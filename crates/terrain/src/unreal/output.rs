use super::*;
use crate::btd4::{self, Btd4Header, Btd4Writer, CellChannels};
use crate::btd4_verify::{Btd4VerifyReport, verify_btd4};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Read;

const MAX_META: usize = 2 << 20;
const MAX_COMPONENT: usize = 256 << 20;

pub(super) fn validate_grass_instance(transform: &[f32; 12]) -> Result<(), String> {
    if transform.iter().enumerate().any(|(i, v)| !v.is_finite() || (i != 3 && i != 7 && v.abs() > 65504.0)) {
        return Err("Grass basis or height exceeds FO4 half-precision instance range".into());
    }
    let m: [[f64; 3]; 3] = std::array::from_fn(|r| std::array::from_fn(|c| {
        let value = transform[r * 4 + c];
        let exponent = ((value.to_bits() >> 23) & 255) as i32 - 127;
        let step = 2.0f64.powi((exponent - 10).max(-24));
        (f64::from(value) / step).round_ties_even() * step
    }));
    let determinant = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    if determinant == 0.0 { return Err("Grass basis collapses in FO4 half-precision instances".into()); }
    Ok(())
}

pub(super) fn hash_file(path: &Path) -> Result<[u8; 32], String> {
    let mut file = source_vfs::open(path).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    let mut bytes = [0; 65536];
    loop {
        let count = file.read(&mut bytes).map_err(|e| e.to_string())?;
        if count == 0 { break; }
        hash.update(&bytes[..count]);
    }
    Ok(hash.finalize().into())
}

fn hex(bytes: &[u8]) -> String { bytes.iter().map(|v| format!("{v:02x}")).collect() }

pub(super) fn envelope(meta: Value, data: Option<Vec<u8>>, geometry: [u8; 32]) -> Result<Vec<u8>, String> {
    let meta = serde_json::to_vec(&meta).map_err(|e| e.to_string())?;
    if meta.len() > MAX_META { return Err("Unreal terrain metadata exceeds 2 MiB".into()); }
    let chunks: Vec<_> = [(b"META", Some(meta)), (b"DATA", data)].into_iter().filter_map(|(tag, data)| data.map(|d| (tag, d))).collect();
    let start = 64 + chunks.len() * 24;
    let size = start + chunks.iter().map(|(_, bytes)| bytes.len()).sum::<usize>();
    if size > MAX_COMPONENT { return Err("Unreal terrain component exceeds 256 MiB".into()); }
    let mut result = Vec::with_capacity(size);
    result.extend_from_slice(b"UTRN");
    result.extend_from_slice(&1u16.to_le_bytes());
    result.extend_from_slice(&0u16.to_le_bytes());
    result.extend_from_slice(&(size as u64).to_le_bytes());
    result.extend_from_slice(&geometry);
    result.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
    result.extend_from_slice(&[0; 12]);
    let mut offset = start;
    for (tag, bytes) in &chunks {
        result.extend_from_slice(*tag);
        result.extend_from_slice(&0u32.to_le_bytes());
        result.extend_from_slice(&(offset as u64).to_le_bytes());
        result.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        offset += bytes.len();
    }
    for (_, bytes) in chunks { result.extend_from_slice(&bytes); }
    Ok(result)
}

impl Landscape {
    pub fn write_geometry(&self, cells: &[(i32, i32)], path: &Path, worldspace: &str, plugins: &[String]) -> Result<Btd4VerifyReport, String> {
        if cells.is_empty() || cells.len() > 1_000_000 || cells.iter().copied().collect::<BTreeSet<_>>().len() != cells.len() {
            return Err("Unreal terrain output requires unique, nonempty cells".into());
        }
        let (mut minimum, mut maximum) = (f64::INFINITY, f64::NEG_INFINITY);
        for tile in &self.tiles {
            let side = tile.component.heights.side;
            let heights = read_heights(&tile.directory, &tile.component.heights.file, side * side)?;
            for (i, &height) in heights.iter().enumerate() {
                let z = tile.transform[2][0] * (i % side) as f64 + tile.transform[2][1] * (i / side) as f64
                    + tile.transform[2][2] * (f64::from(height) - 32768.0) / 128.0 + tile.transform[2][3];
                minimum = minimum.min(z);
                maximum = maximum.max(z);
            }
        }
        let height_min = minimum as f32;
        let height_scale = (((maximum as f32 - height_min) / 65535.0) * (1.0 + f32::EPSILON)).max(1.0 / 65535.0);
        let header = Btd4Header {
            density: 128, height_min, height_scale, worldspace_editor_id: worldspace.into(), plugin_names: plugins.to_vec(),
            cell_min_x: cells.iter().map(|p| p.0).min().unwrap(), cell_min_y: cells.iter().map(|p| p.1).min().unwrap(),
            cell_max_x: cells.iter().map(|p| p.0).max().unwrap(), cell_max_y: cells.iter().map(|p| p.1).max().unwrap(),
        };
        let mut writer = Btd4Writer::with_external_geometry(header, &btd4::spill_path_for(path))?;
        for &(x, y) in cells {
            let cell = self.sample_cell(x, y)?;
            let heights = cell.heights.into_iter().map(|h| ((h - height_min) / height_scale).round().clamp(0.0, 65535.0) as u16).collect();
            writer.add_cell(x, y, CellChannels { heights: Some(heights), raw_terrain: None, alphas: None, layers: None,
                gcvr: None, colors: None, grass_points: None })?;
        }
        writer.finish(path)?;
        let report = verify_btd4(path, &Default::default())?;
        if !report.is_valid() { return Err(format!("Converted Unreal terrain failed verification: {:?}", report.errors)); }
        Ok(report)
    }

    pub fn write_companion(&self, geometry_path: &Path, material_recipes: &Value) -> Result<PathBuf, String> {
        self.write_companion_inner(geometry_path, material_recipes, None)
    }

    pub fn write_companion_with_grass(&self, geometry_path: &Path, material_recipes: &Value, bindings: &[grass::MeshBinding]) -> Result<PathBuf, String> {
        self.write_companion_inner(geometry_path, material_recipes, Some(bindings))
    }

    fn write_companion_inner(&self, geometry_path: &Path, material_recipes: &Value, bindings: Option<&[grass::MeshBinding]>) -> Result<PathBuf, String> {
        grass::validate_bindings(bindings.unwrap_or_default())?;
        if self.tiles.len() > 4096 { return Err("Unreal terrain world index exceeds 4096 components".into()); }
        let geometry = btd4::Btd4Reader::open(geometry_path)?;
        if !geometry.external_geometry() { return Err("Unreal companion requires external BTD4 geometry".into()); }
        let worldspace = &geometry.header().worldspace_editor_id;
        if worldspace.is_empty() || worldspace.contains(['/', '\\', ':']) || matches!(worldspace.as_str(), "." | "..") {
            return Err("Invalid terrain worldspace path".into());
        }
        let directory = geometry_path.parent().ok_or("Terrain geometry has no directory")?;
        let component_dir = directory.join(worldspace);
        std::fs::create_dir_all(&component_dir).map_err(|e| e.to_string())?;
        let digest = hash_file(geometry_path)?;
        let mut components = Vec::new();
        let mut grass_counts = BTreeMap::<(String, i32, i32), usize>::new();
        let mut grass_models = BTreeMap::<String, String>::new();
        for tile in &self.tiles {
            let component = &tile.component;
            let side = component.heights.side;
            let normals = component.normals.as_ref().ok_or("Terrain companion requires source heightmap normals")?;
            let mut data = Vec::new();
            let mut grid = |name: &str, encoding: &str, bytes: usize| -> Result<Value, String> {
                let file = checked_file(&tile.directory, name, bytes)?;
                let offset = data.len();
                if offset + bytes > MAX_COMPONENT - MAX_META - 112 { return Err("Unreal terrain component payload exceeds size limit".into()); }
                data.extend(source_vfs::read(file).map_err(|e| e.to_string())?);
                Ok(json!({"offset":offset,"length":bytes,"side":side,"encoding":encoding}))
            };
            let heights = grid(&component.heights.file, "u16le", side * side * 2)?;
            let normals = grid(&normals.file, "unorm8_xy", side * side * 2)?;
            let grass_heights = match &component.grass_heights_file {
                Some(file) if file == &component.heights.file => heights.clone(),
                Some(file) => grid(file, "u16le", side * side * 2)?,
                None if component.grass.is_empty() => Value::Null,
                None => return Err("Cooked grass lacks a matching height grid".into()),
            };
            let mut masks = |entries: &[Mask]| -> Result<Vec<Value>, String> {
                entries.iter().map(|mask| {
                    let mut descriptor = grid(&mask.weights_file, "unorm8", side * side)?;
                    descriptor["source"] = json!(mask.source);
                    descriptor["layer_name"] = json!(mask.layer_name);
                    Ok(descriptor)
                }).collect()
            };
            let layers = masks(&component.layers)?;
            let grass = masks(&component.grass)?;
            let mut instances = Vec::new();
            let mut instance_count = 0usize;
            if let Some(bindings) = bindings {
                let pixels = tile.load()?;
                let source_component = json!({"size_quads":component.size_quads,"section_base":component.metadata.get("section_base"),
                    "grass_placement":component.metadata.get("grass_placement")});
                for mask in &component.grass {
                    let definition = self.grass_types.get(&mask.source).ok_or("Missing grass definition")?;
                    let varieties = match definition["Properties"].get("GrassVarieties") {
                        None => &[][..],
                        Some(value) => value.as_array().ok_or("Invalid grass varieties")?.as_slice(),
                    };
                    let placed = grass::generate(grass::GrassGrid { component:&source_component, heights:&pixels.grass_heights, weights:&pixels.grass[&mask.source] }, &mask.source, varieties)?;
                    for (variety_index, transforms) in placed.into_iter().enumerate() {
                        if transforms.is_empty() { continue; }
                        let binding = bindings.iter().find(|b| b.grass_type == mask.source && b.variety_index == variety_index)
                            .ok_or_else(|| format!("Missing converted grass model: {} variety {variety_index}", mask.source))?;
                        let model_key = binding.model.to_ascii_lowercase();
                        let mut batch_names = BTreeMap::<usize,String>::new();
                        let mut batches = BTreeMap::<String, Vec<[f32; 12]>>::new();
                        for source in transforms {
                            let target = compose(self.unreal_to_target, source);
                            let packed = std::array::from_fn(|i| {
                                let (r,c) = (i / 4, i % 4);
                                (target[r][c] / if c == 3 { 1.0 } else { f64::from(binding.mesh_scale[c]) }) as f32
                            });
                            if packed.iter().any(|v| !v.is_finite()) { return Err("Grass transform overflows target coordinates".into()); }
                            let cell = [3,7].map(|i| (f64::from(packed[i]) / 4096.0).floor() as i32);
                            if !geometry.contains_cell(cell[0], cell[1]) { continue; }
                            validate_grass_instance(&packed)?;
                            instance_count += 1;
                            if instance_count > 1 << 20 { return Err("Terrain component exceeds one million grass instances".into()); }
                            let count = grass_counts.entry((model_key.clone(), cell[0] / 12, cell[1] / 12)).or_default();
                            // Each FO4 grass shape has room for 8,191 instances across its 12-by-12-cell group.
                            let identity = batch_names.entry(*count / 8191).or_insert_with(|| format!("{:x}", Sha256::digest(format!("{model_key}#{}", *count / 8191)))).clone();
                            *count += 1;
                            grass_models.insert(identity.clone(), binding.model.clone());
                            if grass_models.len() > 8192 { return Err("Terrain grass exceeds 8192 generated model batches".into()); }
                            batches.entry(identity).or_default().push(packed);
                        }
                        for (binding, transforms) in batches {
                            if instances.len() == 256 { return Err("Terrain component exceeds 256 grass batches".into()); }
                            let offset = data.len();
                            let length = transforms.len() * 48;
                            if offset + length > MAX_COMPONENT - MAX_META - 112 { return Err("Grass transforms exceed terrain payload limit".into()); }
                            for transform in &transforms { for value in transform { data.extend_from_slice(&value.to_le_bytes()); } }
                            let variety = &varieties[variety_index];
                            instances.push(json!({"grass_type":mask.source,"variety_index":variety_index,"binding":binding,
                                "mesh":variety["GrassMesh"],"override_materials":variety.get("OverrideMaterials").cloned().unwrap_or_else(|| json!([])),
                                "transforms":{"encoding":"affine3x4_f32le","offset":offset,"length":length,"count":transforms.len()}}));
                        }
                    }
                }
            }
            let cached_box = component.metadata.get("cached_local_box").ok_or("Terrain lacks primitive bounds")?;
            let material_instances = component.metadata.get("material_instances").ok_or("Terrain lacks material bindings")?;
            let meta = json!({"schema":"bethesda-unreal-terrain-component-v1","source":component.source,
                "landscape_guid":component.landscape_guid,"size_quads":component.size_quads,
                "local_to_unreal":component.local_to_unreal,"local_to_target":tile.transform,
                "section_base":component.metadata.get("section_base").ok_or("Terrain lacks original layer grid origin")?,
                "layer_uv_origin":component.metadata.get("layer_uv_origin").ok_or("Terrain lacks original layer UV origin")?,
                "layer_uv_scale":component.metadata.get("layer_uv_scale").ok_or("Terrain lacks original layer UV scale")?,
                "local_to_unreal_no_scaling":component.metadata.get("local_to_unreal_no_scaling").ok_or("Terrain lacks source normal frame")?,
                "primitive_bounds_center_unreal":component.metadata.get("primitive_bounds_center_unreal").ok_or("Terrain lacks primitive center")?,
                "grass_placement":component.metadata.get("grass_placement"),
                "cached_local_box":cached_box,"material_instances":material_instances,"grass_instances":instances,
                "grids":{"heights":heights,"normals":normals,"grass_heights":grass_heights,"layers":layers,"grass":grass}});
            let bytes = envelope(meta, Some(data), digest)?;
            let hash = hex(&Sha256::digest(&bytes));
            let relative = format!("{worldspace}/terrain_{hash}.uterrain");
            std::fs::write(directory.join(&relative), bytes).map_err(|e| e.to_string())?;
            components.push(json!({"source":component.source,"file":relative,"sha256":hash,"bounds":tile.bounds}));
        }
        let meta = json!({"schema":"bethesda-unreal-terrain-index-v1","worldspace":worldspace,
            "unreal_to_target":self.unreal_to_target,"components":components,"material_recipes":material_recipes,
            "grass_types":self.grass_types,"layer_infos":self.layer_infos,"grass_models":grass_models,"grass_placement_complete":bindings.is_some()});
        let path = geometry_path.with_extension("uterrain");
        std::fs::write(&path, envelope(meta, None, digest)?).map_err(|e| e.to_string())?;
        Ok(path)
    }
}
