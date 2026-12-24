//! Choose one of [`tes4`] or [`fo4`] for the archive variant that matches your game, or use [`guess_format`] if you are unsure.
//!
//! # A note on strings
//! The Creation Engine mishandles Unicode, so all strings are binary strings with no encoding (see [`BStr`] and [`BString`]).
//! Archives usually use the writing machine's code page (Windows-1252 for English copies), but that isn't guaranteed.

#![warn(
    clippy::pedantic,
    clippy::single_char_lifetime_names,
    clippy::std_instead_of_core
)]
#![allow(
    unknown_lints,
    clippy::enum_glob_use,
    clippy::missing_errors_doc,
    clippy::struct_field_names
)]

mod cc;
mod containers;
mod derive;
pub mod fo4;
mod guess;
mod hashing;
pub mod incremental;
pub mod manager;
mod io;
pub mod archive_api;
pub mod mod_pack;
pub mod pack;
pub mod pack_fo4_stream;
pub mod source_vfs;
mod protocols;
pub mod ps_audio;
pub mod tes4;
pub mod xbox_tile;
use mk_core::worker_pool;

pub use guess::{FileFormat, guess_format};
pub use archive_api::{
    ArchiveInfo, ArchiveReader, ExtractEvent, archive_entry_count, archive_info, extract_archive_impl,
    extract_one_bounded, extract_one_impl, list_archive_files, visit_archive_files,
};

pub struct Borrowed<'borrow>(pub &'borrow [u8]);

pub struct Copied<'copy>(pub &'copy [u8]);

mod private {
    pub trait Sealed {}
}

use private::Sealed;

pub trait Reader<T>: Sealed {
    type Error;
    type Item;

    fn read(source: T) -> core::result::Result<Self::Item, Self::Error>;
}

pub trait CompressableFrom<T>: Sealed {
    #[must_use]
    fn from_compressed(value: T, decompressed_len: usize) -> Self;

    #[must_use]
    fn from_decompressed(value: T) -> Self;
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CompressionResult {
    Compressed,
    #[default]
    Decompressed,
}

pub trait ReaderWithOptions<T>: Sealed {
    type Error;
    type Item;
    type Options;

    fn read(source: T, options: &Self::Options) -> core::result::Result<Self::Item, Self::Error>;
}

pub use bstr::{BStr, BString, ByteSlice, ByteVec};

pub mod prelude {
    pub use crate::{CompressableFrom as _, Reader as _, ReaderWithOptions as _};
}
