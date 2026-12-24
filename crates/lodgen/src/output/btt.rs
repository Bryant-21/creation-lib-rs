use std::collections::BTreeMap;
use std::path::Path;

pub struct LstEntry {
    pub index: i32,
    pub width: f32,
    pub height: f32,
    pub uv_min_x: f32,
    pub uv_max_x: f32,
    pub uv_min_y: f32,
    pub uv_max_y: f32,
}

pub(crate) struct TreeRecord {
    pub pos: [f32; 3],
    pub rotation: f32,
    pub scale: f32,
    pub form_id: u32,
}

fn write_file(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)?;
    Ok(())
}

pub(crate) fn encode_btt(blocks: &BTreeMap<i32, Vec<TreeRecord>>) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + blocks.values().map(|r| 8 + 32 * r.len()).sum::<usize>());
    out.extend((blocks.len() as i32).to_le_bytes());
    for (index, records) in blocks {
        out.extend(index.to_le_bytes());
        out.extend((records.len() as i32).to_le_bytes());
        for r in records {
            for f in [r.pos[0], r.pos[1], r.pos[2], r.rotation, r.scale] {
                out.extend(f.to_le_bytes());
            }
            out.extend(r.form_id.to_le_bytes());
            out.extend([0u8; 8]);
        }
    }
    out
}

pub(crate) fn write_btt(path: &Path, blocks: &BTreeMap<i32, Vec<TreeRecord>>) -> anyhow::Result<()> {
    write_file(path, &encode_btt(blocks))
}

fn encode_tree_list(entries: &[LstEntry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 32 * entries.len());
    out.extend((entries.len() as i32).to_le_bytes());
    for e in entries {
        out.extend(e.index.to_le_bytes());
        for f in [e.width, e.height, e.uv_min_x, e.uv_min_y, e.uv_max_x, e.uv_max_y] {
            out.extend(f.to_le_bytes());
        }
        out.extend([0u8; 4]);
    }
    out
}

pub fn write_tree_list(path: &Path, entries: &[LstEntry]) -> anyhow::Result<()> {
    write_file(path, &encode_tree_list(entries))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn hex(bytes: &[u8]) -> String {
        bytes
            .chunks(4)
            .map(|c| c.iter().map(|b| format!("{b:02x}")).collect::<String>())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn btt_known_answer() {
        let record = TreeRecord { pos: [1.0, 2.0, 3.0], rotation: 0.25, scale: 1.5, form_id: 0x0A00_1234 };
        let blocks = BTreeMap::from([(7, vec![record])]);
        assert_eq!(
            hex(&encode_btt(&blocks)),
            "01000000 07000000 01000000 0000803f 00000040 00004040 0000803e 0000c03f 3412000a 00000000 00000000"
        );
    }

    #[test]
    fn lst_known_answers() {
        let entry = LstEntry { index: 5, width: 100.0, height: 256.0, uv_min_x: 0.0, uv_max_x: 0.5, uv_min_y: 0.0, uv_max_y: 0.25 };
        assert_eq!(
            hex(&encode_tree_list(&[entry])),
            "01000000 05000000 0000c842 00008043 00000000 00000000 0000003f 0000803e 00000000"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Meshes/Terrain/W/Trees/W.lst");
        write_tree_list(&path, &[]).unwrap();
        assert_eq!(source_vfs::read(&path).unwrap(), [0u8; 4]);
    }
}
