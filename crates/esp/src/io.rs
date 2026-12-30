use super::*;
use flate2::read::DeflateDecoder;

pub(crate) fn read_u16(data: &[u8], offset: usize) -> EspResult<u16> {
    if offset + 2 > data.len() {
        return Err(EspError::value(format!("u16 read past end at offset {offset}")));
    }
    Ok(u16::from_le_bytes([data[offset], data[offset + 1]]))
}

pub(crate) fn read_u32(data: &[u8], offset: usize) -> EspResult<u32> {
    if offset + 4 > data.len() {
        return Err(EspError::value(format!("u32 read past end at offset {offset}")));
    }
    Ok(u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ]))
}

pub(crate) fn read_i32(data: &[u8], offset: usize) -> EspResult<i32> {
    Ok(read_u32(data, offset)? as i32)
}

pub(crate) fn detect_header_size(data: &[u8]) -> usize {
    if data.len() < MODERN_HEADER_SIZE {
        return MODERN_HEADER_SIZE;
    }
    if &data[..4] != b"TES4" {
        return MODERN_HEADER_SIZE;
    }
    let tes4_data_size = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
    let pos24 = MODERN_HEADER_SIZE + tes4_data_size;
    let pos20 = LEGACY_HEADER_SIZE + tes4_data_size;
    if pos24 + 4 <= data.len() && &data[pos24..pos24 + 4] == b"GRUP" {
        return MODERN_HEADER_SIZE;
    }
    if pos20 + 4 <= data.len() && &data[pos20..pos20 + 4] == b"GRUP" {
        return LEGACY_HEADER_SIZE;
    }
    if pos20 == data.len() && &data[LEGACY_HEADER_SIZE..MODERN_HEADER_SIZE] == b"HEDR" {
        return LEGACY_HEADER_SIZE;
    }
    MODERN_HEADER_SIZE
}

pub(crate) fn decode_cp1252(data: &[u8]) -> String {
    let mut end = data.len();
    while end > 0 && data[end - 1] == 0 {
        end -= 1;
    }
    let (decoded, _, _) = WINDOWS_1252.decode(&data[..end]);
    decoded.into_owned()
}

/// Text with a character Windows-1252 lacks (Japanese, Russian, Polish ...) goes in as UTF-8, which the game reads: the encoder
/// would write each such character as `&#12473;`.
pub(crate) fn encode_cp1252(text: &str, null_terminated: bool) -> Vec<u8> {
    let (encoded, _, unmappable) = WINDOWS_1252.encode(text);
    let mut out = if unmappable { text.as_bytes().to_vec() } else { encoded.into_owned() };
    if null_terminated {
        out.push(0);
    }
    out
}

pub(crate) fn parse_subrecords(payload: &Bytes) -> EspResult<Vec<ParsedSubrecord>> {
    parse_subrecords_from(payload, 0, payload.len())
}

/// Splits a (decompressed) record payload into subrecords, honouring `XXXX` size overrides, the same
/// walk `parse_plugin_file` uses. Public so the conversion crate's mmap-backed source store reuses the
/// exact loader semantics.
pub fn split_record_payload(payload: &Bytes) -> Result<Vec<ParsedSubrecord>, String> {
    parse_subrecords(payload).map_err(|e| e.to_string())
}

/// Forward scan counting how many `ParsedSubrecord`s the parse loop pushes over `[start, end)` (an
/// `XXXX` size-override prefix and its subrecord count as one). Reads only signatures and sizes, so
/// `parse_subrecords_from` can presize its Vec instead of doubling across 24.7M subrecords.
fn count_subrecords(data: &Bytes, start: usize, end: usize) -> usize {
    let mut count = 0usize;
    let mut offset = start;
    while offset + 6 <= end {
        if &data[offset..offset + 4] == b"XXXX" {
            if offset + 10 > end {
                break;
            }
            let real_size = u32::from_le_bytes([
                data[offset + 6],
                data[offset + 7],
                data[offset + 8],
                data[offset + 9],
            ]) as usize;
            offset += 10;
            if offset + 6 > end {
                break;
            }
            count += 1;
            offset = (offset + 6).saturating_add(real_size);
            continue;
        }
        let data_size = u16::from_le_bytes([data[offset + 4], data[offset + 5]]) as usize;
        count += 1;
        offset = (offset + 6).saturating_add(data_size);
    }
    count
}

pub(crate) fn parse_subrecords_from(
    data: &Bytes,
    start: usize,
    end: usize,
) -> EspResult<Vec<ParsedSubrecord>> {
    let mut subrecords = Vec::with_capacity(count_subrecords(data, start, end));
    let mut offset = start;
    while offset + 6 <= end {
        let signature = &data[offset..offset + 4];
        if signature == b"XXXX" {
            if offset + 10 > end {
                break;
            }
            let real_size = read_u32(data, offset + 6)? as usize;
            offset += 10;
            if offset + 6 > end {
                break;
            }
            let signature = SmolStr::new(String::from_utf8_lossy(&data[offset..offset + 4]));
            let data_offset = offset + 6;
            let data_end = data_offset.saturating_add(real_size).min(end);
            subrecords.push(ParsedSubrecord {
                signature,
                data: data.slice(data_offset..data_end),
                semantic_type: None,
            });
            offset = data_offset.saturating_add(real_size);
            continue;
        }
        let signature = SmolStr::new(String::from_utf8_lossy(signature));
        let data_size = read_u16(data, offset + 4)? as usize;
        let data_offset = offset + 6;
        let data_end = data_offset.saturating_add(data_size).min(end);
        subrecords.push(ParsedSubrecord {
            signature,
            data: data.slice(data_offset..data_end),
            semantic_type: None,
        });
        offset = data_offset.saturating_add(data_size);
    }
    Ok(subrecords)
}

pub struct DecodedCompressedSubrecords {
    pub subrecords: Vec<ParsedSubrecord>,
    pub salvaged_bad_checksum: bool,
}

fn inflate_compressed_record<R: Read>(decoder: R, declared_size: usize) -> Result<Vec<u8>, String> {
    // Inflate straight into a buffer sized for the declared size (bounded so a corrupt header can't force a
    // huge allocation) instead of growing a Vec through a zeroed 64 KiB stack chunk. Reading one byte past
    // the declared size still detects an over-long stream.
    const MAX_PRESIZE: usize = 16 * 1024 * 1024;
    let mut expanded = Vec::with_capacity(declared_size.min(MAX_PRESIZE));
    decoder
        .take(declared_size as u64 + 1)
        .read_to_end(&mut expanded)
        .map_err(|err| err.to_string())?;
    if expanded.len() > declared_size {
        return Err(format!(
            "compressed record expanded past declared size {declared_size}"
        ));
    }
    if expanded.len() != declared_size {
        return Err(format!(
            "compressed record expanded to {} bytes, declared size is {declared_size}",
            expanded.len()
        ));
    }
    Ok(expanded)
}

fn validate_complete_subrecord_framing(data: &[u8]) -> Result<(), String> {
    let mut offset = 0usize;
    while offset < data.len() {
        if data.len() - offset < 6 {
            return Err(format!(
                "compressed record has {} trailing byte(s) after complete subrecords",
                data.len() - offset
            ));
        }
        if &data[offset..offset + 4] == b"XXXX" {
            if data.len() - offset < 10 {
                return Err("compressed record has truncated XXXX size override".to_string());
            }
            let override_field_size = u16::from_le_bytes([data[offset + 4], data[offset + 5]]);
            if override_field_size != 4 {
                return Err(format!(
                    "compressed record XXXX size field is {override_field_size}, expected 4"
                ));
            }
            let real_size = u32::from_le_bytes([
                data[offset + 6],
                data[offset + 7],
                data[offset + 8],
                data[offset + 9],
            ]) as usize;
            offset += 10;
            if data.len() - offset < 6 {
                return Err(
                    "compressed record XXXX override is missing its subrecord header".to_string(),
                );
            }
            let placeholder_size = u16::from_le_bytes([data[offset + 4], data[offset + 5]]);
            if placeholder_size != 0 {
                return Err(format!(
                    "compressed record XXXX target size placeholder is {placeholder_size}, expected 0"
                ));
            }
            offset += 6;
            offset = offset.checked_add(real_size).ok_or_else(|| {
                "compressed record XXXX subrecord size overflows address space".to_string()
            })?;
        } else {
            let data_size = u16::from_le_bytes([data[offset + 4], data[offset + 5]]) as usize;
            offset += 6;
            offset = offset.checked_add(data_size).ok_or_else(|| {
                "compressed record subrecord size overflows address space".to_string()
            })?;
        }
        if offset > data.len() {
            return Err(format!(
                "compressed record subrecord extends {} byte(s) past payload end",
                offset - data.len()
            ));
        }
    }
    Ok(())
}

fn adler32(data: &[u8]) -> u32 {
    const MOD_ADLER: u64 = 65_521;
    let mut a = 1u64;
    let mut b = 0u64;
    for byte in data {
        a = (a + u64::from(*byte)) % MOD_ADLER;
        b = (b + a) % MOD_ADLER;
    }
    ((b as u32) << 16) | a as u32
}

fn salvage_bad_zlib_checksum(
    payload: &Bytes,
    declared_size: usize,
) -> Result<Vec<ParsedSubrecord>, String> {
    if payload.len() < 12 {
        return Err("compressed record is too short for a zlib wrapper".to_string());
    }
    let cmf = payload[4];
    let flg = payload[5];
    let header = (u16::from(cmf) << 8) | u16::from(flg);
    if cmf & 0x0F != 8 || cmf >> 4 > 7 || header % 31 != 0 || flg & 0x20 != 0 {
        return Err("compressed record has invalid or unsupported zlib framing".to_string());
    }

    let trailer_offset = payload.len() - 4;
    let inner_stream = &payload[6..trailer_offset];
    let mut decoder = DeflateDecoder::new(inner_stream);
    let expanded = inflate_compressed_record(&mut decoder, declared_size)?;
    if decoder.total_in() as usize != inner_stream.len() {
        return Err(format!(
            "compressed record raw DEFLATE stream left {} trailing byte(s)",
            inner_stream.len() - decoder.total_in() as usize
        ));
    }
    let stored_checksum = u32::from_be_bytes([
        payload[trailer_offset],
        payload[trailer_offset + 1],
        payload[trailer_offset + 2],
        payload[trailer_offset + 3],
    ]);
    if stored_checksum == adler32(&expanded) {
        return Err("compressed record has a valid Adler-32 checksum".to_string());
    }
    validate_complete_subrecord_framing(&expanded)?;
    parse_subrecords(&Bytes::from(expanded)).map_err(|err| err.to_string())
}

pub fn decode_compressed_subrecords_from_payload(
    payload: &Bytes,
) -> Result<DecodedCompressedSubrecords, String> {
    if payload.len() < 4 {
        return Err("compressed record missing size prefix".to_string());
    }
    const MAX_COMPRESSED_RECORD_EXPANDED_SIZE: usize = 512 * 1024 * 1024;
    let declared_size =
        u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
    if declared_size > MAX_COMPRESSED_RECORD_EXPANDED_SIZE {
        return Err(format!(
            "compressed record declared size {declared_size} exceeds safety limit {MAX_COMPRESSED_RECORD_EXPANDED_SIZE}"
        ));
    }
    let strict_stream = &payload[4..];
    let mut strict_decoder = ZlibDecoder::new(strict_stream);
    let strict_result =
        inflate_compressed_record(&mut strict_decoder, declared_size).and_then(|expanded| {
            let consumed = strict_decoder.total_in() as usize;
            if consumed != strict_stream.len() {
                return Err(format!(
                    "compressed record zlib stream left {} trailing byte(s)",
                    strict_stream.len() - consumed
                ));
            }
            Ok(expanded)
        });
    match strict_result {
        Ok(expanded) => Ok(DecodedCompressedSubrecords {
            subrecords: parse_subrecords(&Bytes::from(expanded)).map_err(|err| err.to_string())?,
            salvaged_bad_checksum: false,
        }),
        Err(strict_error) => match salvage_bad_zlib_checksum(payload, declared_size) {
            Ok(subrecords) => Ok(DecodedCompressedSubrecords {
                subrecords,
                salvaged_bad_checksum: true,
            }),
            Err(salvage_error) => Err(format!(
                "{strict_error}; raw DEFLATE salvage rejected: {salvage_error}"
            )),
        },
    }
}

#[cfg(test)]
pub(crate) fn parse_compressed_subrecords_from_payload(
    payload: &Bytes,
) -> EspResult<Vec<ParsedSubrecord>> {
    decode_compressed_subrecords_from_payload(payload)
        .map(|parsed| parsed.subrecords)
        .map_err(EspError::value)
}

pub(crate) fn lazy_subrecords_for_record(
    record: &ParsedRecord,
) -> EspResult<Option<Vec<ParsedSubrecord>>> {
    if !record.subrecords.is_empty() {
        return Ok(None);
    }
    let Some(raw_payload) = &record.raw_payload else {
        return Ok(None);
    };
    if record.parse_error.is_some() {
        return Ok(None);
    }
    if record.flags & COMPRESSED_RECORD_FLAG == 0 {
        return parse_subrecords(raw_payload).map(Some);
    }
    decode_compressed_subrecords_from_payload(raw_payload)
        .map(|parsed| Some(parsed.subrecords))
        .map_err(EspError::value)
}

pub(crate) fn parse_record(
    data: &Bytes,
    offset: usize,
    header_size: usize,
    eager_compressed: bool,
) -> EspResult<(ParsedRecord, usize)> {
    parse_record_with_lazy_signatures(data, offset, header_size, eager_compressed, &[])
}

pub(super) fn parse_record_with_lazy_signatures(
    data: &Bytes,
    offset: usize,
    header_size: usize,
    eager_compressed: bool,
    lazy_signatures: &[[u8; 4]],
) -> EspResult<(ParsedRecord, usize)> {
    if offset + header_size > data.len() {
        return Err(EspError::value("record header extends past end of file"));
    }
    let signature = SmolStr::new(String::from_utf8_lossy(&data[offset..offset + 4]));
    let data_size = read_u32(data, offset + 4)? as usize;
    let flags = read_u32(data, offset + 8)?;
    let form_id = read_u32(data, offset + 12)?;
    let version_control = read_u32(data, offset + 16)?;
    let (form_version, version2) = if header_size == LEGACY_HEADER_SIZE {
        (None, None)
    } else {
        (
            Some(read_u16(data, offset + 20)?),
            Some(read_u16(data, offset + 22)?),
        )
    };
    let payload_start = offset + header_size;
    let payload_end = payload_start + data_size;
    if payload_end > data.len() {
        return Err(EspError::value("record extends past end of file"));
    }
    let compressed = (flags & COMPRESSED_RECORD_FLAG) != 0;
    let (subrecords, raw_payload, parse_error) = if compressed {
        if data_size < 4 {
            return Err(EspError::value("compressed record missing size prefix"));
        }
        // raw_payload is a refcount slice of the source buffer, so the compressed payload is not duplicated. The
        // serializer prefers it over re-zlib because Bethesda's compressor settings aren't reproducible.
        let stored_payload = data.slice(payload_start..payload_end);
        if eager_compressed {
            match decode_compressed_subrecords_from_payload(&stored_payload) {
                Ok(parsed) => (
                    parsed.subrecords,
                    (!parsed.salvaged_bad_checksum).then_some(stored_payload),
                    None,
                ),
                Err(err) => (Vec::new(), Some(stored_payload), Some(err.to_string())),
            }
        } else {
            (Vec::new(), Some(stored_payload), None)
        }
    } else if lazy_signatures
        .iter()
        .any(|sig| sig.as_slice() == signature.as_bytes())
    {
        (
            Vec::new(),
            Some(data.slice(payload_start..payload_end)),
            None,
        )
    } else {
        (
            parse_subrecords_from(data, payload_start, payload_end)?,
            None,
            None,
        )
    };
    Ok((
        ParsedRecord {
            signature,
            form_id,
            flags,
            version_control,
            form_version,
            version2,
            subrecords,
            raw_payload,
            parse_error,
        },
        payload_end,
    ))
}

/// Forward scan over a GRUP/root span counting its top-level items, to pre-size `parse_children`'s Vec
/// (Vec doublings burned ~192 MB for a Starfield CELL/REFR group with millions of children). Reads only
/// each item's 4-byte signature and 4-byte size.
pub(crate) fn count_children(
    data: &[u8],
    offset: usize,
    end: usize,
    header_size: usize,
) -> usize {
    let mut count = 0usize;
    let mut cursor = offset;
    while cursor + header_size <= end {
        if cursor + 8 > data.len() {
            break;
        }
        let size = u32::from_le_bytes([
            data[cursor + 4],
            data[cursor + 5],
            data[cursor + 6],
            data[cursor + 7],
        ]) as usize;
        let next = if &data[cursor..cursor + 4] == b"GRUP" {
            cursor + size
        } else {
            cursor + header_size + size
        };
        if next <= cursor || next > end {
            break;
        }
        count += 1;
        cursor = next;
    }
    count
}

#[cfg(test)]
/// Header-only walk recording `form_id -> byte offset` for every record at every nesting level, without
/// building the `ParsedItem` tree. Thin wrapper over [`crate::record_cursor::RecordCursor`], which owns the walk.
pub(crate) fn scan_record_offsets(
    data: &Bytes,
    offset: usize,
    end: usize,
    header_size: usize,
    out: &mut rustc_hash::FxHashMap<u32, usize>,
) {
    let cursor = crate::record_cursor::RecordCursor::new(data, header_size, offset);
    cursor.scan_within(end, &mut |view| {
        out.insert(view.form_id, view.offset);
        std::ops::ControlFlow::Continue(())
    });
}

fn parse_children_with_lazy_signatures(
    data: &Bytes,
    offset: usize,
    end: usize,
    header_size: usize,
    eager_compressed: bool,
    lazy_signatures: &[[u8; 4]],
) -> EspResult<(Vec<ParsedItem>, usize)> {
    let expected = count_children(data, offset, end, header_size);
    if expected > 1 && end.saturating_sub(offset) >= 1024 * 1024 {
        use rayon::prelude::*;

        let mut spans = Vec::with_capacity(expected);
        let mut cursor = offset;
        while cursor + header_size <= end {
            let is_group = &data[cursor..cursor + 4] == b"GRUP";
            let size = read_u32(data, cursor + 4)? as usize;
            let next = if is_group {
                cursor.saturating_add(size)
            } else {
                cursor.saturating_add(header_size).saturating_add(size)
            };
            if next <= cursor || next > end {
                return Err(EspError::value(format!(
                    "plugin item at {cursor} extends past parent boundary"
                )));
            }
            spans.push((cursor, is_group));
            cursor = next;
        }
        let items = spans
            .par_iter()
            .map(|(item_offset, is_group)| {
                if *is_group {
                    parse_group_with_lazy_signatures(
                        data,
                        *item_offset,
                        header_size,
                        eager_compressed,
                        lazy_signatures,
                    )
                    .map(|(group, _)| ParsedItem::Group(group))
                } else {
                    parse_record_with_lazy_signatures(
                        data,
                        *item_offset,
                        header_size,
                        eager_compressed,
                        lazy_signatures,
                    )
                    .map(|(record, _)| ParsedItem::Record(record))
                }
            })
            .collect::<EspResult<Vec<_>>>()?;
        return Ok((items, cursor));
    }
    let mut items = Vec::with_capacity(expected);
    let mut cursor = offset;
    while cursor + header_size <= end {
        let (item, next) = if &data[cursor..cursor + 4] == b"GRUP" {
            let (group, next) = parse_group_with_lazy_signatures(
                data,
                cursor,
                header_size,
                eager_compressed,
                lazy_signatures,
            )?;
            (ParsedItem::Group(group), next)
        } else {
            let (record, next) = parse_record_with_lazy_signatures(
                data,
                cursor,
                header_size,
                eager_compressed,
                lazy_signatures,
            )?;
            (ParsedItem::Record(record), next)
        };
        // Same bound as the parallel path above: a child may not end before it starts or run
        // past its parent.
        if next <= cursor || next > end {
            return Err(EspError::value(format!(
                "plugin item at {cursor} extends past parent boundary"
            )));
        }
        items.push(item);
        cursor = next;
    }
    Ok((items, cursor))
}

pub(crate) fn parse_group(
    data: &Bytes,
    offset: usize,
    header_size: usize,
    eager_compressed: bool,
) -> EspResult<(ParsedGroup, usize)> {
    parse_group_with_lazy_signatures(data, offset, header_size, eager_compressed, &[])
}

fn parse_group_with_lazy_signatures(
    data: &Bytes,
    offset: usize,
    header_size: usize,
    eager_compressed: bool,
    lazy_signatures: &[[u8; 4]],
) -> EspResult<(ParsedGroup, usize)> {
    if offset + header_size > data.len() || &data[offset..offset + 4] != b"GRUP" {
        return Err(EspError::value(format!("expected GRUP at {offset}")));
    }
    let size = read_u32(data, offset + 4)? as usize;
    // A group's size counts its own header, so anything smaller is corrupt; a size of 0 would hand back
    // `offset` as the next item and spin the serial child loop forever.
    if size < header_size {
        return Err(EspError::value(format!(
            "group at {offset} has size {size}, smaller than its {header_size}-byte header"
        )));
    }
    let mut label = [0u8; 4];
    label.copy_from_slice(&data[offset + 8..offset + 12]);
    let group_type = read_i32(data, offset + 12)?;
    let tail_end = offset + header_size;
    if tail_end > data.len() {
        return Err(EspError::value("group header extends past end of file"));
    }
    let tail = data.slice(offset + 16..tail_end);
    let end = offset + size;
    if end > data.len() {
        return Err(EspError::value("group extends past end of file"));
    }
    let (children, _) = parse_children_with_lazy_signatures(
        data,
        offset + header_size,
        end,
        header_size,
        eager_compressed,
        lazy_signatures,
    )?;
    Ok((
        ParsedGroup {
            label,
            group_type,
            tail,
            children,
        },
        end,
    ))
}

pub(crate) fn parse_plugin_header(record: &ParsedRecord) -> ParsedPluginHeader {
    let mut header = ParsedPluginHeader {
        version: 1.0,
        num_records: 0,
        next_object_id: 0x0800,
        author: String::new(),
        description: String::new(),
        masters: Vec::new(),
        master_sizes: Vec::new(),
        overridden_forms: Vec::new(),
        flags: record.flags,
        extra_subrecords: Vec::new(),
        version_control: record.version_control,
        form_version: record.form_version,
        version2: record.version2,
        hedr_raw: None,
        raw_subrecords: record.subrecords.clone(),
    };
    let mut last_master = false;
    for subrecord in &record.subrecords {
        match subrecord.signature.as_str() {
            "HEDR" if subrecord.data.len() >= 12 => {
                header.hedr_raw = Some(subrecord.data.clone());
                header.version = f32::from_le_bytes([
                    subrecord.data[0],
                    subrecord.data[1],
                    subrecord.data[2],
                    subrecord.data[3],
                ]);
                header.num_records = u32::from_le_bytes([
                    subrecord.data[4],
                    subrecord.data[5],
                    subrecord.data[6],
                    subrecord.data[7],
                ]);
                header.next_object_id = u32::from_le_bytes([
                    subrecord.data[8],
                    subrecord.data[9],
                    subrecord.data[10],
                    subrecord.data[11],
                ]);
            }
            "CNAM" => header.author = decode_cp1252(&subrecord.data),
            "SNAM" => header.description = decode_cp1252(&subrecord.data),
            "MAST" => {
                header.masters.push(decode_cp1252(&subrecord.data));
                last_master = true;
            }
            "DATA" if last_master && header.master_sizes.len() < header.masters.len() => {
                let mut padded = [0u8; 8];
                let take = subrecord.data.len().min(8);
                padded[..take].copy_from_slice(&subrecord.data[..take]);
                header.master_sizes.push(u64::from_le_bytes(padded));
                last_master = false;
            }
            "ONAM" if subrecord.data.len() % 4 == 0 => {
                header.overridden_forms = subrecord
                    .data
                    .chunks_exact(4)
                    .map(|chunk| u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
                    .collect();
            }
            _ => header.extra_subrecords.push(subrecord.clone()),
        }
    }
    while header.master_sizes.len() < header.masters.len() {
        header.master_sizes.push(0);
    }
    header
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_only_legacy_plugins_do_not_require_a_group() {
        let mut payload = b"HEDR\x0c\0".to_vec();
        payload.extend_from_slice(&0.8_f32.to_le_bytes());
        payload.extend_from_slice(&0_u32.to_le_bytes());
        payload.extend_from_slice(&0x800_u32.to_le_bytes());
        for size in [LEGACY_HEADER_SIZE, MODERN_HEADER_SIZE] {
            let mut data = b"TES4".to_vec();
            data.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            data.resize(size, 0);
            data.extend_from_slice(&payload);
            let data = Bytes::from(data);
            assert_eq!(detect_header_size(&data), size);
            let (record, end) = parse_record(&data, 0, detect_header_size(&data), true).unwrap();
            assert_eq!(end, data.len());
            assert_eq!(record.subrecords[0].signature, "HEDR");
        }
    }

    fn initialize_python_for_tests() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            if std::env::var_os("PYTHONHOME").is_none() {
                if let Some(home) = option_env!("PYO3_TEST_PYTHON_HOME") {
                    unsafe {
                        std::env::set_var("PYTHONHOME", home);
                    }
                }
            }
        });
    }

    fn compressed_payload(declared_size: u32, expanded: &[u8]) -> Bytes {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(expanded).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut payload = Vec::with_capacity(4 + compressed.len());
        payload.extend_from_slice(&declared_size.to_le_bytes());
        payload.extend_from_slice(&compressed);
        Bytes::from(payload)
    }

    fn corrupt_adler_checksum(payload: Bytes) -> Bytes {
        let mut payload = payload.to_vec();
        let last = payload.len() - 1;
        payload[last] ^= 0x01;
        Bytes::from(payload)
    }

    #[test]
    fn record_bytes_match_header_plus_framed_subrecords() {
        // The single-buffer writer must produce the same bytes as framing the
        // header and each subrecord separately, for both header sizes, XXXX
        // subrecords, raw-only plain records and compressed records.
        fn reference(record: &ParsedRecord, header_size: usize) -> Vec<u8> {
            let compressed = (record.flags & COMPRESSED_RECORD_FLAG) != 0;
            let payload = match (&record.raw_payload, compressed) {
                (Some(raw), false) if record.subrecords.is_empty() => raw.to_vec(),
                (Some(raw), true) if !record.subrecords.is_empty() => raw.to_vec(),
                (None, true) => compress_subrecords_payload(&record.subrecords).unwrap(),
                _ => record
                    .subrecords
                    .iter()
                    .flat_map(|sub| build_subrecord_bytes(sub.signature.as_str(), &sub.data))
                    .collect(),
            };
            let mut out = Vec::new();
            out.extend_from_slice(record.signature.as_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&record.flags.to_le_bytes());
            out.extend_from_slice(&record.form_id.to_le_bytes());
            out.extend_from_slice(&record.version_control.to_le_bytes());
            if header_size == MODERN_HEADER_SIZE {
                out.extend_from_slice(&record.form_version.unwrap_or(0).to_le_bytes());
                out.extend_from_slice(&record.version2.unwrap_or(0).to_le_bytes());
            }
            out.extend_from_slice(&payload);
            out
        }
        let subrecords = vec![
            test_subrecord("EDID", b"Bench\0".to_vec()),
            test_subrecord("DATA", vec![1, 2, 3, 4]),
            test_subrecord("NVNM", vec![7; 0x1_0004]),
            test_subrecord("EMPT", Vec::new()),
        ];
        let base = ParsedRecord {
            signature: SmolStr::new("NPC_"),
            form_id: 0x0001_2345,
            flags: 0x10,
            version_control: 7,
            form_version: Some(131),
            version2: Some(3),
            subrecords: subrecords.clone(),
            raw_payload: None,
            parse_error: None,
        };
        let raw_only = ParsedRecord {
            subrecords: Vec::new(),
            raw_payload: Some(Bytes::from(encode_subrecords_uncompressed(&subrecords))),
            ..base.clone()
        };
        let plain_with_stale_raw = ParsedRecord {
            raw_payload: Some(Bytes::from_static(b"stale")),
            ..base.clone()
        };
        let compressed = ParsedRecord {
            flags: base.flags | COMPRESSED_RECORD_FLAG,
            ..base.clone()
        };
        for record in [&base, &raw_only, &plain_with_stale_raw, &compressed] {
            for header_size in [LEGACY_HEADER_SIZE, MODERN_HEADER_SIZE] {
                let expected = reference(record, header_size);
                assert_eq!(serialized_record_len(record, header_size).unwrap(), expected.len() as u64);
                assert_eq!(record_bytes_from_parsed(record, header_size).unwrap(), expected);
            }
        }
    }

    #[test]
    fn measured_lazy_record_size_includes_checksum_repair() {
        let plain = build_subrecord_bytes("DATA", &[0x2A; 8192]);
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::none());
        encoder.write_all(&plain).unwrap();
        let raw = Bytes::from([&(plain.len() as u32).to_le_bytes()[..], &encoder.finish().unwrap()].concat());
        let canonical = compressed_payload(plain.len() as u32, &plain);
        assert_ne!(raw.len(), canonical.len());
        for (payload, expected) in [
            (raw.clone(), raw.len()),
            (corrupt_adler_checksum(raw), canonical.len()),
            (Bytes::from_static(&[0; 7]), 7),
        ] {
            let source = Bytes::from(legacy_compressed_record_bytes("LAND", 0x800, &payload));
            let (record, _) = parse_record(&source, 0, LEGACY_HEADER_SIZE, false).unwrap();
            assert_eq!(serialized_record_len(&record, LEGACY_HEADER_SIZE).unwrap(), (LEGACY_HEADER_SIZE + expected) as u64);
            assert_eq!(record_bytes_from_parsed(&record, LEGACY_HEADER_SIZE).unwrap().len(), LEGACY_HEADER_SIZE + expected);
        }
    }

    fn test_subrecord(signature: &str, data: Vec<u8>) -> ParsedSubrecord {
        ParsedSubrecord {
            signature: SmolStr::new(signature),
            data: Bytes::from(data),
            semantic_type: None,
        }
    }

    fn land_shape_subrecords() -> Vec<ParsedSubrecord> {
        vec![
            test_subrecord("DATA", vec![0; 4]),
            test_subrecord("VNML", vec![0; 3267]),
            test_subrecord("VHGT", vec![0; 1096]),
        ]
    }

    fn legacy_compressed_record_bytes(signature: &str, form_id: u32, payload: &Bytes) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(LEGACY_HEADER_SIZE + payload.len());
        bytes.extend_from_slice(signature.as_bytes());
        bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&COMPRESSED_RECORD_FLAG.to_le_bytes());
        bytes.extend_from_slice(&form_id.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    fn temp_plugin_path(test_name: &str) -> PathBuf {
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "modkit21-{test_name}-{}-{suffix}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.join("SeventySix.esm")
    }

    fn localized_subrecord(signature: &str, string_id: u32) -> ParsedSubrecord {
        ParsedSubrecord {
            signature: SmolStr::new(signature),
            data: Bytes::from(string_id.to_le_bytes().to_vec()),
            semantic_type: None,
        }
    }

    fn localized_test_plugin_for_record(
        record_signature: &str,
        subrecords: Vec<ParsedSubrecord>,
    ) -> ParsedPlugin {
        let mut header = ParsedPluginHeader::default_for_test();
        header.flags = TES4_FLAG_LOCALIZED;
        ParsedPlugin {
            plugin_name: "SeventySix.esm".to_string(),
            file_path: String::new(),
            header_size: MODERN_HEADER_SIZE,
            header,
            root_items: vec![ParsedItem::Record(ParsedRecord {
                signature: SmolStr::new(record_signature),
                form_id: 0x0700_0800,
                flags: 0,
                version_control: 0,
                form_version: Some(131),
                version2: None,
                subrecords,
                raw_payload: None,
                parse_error: None,
            })],
            game: Some("fo4".to_string()),
        }
    }

    fn localized_test_plugin(subrecords: Vec<ParsedSubrecord>) -> ParsedPlugin {
        localized_test_plugin_for_record("BOOK", subrecords)
    }

    fn parity_record(sig: &str, form_id: u32, edid: &str) -> ParsedRecord {
        ParsedRecord {
            signature: SmolStr::new(sig),
            form_id,
            flags: 0,
            version_control: 0,
            form_version: Some(131),
            version2: Some(0),
            subrecords: vec![ParsedSubrecord {
                signature: SmolStr::new("EDID"),
                data: Bytes::from({
                    let mut v = edid.as_bytes().to_vec();
                    v.push(0);
                    v
                }),
                semantic_type: None,
            }],
            raw_payload: None,
            parse_error: None,
        }
    }

    /// A top-level WRLD group with world children, a CELL and cell children, plus a sibling WEAP group.
    fn parity_multi_group_plugin() -> ParsedPlugin {
        let header = ParsedPluginHeader::default_for_test();
        let weap_group = ParsedGroup {
            label: *b"WEAP",
            group_type: 0,
            tail: Bytes::from(vec![0u8; MODERN_HEADER_SIZE - 16]),
            children: vec![
                ParsedItem::Record(parity_record("WEAP", 0x0700_0801, "WeapA")),
                ParsedItem::Record(parity_record("WEAP", 0x0700_0802, "WeapB")),
            ],
        };
        let inner = ParsedGroup {
            label: 0x0700_0900u32.to_le_bytes(),
            group_type: 6,
            tail: Bytes::from(vec![0u8; MODERN_HEADER_SIZE - 16]),
            children: vec![ParsedItem::Record(parity_record(
                "REFR",
                0xFF00_0901,
                "RefrA",
            ))],
        };
        let cell_children = ParsedGroup {
            label: 0x0700_0900u32.to_le_bytes(),
            group_type: 6,
            tail: Bytes::from(vec![0u8; MODERN_HEADER_SIZE - 16]),
            children: vec![ParsedItem::Group(inner)],
        };
        let world_children = ParsedGroup {
            label: 0x0700_0800u32.to_le_bytes(),
            group_type: 1,
            tail: Bytes::from(vec![0u8; MODERN_HEADER_SIZE - 16]),
            children: vec![
                ParsedItem::Record(parity_record("CELL", 0x0700_0900, "CellA")),
                ParsedItem::Group(cell_children),
            ],
        };
        let world_group = ParsedGroup {
            label: *b"WRLD",
            group_type: 0,
            tail: Bytes::from(vec![0u8; MODERN_HEADER_SIZE - 16]),
            children: vec![
                ParsedItem::Record(parity_record("WRLD", 0x0700_0800, "WorldA")),
                ParsedItem::Group(world_children),
            ],
        };
        ParsedPlugin {
            plugin_name: "Out.esm".to_string(),
            file_path: String::new(),
            header_size: MODERN_HEADER_SIZE,
            header,
            root_items: vec![
                ParsedItem::Group(weap_group),
                ParsedItem::Group(world_group),
            ],
            game: Some("fo4".to_string()),
        }
    }

    fn assert_group_lengths(bytes: &[u8], header_size: usize, start: usize, end: usize) -> usize {
        let mut offset = start;
        let mut groups = 0;
        while offset < end {
            assert!(offset + header_size <= end, "truncated item at {offset}");
            let payload_size =
                u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
            if &bytes[offset..offset + 4] == b"GRUP" {
                let group_end = offset
                    .checked_add(payload_size)
                    .expect("group end overflow");
                assert!(payload_size >= header_size, "undersized GRUP at {offset}");
                assert!(group_end <= end, "GRUP at {offset} exceeds its parent");
                groups +=
                    1 + assert_group_lengths(bytes, header_size, offset + header_size, group_end);
                offset = group_end;
            } else {
                offset = offset
                    .checked_add(header_size)
                    .and_then(|value| value.checked_add(payload_size))
                    .expect("record end overflow");
                assert!(offset <= end, "record exceeds its parent");
            }
        }
        assert_eq!(offset, end, "items did not end on their parent boundary");
        groups
    }

    fn assert_plugin_group_lengths(bytes: &[u8], header_size: usize) -> usize {
        let tes4_payload = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
        assert_group_lengths(bytes, header_size, header_size + tes4_payload, bytes.len())
    }

    fn has_temporary_self_form_id(items: &[ParsedItem]) -> bool {
        items.iter().any(|item| match item {
            ParsedItem::Record(record) => record.form_id >> 24 == 0xFF,
            ParsedItem::Group(group) => has_temporary_self_form_id(&group.children),
        })
    }

    #[test]
    fn streaming_writer_matches_buffered_writer() {
        {
            // The streaming serializer must be byte-identical to the buffered `build_plugin_bytes`: same framing and order, only the sink differs.
            let mut buffered_plugin = parity_multi_group_plugin();
            let buffered = build_plugin_bytes(&mut buffered_plugin).expect("buffered serialize");

            let mut streamed_plugin = parity_multi_group_plugin();
            let mut streamed = std::io::Cursor::new(Vec::new());
            write_plugin_seekable_to(&mut streamed_plugin, &mut streamed).expect("streamed serialize");
            let streamed = streamed.into_inner();

            assert_eq!(
                streamed, buffered,
                "streaming serializer diverged from buffered build_plugin_bytes"
            );
            assert!(!has_temporary_self_form_id(&streamed_plugin.root_items));
            assert!(!has_temporary_self_form_id(&buffered_plugin.root_items));
            assert_eq!(
                assert_plugin_group_lengths(&streamed, MODERN_HEADER_SIZE),
                5
            );

        }
        {
            let mut buffered_plugin = parity_multi_group_plugin();
            buffered_plugin.header_size = LEGACY_HEADER_SIZE;
            let buffered = build_plugin_bytes(&mut buffered_plugin).expect("buffered legacy serialize");

            let mut streamed_plugin = parity_multi_group_plugin();
            streamed_plugin.header_size = LEGACY_HEADER_SIZE;
            let mut streamed = std::io::Cursor::new(Vec::new());
            write_plugin_seekable_to(&mut streamed_plugin, &mut streamed)
                .expect("streamed legacy serialize");
            let streamed = streamed.into_inner();

            assert_eq!(streamed, buffered);
            assert_eq!(
                assert_plugin_group_lengths(&streamed, LEGACY_HEADER_SIZE),
                5
            );

        }
        {
            initialize_python_for_tests();
            let plain = encode_subrecords_uncompressed(&[
                test_subrecord("EDID", b"CompressedRecord\0".to_vec()),
                test_subrecord("DATA", vec![7; 4096]),
            ]);
            let valid_raw = compressed_payload(plain.len() as u32, &plain);
            let bad_checksum = corrupt_adler_checksum(valid_raw.clone());

            let make_compressed = |form_id, raw_payload, subrecords| ParsedRecord {
                signature: SmolStr::new("MISC"),
                form_id,
                flags: COMPRESSED_RECORD_FLAG,
                version_control: 0,
                form_version: Some(131),
                version2: Some(0),
                subrecords,
                raw_payload,
                parse_error: None,
            };
            let mut plugin = parity_multi_group_plugin();
            let ParsedItem::Group(first_group) = &mut plugin.root_items[0] else {
                unreachable!()
            };
            first_group.children.extend([
                ParsedItem::Record(make_compressed(0x0700_0810, Some(valid_raw), Vec::new())),
                ParsedItem::Record(make_compressed(0x0700_0811, Some(bad_checksum), Vec::new())),
                ParsedItem::Record(make_compressed(
                    0x0700_0812,
                    None,
                    vec![test_subrecord("DATA", vec![9; 8192])],
                )),
                ParsedItem::Record(ParsedRecord {
                    signature: SmolStr::new("MISC"),
                    form_id: 0x0700_0813,
                    flags: 0,
                    version_control: 0,
                    form_version: Some(131),
                    version2: Some(0),
                    subrecords: vec![test_subrecord("DATA", vec![3; 70_000])],
                    raw_payload: None,
                    parse_error: None,
                }),
            ]);

            let mut buffered_plugin = plugin.clone();
            let buffered =
                build_plugin_bytes(&mut buffered_plugin).expect("buffered special serialize");
            let mut streamed_plugin = plugin;
            let mut streamed = std::io::Cursor::new(Vec::new());
            write_plugin_seekable_to(&mut streamed_plugin, &mut streamed)
                .expect("streamed special serialize");
            let streamed = streamed.into_inner();

            assert_eq!(streamed, buffered);
            assert_eq!(
                assert_plugin_group_lengths(&streamed, MODERN_HEADER_SIZE),
                5
            );
            assert!(streamed.windows(4).any(|window| window == b"XXXX"));

        }
        {
            let mut buffered_plugin = parity_multi_group_plugin();
            let buffered = build_plugin_bytes(&mut buffered_plugin).expect("buffered serialize");
            let mut streamed_plugin = parity_multi_group_plugin();
            let mut streamed = std::io::Cursor::new(Vec::new());

            rewrite_semantic_formids_in_place(&mut streamed_plugin);
            let deferred = write_normalized_plugin_to_with_buffer(&mut streamed_plugin, &mut streamed, 64, None)
                .expect("small-buffer serialize");

            assert!(
                deferred > 0,
                "fixture did not exercise deferred group patches"
            );
            assert_eq!(streamed.into_inner(), buffered);

        }
        {
            let record_count = crate::default_job_count() * STREAM_RECORD_BATCH_RECORDS_PER_JOB + 1;
            let leaf_groups = (0..record_count)
                .map(|index| {
                    ParsedItem::Group(ParsedGroup {
                        label: (0x0701_0000u32 + index as u32).to_le_bytes(),
                        group_type: 6,
                        tail: Bytes::from(vec![0u8; MODERN_HEADER_SIZE - 16]),
                        children: vec![ParsedItem::Record(parity_record(
                            "REFR",
                            0x0702_0000u32 + index as u32,
                            "BatchRecord",
                        ))],
                    })
                })
                .collect();
            let mut plugin = parity_multi_group_plugin();
            plugin.root_items = vec![ParsedItem::Group(ParsedGroup {
                label: *b"WRLD",
                group_type: 0,
                tail: Bytes::from(vec![0u8; MODERN_HEADER_SIZE - 16]),
                children: vec![ParsedItem::Group(ParsedGroup {
                    label: 0x0700_0800u32.to_le_bytes(),
                    group_type: 1,
                    tail: Bytes::from(vec![0u8; MODERN_HEADER_SIZE - 16]),
                    children: leaf_groups,
                })],
            })];

            let mut buffered_plugin = plugin.clone();
            let buffered = build_plugin_bytes(&mut buffered_plugin).expect("buffered batch serialize");
            let mut streamed = std::io::Cursor::new(Vec::new());
            write_plugin_seekable_to(&mut plugin, &mut streamed).expect("streamed batch serialize");
            let streamed = streamed.into_inner();

            assert_eq!(streamed, buffered);
            assert_eq!(
                assert_plugin_group_lengths(&streamed, MODERN_HEADER_SIZE),
                record_count + 2
            );

        }
    }

    fn unique_temp_dir(test_name: &str) -> PathBuf {
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "modkit21-{test_name}-{}-{suffix}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_plugin_atomic_failure_preserves_existing_file() {
        // The core persistence guarantee: if serialize fails after the write begins, the previous good file must
        // be left intact (an in-place `File::create` would have truncated the target first).
        let dir = unique_temp_dir("atomic-fail");
        let target = dir.join("Good.esp");
        let good_bytes = b"TES4-GOOD-EXISTING-PLUGIN-BYTES".to_vec();
        fs::write(&target, &good_bytes).unwrap();

        let result = write_plugin_atomic(target.to_str().unwrap(), |writer| {
            std::io::Write::write_all(writer, &[0xCC; 4096])?;
            std::io::Seek::seek(writer, std::io::SeekFrom::Start(4))?;
            std::io::Write::write_all(writer, &128u32.to_le_bytes())?;
            Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "injected late group-size patch failure",
            ))
        });

        assert!(result.is_err(), "save must surface the write failure");
        assert_eq!(
            source_vfs::read(&target).unwrap(),
            good_bytes,
            "existing plugin was destroyed by a failed save"
        );
        let strays: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|name| name != "Good.esp")
            .collect();
        assert!(strays.is_empty(), "temp file leaked on failure: {strays:?}");

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn compressed_bad_adler_salvage_and_resave() {
        {
            initialize_python_for_tests();
            let expanded = encode_subrecords_uncompressed(&land_shape_subrecords());
            assert_eq!(expanded.len(), 4385);
            let payload = corrupt_adler_checksum(compressed_payload(expanded.len() as u32, &expanded));

            let parsed = decode_compressed_subrecords_from_payload(&payload).expect("salvage LAND");

            assert!(parsed.salvaged_bad_checksum);
            assert_eq!(
                parsed
                    .subrecords
                    .iter()
                    .map(|subrecord| (subrecord.signature.as_str(), subrecord.data.len()))
                    .collect::<Vec<_>>(),
                vec![("DATA", 4), ("VNML", 3267), ("VHGT", 1096)]
            );

        }
        {
            initialize_python_for_tests();
            let mut expanded = Vec::new();
            expanded.extend_from_slice(b"XXXX");
            expanded.extend_from_slice(&4u16.to_le_bytes());
            expanded.extend_from_slice(&5u32.to_le_bytes());
            expanded.extend_from_slice(b"DATA");
            expanded.extend_from_slice(&0u16.to_le_bytes());
            expanded.extend_from_slice(&[1, 2, 3, 4, 5]);
            let payload = corrupt_adler_checksum(compressed_payload(expanded.len() as u32, &expanded));

            let parsed = decode_compressed_subrecords_from_payload(&payload).expect("salvage XXXX");

            assert!(parsed.salvaged_bad_checksum);
            assert_eq!(parsed.subrecords.len(), 1);
            assert_eq!(parsed.subrecords[0].signature.as_str(), "DATA");
            assert_eq!(parsed.subrecords[0].data.as_ref(), &[1, 2, 3, 4, 5]);

        }
        {
            initialize_python_for_tests();
            let expanded = encode_subrecords_uncompressed(&land_shape_subrecords());
            let bad_payload =
                corrupt_adler_checksum(compressed_payload(expanded.len() as u32, &expanded));
            let source_bytes = legacy_compressed_record_bytes("LAND", 0x0015_0FC0, &bad_payload);

            let (salvaged, next) = parse_record(
                &Bytes::from(source_bytes.clone()),
                0,
                LEGACY_HEADER_SIZE,
                true,
            )
            .expect("parse salvageable record");
            assert_eq!(next, source_bytes.len());
            assert!(salvaged.raw_payload.is_none());
            assert!(salvaged.parse_error.is_none());
            assert_eq!(salvaged.subrecords.len(), 3);

            let canonical = record_bytes_from_parsed(&salvaged, LEGACY_HEADER_SIZE).unwrap();
            let canonical_payload = Bytes::copy_from_slice(&canonical[LEGACY_HEADER_SIZE..]);
            assert_ne!(canonical_payload, bad_payload);
            let strict = decode_compressed_subrecords_from_payload(&canonical_payload)
                .expect("canonical strict zlib decode");
            assert!(!strict.salvaged_bad_checksum);

            let (reloaded, next) =
                parse_record(&Bytes::from(canonical.clone()), 0, LEGACY_HEADER_SIZE, true)
                    .expect("reload canonical record");
            assert_eq!(next, canonical.len());
            assert_eq!(reloaded.raw_payload.as_ref(), Some(&canonical_payload));
            assert!(reloaded.parse_error.is_none());
            assert_eq!(reloaded.subrecords.len(), 3);

        }
        {
            initialize_python_for_tests();
            let expanded = encode_subrecords_uncompressed(&land_shape_subrecords());
            let bad_payload =
                corrupt_adler_checksum(compressed_payload(expanded.len() as u32, &expanded));
            let source_bytes = legacy_compressed_record_bytes("LAND", 0x0015_0FC0, &bad_payload);

            let (lazy, next) = parse_record(
                &Bytes::from(source_bytes.clone()),
                0,
                LEGACY_HEADER_SIZE,
                false,
            )
            .expect("parse lazy salvageable record");
            assert_eq!(next, source_bytes.len());
            assert!(lazy.subrecords.is_empty());
            assert_eq!(lazy.raw_payload.as_ref(), Some(&bad_payload));

            let canonical = record_bytes_from_parsed(&lazy, LEGACY_HEADER_SIZE).unwrap();
            let canonical_payload = Bytes::copy_from_slice(&canonical[LEGACY_HEADER_SIZE..]);
            assert_ne!(canonical_payload, bad_payload);
            let strict = decode_compressed_subrecords_from_payload(&canonical_payload)
                .expect("lazy save canonical strict zlib decode");
            assert!(!strict.salvaged_bad_checksum);
            assert_eq!(strict.subrecords.len(), 3);

        }
        {
            initialize_python_for_tests();
            let expanded = encode_subrecords_uncompressed(&[test_subrecord("DATA", vec![1])]);
            let payload = compressed_payload(expanded.len() as u32, &expanded);
            let source_record = ParsedRecord {
                signature: SmolStr::new("LAND"),
                form_id: 0x0015_0FC0,
                flags: COMPRESSED_RECORD_FLAG,
                version_control: 0,
                form_version: None,
                version2: None,
                subrecords: Vec::new(),
                raw_payload: Some(payload.clone()),
                parse_error: None,
            };
            let source_bytes = record_bytes_from_parsed(&source_record, LEGACY_HEADER_SIZE).unwrap();

            let (parsed, _) = parse_record(
                &Bytes::from(source_bytes.clone()),
                0,
                LEGACY_HEADER_SIZE,
                true,
            )
            .expect("parse strict record");

            assert_eq!(parsed.raw_payload.as_ref(), Some(&payload));
            assert_eq!(
                record_bytes_from_parsed(&parsed, LEGACY_HEADER_SIZE).unwrap(),
                source_bytes
            );

        }
    }

    #[test]
    fn compressed_salvage_rejects_malformed_payloads() {
        {
            initialize_python_for_tests();
            let mut expanded = Vec::new();
            expanded.extend_from_slice(b"XXXX");
            expanded.extend_from_slice(&3u16.to_le_bytes());
            expanded.extend_from_slice(&5u32.to_le_bytes());
            expanded.extend_from_slice(b"DATA");
            expanded.extend_from_slice(&0u16.to_le_bytes());
            expanded.extend_from_slice(&[1, 2, 3, 4, 5]);
            let payload = corrupt_adler_checksum(compressed_payload(expanded.len() as u32, &expanded));

            let err = match decode_compressed_subrecords_from_payload(&payload) {
                Ok(_) => panic!("invalid XXXX size unexpectedly salvaged"),
                Err(err) => err,
            };

            assert!(err.contains("XXXX size field is 3, expected 4"));

        }
        {
            initialize_python_for_tests();
            let mut expanded = Vec::new();
            expanded.extend_from_slice(b"XXXX");
            expanded.extend_from_slice(&4u16.to_le_bytes());
            expanded.extend_from_slice(&5u32.to_le_bytes());
            expanded.extend_from_slice(b"DATA");
            expanded.extend_from_slice(&1u16.to_le_bytes());
            expanded.extend_from_slice(&[1, 2, 3, 4, 5]);
            let payload = corrupt_adler_checksum(compressed_payload(expanded.len() as u32, &expanded));

            let err = match decode_compressed_subrecords_from_payload(&payload) {
                Ok(_) => panic!("nonzero XXXX placeholder unexpectedly salvaged"),
                Err(err) => err,
            };

            assert!(err.contains("XXXX target size placeholder is 1, expected 0"));

        }
        {
            initialize_python_for_tests();
            let expanded = encode_subrecords_uncompressed(&[test_subrecord("DATA", vec![1])]);
            let mut payload = compressed_payload(expanded.len() as u32, &expanded).to_vec();
            payload.extend_from_slice(&[0xAA, 0xBB, 0xCC]);

            let err = match decode_compressed_subrecords_from_payload(&Bytes::from(payload)) {
                Ok(_) => panic!("zlib stream with trailing bytes unexpectedly parsed"),
                Err(err) => err,
            };

            assert!(err.contains("trailing byte"));

        }
        {
            initialize_python_for_tests();
            let expanded = encode_subrecords_uncompressed(&[test_subrecord("DATA", vec![1])]);
            let mut payload =
                corrupt_adler_checksum(compressed_payload(expanded.len() as u32, &expanded)).to_vec();
            payload[4] = 0x79;

            let err = match parse_compressed_subrecords_from_payload(&Bytes::from(payload)) {
                Ok(_) => panic!("invalid zlib header unexpectedly salvaged"),
                Err(err) => err,
            };

            assert!(
                err.to_string()
                    .contains("invalid or unsupported zlib framing")
            );

        }
        {
            initialize_python_for_tests();
            let expanded = encode_subrecords_uncompressed(&[test_subrecord("DATA", vec![1])]);
            let mut payload = compressed_payload(expanded.len() as u32, &expanded).to_vec();
            payload[6] = (payload[6] & 0xF8) | 0x07;

            assert!(parse_compressed_subrecords_from_payload(&Bytes::from(payload)).is_err());

        }
        {
            initialize_python_for_tests();
            let expanded = encode_subrecords_uncompressed(&[test_subrecord("DATA", vec![1])]);
            let mut payload = compressed_payload(expanded.len() as u32, &expanded).to_vec();
            payload[..4].copy_from_slice(&((expanded.len() + 1) as u32).to_le_bytes());

            let err = match parse_compressed_subrecords_from_payload(&Bytes::from(payload)) {
                Ok(_) => panic!("wrong declared size unexpectedly salvaged"),
                Err(err) => err,
            };

            assert!(err.to_string().contains("declared size"));

        }
        {
            initialize_python_for_tests();
            let expanded = b"DATA\x04\0abc";
            let payload = corrupt_adler_checksum(compressed_payload(expanded.len() as u32, expanded));

            let err = match parse_compressed_subrecords_from_payload(&payload) {
                Ok(_) => panic!("malformed subrecord unexpectedly salvaged"),
                Err(err) => err,
            };

            assert!(err.to_string().contains("past payload end"));

        }
        {
            initialize_python_for_tests();
            let mut expanded = encode_subrecords_uncompressed(&[test_subrecord("DATA", vec![1])]);
            expanded.push(0xAA);
            let payload = corrupt_adler_checksum(compressed_payload(expanded.len() as u32, &expanded));

            let err = match parse_compressed_subrecords_from_payload(&payload) {
                Ok(_) => panic!("trailing subrecord bytes unexpectedly salvaged"),
                Err(err) => err,
            };

            assert!(err.to_string().contains("trailing byte"));

        }
        {
            initialize_python_for_tests();
            let expanded = b"EDID\x04\0Test";
            let payload = compressed_payload((expanded.len() - 1) as u32, expanded);

            let err = match parse_compressed_subrecords_from_payload(&payload) {
                Ok(_) => panic!("compressed payload unexpectedly parsed"),
                Err(err) => err,
            };

            assert!(err.to_string().contains("declared size"));

        }
    }

    #[test]
    fn localized_string_save_tables() {
        {
            let string_id = 0x110;
            let plugin = localized_test_plugin(vec![
                localized_subrecord("FULL", string_id),
                localized_subrecord("DESC", string_id),
            ]);
            let mut strings = LocalizedStringsState {
                default_language: "en".to_string(),
                ..LocalizedStringsState::default()
            };
            strings
                .by_language
                .entry("en".to_string())
                .or_default()
                .insert(string_id, "Shared text".to_string());
            strings.table_types.insert(string_id, "strings".to_string());
            let output_path = temp_plugin_path("localized-collision");
            let root = output_path.parent().unwrap().to_path_buf();

            write_localized_strings_for_parsed(&plugin, &strings, output_path.to_str().unwrap())
                .unwrap();

            let strings_values =
                strings::parse_string_table(&root.join("Strings").join("SeventySix_en.STRINGS"))
                    .unwrap();
            let dlstrings_values =
                strings::parse_string_table(&root.join("Strings").join("SeventySix_en.DLSTRINGS"))
                    .unwrap();
            assert_eq!(
                strings_values.get(&string_id).map(String::as_str),
                Some("Shared text")
            );
            assert_eq!(
                dlstrings_values.get(&string_id).map(String::as_str),
                Some("Shared text")
            );
            fs::remove_dir_all(root).unwrap();

        }
        {
            let string_id = 0x110;
            let plugin = localized_test_plugin(vec![localized_subrecord("FULL", string_id)]);
            let mut strings = LocalizedStringsState {
                default_language: "en".to_string(),
                ..LocalizedStringsState::default()
            };
            strings
                .by_language
                .entry("en".to_string())
                .or_default()
                .insert(string_id, "Shared text".to_string());
            let output_path = temp_plugin_path("localized-temp-suffix").with_extension("esm.tmp");
            let root = output_path.parent().unwrap().to_path_buf();

            write_localized_strings_for_parsed(&plugin, &strings, output_path.to_str().unwrap())
                .unwrap();

            assert!(root.join("Strings").join("SeventySix_en.STRINGS").is_file());
            assert!(
                !root
                    .join("Strings")
                    .join("SeventySix.esm_en.STRINGS")
                    .exists()
            );
            for table in ["ILSTRINGS", "DLSTRINGS"] {
                let bytes = fs::read(root.join(format!("Strings/SeventySix_en.{table}"))).unwrap();
                assert_eq!(bytes, [0; 8], "{table}: zero entries, zero bytes of text");
            }

            let textless = localized_test_plugin(Vec::new());
            let written = write_localized_strings_with_refs(
                &textless,
                &LocalizedStringsState::default(),
                output_path.to_str().unwrap(),
                &HashMap::new(),
            )
            .unwrap();
            assert_eq!(written.len(), 3, "a built plugin without any text");
            fs::remove_dir_all(root).unwrap();

        }
        {
            let string_id = 0xBA;
            let plugin = localized_test_plugin(vec![localized_subrecord("DESC", string_id)]);
            let strings = LocalizedStringsState::default();
            let output_path = temp_plugin_path("localized-placeholder");
            let root = output_path.parent().unwrap().to_path_buf();

            write_localized_strings_for_parsed(&plugin, &strings, output_path.to_str().unwrap())
                .unwrap();

            let dlstrings_values =
                strings::parse_string_table(&root.join("Strings").join("SeventySix_en.DLSTRINGS"))
                    .unwrap();
            assert_eq!(
                dlstrings_values.get(&string_id).map(String::as_str),
                Some("LOC_000000BA")
            );
            fs::remove_dir_all(root).unwrap();

        }
        {
            let string_id = 0x423DB;
            let plugin =
                localized_test_plugin_for_record("MGEF", vec![localized_subrecord("DNAM", string_id)]);
            let strings = LocalizedStringsState::default();
            let output_path = temp_plugin_path("localized-schema");
            let root = output_path.parent().unwrap().to_path_buf();

            write_localized_strings_for_parsed(&plugin, &strings, output_path.to_str().unwrap())
                .unwrap();

            let strings_values =
                strings::parse_string_table(&root.join("Strings").join("SeventySix_en.STRINGS"))
                    .unwrap();
            assert_eq!(
                strings_values.get(&string_id).map(String::as_str),
                Some("LOC_000423DB")
            );
            fs::remove_dir_all(root).unwrap();

        }
        {
            let body_id = 0x6100;
            let title_id = 0x6101;
            let plugin = localized_test_plugin_for_record(
                "MESG",
                vec![
                    localized_subrecord("DESC", body_id),
                    localized_subrecord("FULL", title_id),
                ],
            );
            let mut state = LocalizedStringsState {
                default_language: "en".to_string(),
                ..LocalizedStringsState::default()
            };
            state.by_language.insert(
                "en".to_string(),
                HashMap::from([
                    (body_id, "Choose a bounty".to_string()),
                    (title_id, "Bounty".to_string()),
                ]),
            );
            state.by_language.insert(
                "de".to_string(),
                HashMap::from([(title_id, "Kopfgeld".to_string())]),
            );
            let output_path = temp_plugin_path("localized-message-language-fallback");
            let root = output_path.parent().unwrap().to_path_buf();
            write_localized_strings_for_parsed(&plugin, &state, output_path.to_str().unwrap()).unwrap();
            for language in ["en", "de"] {
                let empty = strings::parse_string_table(
                    &root.join(format!("Strings/SeventySix_{language}.ILSTRINGS")),
                )
                .unwrap();
                assert!(empty.is_empty(), "a table without entries is still written");
                let body = strings::parse_string_table(
                    &root.join(format!("Strings/SeventySix_{language}.DLSTRINGS")),
                )
                .unwrap();
                assert_eq!(
                    body.get(&body_id).map(String::as_str),
                    Some("Choose a bounty")
                );
            }
            let titles =
                strings::parse_string_table(&root.join("Strings/SeventySix_de.STRINGS")).unwrap();
            assert_eq!(titles.get(&title_id).map(String::as_str), Some("Kopfgeld"));
            fs::remove_dir_all(root).unwrap();

        }
        {
            let term_title_id = 0x6100_EDB2;
            let term_item_id = 0x0003_A99F;
            let term_plugin = localized_test_plugin_for_record(
                "TERM",
                vec![
                    localized_subrecord("RNAM", term_title_id),
                    localized_subrecord("ITXT", term_item_id),
                ],
            );
            let output_path = temp_plugin_path("localized-term-persistent");
            let root = output_path.parent().unwrap().to_path_buf();

            write_localized_strings_for_parsed(
                &term_plugin,
                &LocalizedStringsState::default(),
                output_path.to_str().unwrap(),
            )
            .unwrap();

            let strings_values =
                strings::parse_string_table(&root.join("Strings").join("SeventySix_en.STRINGS"))
                    .unwrap();
            assert_eq!(
                strings_values.get(&term_title_id).map(String::as_str),
                Some("LOC_6100EDB2")
            );
            assert_eq!(
                strings_values.get(&term_item_id).map(String::as_str),
                Some("LOC_0003A99F")
            );
            fs::remove_dir_all(root).unwrap();

            let message_body_id = 0x0003_A99D;
            let message_item_id = 0x0003_A99B;
            let message_plugin = localized_test_plugin_for_record(
                "MESG",
                vec![
                    localized_subrecord("DESC", message_body_id),
                    localized_subrecord("ITXT", message_item_id),
                ],
            );
            let output_path = temp_plugin_path("localized-message-persistent");
            let root = output_path.parent().unwrap().to_path_buf();

            write_localized_strings_for_parsed(
                &message_plugin,
                &LocalizedStringsState::default(),
                output_path.to_str().unwrap(),
            )
            .unwrap();

            let strings_values =
                strings::parse_string_table(&root.join("Strings").join("SeventySix_en.STRINGS"))
                    .unwrap();
            assert_eq!(
                strings_values.get(&message_body_id).map(String::as_str),
                Some("LOC_0003A99D")
            );
            assert_eq!(
                strings_values.get(&message_item_id).map(String::as_str),
                Some("LOC_0003A99B")
            );
            let dlstrings_values =
                strings::parse_string_table(&root.join("Strings").join("SeventySix_en.DLSTRINGS"))
                    .unwrap();
            assert_eq!(
                dlstrings_values.get(&message_body_id).map(String::as_str),
                Some("LOC_0003A99D")
            );
            assert_eq!(
                dlstrings_values.get(&message_item_id).map(String::as_str),
                Some("LOC_0003A99B")
            );
            fs::remove_dir_all(root).unwrap();

        }
    }

    #[test]
    fn localized_string_save_rebuckets_by_field() {
        // FO76 files INFO.RNAM prompts under .ILSTRINGS; FO4/xEdit reads INFO.RNAM from .STRINGS. A source-carried
        // `table_types[id] = "ilstrings"` must be overridden to the FO4 field table type so the text lands in
        // .STRINGS, not orphaned in .ILSTRINGS.
        {
            let string_id = 0xD900_3F09;
            let plugin =
                localized_test_plugin_for_record("INFO", vec![localized_subrecord("RNAM", string_id)]);
            let mut strings = LocalizedStringsState {
                default_language: "en".to_string(),
                ..LocalizedStringsState::default()
            };
            strings
                .by_language
                .entry("en".to_string())
                .or_default()
                .insert(string_id, "Who are you?".to_string());
            // Pre-seed the FO76 source table type that must be overridden.
            strings
                .table_types
                .insert(string_id, "ilstrings".to_string());
            let output_path = temp_plugin_path("localized-info-rnam-rebucket");
            let root = output_path.parent().unwrap().to_path_buf();

            write_localized_strings_for_parsed(&plugin, &strings, output_path.to_str().unwrap())
                .unwrap();

            let strings_values =
                strings::parse_string_table(&root.join("Strings").join("SeventySix_en.STRINGS"))
                    .unwrap();
            assert_eq!(
                strings_values.get(&string_id).map(String::as_str),
                Some("Who are you?"),
                "INFO.RNAM prompt text must land in .STRINGS with its real text"
            );
            let ilstrings_path = root.join("Strings").join("SeventySix_en.ILSTRINGS");
            if source_vfs::exists(&ilstrings_path) {
                let ilstrings_values = strings::parse_string_table(&ilstrings_path).unwrap();
                assert!(
                    !ilstrings_values.contains_key(&string_id),
                    "INFO.RNAM id must not stay in .ILSTRINGS after rebucket"
                );
            }
            fs::remove_dir_all(root).unwrap();

        }
        // FO76 files LSCR.DESC under .DLSTRINGS; FO4/xEdit reads it from .STRINGS (unlike BOOK/SPEL/PERK DESC).
        // The record-scoped exception must rebucket it.
        {
            let string_id = 0x0002_B4C4;
            let plugin =
                localized_test_plugin_for_record("LSCR", vec![localized_subrecord("DESC", string_id)]);
            let mut strings = LocalizedStringsState {
                default_language: "en".to_string(),
                ..LocalizedStringsState::default()
            };
            strings
                .by_language
                .entry("en".to_string())
                .or_default()
                .insert(string_id, "A loading screen tip.".to_string());
            strings
                .table_types
                .insert(string_id, "dlstrings".to_string());
            let output_path = temp_plugin_path("localized-lscr-desc-rebucket");
            let root = output_path.parent().unwrap().to_path_buf();

            write_localized_strings_for_parsed(&plugin, &strings, output_path.to_str().unwrap())
                .unwrap();

            let strings_values =
                strings::parse_string_table(&root.join("Strings").join("SeventySix_en.STRINGS"))
                    .unwrap();
            assert_eq!(
                strings_values.get(&string_id).map(String::as_str),
                Some("A loading screen tip."),
                "LSCR.DESC must land in .STRINGS"
            );
            let dlstrings_path = root.join("Strings").join("SeventySix_en.DLSTRINGS");
            if source_vfs::exists(&dlstrings_path) {
                let dlstrings_values = strings::parse_string_table(&dlstrings_path).unwrap();
                assert!(
                    !dlstrings_values.contains_key(&string_id),
                    "LSCR.DESC id must not stay in .DLSTRINGS after rebucket"
                );
            }
            fs::remove_dir_all(root).unwrap();

        }
        // BOOK.CNAM is xEdit's Description field and resolves from .DLSTRINGS in FO4. Whole-plugin conversion can
        // carry a CNAM id tagged .STRINGS, so the save pass must re-bucket it.
        {
            let string_id = 0x0003_F8BF;
            let plugin =
                localized_test_plugin_for_record("BOOK", vec![localized_subrecord("CNAM", string_id)]);
            let mut strings = LocalizedStringsState {
                default_language: "en".to_string(),
                ..LocalizedStringsState::default()
            };
            strings
                .by_language
                .entry("en".to_string())
                .or_default()
                .insert(string_id, "Care To Test Your Metal?".to_string());
            strings.table_types.insert(string_id, "strings".to_string());
            let output_path = temp_plugin_path("localized-book-cnam-rebucket");
            let root = output_path.parent().unwrap().to_path_buf();

            write_localized_strings_for_parsed(&plugin, &strings, output_path.to_str().unwrap())
                .unwrap();

            let dlstrings_values =
                strings::parse_string_table(&root.join("Strings").join("SeventySix_en.DLSTRINGS"))
                    .unwrap();
            assert_eq!(
                dlstrings_values.get(&string_id).map(String::as_str),
                Some("Care To Test Your Metal?"),
                "BOOK.CNAM description text must land in .DLSTRINGS"
            );
            let strings_path = root.join("Strings").join("SeventySix_en.STRINGS");
            if source_vfs::exists(&strings_path) {
                let strings_values = strings::parse_string_table(&strings_path).unwrap();
                assert!(
                    !strings_values.contains_key(&string_id),
                    "BOOK.CNAM id must not stay in .STRINGS after rebucket"
                );
            }
            fs::remove_dir_all(root).unwrap();

        }
        // FO76 and FO4 both store QUST quest-log entries (QUST.CNAM) under .DLSTRINGS. The emission classifier has
        // no CNAM case and defaults the id to .STRINGS; the QUST.CNAM exception must re-bucket it or the CK fails
        // the DLSTRINGS lookup for every quest-stage log entry.
        {
            let string_id = 0x0003_69F4;
            let plugin =
                localized_test_plugin_for_record("QUST", vec![localized_subrecord("CNAM", string_id)]);
            let mut strings = LocalizedStringsState {
                default_language: "en".to_string(),
                ..LocalizedStringsState::default()
            };
            strings
                .by_language
                .entry("en".to_string())
                .or_default()
                .insert(string_id, "You found the holotape.".to_string());
            // Whole-plugin conversion loses the source .DLSTRINGS classification, so
            // the id arrives tagged .STRINGS. The exception must force .DLSTRINGS.
            strings.table_types.insert(string_id, "strings".to_string());
            let output_path = temp_plugin_path("localized-qust-cnam-rebucket");
            let root = output_path.parent().unwrap().to_path_buf();

            write_localized_strings_for_parsed(&plugin, &strings, output_path.to_str().unwrap())
                .unwrap();

            let dlstrings_values =
                strings::parse_string_table(&root.join("Strings").join("SeventySix_en.DLSTRINGS"))
                    .unwrap();
            assert_eq!(
                dlstrings_values.get(&string_id).map(String::as_str),
                Some("You found the holotape."),
                "QUST.CNAM quest-log text must land in .DLSTRINGS"
            );
            let strings_path = root.join("Strings").join("SeventySix_en.STRINGS");
            if source_vfs::exists(&strings_path) {
                let strings_values = strings::parse_string_table(&strings_path).unwrap();
                assert!(
                    !strings_values.contains_key(&string_id),
                    "QUST.CNAM id must not stay in .STRINGS after rebucket"
                );
            }
            fs::remove_dir_all(root).unwrap();

        }
    }

    fn scan_test_record_bytes(signature: &[u8; 4], form_id: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(MODERN_HEADER_SIZE);
        bytes.extend_from_slice(signature);
        bytes.extend_from_slice(&0u32.to_le_bytes()); // data size (no payload)
        bytes.extend_from_slice(&0u32.to_le_bytes()); // flags
        bytes.extend_from_slice(&form_id.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 8]); // vc + form version + unknown
        bytes
    }

    fn scan_test_grup_bytes(label: &[u8; 4], children: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(MODERN_HEADER_SIZE + children.len());
        bytes.extend_from_slice(b"GRUP");
        bytes.extend_from_slice(&((MODERN_HEADER_SIZE + children.len()) as u32).to_le_bytes());
        bytes.extend_from_slice(label);
        bytes.extend_from_slice(&[0u8; 12]); // group type + stamp + unknown
        bytes.extend_from_slice(children);
        bytes
    }

    fn tes4_header_bytes() -> Vec<u8> {
        let mut payload = b"HEDR\x0c\0".to_vec();
        payload.extend_from_slice(&1.0_f32.to_le_bytes());
        payload.extend_from_slice(&0_u32.to_le_bytes());
        payload.extend_from_slice(&0x800_u32.to_le_bytes());
        let mut bytes = b"TES4".to_vec();
        bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.resize(MODERN_HEADER_SIZE, 0);
        bytes.extend_from_slice(&payload);
        bytes
    }

    #[test]
    fn corrupt_group_sizes_are_errors_not_hangs() {
        let parse = |body: &[u8]| {
            let mut data = tes4_header_bytes();
            data.extend_from_slice(body);
            parse_plugin_bytes(Bytes::from(data), "Test.esp".into(), String::new(), None)
        };
        let error_of = |body: &[u8]| match parse(body) {
            Ok(_) => panic!("corrupt plugin parsed"),
            Err(err) => err.to_string(),
        };

        // A legal empty group followed by a record still parses.
        let ok = [scan_test_grup_bytes(b"TREE", &[]), scan_test_record_bytes(b"KYWD", 1)].concat();
        assert_eq!(parse(&ok).unwrap().root_items.len(), 2);

        // A group whose size field is 0 is rejected instead of looping forever.
        let mut zero = scan_test_grup_bytes(b"TREE", &[]);
        zero[4..8].copy_from_slice(&0u32.to_le_bytes());
        zero.extend_from_slice(&scan_test_record_bytes(b"KYWD", 1));
        let err = error_of(&zero);
        assert!(err.contains("smaller than its 24-byte header"), "{err}");

        // A child group that runs past its parent is rejected, as the parallel path already did.
        let mut inner = scan_test_grup_bytes(b"DOOR", &scan_test_record_bytes(b"DOOR", 2));
        inner[4..8].copy_from_slice(&((2 * MODERN_HEADER_SIZE + 8) as u32).to_le_bytes());
        let mut outer = scan_test_grup_bytes(b"WRLD", &inner);
        outer.extend_from_slice(&[0u8; 8]);
        let err = error_of(&outer);
        assert!(err.contains("extends past parent boundary"), "{err}");
    }

    #[test]
    fn duplicate_record_form_ids_finds_a_planted_duplicate_at_any_depth() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &[u8]| {
            let path = dir.path().join(name);
            fs::write(&path, [tes4_header_bytes(), body.to_vec()].concat()).unwrap();
            path
        };
        let unique = [
            scan_test_grup_bytes(b"KYWD", &[scan_test_record_bytes(b"KYWD", 1), scan_test_record_bytes(b"KYWD", 2)].concat()),
            scan_test_grup_bytes(b"CELL", &scan_test_grup_bytes(b"CELL", &scan_test_record_bytes(b"REFR", 3))),
        ]
        .concat();
        assert_eq!(duplicate_record_form_ids(&write("Unique.esm", &unique)).unwrap(), Vec::<u32>::new());

        let planted = [unique, scan_test_grup_bytes(b"DOOR", &scan_test_record_bytes(b"DOOR", 3))].concat();
        assert_eq!(duplicate_record_form_ids(&write("Planted.esm", &planted)).unwrap(), [3]);
    }

    #[test]
    fn scan_record_offsets_continues_past_empty_grup() {
        let mut data: Vec<u8> = Vec::new();
        data.extend_from_slice(&scan_test_record_bytes(b"KYWD", 0x0000_0001));
        // Top-level empty group mid-stream (size == header only): legal, present in shipped ESMs (Fallout4.esm TREE).
        data.extend_from_slice(&scan_test_grup_bytes(b"TREE", &[]));
        let after_empty = data.len();
        data.extend_from_slice(&scan_test_record_bytes(b"PACK", 0x0000_0002));
        // Nested case: parent group whose first child is an empty group,
        // followed by a sibling record inside the same parent.
        let inner = [
            scan_test_grup_bytes(b"DOOR", &[]),
            scan_test_record_bytes(b"WRLD", 0x0000_0003),
        ]
        .concat();
        let nested_record_offset = data.len() + 2 * MODERN_HEADER_SIZE;
        data.extend_from_slice(&scan_test_grup_bytes(b"WRLD", &inner));
        data.extend_from_slice(&scan_test_record_bytes(b"QUST", 0x0000_0004));

        let mut offsets = rustc_hash::FxHashMap::default();
        let data = Bytes::from(data);
        scan_record_offsets(&data, 0, data.len(), MODERN_HEADER_SIZE, &mut offsets);

        assert_eq!(offsets.get(&0x0000_0001), Some(&0));
        assert_eq!(
            offsets.get(&0x0000_0002),
            Some(&after_empty),
            "record after a top-level empty GRUP must stay indexed"
        );
        assert_eq!(
            offsets.get(&0x0000_0003),
            Some(&nested_record_offset),
            "record after a nested empty GRUP must stay indexed"
        );
        assert_eq!(
            offsets.get(&0x0000_0004),
            Some(&(data.len() - MODERN_HEADER_SIZE)),
            "record after the parent group must stay indexed"
        );
        assert_eq!(offsets.len(), 4);
    }
}

pub fn parse_plugin_file(
    path: &str,
    game: Option<String>,
    eager_compressed: bool,
) -> EspResult<ParsedPlugin> {
    if eager_compressed {
        parse_plugin_file_with_compression(path, game, true)
    } else {
        parse_plugin_file_lazy_compressed(path, game)
    }
}

pub fn parse_plugin_file_lazy_compressed(
    path: &str,
    game: Option<String>,
) -> EspResult<ParsedPlugin> {
    parse_plugin_file_with_compression(path, game, false)
}

/// Retains topology while leaving selected uncompressed payloads file-backed.
/// Readers must use `effective_subrecords_for_record` for these records.
pub fn parse_plugin_file_lazy_records(
    path: &str,
    game: Option<String>,
    lazy_signatures: &[[u8; 4]],
) -> EspResult<ParsedPlugin> {
    parse_plugin_file_lazy_records_with_image(path, game, lazy_signatures).map(|(plugin, _)| plugin)
}

pub(super) fn parse_plugin_file_lazy_records_with_image(
    path: &str,
    game: Option<String>,
    lazy_signatures: &[[u8; 4]],
) -> EspResult<(ParsedPlugin, Bytes)> {
    let file_path = Path::new(path);
    let image = read_plugin_source_bytes(file_path)?;
    let plugin = parse_plugin_bytes_with_lazy_signatures(
        image.clone(),
        file_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Plugin.esp")
            .to_string(),
        path.to_string(),
        game,
        false,
        lazy_signatures,
    )?;
    Ok((plugin, image))
}

/// Read-only projection: keeps selected records in physical order, including
/// duplicates, but discards group topology. Do not use this to save a plugin.
pub fn parse_plugin_file_projection(
    path: &str,
    game: Option<String>,
    signatures: &[[u8; 4]],
) -> EspResult<ParsedPlugin> {
    parse_projection(path, game, signatures, false)
}

/// [`parse_plugin_file_projection`] with compressed records decoded.
pub fn parse_plugin_file_projection_decompressed(
    path: &str,
    game: Option<String>,
    signatures: &[[u8; 4]],
) -> EspResult<ParsedPlugin> {
    parse_projection(path, game, signatures, true)
}

fn parse_projection(
    path: &str,
    game: Option<String>,
    signatures: &[[u8; 4]],
    eager_compressed: bool,
) -> EspResult<ParsedPlugin> {
    let file_path = Path::new(path);
    let data = read_plugin_source_bytes(file_path)?;
    let header_size = detect_header_size(&data);
    let (header_record, offset) = parse_record(&data, 0, header_size, true)?;
    if header_record.signature != "TES4" {
        return Err(EspError::value(format!(
            "expected TES4 header record, got {}",
            header_record.signature
        )));
    }
    let mut root_items = Vec::new();
    let mut error = None;
    let outcome =
        crate::record_cursor::RecordCursor::new(&data, header_size, offset).scan(&mut |view| {
            if signatures.contains(view.signature) {
                match parse_record(&data, view.offset, header_size, eager_compressed) {
                    Ok((record, _)) => root_items.push(ParsedItem::Record(record)),
                    Err(err) => {
                        error = Some(err);
                        return std::ops::ControlFlow::Break(());
                    }
                }
            }
            std::ops::ControlFlow::Continue(())
        });
    if let Some(error) = error {
        return Err(error);
    }
    if let crate::record_cursor::ScanOutcome::Truncated { offset } = outcome {
        return Err(EspError::value(format!(
            "plugin item at {offset} extends past parent boundary"
        )));
    }
    Ok(ParsedPlugin {
        plugin_name: file_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Plugin.esp")
            .to_string(),
        file_path: file_path.to_string_lossy().into_owned(),
        header_size,
        header: parse_plugin_header(&header_record),
        root_items,
        game,
    })
}

/// Eagerly decompresses every COMPRESSED-flagged record so callers get fully decoded subrecord arrays, for
/// inspect/export entry points that render `raw_payload_hex`-free YAML. General plugin queries should use
/// `parse_plugin_file_lazy_compressed`.
pub fn parse_plugin_file_eager_compressed(
    path: &str,
    game: Option<String>,
) -> EspResult<ParsedPlugin> {
    parse_plugin_file_with_compression(path, game, true)
}

fn parse_plugin_file_with_compression(
    path: &str,
    game: Option<String>,
    eager_compressed: bool,
) -> EspResult<ParsedPlugin> {
    let file_path = Path::new(path);
    let data = read_plugin_source_bytes(file_path)?;
    let plugin_name = file_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("Plugin.esp")
        .to_string();
    parse_plugin_bytes_with_compression(
        data,
        plugin_name,
        file_path.to_string_lossy().into_owned(),
        game,
        eager_compressed,
    )
}

/// FormIDs that more than one record of the plugin at `path` carries, ascending. Walks record headers only (no
/// record is decoded), so every run can afford it on every plugin it writes.
pub fn duplicate_record_form_ids(path: &Path) -> EspResult<Vec<u32>> {
    let data = read_plugin_source_bytes(path)?;
    let header_size = detect_header_size(&data);
    let (header_record, offset) = parse_record(&data, 0, header_size, true)?;
    if header_record.signature != "TES4" {
        return Err(EspError::value(format!(
            "{}: expected TES4 header record, got {}",
            path.display(),
            header_record.signature
        )));
    }
    let mut seen = rustc_hash::FxHashSet::default();
    let mut duplicates = Vec::new();
    let outcome = crate::record_cursor::RecordCursor::new(&data, header_size, offset).scan(&mut |view| {
        if !seen.insert(view.form_id) {
            duplicates.push(view.form_id);
        }
        std::ops::ControlFlow::Continue(())
    });
    if let crate::record_cursor::ScanOutcome::Truncated { offset } = outcome {
        return Err(EspError::value(format!(
            "{}: plugin item at {offset} extends past parent boundary",
            path.display()
        )));
    }
    duplicates.sort_unstable();
    duplicates.dedup();
    Ok(duplicates)
}

/// A texture or material path a plugin names, with the record and field naming it.
pub struct NamedAsset {
    pub signature: SmolStr,
    pub form_id: u32,
    pub field: SmolStr,
    pub path: String,
}

/// Every subrecord of the plugin at `path` that is one whole `.dds`/`.bgsm`/`.bgem` path. Goes by the bytes and not
/// by the asset index's field table, so a field that table forgets shows up here.
pub fn named_texture_paths(path: &Path) -> EspResult<Vec<NamedAsset>> {
    let data = read_plugin_source_bytes(path)?;
    let header_size = detect_header_size(&data);
    let (_, offset) = parse_record(&data, 0, header_size, true)?;
    let mut found = Vec::new();
    let mut error = None;
    let outcome = crate::record_cursor::RecordCursor::new(&data, header_size, offset).scan(&mut |view| {
        if matches!(view.signature, b"REFR" | b"ACHR" | b"PGRE" | b"NAVM" | b"LAND" | b"INFO") {
            return std::ops::ControlFlow::Continue(());
        }
        match parse_record(&data, view.offset, header_size, true) {
            Ok((record, _)) => found.extend(record.subrecords.iter().filter_map(|sub| {
                Some(NamedAsset {
                    signature: record.signature.clone(),
                    form_id: record.form_id,
                    field: sub.signature.clone(),
                    path: whole_texture_path(&sub.data)?,
                })
            })),
            Err(err) => {
                error = Some(err);
                return std::ops::ControlFlow::Break(());
            }
        }
        std::ops::ControlFlow::Continue(())
    });
    if let Some(error) = error {
        return Err(error);
    }
    if let crate::record_cursor::ScanOutcome::Truncated { offset } = outcome {
        return Err(EspError::value(format!("{}: plugin item at {offset} extends past parent boundary", path.display())));
    }
    Ok(found)
}

fn whole_texture_path(data: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(data.strip_suffix(b"\0").unwrap_or(data)).ok()?;
    let extension = text.rsplit_once('.')?.1;
    (["dds", "bgsm", "bgem"].iter().any(|known| extension.eq_ignore_ascii_case(known)) && !text.contains(char::is_control))
        .then(|| text.to_string())
}

/// Reads the source plugin file. Large files (Starfield.esm is 1.39 GB; Skyrim/FO4 ESMs run over a few
/// hundred MB) are mmapped so the bytes stay evictable disk-backed pages instead of committed RAM; smaller
/// plugins use `fs::read`.
const MMAP_THRESHOLD: u64 = 64 * 1024 * 1024;

pub(crate) fn read_plugin_source_bytes(file_path: &Path) -> EspResult<Bytes> {
    let metadata = fs::metadata(file_path).map_err(|err| {
        EspError::io(format!(
            "failed to stat plugin '{}': {err}",
            file_path.display()
        ))
    })?;

    if metadata.len() >= MMAP_THRESHOLD {
        #[expect(clippy::disallowed_methods, reason = "memory-mapped plugin: needs a real file")]
        let file = fs::File::open(file_path).map_err(|err| {
            EspError::io(format!(
                "failed to open plugin '{}': {err}",
                file_path.display()
            ))
        })?;
        // SAFETY: we own the File handle until the Mmap is dropped and treat the file as read-only. Concurrent
        // external writes to the source ESM during a parse would corrupt any reader, mmap or not.
        let mmap = unsafe { memmap2::Mmap::map(&file) }.map_err(|err| {
            EspError::io(format!(
                "failed to mmap plugin '{}': {err}",
                file_path.display()
            ))
        })?;
        return Ok(Bytes::from_owner(mmap));
    }

    let vec = source_vfs::read(file_path).map_err(|err| {
        EspError::io(format!(
            "failed to read plugin '{}': {err}",
            file_path.display()
        ))
    })?;
    Ok(Bytes::from(vec))
}

pub fn parse_plugin_bytes(
    data: Bytes,
    plugin_name: String,
    file_path: String,
    game: Option<String>,
) -> EspResult<ParsedPlugin> {
    parse_plugin_bytes_with_compression(data, plugin_name, file_path, game, true)
}

fn parse_plugin_bytes_with_compression(
    data: Bytes,
    plugin_name: String,
    file_path: String,
    game: Option<String>,
    eager_compressed: bool,
) -> EspResult<ParsedPlugin> {
    parse_plugin_bytes_with_lazy_signatures(
        data,
        plugin_name,
        file_path,
        game,
        eager_compressed,
        &[],
    )
}

fn parse_plugin_bytes_with_lazy_signatures(
    data: Bytes,
    plugin_name: String,
    file_path: String,
    game: Option<String>,
    eager_compressed: bool,
    lazy_signatures: &[[u8; 4]],
) -> EspResult<ParsedPlugin> {
    let header_size = detect_header_size(&data);
    let (header_record, offset) = parse_record(&data, 0, header_size, true)?;
    if header_record.signature != "TES4" {
        return Err(EspError::value(format!(
            "expected TES4 header record, got {}",
            header_record.signature
        )));
    }
    let header = parse_plugin_header(&header_record);
    let data_len = data.len();
    let (root_items, _) = parse_children_with_lazy_signatures(
        &data,
        offset,
        data_len,
        header_size,
        eager_compressed,
        lazy_signatures,
    )?;
    Ok(ParsedPlugin {
        plugin_name,
        file_path,
        header_size,
        header,
        root_items,
        game,
    })
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    use crate::plugin_runtime::test_support::{group, record, subrecord};

    #[test]
    fn lazy_records_preserve_topology_payloads_and_duplicate_lookup() {
        let mut payload = subrecord(b"EDID", b"First\0");
        payload.extend(subrecord(b"NAME", &0x1234_u32.to_le_bytes()));
        payload.extend(subrecord(b"DATA", &[0; 24]));
        let child = record(b"REFR", 0x800, 0, &payload);
        let mut bytes = record(b"TES4", 0, 0, &[]);
        bytes.extend(group(
            *b"WRLD",
            0,
            &group(
                0x900_u32.to_le_bytes(),
                6,
                &[
                    child.clone(),
                    record(b"STAT", 0x801, 0, &subrecord(b"EDID", b"StillEager\0")),
                    record(b"REFR", 0x800, 0, &subrecord(b"EDID", b"Last\0")),
                ]
                .concat(),
            ),
        ));
        let data = Bytes::from(bytes);
        let eager = parse_plugin_bytes_with_compression(
            data.clone(),
            "Test.esm".into(),
            "".into(),
            None,
            false,
        )
        .unwrap();
        let lazy = parse_plugin_bytes_with_lazy_signatures(
            data,
            "Test.esm".into(),
            "".into(),
            None,
            false,
            &[*b"REFR"],
        )
        .unwrap();
        let eager_paths = build_records_section(&eager);
        let lazy_paths = build_records_section(&lazy);
        for raw in [0x800, 0x801] {
            let expected = eager_paths.record(&eager, raw).unwrap();
            let actual = lazy_paths.record(&lazy, raw).unwrap();
            assert_eq!(
                record_bytes_from_parsed(expected, 24).unwrap(),
                record_bytes_from_parsed(actual, 24).unwrap()
            );
            let expected = effective_subrecords_for_record(expected);
            let actual_subrecords = effective_subrecords_for_record(actual);
            assert_eq!(expected.len(), actual_subrecords.len());
            for (left, right) in expected.iter().zip(actual_subrecords.iter()) {
                assert_eq!(left.signature, right.signature);
                assert_eq!(left.data, right.data);
            }
            assert_eq!(actual.subrecords.is_empty(), raw == 0x800);
            assert_eq!(
                serialize_record_payload_to_json(
                    eager_paths.record(&eager, raw).unwrap(),
                    &eager,
                    &LocalizedStringsState::default()
                ),
                serialize_record_payload_to_json(actual, &lazy, &LocalizedStringsState::default()),
            );
        }
        let core = build_core_section(&lazy);
        assert_eq!(
            core.by_form_key
                .get(&FormKey::new(Arc::from("Test.esm"), 0x800))
                .unwrap()
                .eid,
            "Last"
        );
        assert_eq!(
            record_bytes_from_parsed(lazy_paths.record(&lazy, 0x800).unwrap(), 24).unwrap(),
            child
        );
        assert_eq!(
            build_plugin_bytes(&mut eager.clone()).unwrap(),
            build_plugin_bytes(&mut lazy.clone()).unwrap()
        );
    }

    #[test]
    fn lazy_uncompressed_subrecords_match_eager_extended_and_truncated_payloads() {
        let mut extended = subrecord(b"XXXX", &70000_u32.to_le_bytes());
        extended.extend(b"DATA\0\0");
        extended.extend(vec![9u8; 70000]);
        for payload in [
            extended.clone(),
            extended[..23].to_vec(),
            b"XXXX\x04\x00\x01".to_vec(),
            vec![],
        ] {
            let data = Bytes::from(record(b"REFR", 1, 0, &payload));
            let (eager, _) = parse_record(&data, 0, 24, false).unwrap();
            let (lazy, _) =
                parse_record_with_lazy_signatures(&data, 0, 24, false, &[*b"REFR"]).unwrap();
            let actual = effective_subrecords_for_record(&lazy);
            assert_eq!(eager.subrecords.len(), actual.len());
            for (left, right) in eager.subrecords.iter().zip(actual.iter()) {
                assert_eq!(left.signature, right.signature);
                assert_eq!(left.data, right.data);
            }
        }
    }

    #[test]
    #[ignore = "requires SOURCE_LOOKUP_PLUGIN pointing to a corpus plugin"]
    fn lazy_source_corpus_parity() {
        let path = std::env::var("SOURCE_LOOKUP_PLUGIN").unwrap();
        let eager = parse_plugin_file(&path, Some("fo76".into()), false).unwrap();
        let lazy = parse_plugin_file_lazy_records(
            &path,
            Some("fo76".into()),
            &[*b"REFR", *b"ACHR", *b"PGRE", *b"PHZD"],
        )
        .unwrap();
        fn compare(left: &[ParsedItem], right: &[ParsedItem], records: &mut usize) {
            assert_eq!(left.len(), right.len());
            for (left, right) in left.iter().zip(right) {
                match (left, right) {
                    (ParsedItem::Group(left), ParsedItem::Group(right)) => {
                        assert_eq!(left.label, right.label);
                        assert_eq!(left.group_type, right.group_type);
                        assert_eq!(left.tail, right.tail);
                        compare(&left.children, &right.children, records);
                    }
                    (ParsedItem::Record(left), ParsedItem::Record(right)) => {
                        assert_eq!(
                            record_bytes_from_parsed(left, 24).unwrap(),
                            record_bytes_from_parsed(right, 24).unwrap()
                        );
                        let left = effective_subrecords_for_record(left);
                        let right = effective_subrecords_for_record(right);
                        assert_eq!(left.len(), right.len());
                        for (left, right) in left.iter().zip(right.iter()) {
                            assert_eq!(left.signature, right.signature);
                            assert_eq!(left.data, right.data);
                        }
                        *records += 1;
                    }
                    _ => panic!("group topology changed"),
                }
            }
        }
        let mut records = 0;
        compare(&eager.root_items, &lazy.root_items, &mut records);
        eprintln!("lazy_source_corpus_parity records={records}");
        assert!(records > 0);
    }

    #[test]
    fn projection_preserves_nested_order_duplicates_and_compression() {
        let race = record(b"RACE", 0x1000800, 0, &subrecord(b"EDID", b"Race\0"));
        let plain = subrecord(b"EDID", b"Idle\0");
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&plain).unwrap();
        let mut compressed = (plain.len() as u32).to_le_bytes().to_vec();
        compressed.extend(encoder.finish().unwrap());
        let idle = record(b"IDLE", 0x1000801, COMPRESSED_RECORD_FLAG, &compressed);
        let mut bytes = record(b"TES4", 0, 0, &subrecord(b"MAST", b"Fallout4.esm\0"));
        bytes.extend(group(*b"MISC", 0, &[]));
        bytes.extend(group(
            *b"RACE",
            0,
            &[
                race.clone(),
                record(b"STAT", 0x1000802, 0, &subrecord(b"EDID", b"Skip\0")),
                group(*b"IDLE", 0, &idle),
                race.clone(),
            ]
            .concat(),
        ));
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("projection.esp");
        fs::write(&path, bytes).unwrap();
        let projected = parse_plugin_file_projection(
            path.to_str().unwrap(),
            Some("fo4".into()),
            &[*b"RACE", *b"IDLE"],
        )
        .unwrap();
        let actual = projected
            .root_items
            .iter()
            .map(|item| {
                let ParsedItem::Record(record) = item else {
                    panic!("flat projection")
                };
                record_bytes_from_parsed(record, 24).unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(actual, vec![race.clone(), idle, race]);
        assert_eq!(projected.header.masters, vec!["Fallout4.esm"]);
        assert_eq!(projected.plugin_name, "projection.esp");
    }

    #[test]
    fn projection_rejects_truncated_skipped_records() {
        let mut bytes = record(b"TES4", 0, 0, &[]);
        bytes.extend(record(b"STAT", 1, 0, &subrecord(b"EDID", b"Skipped\0")));
        bytes.pop();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("truncated.esp");
        fs::write(&path, bytes).unwrap();
        assert!(parse_plugin_file_projection(path.to_str().unwrap(), None, &[*b"RACE"]).is_err());
    }
}

pub(crate) fn localized_table_type_for_signature(
    record_signature: Option<&str>,
    signature: &str,
) -> Option<&'static str> {
    // LSCR.DESC (loading-screen text) is a plain STRINGS entry in FO4, unlike the BOOK/SPEL/PERK long
    // descriptions that use DLSTRINGS: a record-scoped exception. BOOK.CNAM and QUST.CNAM are the inverse:
    // CNAM defaults to STRINGS, but FO4 reads these description/log entries from DLSTRINGS.
    match (record_signature, signature) {
        (Some("TERM"), "ITXT" | "RNAM") | (Some("MESG"), "DESC" | "ITXT") => Some("strings"),
        (Some("LSCR"), "DESC") => Some("strings"),
        (Some("BOOK"), "CNAM") => Some("dlstrings"),
        (Some("QUST"), "CNAM") => Some("dlstrings"),
        (_, signature) => match signature {
            "DESC" | "ITXT" => Some("dlstrings"),
            "FULL" | "NNAM" | "SHRT" => Some("strings"),
            "NAM1" => Some("ilstrings"),
            // RNAM (INFO Prompt / FLOR Activate Text Override) is plain UI text, never voiced: STRINGS, not ILSTRINGS.
            "RNAM" => Some("strings"),
            _ => None,
        },
    }
}

fn table_type_for_localized_signature(
    record_signature: Option<&str>,
    signature: &str,
) -> &'static str {
    match (record_signature, signature) {
        (Some("TERM"), "ITXT" | "RNAM") | (Some("MESG"), "DESC" | "ITXT") => "strings",
        (Some("LSCR"), "DESC") => "strings",
        (Some("BOOK"), "CNAM") => "dlstrings",
        (Some("QUST"), "CNAM") => "dlstrings",
        (_, signature) => match signature {
            "DESC" | "ITXT" => "dlstrings",
            "NAM1" => "ilstrings",
            "RNAM" => "strings",
            _ => "strings",
        },
    }
}

fn infer_localized_table_types(plugin: &ParsedPlugin, table_types: &mut HashMap<u32, String>) {
    fn walk_items(items: &[ParsedItem], table_types: &mut HashMap<u32, String>) {
        for item in items {
            match item {
                ParsedItem::Group(group) => walk_items(&group.children, table_types),
                ParsedItem::Record(record) => {
                    for subrecord in &record.subrecords {
                        if subrecord.data.len() != 4 {
                            continue;
                        }
                        let Some(table_type) = localized_table_type_for_signature(
                            Some(record.signature.as_str()),
                            subrecord.signature.as_str(),
                        ) else {
                            continue;
                        };
                        let id = u32::from_le_bytes([
                            subrecord.data[0],
                            subrecord.data[1],
                            subrecord.data[2],
                            subrecord.data[3],
                        ]);
                        // OVERRIDE, not or_insert: the FO4 field that references this id determines which table file xEdit
                        // resolves it from. A table type carried from the source plugin (e.g. FO76 files RNAM prompts under
                        // .ILSTRINGS) is wrong for FO4 and must be re-tagged, or the string lands in the wrong file and fails to
                        // resolve. Source tables never share an id across table types, so last-writer-wins is safe.
                        table_types.insert(id, table_type.to_string());
                    }
                }
            }
        }
    }

    walk_items(&plugin.root_items, table_types);
}

fn schema_localized_table_type(
    schema: Option<&CompiledSchema>,
    record: &ParsedRecord,
    signature: &str,
    occurrence: usize,
) -> Option<&'static str> {
    let schema = schema?;
    let record_spec = schema_record_spec(schema, record.signature.as_str())?;
    let subrecord_spec = schema_subrecord_spec(record_spec, signature, occurrence)?;
    subrecord_spec
        .localized
        .then(|| table_type_for_localized_signature(Some(record.signature.as_str()), signature))
}

pub(crate) fn collect_record_localized_table_refs(
    record: &ParsedRecord,
    schema: Option<&CompiledSchema>,
    refs: &mut HashMap<&'static str, HashSet<u32>>,
) {
    let mut occurrences: HashMap<&str, usize> = HashMap::new();
    for subrecord in &record.subrecords {
        let signature = subrecord.signature.as_str();
        let occurrence = *occurrences.get(signature).unwrap_or(&0);
        occurrences.insert(signature, occurrence.saturating_add(1));
        if subrecord.data.len() != 4 {
            continue;
        }
        let Some(table_type) =
            schema_localized_table_type(schema, record, signature, occurrence).or_else(|| {
                localized_table_type_for_signature(Some(record.signature.as_str()), signature)
            })
        else {
            continue;
        };
        let id = u32::from_le_bytes([
            subrecord.data[0],
            subrecord.data[1],
            subrecord.data[2],
            subrecord.data[3],
        ]);
        refs.entry(table_type).or_default().insert(id);
        if record.signature.as_str() == "MESG" && matches!(signature, "DESC" | "ITXT") {
            refs.entry("dlstrings").or_default().insert(id);
        }
    }
}

fn collect_localized_table_refs(
    plugin: &ParsedPlugin,
    schema: Option<&CompiledSchema>,
) -> HashMap<&'static str, HashSet<u32>> {
    fn walk_items(
        items: &[ParsedItem],
        schema: Option<&CompiledSchema>,
        refs: &mut HashMap<&'static str, HashSet<u32>>,
    ) {
        for item in items {
            match item {
                ParsedItem::Group(group) => walk_items(&group.children, schema, refs),
                ParsedItem::Record(record) => {
                    collect_record_localized_table_refs(record, schema, refs);
                }
            }
        }
    }

    let mut refs: HashMap<&'static str, HashSet<u32>> = HashMap::new();
    walk_items(&plugin.root_items, schema, &mut refs);
    refs
}

fn localized_refs_are_empty(refs: &HashMap<&'static str, HashSet<u32>>) -> bool {
    refs.values().all(HashSet::is_empty)
}

fn missing_localized_string_placeholder(string_id: u32) -> String {
    format!("LOC_{string_id:08X}")
}

fn build_string_table_blob(values: &HashMap<u32, String>, table_type: &str) -> EspResult<Vec<u8>> {
    let length_prefixed = match table_type {
        "strings" => false,
        "ilstrings" | "dlstrings" => true,
        _ => {
            return Err(EspError::value(format!(
                "unsupported string table type: {table_type}"
            )));
        }
    };
    let mut ordered: Vec<(&u32, &String)> = values.iter().collect();
    ordered.sort_by_key(|(key, _)| **key);
    let mut directory = Vec::with_capacity(ordered.len() * 8);
    let mut payload = Vec::new();
    for (string_id, text) in ordered {
        let encoded = text.as_bytes();
        let offset = payload.len() as u32;
        directory.extend_from_slice(&string_id.to_le_bytes());
        directory.extend_from_slice(&offset.to_le_bytes());
        if length_prefixed {
            payload.extend_from_slice(&((encoded.len() + 1) as u32).to_le_bytes());
        }
        payload.extend_from_slice(encoded);
        payload.push(0);
    }
    let mut out = Vec::with_capacity(8 + directory.len() + payload.len());
    out.extend_from_slice(&(values.len() as u32).to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&directory);
    out.extend_from_slice(&payload);
    Ok(out)
}

fn build_subrecord_bytes(signature: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + if data.len() > 0xFFFF { 16 } else { 6 });
    write_subrecord_bytes(signature, data, &mut out);
    out
}

/// Append one framed subrecord (with an `XXXX` size prefix when the data is
/// over 64 KiB) to `out`.
fn write_subrecord_bytes(signature: &str, data: &[u8], out: &mut Vec<u8>) {
    if data.len() > 0xFFFF {
        out.extend_from_slice(b"XXXX");
        out.extend_from_slice(&(4u16).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(signature.as_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(data);
        return;
    }
    out.extend_from_slice(signature.as_bytes());
    out.extend_from_slice(&(data.len() as u16).to_le_bytes());
    out.extend_from_slice(data);
}

/// Appends every subrecord to `out`, reserving the exact framed size first so a record encodes with one allocation.
pub(super) fn write_subrecords_uncompressed(subrecords: &[ParsedSubrecord], out: &mut Vec<u8>) {
    out.reserve(subrecords.iter().map(framed_subrecord_size).sum());
    for subrecord in subrecords {
        write_subrecord_bytes(subrecord.signature.as_str(), &subrecord.data, out);
    }
}

pub(crate) fn encode_subrecords_uncompressed(subrecords: &[ParsedSubrecord]) -> Vec<u8> {
    let mut out = Vec::new();
    write_subrecords_uncompressed(subrecords, &mut out);
    out
}

/// Inverse of `parse_compressed_subrecords_from_payload`: encodes a subrecord array into the COMPRESSED
/// record payload (`u32` declared decompressed size, little-endian, then the zlib stream).
pub fn compress_subrecords_payload(subrecords: &[ParsedSubrecord]) -> EspResult<Vec<u8>> {
    let uncompressed = encode_subrecords_uncompressed(subrecords);
    let declared_size = uncompressed.len() as u32;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&uncompressed)
        .map_err(|err| EspError::io(format!("zlib compression failed: {err}")))?;
    let compressed = encoder
        .finish()
        .map_err(|err| EspError::io(format!("zlib compression finalize failed: {err}")))?;
    let mut out = Vec::with_capacity(4 + compressed.len());
    out.extend_from_slice(&declared_size.to_le_bytes());
    out.extend_from_slice(&compressed);
    Ok(out)
}

pub(crate) fn header_subrecords_from_parsed(plugin: &ParsedPlugin) -> Vec<Vec<u8>> {
    let header = &plugin.header;
    if !header.raw_subrecords.is_empty() {
        let mut out = Vec::with_capacity(header.raw_subrecords.len());
        for raw_subrecord in &header.raw_subrecords {
            // Records added since the load move the parsed next object id; the loaded HEDR would
            // write the stale one and later allocations would reuse owned ids.
            if raw_subrecord.signature == "HEDR" && raw_subrecord.data.len() >= 12 {
                let mut hedr = raw_subrecord.data.to_vec();
                hedr[8..12].copy_from_slice(&header.next_object_id.to_le_bytes());
                out.push(build_subrecord_bytes("HEDR", &hedr));
                continue;
            }
            out.push(build_subrecord_bytes(
                raw_subrecord.signature.as_str(),
                &raw_subrecord.data,
            ));
        }
        return out;
    }

    let mut out = Vec::new();
    let mut hedr_bytes: Vec<u8> = header
        .hedr_raw
        .as_ref()
        .map(|b| b.to_vec())
        .unwrap_or_default();
    if hedr_bytes.len() < 12 {
        hedr_bytes.clear();
        hedr_bytes.extend_from_slice(&header.version.to_le_bytes());
        hedr_bytes.extend_from_slice(&header.num_records.to_le_bytes());
        hedr_bytes.extend_from_slice(&header.next_object_id.to_le_bytes());
    } else {
        hedr_bytes[4..8].copy_from_slice(&header.num_records.to_le_bytes());
        hedr_bytes[0..4].copy_from_slice(&header.version.to_le_bytes());
        hedr_bytes[8..12].copy_from_slice(&header.next_object_id.to_le_bytes());
    }
    out.push(build_subrecord_bytes("HEDR", &hedr_bytes));
    if !header.author.is_empty() {
        out.push(build_subrecord_bytes(
            "CNAM",
            &encode_cp1252(&header.author, true),
        ));
    }
    if !header.description.is_empty() {
        out.push(build_subrecord_bytes(
            "SNAM",
            &encode_cp1252(&header.description, true),
        ));
    }
    for (index, master_name) in header.masters.iter().enumerate() {
        out.push(build_subrecord_bytes(
            "MAST",
            &encode_cp1252(master_name, true),
        ));
        let size = header.master_sizes.get(index).copied().unwrap_or(0);
        out.push(build_subrecord_bytes("DATA", &size.to_le_bytes()));
    }
    if !header.overridden_forms.is_empty() {
        let mut payload = Vec::with_capacity(header.overridden_forms.len() * 4);
        for raw in &header.overridden_forms {
            payload.extend_from_slice(&raw.to_le_bytes());
        }
        out.push(build_subrecord_bytes("ONAM", &payload));
    }
    for extra in &header.extra_subrecords {
        out.push(build_subrecord_bytes(extra.signature.as_str(), &extra.data));
    }
    out
}

// None means the writer emits the plain subrecords directly after the header.
fn stored_record_payload(record: &ParsedRecord) -> EspResult<Option<Cow<'_, [u8]>>> {
    let compressed = (record.flags & COMPRESSED_RECORD_FLAG) != 0;
    if !compressed && (record.raw_payload.is_none() || !record.subrecords.is_empty()) {
        return Ok(None);
    }
    if let Some(raw) = &record.raw_payload {
        if compressed && record.subrecords.is_empty()
            && let Ok(decoded) = decode_compressed_subrecords_from_payload(raw)
            && decoded.salvaged_bad_checksum
        {
            return Ok(Some(Cow::Owned(compress_subrecords_payload(&decoded.subrecords)?)));
        }
        return Ok(Some(Cow::Borrowed(raw)));
    }
    Ok(Some(Cow::Owned(compress_subrecords_payload(&record.subrecords)?)))
}

fn record_payload_len(record: &ParsedRecord, stored: Option<&[u8]>) -> usize {
    stored.map_or_else(|| record.subrecords.iter().map(framed_subrecord_size).sum(), <[u8]>::len)
}

pub(crate) fn serialized_record_len(record: &ParsedRecord, header_size: usize) -> EspResult<u64> {
    let stored = stored_record_payload(record)?;
    let fields_len = if header_size == MODERN_HEADER_SIZE { 20 } else { 16 };
    Ok((record.signature.len() + fields_len + record_payload_len(record, stored.as_deref())) as u64)
}

/// Serializes one [`ParsedRecord`] to its on-disk bytes (header + payload), framed as `build_plugin_bytes` does.
pub(crate) fn record_bytes_from_parsed(
    record: &ParsedRecord,
    header_size: usize,
) -> EspResult<Vec<u8>> {
    let payload = stored_record_payload(record)?;
    let payload_len = record_payload_len(record, payload.as_deref());
    let mut out = Vec::with_capacity(payload_len + header_size);
    out.extend_from_slice(record.signature.as_bytes());
    out.extend_from_slice(&(payload_len as u32).to_le_bytes());
    out.extend_from_slice(&record.flags.to_le_bytes());
    out.extend_from_slice(&record.form_id.to_le_bytes());
    out.extend_from_slice(&record.version_control.to_le_bytes());
    if header_size == MODERN_HEADER_SIZE {
        out.extend_from_slice(&record.form_version.unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&record.version2.unwrap_or(0).to_le_bytes());
    }
    match payload {
        Some(payload) => out.extend_from_slice(&payload),
        None => write_subrecords_uncompressed(&record.subrecords, &mut out),
    }
    Ok(out)
}

pub(crate) fn group_bytes_from_parsed(
    group: &ParsedGroup,
    header_size: usize,
) -> EspResult<Vec<u8>> {
    let mut children_bytes = Vec::new();
    append_item_bytes(&group.children, header_size, &mut children_bytes)?;
    let total_size = header_size + children_bytes.len();
    let mut out = Vec::with_capacity(total_size);
    out.extend_from_slice(b"GRUP");
    out.extend_from_slice(&(total_size as u32).to_le_bytes());
    out.extend_from_slice(&group.label);
    out.extend_from_slice(&group.group_type.to_le_bytes());
    let tail_len = header_size.saturating_sub(16);
    let mut padded_tail = vec![0u8; tail_len];
    let copy_len = group.tail.len().min(tail_len);
    padded_tail[..copy_len].copy_from_slice(&group.tail[..copy_len]);
    out.extend_from_slice(&padded_tail);
    out.extend_from_slice(&children_bytes);
    Ok(out)
}

fn item_bytes_from_parsed(item: &ParsedItem, header_size: usize) -> EspResult<Vec<u8>> {
    match item {
        ParsedItem::Group(group) => group_bytes_from_parsed(group, header_size),
        ParsedItem::Record(record) => record_bytes_from_parsed(record, header_size),
    }
}

fn append_item_bytes(
    items: &[ParsedItem],
    header_size: usize,
    output: &mut Vec<u8>,
) -> EspResult<()> {
    if items.len() < 32 {
        for item in items {
            output.extend_from_slice(&item_bytes_from_parsed(item, header_size)?);
        }
        return Ok(());
    }

    use rayon::prelude::*;

    let batch_size = crate::default_job_count() * 64;
    for batch in items.chunks(batch_size) {
        let encoded = batch
            .par_iter()
            .map(|item| item_bytes_from_parsed(item, header_size))
            .collect::<EspResult<Vec<_>>>()?;
        for bytes in encoded {
            output.extend_from_slice(&bytes);
        }
    }
    Ok(())
}

pub(crate) fn write_localized_strings_for_parsed(
    plugin: &ParsedPlugin,
    strings: &LocalizedStringsState,
    output_path: &str,
) -> EspResult<Vec<PathBuf>> {
    if (plugin.header.flags & TES4_FLAG_LOCALIZED) == 0 {
        return Ok(Vec::new());
    }
    let schema = plugin
        .game
        .as_deref()
        .and_then(|game| compiled_schema_for_game(game).ok());
    let localized_table_refs = collect_localized_table_refs(plugin, schema.as_deref());
    // No known text can also mean that the tables were not found (they may sit in an archive): empty ones would hide them.
    if strings.by_language.is_empty() && localized_refs_are_empty(&localized_table_refs) {
        return Ok(Vec::new());
    }
    write_localized_strings_with_refs(plugin, strings, output_path, &localized_table_refs)
}

pub(crate) fn write_localized_strings_with_refs(
    plugin: &ParsedPlugin,
    strings: &LocalizedStringsState,
    output_path: &str,
    localized_table_refs: &HashMap<&'static str, HashSet<u32>>,
) -> EspResult<Vec<PathBuf>> {
    if (plugin.header.flags & TES4_FLAG_LOCALIZED) == 0 {
        return Ok(Vec::new());
    }
    let output = Path::new(output_path);
    let strings_dir = match output.parent() {
        Some(parent) => parent.join("Strings"),
        None => PathBuf::from("Strings"),
    };
    fs::create_dir_all(&strings_dir).map_err(|err| {
        EspError::io(format!(
            "failed to create strings directory '{}': {err}",
            strings_dir.display()
        ))
    })?;
    let mut table_types = strings.table_types.clone();
    infer_localized_table_types(plugin, &mut table_types);
    let raw_stem = output
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("Plugin");
    let raw_stem_lower = raw_stem.to_ascii_lowercase();
    let stem = [".esp", ".esm", ".esl"]
        .iter()
        .find_map(|suffix| {
            raw_stem_lower
                .strip_suffix(suffix)
                .map(|stripped| &raw_stem[..stripped.len()])
        })
        .unwrap_or(raw_stem);
    let mut languages: Vec<String> = strings.by_language.keys().cloned().collect();
    if languages.is_empty() {
        let language = strings.default_language.trim();
        languages.push(if language.is_empty() {
            "en".to_string()
        } else {
            language.to_string()
        });
    }
    languages.sort();
    let mut written: Vec<PathBuf> = Vec::new();
    let default_values = strings
        .by_language
        .get(strings.default_language.trim())
        .or_else(|| strings.by_language.get("en"));
    for language in languages {
        let values = strings.by_language.get(language.as_str());
        let mut buckets: HashMap<&str, HashMap<u32, String>> = HashMap::from([
            ("strings", HashMap::new()),
            ("ilstrings", HashMap::new()),
            ("dlstrings", HashMap::new()),
        ]);
        if let Some(values) = values {
            for (string_id, text) in values {
                let table_type = table_types
                    .get(string_id)
                    .map(|value| value.as_str())
                    .unwrap_or("strings");
                buckets
                    .entry(table_type)
                    .or_insert_with(HashMap::new)
                    .insert(*string_id, text.clone());
            }
        }
        for (table_type, string_ids) in localized_table_refs {
            for string_id in string_ids {
                let text = values
                    .and_then(|table| table.get(string_id))
                    .or_else(|| default_values.and_then(|table| table.get(string_id)))
                    .cloned()
                    .unwrap_or_else(|| missing_localized_string_placeholder(*string_id));
                buckets
                    .entry(*table_type)
                    .or_insert_with(HashMap::new)
                    .entry(*string_id)
                    .or_insert(text);
            }
        }
        // Empty tables are written too: Fallout 4 1.10.163 crashes on a localized plugin that lacks one of the three.
        for (table_type, table_values) in buckets {
            let extension = match table_type {
                "strings" => ".STRINGS",
                "ilstrings" => ".ILSTRINGS",
                "dlstrings" => ".DLSTRINGS",
                _ => {
                    return Err(EspError::value(format!(
                        "unsupported string table type: {table_type}"
                    )));
                }
            };
            let file_name = format!("{stem}_{}{extension}", language);
            let target = strings_dir.join(file_name);
            let blob = build_string_table_blob(&table_values, table_type)?;
            fs::write(&target, blob).map_err(|err| {
                EspError::io(format!(
                    "failed to write localized strings '{}': {err}",
                    target.display()
                ))
            })?;
            written.push(target);
        }
    }
    Ok(written)
}

pub(crate) fn build_plugin_bytes(plugin: &mut ParsedPlugin) -> EspResult<Vec<u8>> {
    // Preserve Bethesda's stored `num_records` when the plugin was loaded with an intact HEDR payload (binary
    // load or JSON/YAML roundtrip): master ESMs ship values that don't match the actual count, and clobbering
    // them with `count_records` breaks byte-exact roundtrip. When hedr_raw is None or num_records is 0 (a
    // freshly constructed plugin), compute from root_items.
    if plugin.header.hedr_raw.is_none() || plugin.header.num_records == 0 {
        plugin.header.num_records = count_hedr_entries(&plugin.root_items) as u32;
    }
    rewrite_semantic_formids_in_place(plugin);
    let header_subrecords = header_subrecords_from_parsed(plugin);
    let mut header_payload = Vec::new();
    for subrecord in &header_subrecords {
        header_payload.extend_from_slice(subrecord);
    }
    let tes4 = tes4_record_from_parsed(plugin, header_payload);
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&record_bytes_from_parsed(&tes4, plugin.header_size)?);
    append_item_bytes(&plugin.root_items, plugin.header_size, &mut bytes)?;
    Ok(bytes)
}

/// Builds the synthetic TES4 header record from a parsed plugin's header state; shared by the buffered and
/// streamed serializers so they cannot drift.
fn tes4_record_from_parsed(plugin: &ParsedPlugin, header_payload: Vec<u8>) -> ParsedRecord {
    ParsedRecord {
        signature: SmolStr::new_static("TES4"),
        form_id: 0,
        flags: plugin.header.flags,
        version_control: plugin.header.version_control,
        form_version: if plugin.header_size == MODERN_HEADER_SIZE {
            plugin.header.form_version
        } else {
            None
        },
        version2: if plugin.header_size == MODERN_HEADER_SIZE {
            plugin.header.version2
        } else {
            None
        },
        subrecords: Vec::new(),
        raw_payload: Some(Bytes::from(header_payload)),
        parse_error: None,
    }
}

const STREAM_OUTPUT_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const STREAM_RECORD_BATCH_MEMORY_BYTES: usize = 32 * 1024 * 1024;
const STREAM_RECORD_BATCH_RECORDS_PER_JOB: usize = 1024;

trait WriteSeek: std::io::Write + std::io::Seek {}
impl<T: std::io::Write + std::io::Seek + ?Sized> WriteSeek for T {}

struct StreamingPatchWriter<'a, W: WriteSeek + ?Sized> {
    inner: &'a mut W,
    buffer: Vec<u8>,
    buffer_start: u64,
    capacity: usize,
    deferred_group_sizes: Vec<(u64, u32)>,
}

impl<'a, W: WriteSeek + ?Sized> StreamingPatchWriter<'a, W> {
    fn new(inner: &'a mut W, capacity: usize) -> Self {
        let capacity = capacity.max(MODERN_HEADER_SIZE);
        Self {
            inner,
            buffer: Vec::with_capacity(capacity),
            buffer_start: 0,
            capacity,
            deferred_group_sizes: Vec::new(),
        }
    }

    fn position(&self) -> std::io::Result<u64> {
        self.buffer_start
            .checked_add(self.buffer.len() as u64)
            .ok_or_else(|| std::io::Error::other("plugin output position overflow"))
    }

    fn flush_buffer(&mut self) -> std::io::Result<()> {
        self.inner.write_all(&self.buffer)?;
        self.buffer_start = self
            .buffer_start
            .checked_add(self.buffer.len() as u64)
            .ok_or_else(|| std::io::Error::other("plugin output position overflow"))?;
        self.buffer.clear();
        Ok(())
    }

    fn write_bytes(&mut self, mut bytes: &[u8]) -> std::io::Result<()> {
        while !bytes.is_empty() {
            if self.buffer.len() == self.capacity {
                self.flush_buffer()?;
            }
            let take = bytes.len().min(self.capacity - self.buffer.len());
            self.buffer.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
        }
        Ok(())
    }

    fn write_contiguous(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        debug_assert!(bytes.len() <= self.capacity);
        if self.capacity - self.buffer.len() < bytes.len() {
            self.flush_buffer()?;
        }
        self.buffer.extend_from_slice(bytes);
        Ok(())
    }

    fn patch_group_size(&mut self, offset: u64, size: u32) {
        let relative = offset.checked_sub(self.buffer_start);
        if let Some(relative) =
            relative.filter(|relative| relative.saturating_add(4) <= self.buffer.len() as u64)
        {
            let relative = relative as usize;
            self.buffer[relative..relative + 4].copy_from_slice(&size.to_le_bytes());
        } else {
            self.deferred_group_sizes.push((offset, size));
        }
    }

    fn reserve_record(&mut self, len: u64) -> std::io::Result<u64> {
        self.flush_buffer()?;
        let start = self.buffer_start;
        let end = start.checked_add(len).ok_or_else(|| std::io::Error::other("WRLD file offset overflow"))?;
        self.buffer_start = self.inner.seek(SeekFrom::Start(end))?;
        Ok(start)
    }

    fn write_reserved_record(&mut self, start: u64, bytes: &[u8]) -> std::io::Result<()> {
        self.inner.seek(SeekFrom::Start(start))?;
        self.inner.write_all(bytes)?;
        self.inner.seek(SeekFrom::Start(self.buffer_start))?;
        Ok(())
    }

    fn finish(mut self) -> std::io::Result<usize> {
        self.flush_buffer()?;
        let end = self.buffer_start;
        self.deferred_group_sizes
            .sort_unstable_by_key(|(offset, _)| *offset);
        for (offset, size) in &self.deferred_group_sizes {
            self.inner.seek(std::io::SeekFrom::Start(*offset))?;
            self.inner.write_all(&size.to_le_bytes())?;
        }
        self.inner.seek(std::io::SeekFrom::Start(end))?;
        self.inner.flush()?;
        Ok(self.deferred_group_sizes.len())
    }
}

fn framed_subrecord_size(subrecord: &ParsedSubrecord) -> usize {
    let size_fields = if subrecord.data.len() > 0xFFFF { 12 } else { 2 };
    subrecord.signature.len() + size_fields + subrecord.data.len()
}

fn zlib_output_bound(input_size: usize) -> usize {
    input_size
        .saturating_add(input_size / 16)
        .saturating_add(64)
}

fn estimated_record_encoding_memory(record: &ParsedRecord, header_size: usize) -> usize {
    let compressed = (record.flags & COMPRESSED_RECORD_FLAG) != 0;
    let subrecord_size = || {
        record
            .subrecords
            .iter()
            .map(framed_subrecord_size)
            .fold(0usize, usize::saturating_add)
    };
    let working_bytes = match &record.raw_payload {
        Some(raw_payload) if compressed && record.subrecords.is_empty() => {
            let declared_size = raw_payload
                .get(..4)
                .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()) as usize)
                .unwrap_or(0);
            declared_size.saturating_mul(2).saturating_add(
                raw_payload
                    .len()
                    .max(zlib_output_bound(declared_size))
                    .saturating_mul(2),
            )
        }
        Some(raw_payload) if record.subrecords.is_empty() || compressed => {
            raw_payload.len().saturating_mul(2)
        }
        _ if compressed => {
            let uncompressed = subrecord_size();
            uncompressed
                .saturating_mul(2)
                .saturating_add(zlib_output_bound(uncompressed).saturating_mul(2))
        }
        _ => subrecord_size().saturating_mul(2),
    };
    header_size.saturating_add(working_bytes).saturating_add(
        record
            .subrecords
            .len()
            .saturating_mul(std::mem::size_of::<ParsedSubrecord>()),
    )
}

fn write_group_start<W: WriteSeek + ?Sized>(
    group: &ParsedGroup,
    header_size: usize,
    out: &mut StreamingPatchWriter<'_, W>,
) -> EspResult<u64> {
    let start = out
        .position()
        .map_err(|err| EspError::io(format!("read plugin stream position: {err}")))?;
    let mut header = Vec::with_capacity(header_size);
    header.extend_from_slice(b"GRUP");
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&group.label);
    header.extend_from_slice(&group.group_type.to_le_bytes());
    let tail_len = header_size.saturating_sub(16);
    let copy_len = group.tail.len().min(tail_len);
    header.extend_from_slice(&group.tail[..copy_len]);
    header.resize(header_size, 0);
    out.write_contiguous(&header)
        .map_err(|err| EspError::io(format!("write plugin group header: {err}")))?;
    Ok(start)
}

fn write_group_end<W: WriteSeek + ?Sized>(
    start: u64,
    out: &mut StreamingPatchWriter<'_, W>,
) -> EspResult<()> {
    let end = out
        .position()
        .map_err(|err| EspError::io(format!("read plugin stream position: {err}")))?;
    let total_size = end
        .checked_sub(start)
        .and_then(|size| u32::try_from(size).ok())
        .ok_or_else(|| EspError::value("serialized GRUP size exceeds the u32 file-format limit"))?;
    let size_offset = start
        .checked_add(4)
        .ok_or_else(|| EspError::value("serialized GRUP offset overflow"))?;
    out.patch_group_size(size_offset, total_size);
    Ok(())
}

enum StreamEvent<'a> {
    GroupStart(&'a ParsedGroup),
    Record(&'a ParsedRecord),
    GroupEnd,
}

struct TraversalFrame<'a> {
    items: &'a [ParsedItem],
    index: usize,
    closes_group: bool,
}

struct StreamTraversal<'a> {
    stack: Vec<TraversalFrame<'a>>,
}

impl<'a> StreamTraversal<'a> {
    fn new(items: &'a [ParsedItem]) -> Self {
        Self {
            stack: vec![TraversalFrame {
                items,
                index: 0,
                closes_group: false,
            }],
        }
    }
}

impl<'a> Iterator for StreamTraversal<'a> {
    type Item = StreamEvent<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let exhausted = self
                .stack
                .last()
                .is_none_or(|frame| frame.index == frame.items.len());
            if exhausted {
                let frame = self.stack.pop()?;
                if frame.closes_group {
                    return Some(StreamEvent::GroupEnd);
                }
                continue;
            }

            let item = {
                let frame = self.stack.last_mut().unwrap();
                let item = &frame.items[frame.index];
                frame.index += 1;
                item
            };
            match item {
                ParsedItem::Record(record) => return Some(StreamEvent::Record(record)),
                ParsedItem::Group(group) => {
                    self.stack.push(TraversalFrame {
                        items: &group.children,
                        index: 0,
                        closes_group: true,
                    });
                    return Some(StreamEvent::GroupStart(group));
                }
            }
        }
    }
}

fn write_items_streaming<W: WriteSeek + ?Sized>(
    items: &[ParsedItem],
    header_size: usize,
    out: &mut StreamingPatchWriter<'_, W>,
    mut compressed_sizes: Option<&mut Vec<usize>>,
) -> EspResult<()> {
    use rayon::prelude::*;

    let max_batch_records = crate::default_job_count() * STREAM_RECORD_BATCH_RECORDS_PER_JOB;
    let max_batch_events = max_batch_records * 16;
    let mut traversal = StreamTraversal::new(items).peekable();
    let mut open_groups = Vec::new();
    while traversal.peek().is_some() {
        let mut events = Vec::with_capacity(max_batch_events);
        let mut estimated_memory = 0usize;
        let mut record_count = 0usize;
        while events.len() < max_batch_events {
            if let Some(StreamEvent::Record(record)) = traversal.peek() {
                let next_memory = estimated_record_encoding_memory(record, header_size);
                if record_count > 0
                    && estimated_memory.saturating_add(next_memory)
                        > STREAM_RECORD_BATCH_MEMORY_BYTES
                {
                    break;
                }
            }
            let Some(event) = traversal.next() else {
                break;
            };
            if let StreamEvent::Record(record) = &event {
                estimated_memory = estimated_memory
                    .saturating_add(estimated_record_encoding_memory(record, header_size));
                record_count += 1;
            }
            events.push(event);
            if record_count > 0
                && (record_count == max_batch_records
                    || estimated_memory == STREAM_RECORD_BATCH_MEMORY_BYTES)
            {
                break;
            }
        }

        let records: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::Record(record) => Some(*record),
                _ => None,
            })
            .collect();
        let encoded = if records.len() == 1 {
            vec![record_bytes_from_parsed(records[0], header_size)?]
        } else {
            records
                .par_iter()
                .map(|record| record_bytes_from_parsed(record, header_size))
                .collect::<EspResult<Vec<_>>>()?
        };
        let mut encoded = encoded.into_iter();
        for event in events {
            match event {
                StreamEvent::GroupStart(group) => {
                    open_groups.push(write_group_start(group, header_size, out)?);
                }
                StreamEvent::Record(record) => {
                    let bytes = encoded.next().unwrap();
                    if let Some(sizes) = &mut compressed_sizes
                        && record.flags & COMPRESSED_RECORD_FLAG != 0
                    {
                        sizes.push(bytes.len());
                    }
                    out.write_bytes(&bytes)
                        .map_err(|err| EspError::io(format!("write plugin record: {err}")))?;
                }
                StreamEvent::GroupEnd => {
                    let start = open_groups
                        .pop()
                        .ok_or_else(|| EspError::value("unbalanced serialized GRUP traversal"))?;
                    write_group_end(start, out)?;
                }
            }
        }
    }
    if !open_groups.is_empty() {
        return Err(EspError::value("unclosed serialized GRUP traversal"));
    }
    Ok(())
}

fn write_items_rebuilding_offsets<W: WriteSeek + ?Sized>(
    items: &mut [ParsedItem],
    header_size: usize,
    out: &mut StreamingPatchWriter<'_, W>,
    report: &mut WorldspaceCellOffsetsPayload,
) -> EspResult<()> {
    if header_size != MODERN_HEADER_SIZE {
        report.warnings.push(format!("skipped OFST rebuild: legacy header size {header_size} is not the FO4 record layout"));
        return write_items_streaming(items, header_size, out, None);
    }

    let mut next_root = 0;
    for index in 0..items.len() {
        if !matches!(&items[index], ParsedItem::Group(g) if g.group_type == 0 && g.label == *b"WRLD") {
            continue;
        }
        write_items_streaming(&items[next_root..index], header_size, out, None)?;
        let ParsedItem::Group(top) = &mut items[index] else { unreachable!() };
        let start = write_group_start(top, header_size, out)?;
        let mut next_child = 0;
        for (wrld, children) in worldspace_offsets::world_pairs(top) {
            let Some(grid) = worldspace_offsets::prepare_worldspace(top, wrld, children, report) else {
                continue;
            };
            write_items_streaming(&top.children[next_child..wrld], header_size, out, None)?;
            let ParsedItem::Record(record) = &top.children[wrld] else { unreachable!() };
            let len = serialized_record_len(record, header_size)?;
            // The plain WRLD has fixed-size tables. Leave its final slot open until its children are encoded.
            let position = out.reserve_record(len).map_err(|err| EspError::io(format!("reserve WRLD: {err}")))?;
            write_items_streaming(&top.children[wrld + 1..children], header_size, out, None)?;
            let mut compressed_sizes = Vec::new();
            write_items_streaming(&top.children[children..=children], header_size, out, Some(&mut compressed_sizes))?;
            let mut sizes = compressed_sizes.into_iter();
            worldspace_offsets::populate_worldspace_tables(top, wrld, children, header_size, grid, report, |r, h| {
                if r.flags & COMPRESSED_RECORD_FLAG != 0 {
                    sizes.next().map(|size| size as u64).ok_or_else(|| EspError::value("missing streamed WRLD record length"))
                } else {
                    serialized_record_len(r, h)
                }
            })?;
            let ParsedItem::Record(record) = &top.children[wrld] else { unreachable!() };
            let bytes = record_bytes_from_parsed(record, header_size)?;
            if bytes.len() as u64 != len || sizes.next().is_some() {
                return Err(EspError::value("streamed WRLD layout changed during offset rebuild"));
            }
            out.write_reserved_record(position, &bytes).map_err(|err| EspError::io(format!("write reserved WRLD: {err}")))?;
            next_child = children + 1;
        }
        write_items_streaming(&top.children[next_child..], header_size, out, None)?;
        write_group_end(start, out)?;
        next_root = index + 1;
    }
    write_items_streaming(&items[next_root..], header_size, out, None)
}

fn write_normalized_plugin_to_with_buffer<W: WriteSeek + ?Sized>(
    plugin: &mut ParsedPlugin,
    out: &mut W,
    buffer_capacity: usize,
    offsets: Option<&mut WorldspaceCellOffsetsPayload>,
) -> EspResult<usize> {
    if plugin.header.hedr_raw.is_none() || plugin.header.num_records == 0 {
        plugin.header.num_records = count_hedr_entries(&plugin.root_items) as u32;
    }
    let header_subrecords = header_subrecords_from_parsed(plugin);
    let mut header_payload = Vec::new();
    for subrecord in &header_subrecords {
        header_payload.extend_from_slice(subrecord);
    }
    let tes4 = tes4_record_from_parsed(plugin, header_payload);
    let mut writer = StreamingPatchWriter::new(out, buffer_capacity);
    writer
        .write_bytes(&record_bytes_from_parsed(&tes4, plugin.header_size)?)
        .map_err(|err| EspError::io(format!("write plugin record: {err}")))?;
    if let Some(report) = offsets {
        write_items_rebuilding_offsets(&mut plugin.root_items, plugin.header_size, &mut writer, report)?;
    } else {
        write_items_streaming(&plugin.root_items, plugin.header_size, &mut writer, None)?;
    }
    writer
        .finish()
        .map_err(|err| EspError::io(format!("finish plugin stream: {err}")))
}

/// Serializes a plugin without materializing any GRUP body. Record siblings are encoded in byte-bounded
/// parallel batches, and group sizes are backpatched in the seekable output after their children are written.
fn write_plugin_seekable_to<W: WriteSeek + ?Sized>(
    plugin: &mut ParsedPlugin,
    out: &mut W,
) -> EspResult<()> {
    refresh_stale_worldspace_cell_offsets(plugin)?;
    rewrite_semantic_formids_in_place(plugin);
    write_normalized_plugin_to_with_buffer(plugin, out, STREAM_OUTPUT_BUFFER_BYTES, None)?;
    Ok(())
}

pub(crate) fn save_parsed_plugin(
    plugin: &mut ParsedPlugin,
    strings: &LocalizedStringsState,
    output_path: &str,
) -> EspResult<()> {
    write_plugin_atomic(output_path, |writer| {
        write_plugin_seekable_to(plugin, writer)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err.to_string()))
    })
    .map_err(|err| EspError::io(format!("failed to save plugin '{}': {err}", output_path)))?;
    write_localized_strings_for_parsed(plugin, strings, output_path)?;
    Ok(())
}

pub(super) fn write_plugin_rebuilding_offsets_to<W: Write + Seek + ?Sized>(
    plugin: &mut ParsedPlugin,
    out: &mut W,
) -> EspResult<WorldspaceCellOffsetsPayload> {
    rewrite_semantic_formids_in_place(plugin);
    let mut offsets = WorldspaceCellOffsetsPayload::default();
    if let Err(error) = write_normalized_plugin_to_with_buffer(plugin, out, STREAM_OUTPUT_BUFFER_BYTES, Some(&mut offsets)) {
        // A failed save still exposes the rebuilt tables on the live handle, including worlds the stream never reached.
        rebuild_worldspace_cell_offsets(plugin)?;
        return Err(error);
    }
    Ok(offsets)
}

/// GIL-free variant of `save_parsed_plugin` that returns `Result<(), std::io::Error>`.
pub(crate) fn save_parsed_plugin_no_py(
    plugin: &mut ParsedPlugin,
    strings: &LocalizedStringsState,
    output_path: &str,
    rebuild_offsets: bool,
) -> std::io::Result<WorldspaceCellOffsetsPayload> {
    let mut offsets = WorldspaceCellOffsetsPayload::default();
    write_plugin_atomic(output_path, |writer| {
        let result = if rebuild_offsets {
            write_plugin_rebuilding_offsets_to(plugin, writer).map(|report| offsets = report)
        } else {
            write_plugin_seekable_to(plugin, writer)
        };
        result.map_err(std::io::Error::other)
    })?;
    write_localized_strings_no_py(plugin, strings, output_path)?;
    Ok(offsets)
}

/// Serializes a plugin to `output_path` atomically: writes the body to a sibling temp file, fsyncs it, then
/// renames it over the target. A failed or interrupted write never truncates the previous good file.
///
/// `serialize` streams the plugin body into the provided writer; its `Err` is surfaced and the target is left
/// untouched. On Windows the final rename is retried briefly to ride out a transient sharing violation
/// (antivirus scanning the temp file, a mod manager or the game holding a read handle).
fn write_plugin_atomic<F>(output_path: &str, serialize: F) -> std::io::Result<()>
where
    F: FnOnce(&mut dyn WriteSeek) -> std::io::Result<()>,
{
    let target = Path::new(output_path);
    let parent = target.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent {
        fs::create_dir_all(dir)?;
    }
    // Temp file in the SAME directory as the target so the rename stays on one filesystem (a cross-device rename would fail or copy).
    let mut temp = match parent {
        Some(dir) => tempfile::NamedTempFile::new_in(dir)?,
        None => tempfile::NamedTempFile::new_in(".")?,
    };
    serialize(&mut temp)?;
    std::io::Write::flush(&mut temp)?;
    // fsync before the rename so a crash can't leave a renamed-but-empty file.
    temp.as_file().sync_all()?;
    persist_temp_over_target(temp, target)
}

#[cfg(windows)]
fn persist_temp_over_target(temp: tempfile::NamedTempFile, target: &Path) -> std::io::Result<()> {
    use std::io::ErrorKind;
    // ERROR_SHARING_VIOLATION (32) / ERROR_ACCESS_DENIED (5): another handle (antivirus, a mod manager, the
    // game) briefly holds the target. Retry the rename.
    let mut held = temp;
    let mut attempt = 0u32;
    loop {
        match held.persist(target) {
            Ok(_) => return Ok(()),
            Err(err) => {
                let raw = err.error.raw_os_error();
                let retryable = matches!(err.error.kind(), ErrorKind::PermissionDenied)
                    || matches!(raw, Some(5) | Some(32) | Some(33));
                if retryable && attempt < 20 {
                    attempt += 1;
                    held = err.file;
                    std::thread::sleep(std::time::Duration::from_millis(25));
                    continue;
                }
                return Err(err.error);
            }
        }
    }
}

#[cfg(not(windows))]
fn persist_temp_over_target(temp: tempfile::NamedTempFile, target: &Path) -> std::io::Result<()> {
    temp.persist(target).map(|_| ()).map_err(|err| err.error)
}

fn write_localized_strings_no_py(
    plugin: &ParsedPlugin,
    strings: &LocalizedStringsState,
    output_path: &str,
) -> std::io::Result<()> {
    write_localized_strings_for_parsed(plugin, strings, output_path)
        .map(|_| ())
        .map_err(|e| std::io::Error::other(e.to_string()))
}
