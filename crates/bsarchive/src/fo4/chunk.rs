use crate::{
    containers::CompressableBytes,
    derive,
    fo4::{ArchiveOptions, CompressionFormat, CompressionLevel, Error, FileWriteOptions, Result},
};
use core::ops::RangeInclusive;
use flate2::{Compress, Compression, write::ZlibEncoder};
use libdeflater::Decompressor;
use lz4_flex::block;
use std::cell::RefCell;
use std::io::Write;

thread_local! {
    static LIBDEFLATE_DECOMPRESSOR: RefCell<Decompressor> =
        RefCell::new(Decompressor::new());
}

#[derive(Debug, Default)]
#[repr(transparent)]
pub struct CompressionOptionsBuilder(CompressionOptions);

impl CompressionOptionsBuilder {
    #[must_use]
    pub fn build(self) -> CompressionOptions {
        self.0
    }

    #[must_use]
    pub fn compression_format(mut self, compression_format: CompressionFormat) -> Self {
        self.0.compression_format = compression_format;
        self
    }

    #[must_use]
    pub fn compression_level(mut self, compression_level: CompressionLevel) -> Self {
        self.0.compression_level = compression_level;
        self
    }

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl From<ArchiveOptions> for CompressionOptionsBuilder {
    fn from(value: ArchiveOptions) -> Self {
        (&value).into()
    }
}

impl From<&ArchiveOptions> for CompressionOptionsBuilder {
    fn from(value: &ArchiveOptions) -> Self {
        Self(value.into())
    }
}

impl From<FileWriteOptions> for CompressionOptionsBuilder {
    fn from(value: FileWriteOptions) -> Self {
        (&value).into()
    }
}

impl From<&FileWriteOptions> for CompressionOptionsBuilder {
    fn from(value: &FileWriteOptions) -> Self {
        Self(value.into())
    }
}

/// Common parameters to configure how chunks are compressed.
#[derive(Clone, Copy, Debug, Default)]
pub struct CompressionOptions {
    pub(crate) compression_format: CompressionFormat,
    pub(crate) compression_level: CompressionLevel,
}

impl CompressionOptions {
    #[must_use]
    pub fn builder() -> CompressionOptionsBuilder {
        CompressionOptionsBuilder::new()
    }

    #[must_use]
    pub fn compression_format(&self) -> CompressionFormat {
        self.compression_format
    }

    #[must_use]
    pub fn compression_level(&self) -> CompressionLevel {
        self.compression_level
    }
}

impl From<ArchiveOptions> for CompressionOptions {
    fn from(value: ArchiveOptions) -> Self {
        (&value).into()
    }
}

impl From<&ArchiveOptions> for CompressionOptions {
    fn from(value: &ArchiveOptions) -> Self {
        Self {
            compression_format: value.compression_format(),
            ..Default::default()
        }
    }
}

impl From<FileWriteOptions> for CompressionOptions {
    fn from(value: FileWriteOptions) -> Self {
        (&value).into()
    }
}

impl From<&FileWriteOptions> for CompressionOptions {
    fn from(value: &FileWriteOptions) -> Self {
        Self {
            compression_format: value.compression_format(),
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Chunk<'bytes> {
    pub(crate) bytes: CompressableBytes<'bytes>,
    pub mips: Option<RangeInclusive<u16>>,
}

derive::compressable_bytes!(Chunk: CompressionOptions);

impl Chunk<'_> {
    pub fn compress_into(&self, out: &mut Vec<u8>, options: &CompressionOptions) -> Result<()> {
        if self.is_compressed() {
            Err(Error::AlreadyCompressed)
        } else {
            match options.compression_format {
                CompressionFormat::Zip => match options.compression_level {
                    CompressionLevel::FO4 => {
                        self.compress_into_zlib(out, Compression::default(), 15)
                    }
                    CompressionLevel::FO4Xbox => {
                        self.compress_into_zlib(out, Compression::best(), 12)
                    }
                    CompressionLevel::SF => self.compress_into_zlib(out, Compression::best(), 15),
                    CompressionLevel::Custom(level) => {
                        self.compress_into_zlib(out, Compression::new(level), 15)
                    }
                },
                CompressionFormat::LZ4 => self.compress_into_lz4(out),
                CompressionFormat::LZ4Frame => self.compress_into_lz4_frame(out),
            }
        }
    }

    pub fn decompress_into(&self, out: &mut Vec<u8>, options: &CompressionOptions) -> Result<()> {
        let Some(decompressed_len) = self.decompressed_len() else {
            return Err(Error::AlreadyDecompressed);
        };

        let out_len = match options.compression_format {
            // Faster Archives repacks FO4 chunks as LZ4 frames (magic 04 22 4D 18) in the same zlib-format archive.
            CompressionFormat::Zip | CompressionFormat::LZ4Frame if self.as_bytes().starts_with(&LZ4_FRAME_MAGIC) => {
                let start = out.len();
                lzzzz::lz4f::decompress_to_vec(self.as_bytes(), out).map_err(|err| {
                    out.truncate(start);
                    std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string())
                })?;
                Ok(out.len() - start)
            }
            CompressionFormat::Zip | CompressionFormat::LZ4Frame => self.decompress_into_zlib(out),
            CompressionFormat::LZ4 => {
                let start = out.len();
                out.resize(start + decompressed_len, 0);
                match self.decompress_into_lz4(&mut out[start..]) {
                    Ok(len) => {
                        out.truncate(start + len);
                        Ok(len)
                    }
                    Err(err) => {
                        out.truncate(start);
                        Err(err)
                    }
                }
            }
        }?;

        if out_len == decompressed_len {
            Ok(())
        } else {
            Err(Error::DecompressionSizeMismatch {
                expected: decompressed_len,
                actual: out_len,
            })
        }
    }

    pub(crate) fn copy_with<'other>(&self, bytes: CompressableBytes<'other>) -> Chunk<'other> {
        Chunk {
            bytes,
            mips: self.mips.clone(),
        }
    }

    fn compress_into_lz4(&self, out: &mut Vec<u8>) -> Result<()> {
        let start = out.len();
        let max_size = block::get_maximum_output_size(self.len());
        out.resize(start + max_size, 0);
        match block::compress_into(self.as_bytes(), &mut out[start..]) {
            Ok(len) => {
                out.truncate(start + len);
                Ok(())
            }
            Err(err) => {
                out.truncate(start);
                Err(err.into())
            }
        }
    }

    // Faster Archives' frames: independent 64 KiB blocks, no checksums.
    fn compress_into_lz4_frame(&self, out: &mut Vec<u8>) -> Result<()> {
        let prefs = lzzzz::lz4f::PreferencesBuilder::new()
            .block_size(lzzzz::lz4f::BlockSize::Max64KB)
            .block_mode(lzzzz::lz4f::BlockMode::Independent)
            .build();
        let start = out.len();
        lzzzz::lz4f::compress_to_vec(self.as_bytes(), out, &prefs).map_err(|err| {
            out.truncate(start);
            std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string())
        })?;
        Ok(())
    }

    fn compress_into_zlib(
        &self,
        out: &mut Vec<u8>,
        level: Compression,
        window_bits: u8,
    ) -> Result<()> {
        let mut e = ZlibEncoder::new_with_compress(
            out,
            Compress::new_with_window_bits(level, true, window_bits),
        );
        e.write_all(self.as_bytes())?;
        e.finish()?;
        Ok(())
    }

    fn decompress_into_lz4(&self, out: &mut [u8]) -> Result<usize> {
        let len = block::decompress_into(self.as_bytes(), out)?;
        Ok(len)
    }

    fn decompress_into_zlib(&self, out: &mut Vec<u8>) -> Result<usize> {
        let start = out.len();
        let decompressed_len = self.decompressed_len().ok_or(Error::AlreadyDecompressed)?;
        out.resize(start.saturating_add(decompressed_len), 0);
        let result = LIBDEFLATE_DECOMPRESSOR.with(|cell| {
            cell.borrow_mut()
                .zlib_decompress(self.as_bytes(), &mut out[start..])
        });
        match result {
            Ok(actual) => {
                out.truncate(start + actual);
                Ok(actual)
            }
            Err(err) => {
                out.truncate(start);
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("libdeflate decompression failed: {err:?}"),
                )
                .into())
            }
        }
    }
}

const LZ4_FRAME_MAGIC: [u8; 4] = [0x04, 0x22, 0x4D, 0x18];

#[cfg(test)]
mod tests {
    use super::{Chunk, CompressionOptions};
    use crate::{
        fo4::CompressionFormat,
        prelude::*,
    };

    #[test]
    fn lz4_frame_compression_writes_faster_archives_frames() {
        let payload = (0..200_000).map(|index| (index * 13 % 241) as u8).collect::<Vec<_>>();
        let chunk = Chunk::from_decompressed(payload.as_slice());
        let options = CompressionOptions::builder()
            .compression_format(CompressionFormat::LZ4Frame)
            .build();

        let compressed = chunk.compress(&options).unwrap();
        let bytes = compressed.as_bytes();
        assert_eq!(&bytes[..4], &super::LZ4_FRAME_MAGIC);
        // FLG: version 01, independent blocks, no block/content checksum, no content size; BD: 64 KiB blocks.
        assert_eq!((bytes[4], bytes[5]), (0x60, 0x40));
        // The game's zlib-format reader path (Zip) decodes it too.
        let zip = CompressionOptions::builder().compression_format(CompressionFormat::Zip).build();
        assert_eq!(compressed.decompress(&zip).unwrap().as_bytes(), payload.as_slice());
        assert_eq!(compressed.decompress(&options).unwrap().as_bytes(), payload.as_slice());
    }

}
