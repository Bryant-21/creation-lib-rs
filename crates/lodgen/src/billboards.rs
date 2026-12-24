use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BillboardManifest {
    pub atlas: String,
    pub atlas_normal: String,
    pub atlas_w: u32,
    pub atlas_h: u32,
    pub entries: Vec<BillboardEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BillboardEntry {
    pub model: String,
    pub index: i32,
    pub width: f32,
    pub height: f32,
    pub shift_z: f32,
    pub uv_min_x: f32,
    pub uv_max_x: f32,
    pub uv_min_y: f32,
    pub uv_max_y: f32,
}

impl BillboardManifest {
    pub fn load(path: &Path) -> anyhow::Result<BillboardManifest> {
        let file = source_vfs::open(path).map_err(|error| anyhow::anyhow!("cannot open manifest {path:?}: {error}"))?;
        serde_json::from_reader(std::io::BufReader::new(file)).map_err(|error| anyhow::anyhow!("cannot parse manifest {path:?}: {error}"))
    }

    pub fn by_model(&self, model: &str) -> Option<&BillboardEntry> {
        let query = model.to_lowercase();
        self.entries.iter().find(|e| e.model.to_lowercase() == query).or_else(|| {
            self.entries.iter().find(|e| {
                let lowered = e.model.to_lowercase();
                let file = lowered.rsplit(['/', '\\']).next().unwrap_or_default();
                let stem = file.split('.').next().unwrap_or_default();
                stem.contains(query.as_str()) || query.contains(stem)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAR_HARBOR: &str = "{\r\n  \"atlas\": \"Textures\\\\Terrain\\\\LODGen\\\\DLC03FarHarbor\\\\DLC03FarHarborTreeLod.dds\",\r\n  \"atlas_h\": 512,\r\n  \"atlas_normal\": \"Textures\\\\Terrain\\\\LODGen\\\\DLC03FarHarbor\\\\DLC03FarHarborTreeLod_n.dds\",\r\n  \"atlas_w\": 1024,\r\n  \"entries\": [\r\n    {\r\n      \"height\": 512.0,\r\n      \"index\": 0,\r\n      \"model\": \"meshes/trees/pinetree01_lod.nif\",\r\n      \"shift_z\": 8.0,\r\n      \"uv_max_x\": 0.5,\r\n      \"uv_max_y\": 1.0,\r\n      \"uv_min_x\": 0.0,\r\n      \"uv_min_y\": 0.0,\r\n      \"width\": 150.0\r\n    },\r\n    {\r\n      \"height\": 600.0,\r\n      \"index\": 1,\r\n      \"model\": \"meshes/trees/oaktree02_lod.nif\",\r\n      \"shift_z\": 0.0,\r\n      \"uv_max_x\": 1.0,\r\n      \"uv_max_y\": 1.0,\r\n      \"uv_min_x\": 0.5,\r\n      \"uv_min_y\": 0.0,\r\n      \"width\": 200.0\r\n    }\r\n  ]\r\n}";

    #[test]
    fn manifest_file_loads_and_looks_up_species() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("DLC03FarHarbor_billboard_manifest.json");
        std::fs::write(&path, FAR_HARBOR).unwrap();
        let manifest = BillboardManifest::load(&path).unwrap();
        assert_eq!(manifest.atlas_w, 1024);
        assert_eq!(manifest.entries.len(), 2);
        assert_eq!(manifest.by_model("pinetree01").unwrap().index, 0);
        assert_eq!(manifest.by_model("PINETREE01").unwrap().index, 0);
        assert_eq!(manifest.by_model("meshes/trees/oaktree02_lod.nif").unwrap().index, 1);
        assert_eq!(manifest.by_model("").unwrap().index, 0);
        assert!(manifest.by_model("birch").is_none());
    }
}
