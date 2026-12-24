//! SWF binary parser: `.swf` bytes into a [`SwfDocument`]. FWS and CWS are
//! supported; ZWS (LZMA) is rejected, Fallout 4 menus are CWS.

use std::collections::BTreeMap;
use std::path::Path;

use crate::container::{Signature, decompress};
use crate::shapes::ShapeDef;
use crate::tags::{RawTag, SourceTag, SwfTag, parse_tag_stream_with_source};
use crate::timeline::{DisplayEntry, Frame, SpriteDef, Timeline};
use crate::types::{BitReader, Rect, Res, Rgba};

#[derive(Debug, Clone, PartialEq)]
pub struct SwfHeader {
    pub compression: Signature,
    pub version: u8,
    /// Uncompressed total length as stored in the file.
    pub file_length: u32,
    pub frame_size: Rect,
    pub fps: f64,
    pub frame_count: u16,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SwfDocument {
    pub header: SwfHeader,
    pub background_color: Rgba,
    pub main_timeline: Timeline,
    pub shapes: BTreeMap<u16, ShapeDef>,
    pub sprites: BTreeMap<u16, SpriteDef>,
    pub symbols: Vec<(u16, String)>,
    pub tags: Vec<SwfTag>,
    /// Unparsed tags only.
    pub raw_tags: Vec<RawTag>,
    /// What the file looked like when parsed; `None` for a built document.
    pub source: Option<SourceMovie>,
}

/// The parsed file's original framing, kept so [`crate::writer::write_swf_preserving`] can write unedited
/// parts back byte for byte. Provenance only: never part of document equality.
#[derive(Debug, Clone)]
pub struct SourceMovie {
    pub header: SwfHeader,
    /// Exact FrameSize, frame rate and frame count bytes.
    pub frame_header: Vec<u8>,
    pub tags: Vec<SourceTag>,
    pub trailing: Vec<u8>,
}

impl PartialEq for SourceMovie {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl SwfDocument {
    pub fn new(header: SwfHeader) -> Self {
        Self {
            header,
            background_color: Rgba::new(0x33, 0x33, 0x33, 255),
            main_timeline: Timeline::default(),
            shapes: BTreeMap::new(),
            sprites: BTreeMap::new(),
            symbols: Vec::new(),
            tags: Vec::new(),
            raw_tags: Vec::new(),
            source: None,
        }
    }
}

pub fn parse_swf(data: &[u8]) -> Res<SwfDocument> {
    let movie = decompress(data)?;
    let mut r = BitReader::new(&movie.body);
    let frame_size = Rect::parse(&mut r)?;
    r.align();
    let fps = (r.read_ui16()? >> 8) as f64;
    let frame_count = r.read_ui16()? as u16;
    let header = SwfHeader {
        compression: movie.signature,
        version: movie.version,
        file_length: u32::from_le_bytes([data[4], data[5], data[6], data[7]]),
        frame_size,
        fps,
        frame_count,
    };
    let frame_header = movie.body[..r.tell()].to_vec();
    let stream = parse_tag_stream_with_source(&movie.body[r.tell()..])?;
    let mut doc = SwfDocument::new(header.clone());
    build_document(&mut doc, stream.tags);
    doc.source = Some(SourceMovie {
        header,
        frame_header,
        tags: stream.source,
        trailing: stream.trailing,
    });
    Ok(doc)
}

pub fn parse_swf_file(path: impl AsRef<Path>) -> Res<SwfDocument> {
    let path = path.as_ref();
    let data = source_vfs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    parse_swf(&data)
}

/// Fill the document's derived views (timeline, shapes, sprites, symbols) from
/// `tags` and store the tags on the document.
pub fn build_document(doc: &mut SwfDocument, tags: Vec<SwfTag>) {
    let mut frame = Frame::default();
    for tag in &tags {
        match tag {
            SwfTag::SetBackgroundColor(color) => doc.background_color = *color,
            SwfTag::SymbolClass(symbols) => doc.symbols.extend(symbols.iter().cloned()),
            SwfTag::DefineShape(t) => {
                doc.shapes.insert(t.shape.shape_id, t.shape.clone());
            }
            SwfTag::DefineSprite(s) => {
                let mut timeline = Timeline::default();
                let mut sprite_frame = Frame::default();
                for inner in &s.tags {
                    if let SwfTag::ShowFrame = inner {
                        timeline.frames.push(std::mem::take(&mut sprite_frame));
                    } else {
                        apply_display_tag(&mut sprite_frame, inner, false);
                    }
                }
                doc.sprites
                    .insert(s.sprite_id, SpriteDef { sprite_id: s.sprite_id, timeline });
            }
            SwfTag::ShowFrame => doc.main_timeline.frames.push(std::mem::take(&mut frame)),
            SwfTag::Raw(raw) => doc.raw_tags.push(raw.clone()),
            other => apply_display_tag(&mut frame, other, true),
        }
    }
    doc.tags = tags;
}

/// Sprite timelines (`full == false`) drop color transform, ratio and clip depth.
fn apply_display_tag(frame: &mut Frame, tag: &SwfTag, full: bool) {
    match tag {
        SwfTag::PlaceObject2(p) => {
            if let Some(character_id) = p.character_id {
                let mut entry = DisplayEntry::new(character_id, p.matrix.unwrap_or_default());
                entry.name = p.name.clone();
                if full {
                    entry.color_transform = p.color_transform.clone();
                    entry.ratio = p.ratio;
                    entry.clip_depth = p.clip_depth;
                }
                frame.place(p.depth, entry);
            } else if let (true, Some(matrix)) = (p.move_, p.matrix) {
                frame.update_transform(p.depth, matrix);
            }
        }
        SwfTag::RemoveObject2 { depth } => frame.remove(*depth),
        SwfTag::FrameLabel(name) => frame.label = Some(name.clone()),
        _ => {}
    }
}
