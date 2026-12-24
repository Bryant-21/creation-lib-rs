//! Typed SWF tags for the ~12 tags Fallout 4 menus use. Everything else is kept
//! as an opaque [`SwfTag::Raw`]. DoABC bodies stay raw on purpose: the ABC
//! codecs in this crate own them.

use crate::container::write_tag_header;
use crate::shapes::{ShapeDef, parse_shape_records, write_shape_records};
use crate::types::{
    BitReader, BitWriter, Matrix, Rect, Res, Rgba, parse_fill_styles, parse_line_styles,
    ubits_needed, write_fill_styles, write_line_styles,
};

pub const TAG_END: u16 = 0;
pub const TAG_SHOW_FRAME: u16 = 1;
pub const TAG_DEFINE_SHAPE: u16 = 2;
pub const TAG_PLACE_OBJECT: u16 = 4;
pub const TAG_REMOVE_OBJECT: u16 = 5;
pub const TAG_SET_BG_COLOR: u16 = 9;
pub const TAG_DEFINE_SHAPE2: u16 = 22;
pub const TAG_PLACE_OBJECT2: u16 = 26;
pub const TAG_REMOVE_OBJECT2: u16 = 28;
pub const TAG_DEFINE_SHAPE3: u16 = 32;
pub const TAG_DEFINE_SPRITE: u16 = 39;
pub const TAG_FRAME_LABEL: u16 = 43;
pub const TAG_FILE_ATTRIBUTES: u16 = 69;
pub const TAG_SYMBOL_CLASS: u16 = 76;
pub const TAG_METADATA: u16 = 77;
pub const TAG_DO_ABC: u16 = 82;
pub const TAG_DEFINE_SHAPE4: u16 = 83;

/// DefineShape tag code for a shape version (1-4), index 0 unused.
pub const SHAPE_TAG_FOR_VERSION: [u16; 5] = [
    0,
    TAG_DEFINE_SHAPE,
    TAG_DEFINE_SHAPE2,
    TAG_DEFINE_SHAPE3,
    TAG_DEFINE_SHAPE4,
];

pub fn shape_version(tag_id: u16) -> Option<u8> {
    match tag_id {
        TAG_DEFINE_SHAPE => Some(1),
        TAG_DEFINE_SHAPE2 => Some(2),
        TAG_DEFINE_SHAPE3 => Some(3),
        TAG_DEFINE_SHAPE4 => Some(4),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawTag {
    pub tag_id: u16,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct FileAttributes {
    pub has_metadata: bool,
    pub action_script3: bool,
    pub use_network: bool,
    pub use_direct_blit: bool,
    pub use_gpu: bool,
    /// Flags as read; reproduced verbatim so unknown bits survive a round trip.
    pub raw_flags: u32,
}

impl FileAttributes {
    pub fn parse(data: &[u8]) -> Res<Self> {
        if data.len() < 4 {
            return Ok(Self::default());
        }
        let flags = BitReader::new(data).read_ui32()? as u32;
        Ok(Self {
            use_direct_blit: flags & (1 << 6) != 0,
            use_gpu: flags & (1 << 5) != 0,
            has_metadata: flags & (1 << 4) != 0,
            action_script3: flags & (1 << 3) != 0,
            use_network: flags & 1 != 0,
            raw_flags: flags,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let flags = if self.raw_flags != 0 {
            self.raw_flags
        } else {
            (self.use_direct_blit as u32) << 6
                | (self.use_gpu as u32) << 5
                | (self.has_metadata as u32) << 4
                | (self.action_script3 as u32) << 3
                | self.use_network as u32
        };
        flags.to_le_bytes().to_vec()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DefineShapeTag {
    pub shape: ShapeDef,
    pub tag_id: u16,
}

impl DefineShapeTag {
    pub fn parse(data: &[u8], shape_tag_id: u16) -> Res<Self> {
        let version = shape_version(shape_tag_id).ok_or("not a DefineShape tag code")?;
        let has_alpha = version >= 3;
        let mut r = BitReader::new(data);
        let shape_id = r.read_ui16()? as u16;
        let bounds = Rect::parse(&mut r)?;
        r.align();
        let (mut edge_bounds, mut shape_flags) = (None, 0);
        if version >= 4 {
            let e = Rect::parse(&mut r)?;
            r.align();
            edge_bounds = Some([e.xmin, e.ymin, e.xmax, e.ymax]);
            shape_flags = r.read_ui8()? as u8;
        }
        let fill_styles = parse_fill_styles(&mut r, has_alpha)?;
        let line_styles = parse_line_styles(&mut r, version, has_alpha)?;
        let nfb = r.read_ubits(4)? as u32;
        let nlb = r.read_ubits(4)? as u32;
        let records = parse_shape_records(&mut r, nfb, nlb, version)?;
        Ok(Self {
            shape: ShapeDef {
                shape_id,
                bounds: [bounds.xmin, bounds.ymin, bounds.xmax, bounds.ymax],
                fill_styles,
                line_styles,
                records,
                shape_version: version,
                edge_bounds,
                shape_flags,
            },
            tag_id: shape_tag_id,
        })
    }

    pub fn to_bytes(&self) -> Res<Vec<u8>> {
        let s = &self.shape;
        let has_alpha = s.shape_version >= 3;
        let rect = |b: &[i64; 4]| Rect { xmin: b[0], xmax: b[2], ymin: b[1], ymax: b[3] };
        let mut w = BitWriter::new();
        w.write_ui16(s.shape_id as i64);
        rect(&s.bounds).write(&mut w);
        w.align();
        if let (4.., Some(edge)) = (s.shape_version, &s.edge_bounds) {
            rect(edge).write(&mut w);
            w.align();
            w.write_ui8(s.shape_flags as i64);
        }
        write_fill_styles(&mut w, &s.fill_styles, has_alpha)?;
        write_line_styles(&mut w, &s.line_styles, s.shape_version, has_alpha)?;
        let nfb = ubits_needed(s.fill_styles.len() as i64);
        let nlb = ubits_needed(s.line_styles.len() as i64);
        w.write_ubits(4, nfb as i64);
        w.write_ubits(4, nlb as i64);
        write_shape_records(&mut w, &s.records, nfb, nlb, s.shape_version)?;
        w.align();
        Ok(w.into_bytes())
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PlaceObject2 {
    pub depth: u16,
    pub character_id: Option<u16>,
    pub matrix: Option<Matrix>,
    /// Raw CXFORM bytes, kept opaque.
    pub color_transform: Option<Vec<u8>>,
    pub ratio: Option<u16>,
    pub name: Option<String>,
    pub clip_depth: Option<u16>,
    pub clip_actions: Option<Vec<u8>>,
    pub move_: bool,
}

fn non_empty(v: &Option<Vec<u8>>) -> Option<&[u8]> {
    v.as_deref().filter(|b| !b.is_empty())
}

impl PlaceObject2 {
    pub fn parse(data: &[u8]) -> Res<Self> {
        let mut r = BitReader::new(data);
        let flags = r.read_ui8()?;
        let depth = r.read_ui16()? as u16;
        let character_id = if flags & 0x02 != 0 { Some(r.read_ui16()? as u16) } else { None };
        let matrix = if flags & 0x04 != 0 { Some(Matrix::parse(&mut r)?) } else { None };
        r.align();
        let mut color_transform = None;
        if flags & 0x08 != 0 {
            let start = r.tell();
            let has_add = r.read_ubits(1)? != 0;
            let has_mult = r.read_ubits(1)? != 0;
            let nbits = r.read_ubits(4)? as u32;
            for _ in 0..(4 * has_mult as usize + 4 * has_add as usize) {
                r.read_sbits(nbits)?;
            }
            r.align();
            color_transform = Some(data[start..r.tell()].to_vec());
        }
        let ratio = if flags & 0x10 != 0 { Some(r.read_ui16()? as u16) } else { None };
        let name = if flags & 0x20 != 0 { Some(r.read_string()?) } else { None };
        let clip_depth = if flags & 0x40 != 0 { Some(r.read_ui16()? as u16) } else { None };
        let clip_actions = if flags & 0x80 != 0 {
            Some(data.get(r.tell()..).unwrap_or(&[]).to_vec())
        } else {
            None
        };
        Ok(Self {
            depth,
            character_id,
            matrix,
            color_transform,
            ratio,
            name,
            clip_depth,
            clip_actions,
            move_: flags & 0x01 != 0,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut w = BitWriter::new();
        let flags = (non_empty(&self.clip_actions).is_some() as i64) << 7
            | (self.clip_depth.is_some() as i64) << 6
            | (self.name.is_some() as i64) << 5
            | (self.ratio.is_some() as i64) << 4
            | (non_empty(&self.color_transform).is_some() as i64) << 3
            | (self.matrix.is_some() as i64) << 2
            | (self.character_id.is_some() as i64) << 1
            | self.move_ as i64;
        w.write_ui8(flags);
        w.write_ui16(self.depth as i64);
        if let Some(id) = self.character_id {
            w.write_ui16(id as i64);
        }
        if let Some(m) = &self.matrix {
            m.write(&mut w);
            w.align();
        }
        if let Some(ct) = non_empty(&self.color_transform) {
            w.write_bytes(ct);
        }
        if let Some(ratio) = self.ratio {
            w.write_ui16(ratio as i64);
        }
        if let Some(name) = &self.name {
            w.write_string(name);
        }
        if let Some(depth) = self.clip_depth {
            w.write_ui16(depth as i64);
        }
        if let Some(ca) = non_empty(&self.clip_actions) {
            w.write_bytes(ca);
        }
        w.into_bytes()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DefineSprite {
    pub sprite_id: u16,
    pub frame_count: u16,
    pub tags: Vec<SwfTag>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SwfTag {
    End,
    ShowFrame,
    SetBackgroundColor(Rgba),
    FileAttributes(FileAttributes),
    Metadata(String),
    /// `(character_id, class_name)` pairs.
    SymbolClass(Vec<(u16, String)>),
    DefineShape(DefineShapeTag),
    PlaceObject2(PlaceObject2),
    RemoveObject2 { depth: u16 },
    FrameLabel(String),
    DefineSprite(DefineSprite),
    Raw(RawTag),
}

fn trim_nul(data: &[u8]) -> String {
    let end = data.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    String::from_utf8_lossy(&data[..end]).into_owned()
}

pub fn parse_symbol_class(data: &[u8]) -> Res<Vec<(u16, String)>> {
    if data.len() < 2 {
        return Ok(Vec::new());
    }
    let mut r = BitReader::new(data);
    let count = r.read_ui16()?;
    (0..count)
        .map(|_| Ok((r.read_ui16()? as u16, r.read_string()?)))
        .collect()
}

pub fn symbol_class_bytes(symbols: &[(u16, String)]) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write_ui16(symbols.len() as i64);
    for (id, name) in symbols {
        w.write_ui16(*id as i64);
        w.write_string(name);
    }
    w.into_bytes()
}

/// Dispatch parsing by tag code; unknown tags become [`SwfTag::Raw`].
pub fn parse_tag_body(tag_id: u16, data: &[u8]) -> Res<SwfTag> {
    Ok(match tag_id {
        TAG_END => SwfTag::End,
        TAG_SHOW_FRAME => SwfTag::ShowFrame,
        TAG_SET_BG_COLOR => SwfTag::SetBackgroundColor(Rgba::parse_rgb(&mut BitReader::new(data))?),
        TAG_FILE_ATTRIBUTES => SwfTag::FileAttributes(FileAttributes::parse(data)?),
        TAG_SYMBOL_CLASS => SwfTag::SymbolClass(parse_symbol_class(data)?),
        TAG_METADATA => SwfTag::Metadata(trim_nul(data)),
        TAG_DEFINE_SHAPE | TAG_DEFINE_SHAPE2 | TAG_DEFINE_SHAPE3 | TAG_DEFINE_SHAPE4 => {
            SwfTag::DefineShape(DefineShapeTag::parse(data, tag_id)?)
        }
        TAG_PLACE_OBJECT2 => SwfTag::PlaceObject2(PlaceObject2::parse(data)?),
        TAG_REMOVE_OBJECT2 => SwfTag::RemoveObject2 {
            depth: BitReader::new(data).read_ui16()? as u16,
        },
        TAG_FRAME_LABEL => SwfTag::FrameLabel(trim_nul(data)),
        TAG_DEFINE_SPRITE => {
            let mut r = BitReader::new(data);
            let sprite_id = r.read_ui16()? as u16;
            let frame_count = r.read_ui16()? as u16;
            SwfTag::DefineSprite(DefineSprite {
                sprite_id,
                frame_count,
                tags: parse_tag_stream(&data[r.tell()..])?,
            })
        }
        _ => SwfTag::Raw(RawTag { tag_id, data: data.to_vec() }),
    })
}

pub fn write_tag(tag: &SwfTag) -> Res<(u16, Vec<u8>)> {
    Ok(match tag {
        SwfTag::End => (TAG_END, Vec::new()),
        SwfTag::ShowFrame => (TAG_SHOW_FRAME, Vec::new()),
        SwfTag::SetBackgroundColor(c) => {
            let mut w = BitWriter::new();
            c.write_rgb(&mut w);
            (TAG_SET_BG_COLOR, w.into_bytes())
        }
        SwfTag::FileAttributes(f) => (TAG_FILE_ATTRIBUTES, f.to_bytes()),
        SwfTag::Metadata(xml) => {
            let mut b = xml.as_bytes().to_vec();
            b.push(0);
            (TAG_METADATA, b)
        }
        SwfTag::SymbolClass(symbols) => (TAG_SYMBOL_CLASS, symbol_class_bytes(symbols)),
        SwfTag::DefineShape(t) => (t.tag_id, t.to_bytes()?),
        SwfTag::PlaceObject2(p) => (TAG_PLACE_OBJECT2, p.to_bytes()),
        SwfTag::RemoveObject2 { depth } => (TAG_REMOVE_OBJECT2, depth.to_le_bytes().to_vec()),
        SwfTag::FrameLabel(name) => {
            let mut b = name.as_bytes().to_vec();
            b.push(0);
            (TAG_FRAME_LABEL, b)
        }
        SwfTag::DefineSprite(s) => {
            let mut b = s.sprite_id.to_le_bytes().to_vec();
            b.extend_from_slice(&s.frame_count.to_le_bytes());
            b.extend(write_tag_stream(&s.tags)?);
            (TAG_DEFINE_SPRITE, b)
        }
        SwfTag::Raw(raw) => (raw.tag_id, raw.data.clone()),
    })
}

/// Parse a run of tags, stopping after End. A truncated trailing header ends the stream quietly and a body
/// that overruns the buffer is clipped.
pub fn parse_tag_stream(data: &[u8]) -> Res<Vec<SwfTag>> {
    Ok(parse_tag_stream_with_source(data)?.tags)
}

/// A top-level tag as it appeared in the file: its parsed form, whether its header was long, and its exact body bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceTag {
    pub tag: SwfTag,
    pub long_header: bool,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedStream {
    pub tags: Vec<SwfTag>,
    pub source: Vec<SourceTag>,
    /// Bytes the tag loop never consumed (after End, or a truncated header).
    pub trailing: Vec<u8>,
}

/// [`parse_tag_stream`] that also records each tag's original header form and
/// body, so an unedited tag can be written back byte for byte.
pub fn parse_tag_stream_with_source(data: &[u8]) -> Res<ParsedStream> {
    let mut stream = ParsedStream { tags: Vec::new(), source: Vec::new(), trailing: Vec::new() };
    let mut pos = 0;
    while pos + 2 <= data.len() {
        let start = pos;
        let head = u16::from_le_bytes([data[pos], data[pos + 1]]);
        pos += 2;
        let tag_id = head >> 6;
        let mut length = (head & 0x3F) as usize;
        let long_header = length == 0x3F;
        if long_header {
            if pos + 4 > data.len() {
                pos = start;
                break;
            }
            length = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                as usize;
            pos += 4;
        }
        let end = (pos + length).min(data.len());
        let tag = parse_tag_body(tag_id, &data[pos..end])?;
        stream.source.push(SourceTag {
            tag: tag.clone(),
            long_header,
            body: data[pos..end].to_vec(),
        });
        stream.tags.push(tag);
        pos += length;
        if tag_id == TAG_END {
            break;
        }
    }
    stream.trailing = data.get(pos..).unwrap_or(&[]).to_vec();
    Ok(stream)
}

/// Write `tags`, reusing the original header form and body of every tag that is
/// still equal to what was parsed at the same position.
pub fn write_tag_stream_preserving(tags: &[SwfTag], source: &[SourceTag]) -> Res<Vec<u8>> {
    let mut out = Vec::new();
    for (i, tag) in tags.iter().enumerate() {
        match source.get(i).filter(|s| s.tag == *tag) {
            Some(s) => {
                out.extend(write_tag_header(tag_code(tag), s.body.len(), s.long_header));
                out.extend_from_slice(&s.body);
            }
            None => {
                let (id, body) = write_tag(tag)?;
                out.extend(write_tag_header(id, body.len(), false));
                out.extend(body);
            }
        }
    }
    Ok(out)
}

fn tag_code(tag: &SwfTag) -> u16 {
    match tag {
        SwfTag::End => TAG_END,
        SwfTag::ShowFrame => TAG_SHOW_FRAME,
        SwfTag::SetBackgroundColor(_) => TAG_SET_BG_COLOR,
        SwfTag::FileAttributes(_) => TAG_FILE_ATTRIBUTES,
        SwfTag::Metadata(_) => TAG_METADATA,
        SwfTag::SymbolClass(_) => TAG_SYMBOL_CLASS,
        SwfTag::DefineShape(t) => t.tag_id,
        SwfTag::PlaceObject2(_) => TAG_PLACE_OBJECT2,
        SwfTag::RemoveObject2 { .. } => TAG_REMOVE_OBJECT2,
        SwfTag::FrameLabel(_) => TAG_FRAME_LABEL,
        SwfTag::DefineSprite(_) => TAG_DEFINE_SPRITE,
        SwfTag::Raw(raw) => raw.tag_id,
    }
}

pub fn write_tag_stream(tags: &[SwfTag]) -> Res<Vec<u8>> {
    let mut out = Vec::new();
    for tag in tags {
        let (id, body) = write_tag(tag)?;
        out.extend(write_tag_header(id, body.len(), false));
        out.extend(body);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbol_class_layout_and_round_trip() {
        let symbols = vec![(10, "StarRow".to_string()), (0, "Root".to_string())];
        let bytes = symbol_class_bytes(&symbols);
        assert_eq!(bytes, b"\x02\x00\x0a\x00StarRow\x00\x00\x00Root\x00");
        assert_eq!(parse_symbol_class(&bytes).unwrap(), symbols);
        assert_eq!(symbol_class_bytes(&[]), b"\x00\x00");
        assert!(parse_symbol_class(b"\x00\x00").unwrap().is_empty());
        let tag = parse_tag_body(TAG_SYMBOL_CLASS, &bytes).unwrap();
        assert_eq!(write_tag(&tag).unwrap(), (TAG_SYMBOL_CLASS, bytes));
    }

    #[test]
    fn place_object2_round_trip() {
        let place = PlaceObject2 {
            depth: 3,
            character_id: Some(9),
            matrix: Some(Matrix { translate_x: 100, translate_y: -20, ..Matrix::default() }),
            name: Some("starRow".into()),
            move_: false,
            ..PlaceObject2::default()
        };
        let bytes = place.to_bytes();
        assert_eq!(PlaceObject2::parse(&bytes).unwrap(), place);
    }

    #[test]
    fn file_attributes_keep_unknown_bits() {
        let bytes = 0x0000_0188u32.to_le_bytes();
        let fa = FileAttributes::parse(&bytes).unwrap();
        assert!(fa.action_script3);
        assert_eq!(fa.to_bytes(), bytes);
    }
}
