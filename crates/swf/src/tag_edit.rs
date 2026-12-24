//! Tag-level SWF editing shared by the Tales UI converters: split a movie into
//! `(code, body)` pairs, filter or rewrite them, and reassemble. Nothing here
//! decodes a tag body, so untouched tags stay byte-identical.

use crate::container::{Signature, assemble, decompress};
use crate::types::Res;

pub const TAG_DEFINE_EDIT_TEXT: u16 = 37;
const IMPORT_TAGS: [u16; 2] = [57, 71];
const SCRIPT_TAGS: [u16; 2] = [72, 82];

pub type RawTags = Vec<(u16, Vec<u8>)>;

/// Bytes of FrameSize RECT + frame rate + frame count at the start of a body.
fn frame_header_len(body: &[u8]) -> Res<usize> {
    let first = *body.first().ok_or("empty movie body")?;
    Ok((5 + 4 * (first >> 3) as usize).div_ceil(8) + 4)
}

fn movie_body(data: &[u8]) -> Res<Vec<u8>> {
    match data.get(..3) {
        Some(b"CWS" | b"FWS") if data.len() >= 8 => Ok(decompress(data)?.body),
        _ => Err("Expected an FWS or CWS menu".into()),
    }
}

/// Every top-level tag as `(code, body)`. Strict: the length field must match
/// and the End tag must be last.
pub fn swf_tags(data: &[u8]) -> Res<RawTags> {
    let body = movie_body(data)?;
    let file_length = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
    if body.len() + 8 != file_length {
        return Err("SWF length mismatch".into());
    }
    let mut offset = frame_header_len(&body)?;
    let mut tags = Vec::new();
    while offset < body.len() {
        let head = body
            .get(offset..offset + 2)
            .ok_or("Truncated SWF tag")?;
        let head = u16::from_le_bytes([head[0], head[1]]);
        offset += 2;
        let mut size = (head & 63) as usize;
        if size == 63 {
            let long = body.get(offset..offset + 4).ok_or("Truncated SWF tag")?;
            size = u32::from_le_bytes([long[0], long[1], long[2], long[3]]) as usize;
            offset += 4;
        }
        if offset + size > body.len() {
            return Err("Truncated SWF tag".into());
        }
        let code = head >> 6;
        tags.push((code, body[offset..offset + size].to_vec()));
        offset += size;
        if code == 0 {
            if offset != body.len() {
                return Err("Trailing data after SWF End tag".into());
            }
            return Ok(tags);
        }
    }
    Err("Missing SWF End tag".into())
}

/// Library names from ImportAssets (57) and ImportAssets2 (71) tags.
pub fn imports(data: &[u8]) -> Res<Vec<String>> {
    swf_tags(data)?
        .into_iter()
        .filter(|(code, _)| IMPORT_TAGS.contains(code))
        .map(|(_, body)| {
            let name = body.split(|&b| b == 0).next().unwrap_or(&[]);
            String::from_utf8(name.to_vec()).map_err(|e| format!("import name is not UTF-8: {e}"))
        })
        .collect()
}

/// Error unless `converted` differs from `source` only in ActionScript tags
/// (DoABC 72 and DoABCDefine 82); returns `converted`.
pub fn verify_script_only(source: &[u8], converted: &[u8]) -> Res<Vec<u8>> {
    let non_script = |data: &[u8]| -> Res<RawTags> {
        Ok(swf_tags(data)?
            .into_iter()
            .filter(|(code, _)| !SCRIPT_TAGS.contains(code))
            .collect())
    };
    if non_script(source)? != non_script(converted)? {
        return Err("UI conversion changed non-ActionScript tags".into());
    }
    Ok(converted.to_vec())
}

pub fn replace_all(data: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i..].starts_with(from) {
            out.extend_from_slice(to);
            i += from.len();
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    out
}

/// Point edit-text fonts at the game's `$MAIN_Font` family. Returns `data`
/// unchanged when nothing matches; otherwise every tag is re-emitted with a long
/// header and a CWS movie is recompressed at zlib level 6.
pub fn remap_menu_fonts(data: &[u8]) -> Res<Vec<u8>> {
    const REMAPS: [(&[u8], &[u8]); 5] = [
        (b"$ChowderHead\0", b"$MAIN_Font\0"),
        (b"$Brush_Script_Std\0", b"$MAIN_Font\0"),
        (b"$Futura_Bold\0", b"$MAIN_Font_Bold\0"),
        (b"$Futura_bold\0", b"$MAIN_Font_Bold\0"),
        (b"$BerlinDemi\0", b"$MAIN_Font_Bold\0"),
    ];
    let tags = swf_tags(data)?;
    let converted: RawTags = tags
        .iter()
        .map(|(code, payload)| {
            if *code != TAG_DEFINE_EDIT_TEXT {
                return (*code, payload.clone());
            }
            let remapped = REMAPS
                .iter()
                .fold(payload.clone(), |acc, (from, to)| replace_all(&acc, from, to));
            (*code, remapped)
        })
        .collect();
    if converted == tags {
        return Ok(data.to_vec());
    }
    let body = movie_body(data)?;
    reassemble(data, &body, &converted)
}

fn reassemble(data: &[u8], body: &[u8], tags: &[(u16, Vec<u8>)]) -> Res<Vec<u8>> {
    let mut new_body = body[..frame_header_len(body)?].to_vec();
    for (code, payload) in tags {
        new_body.extend_from_slice(&(code << 6 | 63).to_le_bytes());
        new_body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        new_body.extend_from_slice(payload);
    }
    let signature = if data.starts_with(b"CWS") { Signature::Zlib } else { Signature::Uncompressed };
    assemble(signature, data[3], &new_body)
}

/// Decompressed copy of a CWS movie that keeps the original header fields
/// (`FWS` + version + length), or the input itself for an FWS movie.
pub fn uncompressed(data: &[u8]) -> Res<Vec<u8>> {
    match data.get(..3) {
        Some(b"CWS") if data.len() >= 8 => {
            let mut out = b"FWS".to_vec();
            out.extend_from_slice(&data[3..8]);
            out.extend(decompress(data)?.body);
            Ok(out)
        }
        Some(b"FWS") => Ok(data.to_vec()),
        _ => Err("Unsupported workshop SWF compression".into()),
    }
}

/// Rebuild an uncompressed movie around `tags`, keeping its header and
/// emitting every tag with a long header.
pub fn rebuild(data: &[u8], tags: &[(u16, Vec<u8>)]) -> Res<Vec<u8>> {
    if data.get(..3) != Some(b"FWS") || data.len() < 8 {
        return Err("Expected an uncompressed movie".into());
    }
    reassemble(data, &data[8..], tags)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn movie(tags: &[(u16, &[u8])], signature: Signature) -> Vec<u8> {
        // RECT with zero-width fields: one byte (nbits = 0), then fps and frame count.
        let mut body = vec![0x00, 0x00, 0x1E, 0x01, 0x00];
        for (code, payload) in tags {
            body.extend(crate::container::write_tag_header(*code, payload.len(), false));
            body.extend_from_slice(payload);
        }
        assemble(signature, 17, &body).unwrap()
    }

    #[test]
    fn splits_tags_and_reads_imports() {
        let swf = movie(&[(57, b"lib.swf\0extra"), (1, b""), (0, b"")], Signature::Zlib);
        let tags = swf_tags(&swf).unwrap();
        assert_eq!(tags.iter().map(|t| t.0).collect::<Vec<_>>(), [57, 1, 0]);
        assert_eq!(imports(&swf).unwrap(), ["lib.swf"]);
    }

    #[test]
    fn rejects_malformed_movies() {
        assert!(swf_tags(b"ZWS\x11\0\0\0\0").is_err());
        let mut swf = movie(&[(1, b""), (0, b"")], Signature::Uncompressed);
        swf[4] ^= 1;
        assert_eq!(swf_tags(&swf).unwrap_err(), "SWF length mismatch");
        let no_end = movie(&[(1, b"")], Signature::Uncompressed);
        assert_eq!(swf_tags(&no_end).unwrap_err(), "Missing SWF End tag");
    }

    #[test]
    fn script_only_verification() {
        let a = movie(&[(82, b"abc"), (1, b""), (0, b"")], Signature::Zlib);
        let b = movie(&[(82, b"xyz"), (1, b""), (0, b"")], Signature::Zlib);
        let c = movie(&[(82, b"abc"), (2, b"shape"), (1, b""), (0, b"")], Signature::Zlib);
        assert_eq!(verify_script_only(&a, &b).unwrap(), b);
        assert!(verify_script_only(&a, &c).is_err());
    }

    #[test]
    fn font_remap_rewrites_only_edit_text() {
        let swf = movie(
            &[(37, b"\x01$Futura_Bold\0"), (82, b"$Futura_Bold\0"), (1, b""), (0, b"")],
            Signature::Zlib,
        );
        let out = remap_menu_fonts(&swf).unwrap();
        let tags = swf_tags(&out).unwrap();
        assert_eq!(tags[0].1, b"\x01$MAIN_Font_Bold\0");
        assert_eq!(tags[1].1, b"$Futura_Bold\0");
        let untouched = movie(&[(37, b"plain"), (0, b"")], Signature::Zlib);
        assert_eq!(remap_menu_fonts(&untouched).unwrap(), untouched);
    }
}
