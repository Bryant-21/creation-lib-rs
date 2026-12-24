//! Serialize a [`SwfDocument`] to `.swf`.
//!
//! [`write_swf`] re-encodes every typed tag as CWS (zlib), version 17 unless the document or caller says
//! otherwise. Bit widths are re-minimized and tag headers shortened, so the output is not byte-identical to a
//! real menu SWF. [`write_swf_preserving`] keeps the original bytes of every unedited part of a parsed
//! document, so parse then write reproduces the movie body exactly. Use the byte-exact tag-span editors
//! (`inject`, `tag_edit`) to change real menus.

use std::path::Path;

use crate::container::{Signature, assemble};
use crate::parser::SwfDocument;
use crate::tags::{write_tag_stream, write_tag_stream_preserving};
use crate::types::{BitWriter, Res};

fn encode_frame_header(doc: &SwfDocument) -> Res<Vec<u8>> {
    let fps = doc.header.fps as i64;
    if !(0..=255).contains(&fps) {
        return Err(format!("frame rate {fps} does not fit the 8.8 header field"));
    }
    let mut w = BitWriter::new();
    doc.header.frame_size.write(&mut w);
    w.align();
    w.write_ui16(fps << 8);
    w.write_ui16(doc.header.frame_count as i64);
    Ok(w.into_bytes())
}

/// The decompressed movie body: FrameSize, frame rate, frame count, tags.
pub fn write_swf_body(doc: &SwfDocument) -> Res<Vec<u8>> {
    let mut body = encode_frame_header(doc)?;
    body.extend(write_tag_stream(&doc.tags)?);
    Ok(body)
}

/// Like [`write_swf_body`], reusing the parsed file's frame header, tag headers
/// and tag bodies wherever the document still matches them.
pub fn write_swf_body_preserving(doc: &SwfDocument) -> Res<Vec<u8>> {
    let Some(source) = &doc.source else {
        return write_swf_body(doc);
    };
    let unchanged = doc.header.frame_size == source.header.frame_size
        && doc.header.fps == source.header.fps
        && doc.header.frame_count == source.header.frame_count;
    let mut body = if unchanged { source.frame_header.clone() } else { encode_frame_header(doc)? };
    body.extend(write_tag_stream_preserving(&doc.tags, &source.tags)?);
    if doc.tags.len() == source.tags.len() {
        body.extend_from_slice(&source.trailing);
    }
    Ok(body)
}

fn effective_version(doc: &SwfDocument, version: Option<u8>) -> u8 {
    version
        .filter(|&v| v != 0)
        .or(Some(doc.header.version).filter(|&v| v != 0))
        .unwrap_or(17)
}

pub fn write_swf(doc: &SwfDocument, version: Option<u8>) -> Res<Vec<u8>> {
    assemble(Signature::Zlib, effective_version(doc, version), &write_swf_body(doc)?)
}

/// Keeps the document's own container (FWS or CWS); a ZWS source is written as CWS.
pub fn write_swf_preserving(doc: &SwfDocument, version: Option<u8>) -> Res<Vec<u8>> {
    let signature = match doc.header.compression {
        Signature::Uncompressed => Signature::Uncompressed,
        Signature::Zlib | Signature::Lzma => Signature::Zlib,
    };
    assemble(signature, effective_version(doc, version), &write_swf_body_preserving(doc)?)
}

pub fn write_swf_file(doc: &SwfDocument, path: impl AsRef<Path>, version: Option<u8>) -> Res<()> {
    let path = path.as_ref();
    std::fs::write(path, write_swf(doc, version)?)
        .map_err(|e| format!("write {}: {e}", path.display()))
}
