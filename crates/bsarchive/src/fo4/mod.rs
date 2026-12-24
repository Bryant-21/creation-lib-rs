#![doc(alias = "fallout 4")]
#![doc(alias = "starfield")]

//! Fallout 4 and later BA2 archives (Fallout 76, Starfield).
//!
//! Compression is mostly zlib, with lz4 added in Starfield. Texture files are split into chunks so
//! mips can stream at a finer grain.
//!
//! # Reading
//! ```rust
//! use bsarchive_native::{
//!     fo4::{Archive, ArchiveKey, FileWriteOptions},
//!     prelude::*,
//! };
//! use std::{fs, path::Path};
//!
//! fn example() -> Option<()> {
//!     let path = Path::new(r"path/to/fallout4/Data/Fallout4 - Interface.ba2");
//!     let (archive, meta) = Archive::read(path).ok()?;
//!     let key: ArchiveKey = b"Interface/HUDMenu.swf".into();
//!     let file = archive.get(&key)?;
//!     let mut dst = fs::File::create("HUDMenu.swf").ok()?;
//!     let options: FileWriteOptions = meta.into();
//!     file.write(&mut dst, &options).ok()?;
//!     Some(())
//! }
//! ```
//!
//! # Writing
//! ```rust
//! use bsarchive_native::{
//!     fo4::{Archive, ArchiveKey, ArchiveOptions, Chunk, File},
//!     prelude::*,
//! };
//! use std::fs;
//!
//! fn example() -> Option<()> {
//!     let chunk = Chunk::from_decompressed(b"Hello world!\n");
//!     let file: File = [chunk].into_iter().collect();
//!     let key: ArchiveKey = b"hello.txt".into();
//!     let archive: Archive = [(key, file)].into_iter().collect();
//!     let mut dst = fs::File::create("example.ba2").ok()?;
//!     let options = ArchiveOptions::default();
//!     archive.write(&mut dst, &options).ok()?;
//!     Some(())
//! }
//! ```

pub(crate) mod archive;
mod chunk;
mod file;
mod hashing;

pub use self::{
    archive::{
        Archive, Key as ArchiveKey, Options as ArchiveOptions,
        OptionsBuilder as ArchiveOptionsBuilder,
    },
    chunk::{
        Chunk, CompressionOptions as ChunkCompressionOptions,
        CompressionOptionsBuilder as ChunkCompressionOptionsBuilder,
    },
    file::{
        CapacityError as FileCapacityError, DX10 as DX10Header, File, GNMF as GNMFHeader,
        Header as FileHeader, ReadOptions as FileReadOptions,
        ReadOptionsBuilder as FileReadOptionsBuilder, WriteOptions as FileWriteOptions,
        WriteOptionsBuilder as FileWriteOptionsBuilder,
    },
    hashing::{FileHash, Hash, hash_file, hash_file_in_place},
};

use core::num::TryFromIntError;
use directxtex::HResultError;
use lz4_flex::block;
use std::io;

#[non_exhaustive]
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("can not compress the given file because it is already compressed")]
    AlreadyCompressed,

    #[error("can not decompress the given file because it is already decompressed")]
    AlreadyDecompressed,

    #[error(
        "buffer failed to decompress to the expected size... expected {expected} bytes, but got {actual} bytes"
    )]
    DecompressionSizeMismatch { expected: usize, actual: usize },

    #[error("error while working with a dds file")]
    DX10(#[from] HResultError),

    #[error("attempted to write in a format that does not match a file/chunk")]
    FormatMismatch,

    #[error("an operation on two integers would have overflowed and corrupted data")]
    IntegralOverflow,

    #[error("an operation on an integer would have truncated and corrupted data")]
    IntegralTruncation,

    #[error("invalid sentinel read from chunk: {0}")]
    InvalidChunkSentinel(u32),

    #[error("invalid chunk size read from file header: {0}")]
    InvalidChunkSize(u16),

    #[error("invalid format read from archive header: {0}")]
    InvalidFormat(u32),

    #[error("invalid magic read from archive header: {0}")]
    InvalidMagic(u32),

    #[error("invalid version read from archive header: {0}")]
    InvalidVersion(u32),

    #[error(transparent)]
    Io(#[from] io::Error),

    #[error(transparent)]
    LZ4Compress(#[from] block::CompressError),

    #[error(transparent)]
    LZ4Decompress(#[from] block::DecompressError),

    #[error("support for this feature is not yet implemented")]
    NotImplemented,
}

impl From<TryFromIntError> for Error {
    fn from(_: TryFromIntError) -> Self {
        Self::IntegralTruncation
    }
}

pub type Result<T> = core::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CompressionFormat {
    /// Compatible with every game that uses BA2.
    #[default]
    Zip,

    /// Uses lz4's fast decompression to speed up streaming. Starfield or later only.
    LZ4,

    /// Each chunk is an LZ4 frame inside a Fallout 4 (v1/v7/v8) archive, as Asciim0v's Faster Archives packs them.
    /// Fallout 4 reads these only with a plugin that decodes them (FasterArchives.dll).
    LZ4Frame,
}

/// Compression level. Only compatible with [`CompressionFormat::Zip`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CompressionLevel {
    #[default]
    FO4,

    /// Fallout 4 on the Xbox: a smaller window size and a higher level give a better compression ratio.
    FO4Xbox,

    /// Starfield. A custom DEFLATE algorithm with a zlib wrapper gives a good compression ratio.
    SF,

    Custom(u32),
}

impl CompressionLevel {
    pub const FO76: Self = Self::FO4;
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Format {
    /// A GNRL archive can contain any kind of file.
    #[default]
    GNRL,

    /// A DX10 archive can only contain .dds files (Microsoft DirectX).
    DX10,

    /// A GNMF archive can only contain .gnf files (Sony GNM).
    GNMF,
}

#[allow(non_camel_case_types)]
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum Version {
    /// Initial format introduced in Fallout 4.
    #[default]
    v1 = 1,

    /// Introduced in Starfield.
    v2 = 2,

    /// Introduced in Starfield.
    v3 = 3,

    /// Introduced in the Fallout 4 next-gen update.
    v7 = 7,

    /// Introduced in the Fallout 4 next-gen update.
    v8 = 8,
}
