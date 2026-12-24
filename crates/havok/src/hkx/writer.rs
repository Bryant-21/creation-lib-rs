//! Havok packfile writer. Objects go to a data buffer first, collecting fixup lists; then the sections are assembled and the fixup tables written.

use std::collections::HashMap;
use std::sync::Arc;

use tracing::warn;

use super::descriptors::{DescriptorRegistry, MemberTemplate, StructureLayout};
use super::model::{HkxFile, HkxMember, HkxObject};
use super::packfile::{
    ClassnameEntry, PackfileHeader, SectionHeader, snap_to_16, write_classnames,
    write_global_fixups, write_header, write_local_fixups, write_section_header,
    write_section_header_v8, write_virtual_fixups,
};
use super::types::{HkxType, HkxTypeFamily, HkxValue, f32_to_half};

pub(crate) fn serialize_value(vtype: HkxType, vsubtype: HkxType, value: &HkxValue) -> Vec<u8> {
    let mut out = Vec::new();
    serialize_value_into(vtype, vsubtype, value, &mut out);
    out
}

/// Like [`serialize_value`], into `out` (cleared first) so a loop over array elements reuses one buffer.
pub(crate) fn serialize_value_into(
    vtype: HkxType,
    vsubtype: HkxType,
    value: &HkxValue,
    out: &mut Vec<u8>,
) {
    // For ENUM/FLAGS the storage width is vsubtype.size().
    let effective_type = if vtype.family() == HkxTypeFamily::Enum {
        vsubtype
    } else {
        vtype
    };
    let size = effective_type.size().max(1);
    out.clear();
    out.resize(size, 0);
    match value {
        HkxValue::Bool(b) => {
            out[0] = if *b { 1 } else { 0 };
        }
        HkxValue::I8(v) => out[0] = *v as u8,
        HkxValue::U8(v) => out[0] = *v,
        HkxValue::I16(v) => {
            let bytes = v.to_le_bytes();
            let copy = bytes.len().min(size);
            out[..copy].copy_from_slice(&bytes[..copy]);
        }
        HkxValue::U16(v) => {
            let bytes = v.to_le_bytes();
            let copy = bytes.len().min(size);
            out[..copy].copy_from_slice(&bytes[..copy]);
        }
        HkxValue::I32(v) => {
            let bytes = v.to_le_bytes();
            let copy = bytes.len().min(size);
            out[..copy].copy_from_slice(&bytes[..copy]);
        }
        HkxValue::U32(v) => {
            let bytes = v.to_le_bytes();
            let copy = bytes.len().min(size);
            out[..copy].copy_from_slice(&bytes[..copy]);
        }
        HkxValue::I64(v) => {
            let bytes = v.to_le_bytes();
            let copy = bytes.len().min(size);
            out[..copy].copy_from_slice(&bytes[..copy]);
        }
        HkxValue::U64(v) => {
            let bytes = v.to_le_bytes();
            let copy = bytes.len().min(size);
            out[..copy].copy_from_slice(&bytes[..copy]);
        }
        HkxValue::Half(v) | HkxValue::F32(v) if effective_type == HkxType::Half => {
            out.copy_from_slice(&f32_to_half(*v).to_le_bytes());
        }
        HkxValue::F32(v) | HkxValue::Half(v) => {
            let bytes = v.to_le_bytes();
            let copy = bytes.len().min(size);
            out[..copy].copy_from_slice(&bytes[..copy]);
        }
        HkxValue::F32List(floats) => {
            let mut off = 0;
            for f in floats {
                if off + 4 > size {
                    break;
                }
                out[off..off + 4].copy_from_slice(&f.to_le_bytes());
                off += 4;
            }
        }
        // Containers are serialized through other paths (deferred callbacks, write_inline_struct), so a payload-carrying
        // variant here is a writer bug: emit zero bytes and warn rather than silently truncate.
        other => warn!(
            "serialize_value: no scalar encoding for {} (vtype={:?}, vsubtype={:?}); writing {} zero bytes",
            other.variant_name(),
            vtype,
            vsubtype,
            size,
        ),
    }
}

pub fn member_byte_span(mt: &MemberTemplate, registry: &mut DescriptorRegistry) -> usize {
    if mt.vtype.family() == HkxTypeFamily::Object && !mt.ctype.is_empty() {
        let nested = registry
            .get_all_members_shared(&mt.ctype)
            .unwrap_or_default();
        return calc_inline_struct_size(&nested, registry);
    }
    let elem_size = if mt.vtype.family() == HkxTypeFamily::Enum {
        mt.vsubtype.size().max(1)
    } else {
        mt.vtype.size().max(1)
    };
    let count = if mt.arrsize > 0 { mt.arrsize } else { 1 };
    elem_size * count
}

/// Natural alignment of a struct from its member families: COMPLEX 16, POINTER/ARRAY/STRING 8, ENUM
/// vsubtype.size, OBJECT recurse, DIRECT scalars their own width.
pub fn max_member_alignment(
    members: &[MemberTemplate],
    registry: &mut DescriptorRegistry,
) -> usize {
    let mut max_align = 1usize;
    for m in members {
        let inferred = match m.vtype.family() {
            HkxTypeFamily::Complex => 16,
            HkxTypeFamily::Object if !m.ctype.is_empty() => {
                let nested = registry
                    .get_all_members_shared(&m.ctype)
                    .unwrap_or_default();
                max_member_alignment(&nested, registry)
            }
            HkxTypeFamily::Pointer | HkxTypeFamily::Array | HkxTypeFamily::String => 8,
            HkxTypeFamily::Enum => m.vsubtype.size().max(1),
            _ => m.vtype.size().max(1).min(8),               // Direct scalars, capped at 8
        };
        let a = if m.flags.contains("ALIGN_16") {
            inferred.max(16)
        } else if m.flags.contains("ALIGN_8") {
            inferred.max(8)
        } else {
            inferred
        };
        if a > max_align {
            max_align = a;
        }
    }
    max_align
}

pub fn calc_object_size(members: &[MemberTemplate], registry: &mut DescriptorRegistry) -> usize {
    if members.is_empty() {
        return 16;
    }
    let last = &members[members.len() - 1];
    let raw = last.offset + member_byte_span(last, registry);
    snap_to_16(raw)
}

/// Natural alignment, not the 16-byte snap: the stride is the raw end rounded up to the struct's alignment.
pub fn calc_inline_struct_size(
    members: &[MemberTemplate],
    registry: &mut DescriptorRegistry,
) -> usize {
    if members.is_empty() {
        return 0;
    }
    let last = &members[members.len() - 1];
    let raw_size = last.offset + member_byte_span(last, registry);
    let max_align = max_member_alignment(members, registry);
    (raw_size + max_align - 1) & !(max_align - 1)
}

struct WriterContext {
    buf: Vec<u8>,
    structure_layout: StructureLayout,
    /// DATA1 local fixups (src_rel, dst_rel), section-relative; written sorted by (dst, src) via write_local_fixups.
    data1: Vec<(u32, u32)>,
    /// DATA2 global fixups (target_obj_index, src_rel), deferred until all objects are written, then resolved to
    /// (src_rel, 2, dst_rel).
    data2_deferred: Vec<(usize, u32)>,
    /// DATA3: virtual fixups (from_rel, section=0, cn_pos).
    data3: Vec<(u32, u32, u32)>,
    object_offsets: Vec<usize>,
    classnames: Vec<ClassnameEntry>,
    classname_map: HashMap<String, usize>,
    cn_byte_pos: usize,
}

impl WriterContext {
    fn new(structure_layout: StructureLayout) -> Self {
        Self {
            buf: Vec::new(),
            structure_layout,
            data1: Vec::new(),
            data2_deferred: Vec::new(),
            data3: Vec::new(),
            object_offsets: Vec::new(),
            classnames: Vec::new(),
            classname_map: HashMap::new(),
            cn_byte_pos: 0,
        }
    }

    /// Returns the position of the name STRING within the classnames section (after the 4-byte signature and 1-byte separator).
    fn get_classname_pos(&mut self, class_name: &str) -> u32 {
        if let Some(&idx) = self.classname_map.get(class_name) {
            return self.classnames[idx].position as u32;
        }
        let string_pos = self.cn_byte_pos + 5;
        let entry = ClassnameEntry {
            position: string_pos,
            signature: 0,
            name: class_name.to_string(),
        };
        let idx = self.classnames.len();
        self.classnames.push(entry);
        self.classname_map.insert(class_name.to_string(), idx);
        self.cn_byte_pos += 4 + 1 + class_name.len() + 1;
        string_pos as u32
    }

    fn ensure_len(&mut self, end: usize) {
        if end > self.buf.len() {
            self.buf.resize(end, 0u8);
        }
    }

    fn write_at(&mut self, offset: usize, data: &[u8]) {
        let end = offset + data.len();
        self.ensure_len(end);
        self.buf[offset..end].copy_from_slice(data);
    }
}

/// Writes an HkxFile as packfile bytes: v11 for new files, the source version otherwise.
pub fn write_hkx(hkx_file: &HkxFile, registry: &mut DescriptorRegistry) -> Vec<u8> {
    write_hkx_with_layout(hkx_file, registry, StructureLayout::Msvc)
}

pub fn write_hkx_with_layout(
    hkx_file: &HkxFile,
    registry: &mut DescriptorRegistry,
    structure_layout: StructureLayout,
) -> Vec<u8> {
    registry.set_structure_layout(structure_layout);
    let mut ctx = WriterContext::new(structure_layout);

    // Collect classnames. The four Havok reflection-metadata classes always come first so the root object's class
    // lands at the expected offset (position 75).
    for reflect_cn in &["hkClass", "hkClassMember", "hkClassEnum", "hkClassEnumItem"] {
        ctx.get_classname_pos(reflect_cn);
    }
    for obj in hkx_file.objects() {
        ctx.get_classname_pos(&obj.class_name);
    }

    let cn_entries: Vec<ClassnameEntry> = ctx
        .classnames
        .iter()
        .map(|entry| {
            let sig = registry
                .get(&entry.name)
                .ok()
                .flatten()
                .and_then(|desc| {
                    u32::from_str_radix(desc.signature.trim_start_matches("0x"), 16).ok()
                })
                .unwrap_or_else(|| {
                    warn!(
                        class = %entry.name,
                        "no descriptor found for class; writing signature=0x00000000"
                    );
                    0
                });
            ClassnameEntry {
                position: entry.position,
                signature: sig,
                name: entry.name.clone(),
            }
        })
        .collect();
    let cn_data = write_classnames(&cn_entries);

    let root_class_name = hkx_file
        .objects()
        .first()
        .map(|o| o.class_name.as_str())
        .unwrap_or("hkRootLevelContainer");
    let contents_cn_offset = ctx
        .classname_map
        .get(root_class_name)
        .map(|&idx| ctx.classnames[idx].position as u32)
        .unwrap_or(0);

    // padding_size is preserved from the source bytes if known, else derived from whether any object needs 16-byte data alignment.
    // Vanilla FO4 physics packfiles (root = hknpPhysicsSystemData) never use the padding extension: padding_size > 0 would move the section table
    // from 0x40 to 0x50, but the game's runtime hardcodes 0x40 for them and misreads offsets. Animation HKX uses padding=16 in vanilla.
    let is_physics_packfile = root_class_name == "hknpPhysicsSystemData";
    let padding_size = if !hkx_file.source_bytes().is_empty() {
        hkx_file.padding_size()
    } else if !is_physics_packfile && needs_sixteen_byte_data_padding(hkx_file, registry) {
        16
    } else {
        0
    };

    // Preserve the source packfile version (v8 = Skyrim/FO3, v11 = FO4); new files default to v11.
    let packfile_version = match hkx_file.class_version() {
        8 => 8u32,
        _ => 11,
    };
    let section_header_size = if packfile_version == 8 {
        0x30usize
    } else {
        0x40
    };
    let header = PackfileHeader {
        version: packfile_version,
        version_name: hkx_file.contents_version().to_string(),
        padding_size,
        pointer_size: 8,
        little_endian: 1,
        reuse_padding_optimization: u8::from(structure_layout == StructureLayout::Generic),
        empty_base_class_optimization: 1,
        section_header_size,
        contents_section_index: 2,
        contents_section_offset: 0,
        contents_class_name_section_index: 0,
        contents_class_name_section_offset: contents_cn_offset,
    };

    let header_size = 64 + header.padding_size;
    let section_headers_size = section_header_size * 3;
    let cn_offset = snap_to_16(header_size + section_headers_size);
    let types_offset = snap_to_16(cn_offset + cn_data.len());
    let data_offset = types_offset;

    ctx.object_offsets = vec![0usize; hkx_file.objects().len()];
    let mut pos = 0usize;
    for (obj_idx, obj) in hkx_file.objects().iter().enumerate() {
        if pos > 0 {
            pos = snap_to_16(pos);
        }
        ctx.object_offsets[obj_idx] = pos;
        pos = write_object(&mut ctx, registry, obj, pos);
    }

    while pos % 16 != 0 {
        pos += 1;
    }
    ctx.buf.resize(pos, 0u8);

    let resolved_data2: Vec<(u32, u32, u32)> = ctx
        .data2_deferred
        .iter()
        .map(|&(obj_idx, src_rel)| {
            let dst_rel = ctx.object_offsets.get(obj_idx).copied().unwrap_or(0) as u32;
            (src_rel, 0x02u32, dst_rel)
        })
        .collect();

    let data1_bytes = write_local_fixups(&ctx.data1);
    let data2_bytes = write_global_fixups(&resolved_data2);
    let data3_bytes = write_virtual_fixups(&ctx.data3);

    let data_content = ctx.buf;
    let data1_start = data_content.len();
    let data2_start = data1_start + data1_bytes.len();
    let data3_start = data2_start + data2_bytes.len();
    let data_end = data3_start + data3_bytes.len();

    let cn_section = SectionHeader {
        name: "__classnames__".to_string(),
        offset: cn_offset,
        data1: cn_offset + cn_data.len(),
        data2: cn_offset + cn_data.len(),
        data3: cn_offset + cn_data.len(),
        exports: cn_offset + cn_data.len(),
        imports: cn_offset + cn_data.len(),
        end: cn_offset + cn_data.len(),
    };
    let types_section = SectionHeader {
        name: "__types__".to_string(),
        offset: types_offset,
        data1: types_offset,
        data2: types_offset,
        data3: types_offset,
        exports: types_offset,
        imports: types_offset,
        end: types_offset,
    };
    let data_section = SectionHeader {
        name: "__data__".to_string(),
        offset: data_offset,
        data1: data_offset + data1_start,
        data2: data_offset + data2_start,
        data3: data_offset + data3_start,
        exports: data_offset + data_end,
        imports: data_offset + data_end,
        end: data_offset + data_end,
    };

    let write_sh: fn(&SectionHeader) -> Vec<u8> = if packfile_version == 8 {
        write_section_header_v8
    } else {
        write_section_header
    };
    let mut result = Vec::new();
    result.extend_from_slice(&write_header(&header));
    result.extend_from_slice(&write_sh(&cn_section));
    result.extend_from_slice(&write_sh(&types_section));
    result.extend_from_slice(&write_sh(&data_section));

    while result.len() < cn_offset {
        result.push(0x00);
    }
    result.extend_from_slice(&cn_data);

    while result.len() < data_offset {
        result.push(0x00);
    }
    result.extend_from_slice(&data_content);
    result.extend_from_slice(&data1_bytes);
    result.extend_from_slice(&data2_bytes);
    result.extend_from_slice(&data3_bytes);

    result
}

enum Deferred {
    String(usize, String),
    Array(usize, HkxMember, MemberTemplate),
    /// (header_abs_off, member, mt): hkRelArray contents, written between the object body end and the other deferred
    /// payloads. The header offset (relative to the header position) is backpatched and the block 16-byte aligned.
    RelArray(usize, HkxMember, MemberTemplate),
}

/// Returns the next free position.
fn write_object(
    ctx: &mut WriterContext,
    registry: &mut DescriptorRegistry,
    obj: &HkxObject,
    pos: usize,
) -> usize {
    let cn_pos = ctx.get_classname_pos(&obj.class_name);
    ctx.data3.push((pos as u32, 0x00, cn_pos));

    let all_members = registry
        .get_all_members_shared(&obj.class_name)
        .unwrap_or_default();
    let obj_size = calc_object_size(&all_members, registry);
    ctx.ensure_len(pos + obj_size);

    // (member_obj_off_key, deferred_item); the key orders the interleaving of callbacks and direct pointers.
    let mut callbacks: Vec<(usize, Deferred)> = Vec::new();
    // Direct-pointer fixups: (member_offset_in_obj, tgt_obj_idx, src_abs).
    let mut direct_pointers: Vec<(usize, usize, usize)> = Vec::new();

    let member_map: HashMap<&str, &HkxMember> =
        obj.members.iter().map(|m| (m.name.as_str(), m)).collect();

    for mt in all_members.iter() {
        // SERIALIZE_IGNORED hkArray headers get capacity = 0x80000000.
        if mt.flags == "SERIALIZE_IGNORED" {
            if mt.vtype == HkxType::Array && mt.arrsize == 0 {
                ctx.write_at(pos + mt.offset + 12, &0x80000000u32.to_le_bytes());
            }
            continue;
        }
        let Some(member) = member_map.get(mt.name.as_str()) else {
            continue;
        };
        let abs_off = pos + mt.offset;
        write_member_body(
            ctx,
            registry,
            member,
            mt,
            abs_off,
            pos,
            mt.offset,
            &mut callbacks,
            &mut direct_pointers,
        );
    }

    let mut relarray_write_pos = snap_to_16(pos + obj_size);
    for (_, deferred) in &callbacks {
        let Deferred::RelArray(header_abs_off, ra_member, ra_mt) = deferred else {
            continue;
        };
        let HkxValue::Array(values) = &ra_member.value else {
            continue;
        };
        if values.is_empty() {
            continue;
        }
        relarray_write_pos = snap_to_16(relarray_write_pos);
        let ra_offset = relarray_write_pos - *header_abs_off;
        ctx.write_at(*header_abs_off + 2, &(ra_offset as u16).to_le_bytes());

        let sub_family = ra_mt.vsubtype.family();
        match sub_family {
            HkxTypeFamily::Direct | HkxTypeFamily::Complex => {
                let elem_size = ra_mt.vsubtype.size().max(1);
                let mut raw = Vec::new();
                for val in values {
                    serialize_value_into(ra_mt.vsubtype, HkxType::Void, val, &mut raw);
                    let copy = raw.len().min(elem_size);
                    ctx.ensure_len(relarray_write_pos + elem_size);
                    ctx.buf[relarray_write_pos..relarray_write_pos + copy]
                        .copy_from_slice(&raw[..copy]);
                    relarray_write_pos += elem_size;
                }
            }
            HkxTypeFamily::Object if !ra_mt.ctype.is_empty() => {
                let struct_members = registry
                    .get_all_members_shared(&ra_mt.ctype)
                    .unwrap_or_default();
                let struct_size = calc_inline_struct_size(&struct_members, registry);
                for val in values {
                    let (elem_class, elem_members): (Option<&str>, Option<&Vec<HkxMember>>) =
                        match val {
                            HkxValue::Object(m) => (Some(ra_mt.ctype.as_str()), Some(m)),
                            HkxValue::TypedObject {
                                class_name,
                                members,
                            } => (Some(class_name.as_str()), Some(members)),
                            _ => (None, None),
                        };
                    if let (Some(cls), Some(members)) = (elem_class, elem_members) {
                        // RelArray elements have no nested deferred payloads in vanilla FO4; the sink still routes any surprise pointer or string to DATA2.
                        let mut sink_cbs: Vec<(usize, Deferred)> = Vec::new();
                        let mut sink_dp: Vec<(usize, usize, usize)> = Vec::new();
                        write_inline_struct(
                            ctx,
                            registry,
                            members,
                            relarray_write_pos,
                            cls,
                            &mut sink_cbs,
                            &mut sink_dp,
                            relarray_write_pos,
                        );
                        for (_, tgt_idx, src_abs) in sink_dp {
                            ctx.data2_deferred.push((tgt_idx, src_abs as u32));
                        }
                    }
                    relarray_write_pos += struct_size;
                }
            }
            other => {
                // Other sub-families inside a RelArray do not occur in vanilla FO4; warn so a new descriptor cannot silently drop a payload.
                warn!(
                    "write_object: RelArray sub-family {:?} ({:?}) not implemented for class {:?} member {:?}; {} elements skipped",
                    other,
                    ra_mt.vsubtype,
                    obj.class_name,
                    ra_member.name,
                    values.len(),
                );
            }
        }
    }

    let body_end = snap_to_16(pos + obj_size);
    let next_pos = if relarray_write_pos > body_end {
        snap_to_16(relarray_write_pos)
    } else {
        body_end
    };
    let mut write_pos = next_pos;

    let mut dp_idx = 0;
    for (cb_off_key, deferred) in &callbacks {
        if matches!(deferred, Deferred::RelArray(_, _, _)) {
            continue;
        }
        while dp_idx < direct_pointers.len() && direct_pointers[dp_idx].0 < *cb_off_key {
            let (_, tgt_idx, src_abs) = direct_pointers[dp_idx];
            ctx.data2_deferred.push((tgt_idx, src_abs as u32));
            dp_idx += 1;
        }
        match deferred {
            Deferred::String(ptr_slot_abs, str_val) => {
                let str_bytes: Vec<u8> = str_val.bytes().chain(std::iter::once(0u8)).collect();
                ctx.write_at(write_pos, &str_bytes);
                ctx.data1.push((*ptr_slot_abs as u32, write_pos as u32));
                write_pos += str_bytes.len();
                while write_pos % 16 != 0 {
                    write_pos += 1;
                }
                ctx.ensure_len(write_pos);
            }
            Deferred::Array(header_abs_off, arr_member, arr_mt) => {
                let obj_pos_for_array = *header_abs_off - arr_mt.offset;
                write_pos = write_array_contents(
                    ctx,
                    registry,
                    arr_member,
                    arr_mt,
                    obj_pos_for_array,
                    write_pos,
                );
            }
            Deferred::RelArray(_, _, _) => unreachable!(),
        }
    }
    while dp_idx < direct_pointers.len() {
        let (_, tgt_idx, src_abs) = direct_pointers[dp_idx];
        ctx.data2_deferred.push((tgt_idx, src_abs as u32));
        dp_idx += 1;
    }

    write_pos
}

/// `obj_pos` is the start of the containing object; `member_off_key` orders callbacks.
fn write_member_body(
    ctx: &mut WriterContext,
    registry: &mut DescriptorRegistry,
    member: &HkxMember,
    mt: &MemberTemplate,
    abs_off: usize,
    obj_pos: usize,
    member_off_key: usize,
    callbacks: &mut Vec<(usize, Deferred)>,
    direct_pointers: &mut Vec<(usize, usize, usize)>,
) {
    // PendingPtr is the bake-pipeline forward-reference sentinel; reaching the writer means the resolve pass missed it.
    // Zeroing it silently in release would surface as a null deref in-game, far from here.
    debug_assert!(
        !matches!(&member.value, HkxValue::PendingPtr(_)),
        "write_member_body: unresolved PendingPtr on member {:?}",
        member.name,
    );
    match &member.value {
        HkxValue::Bool(_)
        | HkxValue::I8(_)
        | HkxValue::U8(_)
        | HkxValue::I16(_)
        | HkxValue::U16(_)
        | HkxValue::I32(_)
        | HkxValue::U32(_)
        | HkxValue::I64(_)
        | HkxValue::U64(_)
        | HkxValue::F32(_)
        | HkxValue::Half(_) => {
            ctx.write_at(
                abs_off,
                &serialize_value(mt.vtype, mt.vsubtype, &member.value),
            );
        }

        HkxValue::F32List(floats) if mt.arrsize == 0 => {
            ctx.write_at(
                abs_off,
                &serialize_value(mt.vtype, mt.vsubtype, &member.value),
            );
        }
        HkxValue::F32List(floats) => {
            let elem_size = mt.vtype.size();
            for (j, f) in floats.iter().enumerate() {
                let offset = abs_off + j * elem_size;
                if mt.vtype == HkxType::Half {
                    ctx.write_at(offset, &f32_to_half(*f).to_le_bytes());
                } else {
                    ctx.write_at(offset, &f.to_le_bytes());
                }
            }
        }

        HkxValue::Array(values)
            if mt.arrsize > 0
                && !matches!(
                    mt.vtype,
                    HkxType::Array | HkxType::SimpleArray | HkxType::RelArray
                ) =>
        {
            if mt.vtype == HkxType::Struct && !mt.ctype.is_empty() {
                let elem_members = registry
                    .get_all_members_shared(&mt.ctype)
                    .unwrap_or_default();
                let elem_size = calc_inline_struct_size(&elem_members, registry).max(1);
                for (j, val) in values.iter().enumerate() {
                    let elem_base = abs_off + j * elem_size;
                    if let HkxValue::Object(inner_members) = val {
                        write_inline_struct(
                            ctx,
                            registry,
                            inner_members,
                            elem_base,
                            &mt.ctype,
                            callbacks,
                            direct_pointers,
                            obj_pos,
                        );
                    }
                }
            } else if mt.vtype == HkxType::Pointer {
                let elem_size = mt.vtype.size().max(1);
                for (j, val) in values.iter().enumerate() {
                    if let HkxValue::Pointer(Some(tgt_idx)) = val {
                        direct_pointers.push((
                            member_off_key + j,
                            *tgt_idx,
                            abs_off + j * elem_size,
                        ));
                    }
                }
            } else {
                let elem_size = if mt.vtype.family() == HkxTypeFamily::Enum {
                    mt.vsubtype.size().max(1)
                } else {
                    mt.vtype.size().max(1)
                };
                let mut raw = Vec::new();
                for (j, val) in values.iter().enumerate() {
                    serialize_value_into(mt.vtype, mt.vsubtype, val, &mut raw);
                    let copy = raw.len().min(elem_size);
                    ctx.write_at(abs_off + j * elem_size, &raw[..copy]);
                }
            }
        }

        HkxValue::Object(inner_members) if mt.vtype == HkxType::Struct && mt.arrsize == 0 => {
            write_inline_struct(
                ctx,
                registry,
                inner_members,
                abs_off,
                &mt.ctype,
                callbacks,
                direct_pointers,
                obj_pos,
            );
        }
        HkxValue::TypedObject {
            class_name: typed_class,
            members: inner_members,
        } if mt.vtype == HkxType::Struct && mt.arrsize == 0 => {
            // A synthesizer-supplied class name overrides the parent template (one `atoms` array holding entries of different classes).
            write_inline_struct(
                ctx,
                registry,
                inner_members,
                abs_off,
                typed_class,
                callbacks,
                direct_pointers,
                obj_pos,
            );
        }

        HkxValue::Pointer(Some(tgt_idx)) => {
            direct_pointers.push((member_off_key, *tgt_idx, abs_off));
        }
        HkxValue::Pointer(None) => {}

        HkxValue::String { value, is_null } if !is_null => {
            callbacks.push((member_off_key, Deferred::String(abs_off, value.clone())));
        }
        HkxValue::String { .. } => {}

        HkxValue::Array(values) if mt.vtype == HkxType::RelArray => {
            // Header: (size: u16, offset: u16). The offset is backpatched after the object body.
            ctx.write_at(abs_off, &(values.len() as u16).to_le_bytes());
            ctx.write_at(abs_off + 2, &0u16.to_le_bytes());
            callbacks.push((
                member_off_key,
                Deferred::RelArray(abs_off, member.clone(), mt.clone()),
            ));
        }

        HkxValue::Array(values) if matches!(mt.vtype, HkxType::Array | HkxType::SimpleArray) => {
            // Standard array: [ptr(8)][size(4)][capacity(4)|0x80000000]
            let sz = values.len() as u32;
            ctx.write_at(abs_off + 8, &sz.to_le_bytes());
            ctx.write_at(abs_off + 12, &(sz | 0x80000000u32).to_le_bytes());
            // Deferred unconditionally (empty arrays still get a DATA1 fixup); write_array_contents adds or removes it.
            callbacks.push((
                member_off_key,
                Deferred::Array(abs_off, member.clone(), mt.clone()),
            ));
        }

        // Any other HkxValue variant writes zero bytes; the warning makes a new variant fail loudly instead of in game.
        other => warn!(
            "write_member_body: unhandled value variant {} on member {:?} (vtype={:?}, vsubtype={:?}, arrsize={}); destination at offset {} left zero-initialised",
            other.variant_name(),
            member.name,
            mt.vtype,
            mt.vsubtype,
            mt.arrsize,
            abs_off,
        ),
    }
}

/// Strings and arrays become deferred callbacks; pointers go to direct_pointers.
fn write_inline_struct(
    ctx: &mut WriterContext,
    registry: &mut DescriptorRegistry,
    members: &[HkxMember],
    base_off: usize,
    class_name: &str,
    callbacks: &mut Vec<(usize, Deferred)>,
    direct_pointers: &mut Vec<(usize, usize, usize)>,
    obj_pos: usize,
) {
    let all_members = registry
        .get_all_members_shared(class_name)
        .unwrap_or_default();
    let member_map: HashMap<&str, &HkxMember> =
        members.iter().map(|m| (m.name.as_str(), m)).collect();

    for mt in all_members.iter() {
        if mt.flags == "SERIALIZE_IGNORED" {
            if mt.vtype == HkxType::Array && mt.arrsize == 0 {
                ctx.write_at(base_off + mt.offset + 12, &0x80000000u32.to_le_bytes());
            }
            continue;
        }
        let Some(member) = member_map.get(mt.name.as_str()) else {
            continue;
        };
        let abs_off = base_off + mt.offset;
        let off_key = abs_off.saturating_sub(obj_pos);
        write_member_body(
            ctx,
            registry,
            member,
            mt,
            abs_off,
            obj_pos,
            off_key,
            callbacks,
            direct_pointers,
        );
    }
}

/// Writes array element data at `write_pos`; returns the next free position. Arrays of inline structs interleave
/// each element's deferred payloads, and consecutive STRINGPTR bodies use 2-byte padding, not 8.
fn write_array_contents(
    ctx: &mut WriterContext,
    registry: &mut DescriptorRegistry,
    member: &HkxMember,
    mt: &MemberTemplate,
    obj_pos: usize,
    write_pos: usize,
) -> usize {
    let values = match &member.value {
        HkxValue::Array(v) => v,
        _ => return write_pos,
    };

    let mut write_pos = snap_to_16(write_pos);

    let arr_header_rel = (obj_pos + mt.offset) as u32;
    ctx.data1.push((arr_header_rel, write_pos as u32));

    if values.is_empty() {
        ctx.data1.pop();
        return write_pos;
    }

    let sub_family = mt.vsubtype.family();

    match sub_family {
        HkxTypeFamily::Direct | HkxTypeFamily::Complex => {
            let elem_size = mt.vsubtype.size().max(1);
            let mut raw = Vec::new();
            for val in values {
                serialize_value_into(mt.vsubtype, HkxType::Void, val, &mut raw);
                let copy = raw.len().min(elem_size);
                ctx.ensure_len(write_pos + elem_size);
                ctx.buf[write_pos..write_pos + copy].copy_from_slice(&raw[..copy]);
                write_pos += elem_size;
            }
        }

        HkxTypeFamily::Object => {
            let struct_members = if mt.ctype.is_empty() {
                Arc::default()
            } else {
                registry
                    .get_all_members_shared(&mt.ctype)
                    .unwrap_or_default()
            };
            // The stride comes from the parent's ctype. TypedObject elements use their own class for descriptor lookup but inherit
            // that stride, so mixed-class atoms still pack contiguously.
            let struct_size = calc_inline_struct_size(&struct_members, registry);

            let mut body_pos = write_pos;
            let mut per_elem: Vec<Vec<(usize, Deferred)>> = Vec::new();
            let mut per_elem_dp: Vec<Vec<(usize, usize, usize)>> = Vec::new();

            for val in values {
                let mut elem_cbs: Vec<(usize, Deferred)> = Vec::new();
                let mut elem_dp: Vec<(usize, usize, usize)> = Vec::new();

                match val {
                    HkxValue::Object(inner_members) => {
                        write_inline_struct(
                            ctx,
                            registry,
                            inner_members,
                            body_pos,
                            &mt.ctype,
                            &mut elem_cbs,
                            &mut elem_dp,
                            body_pos,
                        );
                    }
                    HkxValue::TypedObject {
                        class_name: typed_class,
                        members: inner_members,
                    } => {
                        write_inline_struct(
                            ctx,
                            registry,
                            inner_members,
                            body_pos,
                            typed_class,
                            &mut elem_cbs,
                            &mut elem_dp,
                            body_pos,
                        );
                    }
                    // Tagfile reader unwraps single-field wrapper structs to raw values.
                    _ if !struct_members.is_empty() => {
                        let first_mt = &struct_members[0];
                        let raw = serialize_value(first_mt.vtype, first_mt.vsubtype, val);
                        ctx.write_at(body_pos + first_mt.offset, &raw);
                    }
                    other => warn!(
                        "write_array_contents: cannot write inline-struct element {} in {:?} array (ctype={:?}, struct_members empty); element zero-initialised",
                        other.variant_name(),
                        member.name,
                        mt.ctype,
                    ),
                }

                per_elem.push(elem_cbs);
                per_elem_dp.push(elem_dp);
                body_pos += struct_size;
            }
            write_pos = body_pos;

            // Havok 64g consumes the tail padding of inline array elements;
            // 64m starts their deferred payloads on the next 16-byte line.
            if ctx.structure_layout == StructureLayout::Msvc {
                write_pos = snap_to_16(write_pos);
            }

            for (elem_cbs, elem_dp) in per_elem.into_iter().zip(per_elem_dp.into_iter()) {
                for (_, tgt_idx, src_abs) in elem_dp {
                    ctx.data2_deferred.push((tgt_idx, src_abs as u32));
                }
                for (_off_key, deferred) in elem_cbs {
                    match deferred {
                        Deferred::String(ptr_slot_abs, str_val) => {
                            // String slots within inline struct elements use 16-byte stride.
                            let str_bytes: Vec<u8> =
                                str_val.bytes().chain(std::iter::once(0u8)).collect();
                            ctx.data1.push((ptr_slot_abs as u32, write_pos as u32));
                            ctx.write_at(write_pos, &str_bytes);
                            write_pos += str_bytes.len();
                            while write_pos % 16 != 0 {
                                write_pos += 1;
                            }
                            ctx.ensure_len(write_pos);
                        }
                        Deferred::Array(header_abs, arr_member, arr_mt) => {
                            let arr_obj_pos = header_abs - arr_mt.offset;
                            write_pos = write_array_contents(
                                ctx,
                                registry,
                                &arr_member,
                                &arr_mt,
                                arr_obj_pos,
                                write_pos,
                            );
                        }
                        Deferred::RelArray(_, _, _) => {
                            // RelArray payloads are not emitted here.
                        }
                    }
                }
            }
        }

        HkxTypeFamily::String => {
            let ptrs_start = write_pos;
            write_pos += values.len() * 8;
            for (i, val) in values.iter().enumerate() {
                if let HkxValue::String { value, is_null } = val {
                    if !is_null && !value.is_empty() {
                        let str_bytes: Vec<u8> =
                            value.bytes().chain(std::iter::once(0u8)).collect();
                        ctx.data1
                            .push(((ptrs_start + i * 8) as u32, write_pos as u32));
                        ctx.write_at(write_pos, &str_bytes);
                        write_pos += str_bytes.len();
                        if write_pos % 2 != 0 {
                            write_pos += 1;
                        }
                    }
                }
            }
        }

        HkxTypeFamily::Pointer => {
            for (i, val) in values.iter().enumerate() {
                if let HkxValue::Pointer(Some(tgt_idx)) = val {
                    ctx.data2_deferred
                        .push((*tgt_idx, (write_pos + i * 8) as u32));
                }
            }
            write_pos += values.len() * 8;
        }

        HkxTypeFamily::Enum => {
            for val in values {
                let raw = match val {
                    HkxValue::I32(v) => v.to_le_bytes().to_vec(),
                    HkxValue::U32(v) => v.to_le_bytes().to_vec(),
                    other => {
                        warn!(
                            "write_array_contents: enum-array element {} on {:?} cannot be widened to i32; writing 0",
                            other.variant_name(),
                            member.name,
                        );
                        0i32.to_le_bytes().to_vec()
                    }
                };
                ctx.write_at(write_pos, &raw);
                write_pos += 4;
            }
        }

        other => warn!(
            "write_array_contents: array sub-family {:?} on {:?} (vsubtype={:?}) not implemented; {} elements skipped",
            other,
            member.name,
            mt.vsubtype,
            values.len(),
        ),
    }

    write_pos
}

/// True when any member of any object needs 16-byte data alignment (Vector4, Quaternion, Matrix3/4, Transform, QsTransform),
/// which requires a non-zero `padding_size`.
fn needs_sixteen_byte_data_padding(hkx_file: &HkxFile, registry: &mut DescriptorRegistry) -> bool {
    const ALIGNED_TYPES: &[HkxType] = &[
        HkxType::Vector4,
        HkxType::Quaternion,
        HkxType::Matrix3,
        HkxType::Matrix4,
        HkxType::Transform,
        HkxType::QsTransform,
    ];
    for obj in hkx_file.objects() {
        let Ok(members) = registry.get_all_members_shared(&obj.class_name) else {
            continue;
        };
        for mt in members.iter() {
            if ALIGNED_TYPES.contains(&mt.vtype) || ALIGNED_TYPES.contains(&mt.vsubtype) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_value_buffer_writes_the_same_bytes_as_a_fresh_one() {
        let cases = [
            (HkxType::Bool, HkxType::Void, HkxValue::Bool(true)),
            (HkxType::Int8, HkxType::Void, HkxValue::I8(-3)),
            (HkxType::Uint16, HkxType::Void, HkxValue::U16(0xbeef)),
            (HkxType::Half, HkxType::Void, HkxValue::Half(0.5)),
            (HkxType::Int32, HkxType::Void, HkxValue::I32(-123_456)),
            (HkxType::Real, HkxType::Void, HkxValue::F32(1.25)),
            (HkxType::Uint64, HkxType::Void, HkxValue::U64(u64::MAX - 7)),
            (
                HkxType::Vector4,
                HkxType::Void,
                HkxValue::F32List(vec![1.0, 2.0, 3.0, 4.0]),
            ),
            (
                HkxType::Matrix3,
                HkxType::Void,
                HkxValue::F32List((0..12).map(|v| v as f32).collect()),
            ),
            (HkxType::Enum, HkxType::Uint8, HkxValue::U8(7)),
            (HkxType::Flags, HkxType::Uint32, HkxValue::U32(0x8000_0001)),
            (HkxType::Uint8, HkxType::Void, HkxValue::U8(0)),
        ];
        // Start dirty and larger than any case, so stale bytes would show.
        let mut reused = vec![0xAA; 128];
        for (vtype, vsubtype, value) in cases.iter().chain(cases.iter().rev()) {
            serialize_value_into(*vtype, *vsubtype, value, &mut reused);
            assert_eq!(
                reused,
                serialize_value(*vtype, *vsubtype, value),
                "{vtype:?}"
            );
        }
    }

    #[test]
    fn hk_half_preserves_raw_words_and_truncates_numeric_edits() {
        let encode = |value| serialize_value(HkxType::Half, HkxType::Void, &value);
        for word in u16::MIN..=u16::MAX {
            let bytes = word.to_le_bytes();
            let value = HkxType::Half.deserialize(&bytes).unwrap();
            let HkxValue::Half(number) = value else {
                panic!("expected hkHalf")
            };
            assert_eq!(number.to_bits(), u32::from(word) << 16);
            assert_eq!(encode(value), bytes);
        }
        let value = HkxValue::F32(f32::from_bits(0x3ecd_ffff));
        assert_eq!(encode(value), 0x3ecdu16.to_le_bytes());
        assert_eq!(encode(HkxValue::U16(0x3ecd)), 0x3ecdu16.to_le_bytes());
    }

    #[test]
    fn hk_half_motion_array_writes_two_bytes_per_value() {
        let values = [0.5, 0.400390625, -1.0, f32::from_bits(0x2edb_0000)];
        let file = HkxFile::from_tagxml(11, "hk_2014.1.0-r1", vec![HkxObject {
            name: None,
            class_name: "hknpMotion".into(),
            signature: 0xbaa216da,
            offset: 0,
            members: vec![HkxMember {
                name: "inverseInertia".into(),
                value: HkxValue::F32List(values.to_vec()),
            }],
        }]);
        let xml = crate::hkx::tagxml::write_tagxml_string(&file).unwrap();
        for packed in [file.save(), crate::hkx::tagxml::read_tagxml_string(&xml).unwrap().save()] {
            let reread = HkxFile::read(&packed).unwrap();
            let fields = &reread.objects()[0].members;
            let get = |name| &fields.iter().find(|m| m.name == name).unwrap().value;
            assert_eq!(get("inverseInertia"), &HkxValue::Array(values.map(HkxValue::Half).to_vec()));
            assert_eq!(get("firstAttachedBodyId"), &HkxValue::U32(0));
        }
    }
}
