//! Native Xbox One texture tiling for FO4 Xbox BA2s: standard DDS in, "XBOX" DDS (tile mode 13) out.
//! Clean-room reimplementation of the `xtexconv -xbox` behaviour documented from black-box vectors.

use core::slice;
use directxtex::{
    DDS_FLAGS, DXGI_FORMAT, ScratchImage, TEX_COMPRESS_FLAGS, TEX_DIMENSION, TEX_FILTER_FLAGS,
    TEX_THRESHOLD_DEFAULT,
};

pub const XBOX_TILE_MODE: u32 = 13;
const HEADER_LEN: usize = 164;
const BASE_ALIGNMENT: u32 = 256;
const XDK_VERSION: u32 = 13202;

/// (pixels per element side, bytes per element) for every format the tiler is verified on.
fn element_info(format: DXGI_FORMAT) -> Option<(usize, usize)> {
    use DXGI_FORMAT as F;
    Some(match format {
        F::DXGI_FORMAT_BC1_UNORM | F::DXGI_FORMAT_BC1_UNORM_SRGB | F::DXGI_FORMAT_BC4_UNORM => (4, 8),
        F::DXGI_FORMAT_BC3_UNORM | F::DXGI_FORMAT_BC5_UNORM | F::DXGI_FORMAT_BC7_UNORM => (4, 16),
        F::DXGI_FORMAT_R8_UNORM => (1, 1),
        F::DXGI_FORMAT_R8G8_UNORM | F::DXGI_FORMAT_B5G6R5_UNORM => (1, 2),
        F::DXGI_FORMAT_R8G8B8A8_UNORM | F::DXGI_FORMAT_B8G8R8A8_UNORM | F::DXGI_FORMAT_B8G8R8X8_UNORM => (1, 4),
        F::DXGI_FORMAT_R16G16B16A16_FLOAT => (1, 8),
        _ => return None,
    })
}

struct MipSlot {
    pitch: usize,
    size: usize,
}

fn mip_slots(bd: usize, bpe: usize, width: usize, height: usize, mips: usize) -> Vec<MipSlot> {
    let (w, h) = if mips > 1 { (width.next_power_of_two(), height.next_power_of_two()) } else { (width, height) };
    (0..mips)
        .map(|m| {
            let ew = usize::max(1, w >> m).div_ceil(bd);
            let eh = usize::max(1, h >> m).div_ceil(bd);
            let pitch = ew.next_multiple_of(8);
            MipSlot { pitch, size: (pitch * eh.next_multiple_of(8) * bpe).next_multiple_of(256) }
        })
        .collect()
}

fn slot_count(faces: usize, mips: usize) -> usize {
    if mips > 1 { faces.next_power_of_two() } else { faces }
}

/// Bytes each mip occupies in the tiled payload, including phantom cube-face / array-slice slots. Mips are stored mip-major
/// and back to back. `faces` = array size × 6 for cubes.
#[must_use]
pub fn xbox_mip_sizes(format: DXGI_FORMAT, width: usize, height: usize, mips: usize, faces: usize) -> Option<Vec<usize>> {
    let (bd, bpe) = element_info(format)?;
    let slots = slot_count(faces, mips);
    Some(mip_slots(bd, bpe, width, height, mips).iter().map(|s| s.size * slots).collect())
}

fn morton8(x: usize, y: usize) -> usize {
    (x & 1) | ((y & 1) << 1) | ((x & 2) << 1) | ((y & 2) << 2) | ((x & 4) << 2) | ((y & 4) << 3)
}

/// Tiles a standard DDS (legacy or DX10 header) into the Xbox DDS layout used by FO4 Xbox BA2s.
/// Single-mip inputs larger than 1x1 get a full mip chain from DirectXTex first (BC formats are re-encoded).
pub fn tile_dds_for_xbox(dds: &[u8]) -> Result<Vec<u8>, String> {
    if dds.len() >= 88 && &dds[..4] == b"DDS " && &dds[84..88] == b"XBOX" {
        return Err("input is already an Xbox-tiled DDS".into());
    }
    let mut scratch = ScratchImage::load_dds(dds, DDS_FLAGS::DDS_FLAGS_NONE, None, None)
        .map_err(|err| format!("could not read DDS: {err}"))?;
    let meta = scratch.metadata().clone();
    if meta.dimension != TEX_DIMENSION::TEX_DIMENSION_TEXTURE2D || meta.depth != 1 {
        return Err(format!("unsupported texture dimension {:?} (only 2D textures and cubemaps tile)", meta.dimension));
    }
    let format = meta.format;
    let (bd, bpe) =
        element_info(format).ok_or_else(|| format!("unsupported DXGI format {} for Xbox tiling", format.bits()))?;

    if meta.mip_levels == 1 && (meta.width > 1 || meta.height > 1) {
        scratch = generate_full_chain(&scratch, format).map_err(|err| format!("mip generation failed: {err}"))?;
    }
    let meta = scratch.metadata().clone();
    let mips = meta.mip_levels;
    let faces = meta.array_size;
    let cube = meta.is_cubemap();

    let alpha_mode: u32 = if !format.has_alpha() {
        0
    } else if all_alpha_at_least_253(&scratch, format).map_err(|err| format!("alpha check failed: {err}"))? {
        3
    } else {
        1
    };

    let slots_per_mip = slot_count(faces, mips);
    let layout = mip_slots(bd, bpe, meta.width, meta.height, mips);
    let data_size: usize = layout.iter().map(|s| s.size * slots_per_mip).sum();
    let mut out = vec![0u8; HEADER_LEN + data_size];
    write_header(&mut out, &meta, bd, bpe, cube, alpha_mode, data_size)?;

    let force_x = format == DXGI_FORMAT::DXGI_FORMAT_B8G8R8X8_UNORM;
    let mut mip_base = HEADER_LEN;
    for (m, slot) in layout.iter().enumerate() {
        let ew_src = usize::max(1, meta.width >> m).div_ceil(bd);
        let eh_src = usize::max(1, meta.height >> m).div_ceil(bd);
        for face in 0..faces {
            let image = scratch.image(m, face, 0).ok_or("missing subresource")?;
            // SAFETY: DirectXTex owns `slice_pitch` bytes at `pixels` for the life of `scratch`.
            let pixels = unsafe { slice::from_raw_parts(image.pixels, image.slice_pitch) };
            let base = mip_base + face * slot.size;
            for y in 0..eh_src {
                let row = &pixels[y * image.row_pitch..];
                for x in 0..ew_src {
                    let tile = (y >> 3) * (slot.pitch >> 3) + (x >> 3);
                    let dst = base + (tile * 64 + morton8(x & 7, y & 7)) * bpe;
                    out[dst..dst + bpe].copy_from_slice(&row[x * bpe..x * bpe + bpe]);
                    if force_x {
                        out[dst + 3] = 0xFF;
                    }
                }
            }
        }
        mip_base += slot.size * slots_per_mip;
    }
    Ok(out)
}

/// xtexconv's opaque cut-off is alpha/255 >= 0.99 on decoded alpha; DirectXTex's `IsAlphaAllOpaque` rejects 253.
fn all_alpha_at_least_253(scratch: &ScratchImage, format: DXGI_FORMAT) -> Result<bool, directxtex::HResultError> {
    let rgba8 = DXGI_FORMAT::DXGI_FORMAT_R8G8B8A8_UNORM;
    let decoded = if format == rgba8 || format == DXGI_FORMAT::DXGI_FORMAT_B8G8R8A8_UNORM {
        None
    } else if format.is_compressed() {
        Some(scratch.decompress(rgba8)?)
    } else {
        Some(scratch.convert(rgba8, TEX_FILTER_FLAGS::TEX_FILTER_FORCE_NON_WIC, TEX_THRESHOLD_DEFAULT)?)
    };
    let images = decoded.as_ref().unwrap_or(scratch).images();
    Ok(images.iter().all(|image| {
        // SAFETY: DirectXTex owns `slice_pitch` bytes at `pixels` for the life of the scratch image.
        let pixels = unsafe { slice::from_raw_parts(image.pixels, image.slice_pitch) };
        (0..image.height).all(|y| {
            pixels[y * image.row_pitch..][..image.width * 4].chunks_exact(4).all(|texel| texel[3] >= 253)
        })
    }))
}

fn generate_full_chain(scratch: &ScratchImage, format: DXGI_FORMAT) -> Result<ScratchImage, directxtex::HResultError> {
    if !format.is_compressed() {
        return scratch.generate_mip_maps(TEX_FILTER_FLAGS::TEX_FILTER_FORCE_NON_WIC, 0);
    }
    let chain = scratch
        .decompress(DXGI_FORMAT::DXGI_FORMAT_UNKNOWN)?
        .generate_mip_maps(TEX_FILTER_FLAGS::TEX_FILTER_FORCE_NON_WIC, 0)?;
    chain.compress(format, TEX_COMPRESS_FLAGS::TEX_COMPRESS_PARALLEL, TEX_THRESHOLD_DEFAULT)
}

fn write_header(
    out: &mut [u8],
    meta: &directxtex::TexMetadata,
    bd: usize,
    bpe: usize,
    cube: bool,
    alpha_mode: u32,
    data_size: usize,
) -> Result<(), String> {
    let u32_of = |v: usize| u32::try_from(v).map_err(|_| "texture too large".to_string());
    let compressed = bd == 4;
    let linear = if compressed {
        meta.width.div_ceil(4).max(1) * meta.height.div_ceil(4).max(1) * bpe
    } else {
        meta.width * bpe
    };
    let mut caps = 0x1000u32;
    if meta.mip_levels > 1 {
        caps |= 0x40_0008;
    }
    if cube {
        caps |= 0x8;
    }
    let fields: [(usize, u32); 20] = [
        (0, u32::from_le_bytes(*b"DDS ")),
        (4, 124),
        (8, if compressed { 0x000A_1007 } else { 0x0002_100F }),
        (12, u32_of(meta.height)?),
        (16, u32_of(meta.width)?),
        (20, u32_of(linear)?),
        (24, 1),
        (28, u32_of(meta.mip_levels)?),
        (76, 32),
        (80, 4),
        (84, u32::from_le_bytes(*b"XBOX")),
        (108, caps),
        (112, if cube { 0xFE00 } else { 0 }),
        (128, meta.format.bits()),
        (132, 3),
        (136, if cube { 4 } else { 0 }),
        (140, u32_of(if cube { meta.array_size / 6 } else { meta.array_size })?),
        (144, alpha_mode),
        (148, XBOX_TILE_MODE),
        (152, BASE_ALIGNMENT),
    ];
    for (offset, value) in fields.into_iter().chain([(156, u32_of(data_size)?), (160, XDK_VERSION)]) {
        out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    Ok(())
}
