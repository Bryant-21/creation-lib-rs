//! Table-driven BC1, BC3, BC4 and BC5 decoding with DirectXTex's exact RGBA8 output, replacing its float-vector path (10 to 26 ns a pixel).
//! Each output byte depends only on one channel's two endpoints and the selector, so the tables are captured once from DirectXTex
//! on a synthetic image.

use std::sync::OnceLock;

use super::*;

fn directxtex_rgba8(format: DXGI_FORMAT, width: usize, height: usize, blocks: &[u8]) -> Option<Vec<u8>> {
    let mut scratch = ScratchImage::default();
    scratch.initialize_2d(format, width, height, 1, 1, CP_FLAGS::CP_FLAGS_NONE).ok()?;
    scratch.pixels_mut().get_mut(..blocks.len())?.copy_from_slice(blocks);
    let decoded = scratch.image(0, 0, 0)?.decompress(DXGI_FORMAT::DXGI_FORMAT_R8G8B8A8_UNORM).ok()?;
    packed_pixels_from_image(decoded.image(0, 0, 0)?, false, false).ok()
}

/// `[three-colour mode][endpoint 0][endpoint 1][selector]` for a 5-bit and a 6-bit colour channel.
struct ColorTables {
    five: Vec<u8>,
    six: Vec<u8>,
}

fn color_tables(srgb: bool) -> Option<&'static ColorTables> {
    static TABLES: [OnceLock<Option<ColorTables>>; 2] = [OnceLock::new(), OnceLock::new()];
    TABLES[usize::from(srgb)]
        .get_or_init(|| {
            let format = if srgb { DXGI_FORMAT::DXGI_FORMAT_BC1_UNORM_SRGB } else { DXGI_FORMAT::DXGI_FORMAT_BC1_UNORM };
            Some(ColorTables { five: color_table(format, 5)?, six: color_table(format, 6)? })
        })
        .as_ref()
}

/// One channel's table, read from blue (5 bits; red decodes the same way) or green (6 bits).
fn color_table(format: DXGI_FORMAT, bits: u32) -> Option<Vec<u8>> {
    let levels = 1usize << bits;
    let (shift, channel) = if bits == 5 { (0, 2) } else { (5, 1) };
    let mut blocks = Vec::with_capacity(2 * levels * levels * 8);
    for three in [false, true] {
        // Red orders the two colours: c0 > c1 is the four-colour mode, c0 < c1 the three-colour one.
        let (red0, red1) = if three { (0u16, 1u16) } else { (1, 0) };
        for e0 in 0..levels as u16 {
            for e1 in 0..levels as u16 {
                blocks.extend_from_slice(&(red0 << 11 | e0 << shift).to_le_bytes());
                blocks.extend_from_slice(&(red1 << 11 | e1 << shift).to_le_bytes());
                // Pixel i selects i % 4.
                blocks.extend_from_slice(&0xE4E4_E4E4u32.to_le_bytes());
            }
        }
    }
    let width = levels * 4;
    let rgba = directxtex_rgba8(format, width, 2 * levels * 4, &blocks)?;
    let mut table = vec![0u8; 2 * levels * levels * 4];
    for (block, entry) in table.chunks_exact_mut(4).enumerate() {
        let (bx, by) = (block % levels, block / levels);
        for (selector, value) in entry.iter_mut().enumerate() {
            *value = rgba[(by * 4 * width + bx * 4 + selector) * 4 + channel];
        }
    }
    Some(table)
}

#[derive(Clone, Copy)]
enum Ramp {
    Bc3Alpha,
    Bc4Unorm,
    Bc5Snorm,
}

/// `[endpoint 0][endpoint 1][index]` of an eight-value ramp block, holding the whole pixel because the other channels depend on
/// the format (BC4 repeats red, BC5 biases the missing blue).
type RampTable = Vec<[u8; 4]>;

fn ramp_table(ramp: Ramp) -> Option<&'static RampTable> {
    static TABLES: [OnceLock<Option<RampTable>>; 3] = [OnceLock::new(), OnceLock::new(), OnceLock::new()];
    TABLES[ramp as usize]
        .get_or_init(|| {
            let format = match ramp {
                Ramp::Bc3Alpha => DXGI_FORMAT::DXGI_FORMAT_BC3_UNORM,
                Ramp::Bc4Unorm => DXGI_FORMAT::DXGI_FORMAT_BC4_UNORM,
                Ramp::Bc5Snorm => DXGI_FORMAT::DXGI_FORMAT_BC5_SNORM,
            };
            let indices = (0..16u64).fold(0, |bits, pixel| bits | (pixel & 7) << (3 * pixel));
            let mut blocks = Vec::with_capacity(65536 * 16);
            for e0 in 0..=255u8 {
                for e1 in 0..=255u8 {
                    let mut block = [0u8; 8];
                    block[0] = e0;
                    block[1] = e1;
                    block[2..].copy_from_slice(&indices.to_le_bytes()[..6]);
                    blocks.extend_from_slice(&block);
                    match ramp {
                        Ramp::Bc3Alpha => blocks.extend_from_slice(&[0; 8]),
                        Ramp::Bc4Unorm => {}
                        Ramp::Bc5Snorm => blocks.extend_from_slice(&block),
                    }
                }
            }
            let rgba = directxtex_rgba8(format, 1024, 1024, &blocks)?;
            let pixels: &[[u8; 4]] = rgba.as_chunks().0;
            Some(
                (0..65536 * 8)
                    .map(|entry| {
                        let (block, index) = (entry / 8, entry % 8);
                        pixels[((block / 256) * 4 + index / 4) * 1024 + (block % 256) * 4 + index % 4]
                    })
                    .collect(),
            )
        })
        .as_ref()
}

fn color_block(tables: &ColorTables, block: &[u8], bc1: bool) -> [[u8; 4]; 16] {
    let c0 = u16::from_le_bytes([block[0], block[1]]);
    let c1 = u16::from_le_bytes([block[2], block[3]]);
    let three = bc1 && c0 <= c1;
    let mode = usize::from(three);
    let five = |shift: u32, selector: usize| {
        tables.five[((mode << 5 | usize::from(c0 >> shift & 31)) << 5 | usize::from(c1 >> shift & 31)) << 2 | selector]
    };
    let six = |selector: usize| {
        tables.six[((mode << 6 | usize::from(c0 >> 5 & 63)) << 6 | usize::from(c1 >> 5 & 63)) << 2 | selector]
    };
    let palette: [[u8; 4]; 4] = std::array::from_fn(|selector| {
        [five(11, selector), six(selector), five(0, selector), if three && selector == 3 { 0 } else { 255 }]
    });
    let selectors = u32::from_le_bytes([block[4], block[5], block[6], block[7]]);
    std::array::from_fn(|pixel| palette[(selectors >> (2 * pixel) & 3) as usize])
}

fn ramp_block(table: &RampTable, block: &[u8]) -> [[u8; 4]; 16] {
    let entry = (usize::from(block[0]) << 8 | usize::from(block[1])) << 3;
    let indices = u64::from_le_bytes([block[2], block[3], block[4], block[5], block[6], block[7], 0, 0]);
    std::array::from_fn(|pixel| table[entry | (indices >> (3 * pixel) & 7) as usize])
}

fn decode_blocks(image: &Image, block_bytes: usize, decode: impl Fn(&[u8]) -> [[u8; 4]; 16]) -> Option<Vec<u8>> {
    let (width, height) = (image.width, image.height);
    let (blocks_x, blocks_y) = (width.div_ceil(4), height.div_ceil(4));
    if image.pixels.is_null()
        || image.row_pitch < blocks_x * block_bytes
        || image.slice_pitch < blocks_y.checked_mul(image.row_pitch)?
    {
        return None;
    }
    let source = unsafe { slice::from_raw_parts(image.pixels.cast_const(), image.slice_pitch) };
    let mut rgba = vec![0u8; width.checked_mul(height)?.checked_mul(4)?];
    for by in 0..blocks_y {
        let row = &source[by * image.row_pitch..];
        for bx in 0..blocks_x {
            let pixels = decode(&row[bx * block_bytes..][..block_bytes]);
            let across = (width - bx * 4).min(4);
            for y in 0..(height - by * 4).min(4) {
                let at = ((by * 4 + y) * width + bx * 4) * 4;
                rgba[at..at + across * 4].copy_from_slice(pixels[y * 4..y * 4 + across].as_flattened());
            }
        }
    }
    Some(rgba)
}

/// Packed RGBA8, byte for byte what `Image::decompress` to R8G8B8A8_UNORM gives.
/// `None` for a format without tables.
pub(crate) fn decompress_rgba8(image: &Image) -> Option<Vec<u8>> {
    match image.format {
        DXGI_FORMAT::DXGI_FORMAT_BC1_UNORM | DXGI_FORMAT::DXGI_FORMAT_BC1_UNORM_SRGB => {
            let colors = color_tables(image.format == DXGI_FORMAT::DXGI_FORMAT_BC1_UNORM_SRGB)?;
            decode_blocks(image, 8, |block| color_block(colors, block, true))
        }
        DXGI_FORMAT::DXGI_FORMAT_BC3_UNORM | DXGI_FORMAT::DXGI_FORMAT_BC3_UNORM_SRGB => {
            let colors = color_tables(image.format == DXGI_FORMAT::DXGI_FORMAT_BC3_UNORM_SRGB)?;
            let alpha = ramp_table(Ramp::Bc3Alpha)?;
            decode_blocks(image, 16, |block| {
                let mut pixels = color_block(colors, &block[8..], false);
                for (pixel, alpha) in pixels.iter_mut().zip(ramp_block(alpha, block)) {
                    pixel[3] = alpha[3];
                }
                pixels
            })
        }
        DXGI_FORMAT::DXGI_FORMAT_BC4_UNORM => {
            let red = ramp_table(Ramp::Bc4Unorm)?;
            decode_blocks(image, 8, |block| ramp_block(red, block))
        }
        DXGI_FORMAT::DXGI_FORMAT_BC5_SNORM => {
            let ramp = ramp_table(Ramp::Bc5Snorm)?;
            decode_blocks(image, 16, |block| {
                let (red, green) = (ramp_block(ramp, block), ramp_block(ramp, &block[8..]));
                std::array::from_fn(|pixel| [red[pixel][0], green[pixel][1], red[pixel][2], red[pixel][3]])
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORMATS: [(DXGI_FORMAT, usize); 6] = [
        (DXGI_FORMAT::DXGI_FORMAT_BC1_UNORM, 8),
        (DXGI_FORMAT::DXGI_FORMAT_BC1_UNORM_SRGB, 8),
        (DXGI_FORMAT::DXGI_FORMAT_BC3_UNORM, 16),
        (DXGI_FORMAT::DXGI_FORMAT_BC3_UNORM_SRGB, 16),
        (DXGI_FORMAT::DXGI_FORMAT_BC4_UNORM, 8),
        (DXGI_FORMAT::DXGI_FORMAT_BC5_SNORM, 16),
    ];

    /// xorshift bytes; every seventh block gets equal endpoints in each of its halves.
    fn noise_blocks(seed: u64, blocks: usize, block_bytes: usize) -> Vec<u8> {
        let mut state = seed | 1;
        let mut bytes: Vec<u8> = (0..blocks * block_bytes)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 32) as u8
            })
            .collect();
        for block in bytes.chunks_exact_mut(block_bytes).step_by(7) {
            for half in block.chunks_exact_mut(8) {
                half[1] = half[0];
                half.copy_within(0..2, 2);
            }
        }
        bytes
    }

    #[test]
    fn random_blocks_decode_as_directxtex_decodes_them() {
        for (index, (format, block_bytes)) in FORMATS.into_iter().enumerate() {
            for (width, height) in [(256usize, 256usize), (13, 7), (5, 4), (2, 2), (1, 1)] {
                let blocks = noise_blocks(0x9E37_79B9 + index as u64 + width as u64, width.div_ceil(4) * height.div_ceil(4), block_bytes);
                let mut scratch = ScratchImage::default();
                scratch.initialize_2d(format, width, height, 1, 1, CP_FLAGS::CP_FLAGS_NONE).unwrap();
                scratch.pixels_mut()[..blocks.len()].copy_from_slice(&blocks);
                let image = scratch.image(0, 0, 0).unwrap();
                let reference = image.decompress(DXGI_FORMAT::DXGI_FORMAT_R8G8B8A8_UNORM).unwrap();
                let expected = packed_pixels_from_image(reference.image(0, 0, 0).unwrap(), false, false).unwrap();
                let decoded = decompress_rgba8(image).unwrap();
                let first = decoded.iter().zip(&expected).position(|(ours, theirs)| ours != theirs);
                assert_eq!(first, None, "dxgi {} {width}x{height}: first differing byte", format.bits());
                assert_eq!(decoded.len(), expected.len());
            }
        }
    }

}
