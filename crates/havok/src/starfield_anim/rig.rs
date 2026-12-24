use std::path::Path;

use crate::error::{HavokError, HavokResult};

const HEADER_SIZE: usize = 80;
const BONE_SIZE: usize = 96;
const BONE_MAP_COUNT: usize = 157;
const BONE_MAP_SIZE: usize = BONE_MAP_COUNT * 2;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RigTransform {
    pub translation: [f32; 3],
    pub rotation_xyzw: [f32; 4],
    pub scale: [f32; 3],
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TwistDriver {
    pub driver_index: i32,
    pub mqn_index: i32,
    pub weight: f32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RigData {
    pub name: String,
    pub version: i32,
    pub bone_count: u16,
    pub animated_bone_count: u16,
    pub low_precision: f32,
    pub high_precision: f32,
    pub bone_names: Vec<String>,
    pub parent_indices: Vec<i32>,
    pub reference_pose: Vec<RigTransform>,
    pub bone_types: Vec<i32>,
    pub mirror_indices: Vec<i32>,
    pub twist_drivers: Vec<TwistDriver>,
    pub bone_map: Vec<i16>,
    /// Per-bone quaternion at +16; in vanilla rigs it matches the model-space rotation.
    pub model_rotations_xyzw: Vec<[f32; 4]>,
    /// Per-bone i32 at +76; 5 at the root falling to 0 at leaf bones, so read as a LOD level.
    pub lod_levels: Vec<i32>,
    /// Per-bone f32 at +88 with no known meaning (0.1, 1, 60, ...).
    pub unknown_88: Vec<f32>,
    /// Per-bone bytes +92..96: uninitialised memory in vanilla files, kept for byte-exact writes.
    pub padding_92: Vec<[u8; 4]>,
    /// Header +24..48: three runtime pointer slots baked into vanilla files.
    pub header_pointers: [u64; 3],
    /// Header +64..80: uninitialised memory in vanilla files.
    pub header_padding: [u8; 16],
}

pub fn parse_rig(path: &Path) -> HavokResult<RigData> {
    let data = source_vfs::read(path).map_err(|source| HavokError::Io {
        path: path.display().to_string(),
        operation: "read Starfield rig",
        source,
    })?;
    parse_rig_bytes(&data)
}

pub fn parse_rig_bytes(data: &[u8]) -> HavokResult<RigData> {
    if data.len() < HEADER_SIZE {
        return Err(HavokError::InvalidInput(format!(
            "Starfield rig is {} bytes, shorter than its {HEADER_SIZE}-byte header",
            data.len()
        )));
    }

    let bone_map_offset = u32_at(data, 16) as usize;
    let mut rig = RigData {
        version: i32_at(data, 0),
        low_precision: f32_at(data, 48),
        high_precision: f32_at(data, 52),
        bone_count: u16_at(data, 56),
        animated_bone_count: u16_at(data, 58),
        header_pointers: [u64_at(data, 24), u64_at(data, 32), u64_at(data, 40)],
        header_padding: data[64..80].try_into().unwrap(),
        ..RigData::default()
    };

    let mut name_offsets = Vec::new();
    for index in 0..rig.bone_count as usize {
        let base = HEADER_SIZE + index * BONE_SIZE;
        if base + BONE_SIZE > data.len() {
            break;
        }
        rig.reference_pose.push(RigTransform {
            translation: [
                f32_at(data, base + 32),
                f32_at(data, base + 36),
                f32_at(data, base + 40),
            ],
            rotation_xyzw: [
                f32_at(data, base + 4),
                f32_at(data, base + 8),
                f32_at(data, base + 12),
                f32_at(data, base),
            ],
            scale: [1.0; 3],
        });
        rig.bone_types.push(i32_at(data, base + 44));
        name_offsets.push(u64_at(data, base + 48) as usize);
        rig.parent_indices.push(i32_at(data, base + 56));
        rig.twist_drivers.push(TwistDriver {
            mqn_index: i32_at(data, base + 60),
            driver_index: i32_at(data, base + 64),
            weight: f32_at(data, base + 80),
        });
        rig.mirror_indices.push(i32_at(data, base + 72));
        rig.model_rotations_xyzw.push([
            f32_at(data, base + 20),
            f32_at(data, base + 24),
            f32_at(data, base + 28),
            f32_at(data, base + 16),
        ]);
        rig.lod_levels.push(i32_at(data, base + 76));
        rig.unknown_88.push(f32_at(data, base + 88));
        rig.padding_92
            .push(data[base + 92..base + 96].try_into().unwrap());
    }

    if bone_map_offset + BONE_MAP_SIZE <= data.len() {
        rig.bone_map = (0..BONE_MAP_COUNT)
            .map(|index| {
                i16::from_le_bytes(data[bone_map_offset + index * 2..][..2].try_into().unwrap())
            })
            .collect();
    }

    rig.bone_names = name_offsets
        .into_iter()
        .map(|offset| c_string_at(data, offset))
        .collect();
    rig.name = rig.bone_names.first().cloned().unwrap_or_default();
    Ok(rig)
}

/// Inverse of [`parse_rig_bytes`]: header, 96-byte bone records, the 157-slot bone map, then the
/// bone names as consecutive C strings (the layout of every vanilla rig).
pub fn write_rig(rig: &RigData) -> Vec<u8> {
    let bone_count = rig.bone_names.len();
    let bone_map_offset = HEADER_SIZE + bone_count * BONE_SIZE;
    let mut out = vec![0u8; bone_map_offset + BONE_MAP_SIZE];
    put(&mut out, 0, &rig.version.to_le_bytes());
    put(&mut out, 8, &(HEADER_SIZE as u64).to_le_bytes());
    put(&mut out, 16, &(bone_map_offset as u64).to_le_bytes());
    for (slot, pointer) in rig.header_pointers.iter().enumerate() {
        put(&mut out, 24 + slot * 8, &pointer.to_le_bytes());
    }
    put(&mut out, 48, &rig.low_precision.to_le_bytes());
    put(&mut out, 52, &rig.high_precision.to_le_bytes());
    put(&mut out, 56, &(bone_count as u16).to_le_bytes());
    put(&mut out, 58, &rig.animated_bone_count.to_le_bytes());
    put(&mut out, 64, &rig.header_padding);

    for index in 0..bone_count {
        let base = HEADER_SIZE + index * BONE_SIZE;
        let identity = RigTransform {
            translation: [0.0; 3],
            rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
            scale: [1.0; 3],
        };
        let pose = rig.reference_pose.get(index).unwrap_or(&identity);
        let [x, y, z, w] = pose.rotation_xyzw;
        put_f32s(&mut out, base, &[w, x, y, z]);
        let [x, y, z, w] = rig
            .model_rotations_xyzw
            .get(index)
            .copied()
            .unwrap_or([0.0, 0.0, 0.0, 1.0]);
        put_f32s(&mut out, base + 16, &[w, x, y, z]);
        put_f32s(&mut out, base + 32, &pose.translation);
        put(
            &mut out,
            base + 44,
            &rig.bone_types
                .get(index)
                .copied()
                .unwrap_or(-1)
                .to_le_bytes(),
        );
        put(
            &mut out,
            base + 56,
            &rig.parent_indices
                .get(index)
                .copied()
                .unwrap_or(-1)
                .to_le_bytes(),
        );
        let twist = rig
            .twist_drivers
            .get(index)
            .copied()
            .unwrap_or(TwistDriver {
                driver_index: -1,
                mqn_index: -1,
                weight: 0.0,
            });
        put(&mut out, base + 60, &twist.mqn_index.to_le_bytes());
        put(&mut out, base + 64, &twist.driver_index.to_le_bytes());
        put(&mut out, base + 68, &(-1i32).to_le_bytes());
        put(
            &mut out,
            base + 72,
            &rig.mirror_indices
                .get(index)
                .copied()
                .unwrap_or(-1)
                .to_le_bytes(),
        );
        put(
            &mut out,
            base + 76,
            &rig.lod_levels
                .get(index)
                .copied()
                .unwrap_or(0)
                .to_le_bytes(),
        );
        put(&mut out, base + 80, &twist.weight.to_le_bytes());
        put(
            &mut out,
            base + 88,
            &rig.unknown_88
                .get(index)
                .copied()
                .unwrap_or(0.0)
                .to_le_bytes(),
        );
        put(
            &mut out,
            base + 92,
            &rig.padding_92.get(index).copied().unwrap_or_default(),
        );
    }

    for (slot, value) in rig.bone_map.iter().take(BONE_MAP_COUNT).enumerate() {
        put(&mut out, bone_map_offset + slot * 2, &value.to_le_bytes());
    }
    for (index, name) in rig.bone_names.iter().enumerate() {
        let name_offset = out.len() as u64;
        put(
            &mut out,
            HEADER_SIZE + index * BONE_SIZE + 48,
            &name_offset.to_le_bytes(),
        );
        out.extend_from_slice(name.as_bytes());
        out.push(0);
    }
    let file_size = out.len() as u32;
    put(&mut out, 4, &file_size.to_le_bytes());
    out
}

fn put(out: &mut [u8], offset: usize, bytes: &[u8]) {
    out[offset..offset + bytes.len()].copy_from_slice(bytes);
}

fn put_f32s(out: &mut [u8], offset: usize, values: &[f32]) {
    for (slot, value) in values.iter().enumerate() {
        put(out, offset + slot * 4, &value.to_le_bytes());
    }
}

fn c_string_at(data: &[u8], offset: usize) -> String {
    if offset >= data.len() {
        return String::new();
    }
    let tail = &data[offset..];
    let end = tail
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(tail.len());
    String::from_utf8_lossy(&tail[..end]).into_owned()
}

fn u16_at(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(data[offset..][..2].try_into().unwrap())
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..][..4].try_into().unwrap())
}

fn u64_at(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..][..8].try_into().unwrap())
}

fn i32_at(data: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes(data[offset..][..4].try_into().unwrap())
}

fn f32_at(data: &[u8], offset: usize) -> f32 {
    f32::from_le_bytes(data[offset..][..4].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_u32(buf: &mut [u8], offset: usize, value: u32) {
        buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_f32(buf: &mut [u8], offset: usize, value: f32) {
        buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_i32(buf: &mut [u8], offset: usize, value: i32) {
        buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn rig_with_two_bones() -> Vec<u8> {
        let names = b"Root\0Spine\0";
        let bone_map_offset = HEADER_SIZE + 2 * BONE_SIZE;
        let string_offset = bone_map_offset + BONE_MAP_SIZE;
        let mut data = vec![0u8; string_offset + names.len()];
        put_i32(&mut data, 0, 7);
        put_u32(&mut data, 16, bone_map_offset as u32);
        put_f32(&mut data, 48, 0.25);
        put_f32(&mut data, 52, 4.5);
        data[56..58].copy_from_slice(&2u16.to_le_bytes());
        data[58..60].copy_from_slice(&1u16.to_le_bytes());
        data[string_offset..].copy_from_slice(names);

        let root = HEADER_SIZE;
        put_f32(&mut data, root, 0.5);
        put_f32(&mut data, root + 4, 0.1);
        put_f32(&mut data, root + 8, 0.2);
        put_f32(&mut data, root + 12, 0.3);
        put_f32(&mut data, root + 32, 1.0);
        put_f32(&mut data, root + 36, 2.0);
        put_f32(&mut data, root + 40, 3.0);
        put_i32(&mut data, root + 44, 1);
        data[root + 48..root + 56].copy_from_slice(&(string_offset as u64).to_le_bytes());
        put_i32(&mut data, root + 56, -1);
        put_i32(&mut data, root + 60, -1);
        put_i32(&mut data, root + 64, -1);
        put_i32(&mut data, root + 72, 1);
        put_f32(&mut data, root + 80, 0.75);

        let spine = root + BONE_SIZE;
        put_i32(&mut data, spine + 56, 0);
        put_i32(&mut data, spine + 44, 2);
        data[spine + 48..spine + 56].copy_from_slice(&((string_offset + 5) as u64).to_le_bytes());
        put_i32(&mut data, spine + 72, 0);

        data[bone_map_offset..bone_map_offset + 2].copy_from_slice(&9i16.to_le_bytes());
        data
    }

    #[test]
    fn parses_header_bones_and_names() {
        let rig = parse_rig_bytes(&rig_with_two_bones()).unwrap();

        assert_eq!(rig.version, 7);
        assert_eq!(rig.bone_count, 2);
        assert_eq!(rig.animated_bone_count, 1);
        assert_eq!(rig.low_precision, 0.25);
        assert_eq!(rig.high_precision, 4.5);
        assert_eq!(rig.bone_names, ["Root", "Spine"]);
        assert_eq!(rig.name, "Root");
        assert_eq!(rig.parent_indices, [-1, 0]);
        assert_eq!(rig.bone_types, [1, 2]);
        assert_eq!(rig.mirror_indices, [1, 0]);
        assert_eq!(rig.bone_map.len(), BONE_MAP_COUNT);
        assert_eq!(rig.bone_map[0], 9);
    }

    #[test]
    fn write_rig_round_trips_parsed_fields() {
        let rig = parse_rig_bytes(&rig_with_two_bones()).unwrap();
        assert_eq!(parse_rig_bytes(&write_rig(&rig)).unwrap(), rig);
    }

    #[test]
    #[ignore = "requires extracted Starfield meshes (MODKIT_STARFIELD_MESH_ROOT)"]
    fn vanilla_rigs_rewrite_byte_identical() {
        let files = crate::starfield_anim::corpus_files("rig");
        assert!(
            !files.is_empty(),
            "no .rig files under the Starfield mesh root"
        );
        let mismatched: Vec<_> = files
            .iter()
            .filter(|path| {
                let bytes = source_vfs::read(path).unwrap();
                write_rig(&parse_rig_bytes(&bytes).unwrap()) != bytes
            })
            .collect();
        println!(
            "rig rewrite: {} / {} byte-identical",
            files.len() - mismatched.len(),
            files.len()
        );
        assert!(
            mismatched.is_empty(),
            "rigs not byte-identical: {mismatched:?}"
        );
    }

    #[test]
    fn truncated_bone_table_keeps_the_bones_that_fit() {
        let mut data = rig_with_two_bones();
        data.truncate(HEADER_SIZE + BONE_SIZE + 10);
        let rig = parse_rig_bytes(&data).unwrap();

        assert_eq!(rig.bone_count, 2);
        assert_eq!(rig.bone_names.len(), 1);
        assert!(rig.bone_map.is_empty());
    }
}
