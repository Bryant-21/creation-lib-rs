use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

mod output;
pub mod archive;
pub mod grass;

pub type Affine = [[f64; 4]; 3];
pub const CELL_SIDE: usize = 129;

#[derive(Clone, Deserialize)]
struct Mask {
    source: String,
    weights_file: String,
    #[serde(default)]
    layer_name: String,
}

#[derive(Clone, Deserialize)]
struct HeightGrid {
    file: String,
    encoding: String,
    side: usize,
}

#[derive(Clone, Deserialize)]
struct Component {
    source: String,
    landscape_guid: String,
    size_quads: usize,
    local_to_unreal: Affine,
    heights: HeightGrid,
    #[serde(default)]
    normals: Option<HeightGrid>,
    #[serde(default)]
    grass_heights_file: Option<String>,
    layers: Vec<Mask>,
    grass: Vec<Mask>,
    #[serde(flatten)]
    metadata: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct Export {
    schema: String,
    operation: String,
    payload: Payload,
}

#[derive(Deserialize)]
struct Payload {
    coordinate_space: String,
    height_midpoint: u16,
    height_scale: f64,
    components: Vec<Component>,
    #[serde(default)]
    grass_types: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    layer_infos: BTreeMap<String, serde_json::Value>,
}

struct Tile {
    component: Component,
    directory: PathBuf,
    transform: Affine,
    determinant: f64,
    bounds: [f64; 4],
}

struct Pixels {
    heights: Vec<u16>,
    grass_heights: Vec<u16>,
    layers: BTreeMap<String, Vec<u8>>,
    grass: BTreeMap<String, Vec<u8>>,
}

pub struct Landscape {
    tiles: Vec<Tile>,
    cells: BTreeMap<(i32, i32), Vec<usize>>,
    unreal_to_target: Affine,
    grass_types: BTreeMap<String, serde_json::Value>,
    layer_infos: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug)]
pub struct CellSamples {
    pub heights: Vec<f32>,
    pub grass_heights: Vec<f32>,
    pub layers: BTreeMap<String, Vec<f32>>,
    pub grass: BTreeMap<String, Vec<u8>>,
}

fn checked_file(directory: &Path, name: &str, bytes: usize) -> Result<PathBuf, String> {
    if name.is_empty() || name.contains(['/', '\\', ':']) || matches!(name, "." | "..") {
        return Err(format!("Invalid Unreal landscape payload path: {name}"));
    }
    let path = directory.join(name);
    if std::fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?.len() != bytes as u64 {
        return Err(format!("Unreal landscape payload length mismatch: {}", path.display()));
    }
    Ok(path)
}

fn read_heights(directory: &Path, name: &str, count: usize) -> Result<Vec<u16>, String> {
    let bytes = source_vfs::read(checked_file(directory, name, count * 2)?).map_err(|e| e.to_string())?;
    Ok(bytes.chunks_exact(2).map(|v| u16::from_le_bytes([v[0], v[1]])).collect())
}

pub fn compose(parent: Affine, local: Affine) -> Affine {
    std::array::from_fn(|r| std::array::from_fn(|c| {
        (if c == 3 { parent[r][3] } else { 0.0 }) + (0..3).map(|k| parent[r][k] * local[k][c]).sum::<f64>()
    }))
}

impl Landscape {
    pub fn open(manifests: &[PathBuf], unreal_to_target: Affine) -> Result<Self, String> {
        if unreal_to_target.iter().flatten().any(|v| !v.is_finite()) {
            return Err("Non-finite Unreal world transform".into());
        }
        let mut tiles = Vec::new();
        let mut sources = BTreeSet::new();
        let mut guid = None;
        let mut grass_types = BTreeMap::new();
        let mut layer_infos = BTreeMap::new();
        for manifest in manifests {
            let export: Export = serde_json::from_slice(&source_vfs::read(manifest).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            let payload = export.payload;
            if export.schema != "bethesda-unreal-export-v1" || export.operation != "landscape"
                || payload.coordinate_space != "unreal-world" || payload.height_midpoint != 32768 || payload.height_scale != 1.0 / 128.0 {
                return Err(format!("Unsupported Unreal landscape export: {}", manifest.display()));
            }
            let directory = manifest.parent().ok_or("Landscape manifest has no directory")?;
            for (target, incoming) in [(&mut grass_types, payload.grass_types), (&mut layer_infos, payload.layer_infos)] {
                for (key, value) in incoming {
                    if target.get(&key).is_some_and(|old| old != &value) { return Err(format!("Conflicting landscape definition: {key}")); }
                    target.insert(key, value);
                }
            }
            for component in payload.components {
                if component.source.is_empty() || component.landscape_guid.is_empty() { return Err("Missing landscape component identity".into()); }
                if !sources.insert(component.source.clone()) { return Err(format!("Duplicate landscape component: {}", component.source)); }
                if guid.as_ref().is_some_and(|g| g != &component.landscape_guid) { return Err("Landscape exports belong to different worlds".into()); }
                guid = Some(component.landscape_guid.clone());
                if !(1..=2048).contains(&component.size_quads) { return Err("Invalid Unreal landscape quad count".into()); }
                let side = component.size_quads + 1;
                if component.heights.side != side || component.heights.encoding != "u16le" {
                    return Err("Invalid Unreal landscape grid dimensions or encoding".into());
                }
                checked_file(directory, &component.heights.file, side * side * 2)?;
                if let Some(normals) = &component.normals {
                    if normals.side != side || normals.encoding != "unorm8_xy" { return Err("Invalid landscape normal encoding".into()); }
                    checked_file(directory, &normals.file, side * side * 2)?;
                }
                if let Some(name) = &component.grass_heights_file { checked_file(directory, name, side * side * 2)?; }
                for masks in [&component.layers, &component.grass] {
                    let mut names = BTreeSet::new();
                    for mask in masks {
                        if mask.source.is_empty() || !names.insert(&mask.source) { return Err("Empty or duplicate landscape mask source".into()); }
                        checked_file(directory, &mask.weights_file, side * side)?;
                    }
                }
                let transform = compose(unreal_to_target, component.local_to_unreal);
                let determinant = transform[0][0] * transform[1][1] - transform[0][1] * transform[1][0];
                if transform.iter().flatten().any(|v| !v.is_finite()) || determinant.abs() < 1e-12
                    || transform[0][2] != 0.0 || transform[1][2] != 0.0 || transform[2][2] == 0.0 {
                    return Err("Landscape transform is not a finite heightfield plane".into());
                }
                let mut bounds = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
                for x in [0.0, component.size_quads as f64] {
                    for y in [0.0, component.size_quads as f64] {
                        for r in 0..2 {
                            let value = transform[r][0] * x + transform[r][1] * y + transform[r][3];
                            bounds[r] = bounds[r].min(value);
                            bounds[r + 2] = bounds[r + 2].max(value);
                        }
                    }
                }
                if bounds.iter().any(|v| v.abs() > i32::MAX as f64) { return Err("Landscape exceeds supported world coordinates".into()); }
                tiles.push(Tile { component, directory: directory.into(), transform, determinant, bounds });
            }
        }
        if tiles.is_empty() { return Err("No Unreal landscape components".into()); }
        tiles.sort_by(|a, b| a.component.source.cmp(&b.component.source));
        let mut cells: BTreeMap<(i32, i32), Vec<usize>> = BTreeMap::new();
        for (index, tile) in tiles.iter().enumerate() {
            let min = [0, 1].map(|i| (tile.bounds[i] / 4096.0).floor() as i32);
            let max = [2, 3].map(|i| (tile.bounds[i] / 4096.0).floor() as i32);
            let count = i64::from(max[0] - min[0] + 1) * i64::from(max[1] - min[1] + 1);
            if count > 1_000_000 { return Err("One landscape component covers too many cells".into()); }
            for y in min[1]..=max[1] {
                for x in min[0]..=max[0] { cells.entry((x, y)).or_default().push(index); }
            }
            if cells.len() > 1_000_000 { return Err("Unreal landscape exceeds the BTD4 cell limit".into()); }
        }
        Ok(Self { tiles, cells, unreal_to_target, grass_types, layer_infos })
    }

    pub fn candidate_cells(&self) -> impl Iterator<Item = (i32, i32)> + '_ {
        self.cells.keys().copied()
    }

    pub fn component_count(&self) -> usize { self.tiles.len() }

    pub fn sample_cell(&self, cell_x: i32, cell_y: i32) -> Result<CellSamples, String> {
        let indices = self.cells.get(&(cell_x, cell_y)).ok_or("Cell is outside the Unreal landscape")?;
        let loaded = indices.iter().map(|&i| self.tiles[i].load().map(|p| (&self.tiles[i], p))).collect::<Result<Vec<_>, _>>()?;
        let mut result = CellSamples { heights: Vec::with_capacity(CELL_SIDE * CELL_SIDE), grass_heights: Vec::with_capacity(CELL_SIDE * CELL_SIDE),
            layers: BTreeMap::new(), grass: BTreeMap::new() };
        for (tile, _) in &loaded {
            for mask in &tile.component.layers { result.layers.entry(mask.source.clone()).or_insert_with(|| vec![0.0; CELL_SIDE * CELL_SIDE]); }
            for mask in &tile.component.grass { result.grass.entry(mask.source.clone()).or_insert_with(|| vec![0; 128 * 128]); }
        }
        for y in 0..CELL_SIDE {
            for x in 0..CELL_SIDE {
                let wx = f64::from(cell_x) * 4096.0 + x as f64 * 32.0;
                let wy = f64::from(cell_y) * 4096.0 + y as f64 * 32.0;
                let matches: Vec<_> = loaded.iter().filter_map(|(tile, pixels)| tile.local(wx, wy).map(|local| (*tile, pixels, local))).collect();
                let (tile, pixels, [lx, ly]) = matches.first().copied().ok_or_else(|| format!("Uncovered terrain sample at ({wx},{wy}) in cell ({cell_x},{cell_y})"))?;
                let height = tile.height(&pixels.heights, lx, ly);
                if !height.is_finite() || height.abs() > i32::MAX as f64 { return Err("Landscape height exceeds supported world coordinates".into()); }
                if matches.iter().skip(1).any(|(other, p, [ox, oy])| (other.height(&p.heights, *ox, *oy) - height).abs() > 0.05) {
                    return Err(format!("Inconsistent overlapping landscape heights at ({wx},{wy})"));
                }
                result.heights.push(height as f32);
                result.grass_heights.push(tile.height(&pixels.grass_heights, lx, ly) as f32);
                for mask in &tile.component.layers {
                    let weight = sample(&pixels.layers[&mask.source], tile.component.heights.side, lx, ly) / 255.0;
                    if mask.layer_name == "Visibility" && weight > 0.0 { return Err("BTD4 cannot represent landscape visibility holes".into()); }
                    result.layers.get_mut(&mask.source).unwrap()[y * CELL_SIDE + x] = weight as f32;
                }
            }
        }
        for y in 0..128 {
            for x in 0..128 {
                let wx = f64::from(cell_x) * 4096.0 + (x as f64 + 0.5) * 32.0;
                let wy = f64::from(cell_y) * 4096.0 + (y as f64 + 0.5) * 32.0;
                let (tile, pixels, [lx, ly]) = loaded.iter().find_map(|(tile, pixels)| tile.local(wx, wy).map(|p| (*tile, pixels, p)))
                    .ok_or_else(|| format!("Uncovered grass sample at ({wx},{wy})"))?;
                for mask in &tile.component.grass {
                    result.grass.get_mut(&mask.source).unwrap()[y * 128 + x] = sample(&pixels.grass[&mask.source], tile.component.heights.side, lx, ly).round() as u8;
                }
            }
        }
        Ok(result)
    }
}

impl Tile {
    fn local(&self, x: f64, y: f64) -> Option<[f64; 2]> {
        let (x, y) = (x - self.transform[0][3], y - self.transform[1][3]);
        let lx = (self.transform[1][1] * x - self.transform[0][1] * y) / self.determinant;
        let ly = (self.transform[0][0] * y - self.transform[1][0] * x) / self.determinant;
        let max = self.component.size_quads as f64;
        (lx >= -1e-7 && ly >= -1e-7 && lx <= max + 1e-7 && ly <= max + 1e-7).then(|| [lx.clamp(0.0, max), ly.clamp(0.0, max)])
    }

    fn height(&self, heights: &[u16], x: f64, y: f64) -> f64 {
        self.transform[2][0] * x + self.transform[2][1] * y + self.transform[2][2]
            * (sample(heights, self.component.heights.side, x, y) - 32768.0) / 128.0 + self.transform[2][3]
    }

    fn load(&self) -> Result<Pixels, String> {
        let count = self.component.heights.side.pow(2);
        let heights = read_heights(&self.directory, &self.component.heights.file, count)?;
        let grass_heights = match &self.component.grass_heights_file {
            Some(file) => read_heights(&self.directory, file, count)?,
            None if self.component.grass.is_empty() => heights.clone(),
            None => return Err("Cooked grass masks lack a matching grass height grid".into()),
        };
        let masks = |entries: &[Mask]| entries.iter().map(|m| {
            let path = checked_file(&self.directory, &m.weights_file, count)?;
            Ok((m.source.clone(), source_vfs::read(path).map_err(|e| e.to_string())?))
        }).collect::<Result<BTreeMap<_, _>, String>>();
        Ok(Pixels { heights, grass_heights, layers: masks(&self.component.layers)?, grass: masks(&self.component.grass)? })
    }
}

fn sample<T: Copy + Into<f64>>(data: &[T], side: usize, x: f64, y: f64) -> f64 {
    let (x0, y0) = (x.floor() as usize, y.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(side - 1), (y0 + 1).min(side - 1));
    let (fx, fy) = (x - x0 as f64, y - y0 as f64);
    let at = |x: usize, y: usize| -> f64 { data[y * side + x].into() };
    let south = at(x0, y0) * (1.0 - fx) + at(x1, y0) * fx;
    let north = at(x0, y1) * (1.0 - fx) + at(x1, y1) * fx;
    south * (1.0 - fy) + north * fy
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const IDENTITY: Affine = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]];

    fn fixture(root: &Path, part: usize, seam_error: bool) -> PathBuf {
        let dir = root.join(part.to_string());
        std::fs::create_dir(&dir).unwrap();
        let mut heights = Vec::new();
        let mut mask = Vec::new();
        for y in 0..129 {
            for x in 0..129 {
                let bump = if (part, x, y) == (0, 1, 1) { 100 } else { 0 };
                let error = if seam_error && x == 0 { 5 } else { 0 };
                heights.extend((32768 + (x + part * 128) * 16 + y * 8 + bump + error).to_le_bytes()[..2].iter());
                mask.push(((x + y) % 256) as u8);
            }
        }
        std::fs::write(dir.join("height.bin"), heights).unwrap();
        std::fs::write(dir.join("mask.bin"), mask).unwrap();
        std::fs::write(dir.join("normal.bin"), vec![128u8; 129 * 129 * 2]).unwrap();
        let manifest = dir.join("manifest.json");
        let data = json!({"schema":"bethesda-unreal-export-v1", "operation":"landscape", "payload":{
            "coordinate_space":"unreal-world", "height_midpoint":32768,"height_scale":1.0/128.0,
            "components":[{"source":format!("tile{part}"), "landscape_guid":"same-world", "size_quads":128,
                "local_to_unreal":[[32,0,0,part*4096],[0,32,0,0],[0,0,128,0]],
                "heights":{"file":"height.bin","encoding":"u16le","side":129}, "grass_heights_file":"height.bin",
                "normals":{"file":"normal.bin","encoding":"unorm8_xy","side":129},
                "cached_local_box":{"Min":{"X":0,"Y":0,"Z":0},"Max":{"X":128,"Y":128,"Z":24},"IsValid":1},
                "section_base":[part*128,0],"material_instances":[],
                "layer_uv_origin":[part*128,0],"layer_uv_scale":[1,1],"local_to_unreal_no_scaling":[[1,0,0],[0,1,0],[0,0,1]],
                "primitive_bounds_center_unreal":[part*4096+2048,2048,1536],
                "layers":[{"source":"soil","layer_name":"Soil","weights_file":"mask.bin"}],
                "grass":[{"source":"grass","weights_file":"mask.bin"}]}]}});
        std::fs::write(&manifest, serde_json::to_vec(&data).unwrap()).unwrap();
        manifest
    }

    #[test]
    fn preserves_dense_heights_and_reflected_grass_masks() {
        let root = tempfile::tempdir().unwrap();
        let path = fixture(root.path(), 0, false);
        let landscape = Landscape::open(&[path.clone()], IDENTITY).unwrap();
        let cell = landscape.sample_cell(0, 0).unwrap();
        assert_eq!(cell.heights[130], 124.0, "detail between native LAND anchors must survive");
        assert_eq!(cell.heights[128 * 129 + 128], 3072.0);
        assert_eq!(cell.grass_heights, cell.heights);
        assert_eq!(cell.grass["grass"][0], 1);
        assert!((cell.layers["soil"][130] - 2.0 / 255.0).abs() < 1e-7);
        let flip = [[1.0, 0.0, 0.0, 0.0], [0.0, -1.0, 0.0, 4096.0], [0.0, 0.0, 1.0, 0.0]];
        let mirrored = Landscape::open(&[path], flip).unwrap().sample_cell(0, 0).unwrap();
        assert_eq!(mirrored.heights[0], 1024.0);
        assert_eq!(mirrored.grass["grass"][0], 128);
        assert!(landscape.sample_cell(1, 0).unwrap_err().contains("Uncovered terrain sample"));
    }

    #[test]
    fn validates_shared_edges_and_payloads() {
        let root = tempfile::tempdir().unwrap();
        let a = fixture(root.path(), 0, false);
        let b = fixture(root.path(), 1, false);
        let landscape = Landscape::open(&[a.clone(), b.clone()], IDENTITY).unwrap();
        let west = landscape.sample_cell(0, 0).unwrap();
        let east = landscape.sample_cell(1, 0).unwrap();
        for y in 0..129 { assert_eq!(west.heights[y * 129 + 128], east.heights[y * 129]); }
        let mut bytes = source_vfs::read(root.path().join("1/height.bin")).unwrap();
        bytes[0] += 5;
        std::fs::write(root.path().join("1/height.bin"), bytes).unwrap();
        assert!(landscape.sample_cell(1, 0).unwrap_err().contains("Inconsistent overlapping"));
        assert!(Landscape::open(&[a.clone(), a.clone()], IDENTITY).err().unwrap().contains("Duplicate"));
        let mut payload: serde_json::Value = serde_json::from_slice(&source_vfs::read(&a).unwrap()).unwrap();
        payload["payload"]["components"][0]["heights"]["file"] = json!("../height.bin");
        std::fs::write(&a, serde_json::to_vec(&payload).unwrap()).unwrap();
        assert!(Landscape::open(&[a], IDENTITY).err().unwrap().contains("payload path"));
    }

    #[test]
    fn grass_transport_shards_shared_models_and_binds_unique_records() {
        let root = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..2).map(|part| {
            let path = fixture(root.path(), part, false);
            let mut export: serde_json::Value = serde_json::from_slice(&source_vfs::read(&path).unwrap()).unwrap();
            export["payload"]["grass_types"] = json!({"grass":{"Properties":{"GrassVarieties":[{
                "GrassMesh":{"ObjectPath":"/Game/Grass.Mesh"},"GrassDensity":{"bCooked":true,"Value":600},
                "PlacementJitter":0,"RandomRotation":false,"AlignToSurface":false}]}}});
            export["payload"]["components"][0]["grass_placement"] = json!({
                "component_name":format!("LandscapeComponent_{part}"),"proxy_root_draw_scale":{"X":32,"Y":32,"Z":128},
                "landscape_section_offset":{"X":0,"Y":0},"proxy_root_to_unreal_no_scaling":IDENTITY});
            std::fs::write(&path, serde_json::to_vec(&export).unwrap()).unwrap();
            std::fs::write(path.parent().unwrap().join("mask.bin"), vec![255;129*129]).unwrap();
            path
        }).collect();
        let frame = [[1.0,0.0,0.0,0.0],[0.0,-1.0,0.0,4096.0],[0.0,0.0,1.0,0.0]];
        let landscape = Landscape::open(&paths, frame).unwrap();
        let geometry = root.path().join("Terrain/Fixture.btd4");
        landscape.write_geometry(&[(0,0),(1,0)], &geometry, "Fixture", &["Fixture.esm".into()]).unwrap();
        let bindings = [grass::MeshBinding { grass_type:"grass".into(),variety_index:0,model:"B21_ImperialCity/grass.nif".into(),mesh_scale:[1.0,-1.0,1.0] }];
        landscape.write_companion_with_grass(&geometry, &json!({}), &bindings).unwrap();
        let index = archive::Index::open(&geometry).unwrap();
        assert_eq!(index.metadata["grass_placement_complete"], true);
        let models = index.metadata["grass_models"].as_object().unwrap();
        assert_eq!(models.len(),3);
        let mut totals = BTreeMap::<String,usize>::new();
        let mut positions = BTreeSet::new();
        for (i, entry) in index.components.iter().enumerate() {
            let component = index.component(i).unwrap();
            let bytes = source_vfs::read(geometry.parent().unwrap().join(&entry.file)).unwrap();
            let data_start = u64::from_le_bytes(bytes[96..104].try_into().unwrap()) as usize;
            for set in component.metadata["grass_instances"].as_array().unwrap() {
                let descriptor = &set["transforms"];
                let offset = descriptor["offset"].as_u64().unwrap() as usize + data_start;
                let count = descriptor["count"].as_u64().unwrap() as usize;
                let key = set["binding"].as_str().unwrap();
                assert!(models.contains_key(key));
                *totals.entry(key.into()).or_default() += count;
                for transform in bytes[offset..offset + count*48].chunks_exact(48) {
                    let m: Vec<_> = transform.chunks_exact(4).map(|v| f32::from_le_bytes(v.try_into().unwrap())).collect();
                    assert_eq!([m[0],m[5],m[10]],[1.0,1.0,1.0], "mesh reflection must be removed from each instance");
                    assert!((0.0..8192.0).contains(&m[3]) && (0.0..4096.0).contains(&m[7]));
                    assert!(positions.insert((m[3].to_bits(),m[7].to_bits())), "component boundary duplicated an instance");
                }
            }
        }
        assert_eq!(totals.values().sum::<usize>(),20402);
        assert!(totals.values().all(|&count| count <= 8191));
        let mut forms = json!({});
        for (i,key) in models.keys().enumerate() { forms[key] = json!({"plugin":"Fixture.esm","object_id":2048+i}); }
        index.bind_grass_forms(&geometry,&forms).unwrap();
        let bound = archive::Index::open(&geometry).unwrap();
        assert_eq!(bound.metadata["grass_forms"], forms);
        assert!(index.bind_grass_forms(&geometry,&json!({})).is_err());
        for value in forms.as_object_mut().unwrap().values_mut() { value["object_id"] = json!(2048); }
        assert!(index.bind_grass_forms(&geometry,&forms).unwrap_err().contains("distinct"));
        assert_eq!(archive::Index::open(&geometry).unwrap().metadata, bound.metadata);
        assert!(landscape.write_companion_with_grass(&geometry,&json!({}),&[]).unwrap_err().contains("Missing converted grass model"));
        let mut empty = landscape;
        empty.grass_types.get_mut("grass").unwrap()["Properties"]["GrassVarieties"][0]["GrassMesh"] = serde_json::Value::Null;
        empty.write_companion_with_grass(&geometry,&json!({}),&[]).unwrap();
        let index = archive::Index::open(&geometry).unwrap();
        assert_eq!(index.metadata["grass_placement_complete"],true);
        assert_eq!(index.metadata["grass_models"],json!({}));
        index.bind_grass_forms(&geometry,&json!({})).unwrap();
    }

    #[test]
    fn grass_transforms_must_survive_engine_half_precision() {
        let mut transform = [1.0,0.0,0.0,100000.0, 0.0,-2.0,0.0,-100000.0, 0.0,0.0,3.0,10.0];
        assert!(output::validate_grass_instance(&transform).is_ok());
        transform[0] = 1e-9;
        assert!(output::validate_grass_instance(&transform).unwrap_err().contains("collapses"));
        transform = [1.0,1.0,0.0,0.0, 1.0,1.0001,0.0,0.0, 0.0,0.0,1.0,0.0];
        assert!(output::validate_grass_instance(&transform).unwrap_err().contains("collapses"));
        transform[5] = 1.0009765625;
        assert!(output::validate_grass_instance(&transform).is_ok());
        transform[11] = 65505.0;
        assert!(output::validate_grass_instance(&transform).unwrap_err().contains("range"));
        transform[11] = f32::NAN;
        assert!(output::validate_grass_instance(&transform).is_err());
    }

    #[test]
    fn geometry_and_component_transport_preserve_source_grids() {
        let root = tempfile::tempdir().unwrap();
        let manifest = fixture(root.path(), 0, false);
        let landscape = Landscape::open(&[manifest], IDENTITY).unwrap();
        let geometry_path = root.path().join("Terrain/Fixture.btd4");
        let report = landscape.write_geometry(&[(0, 0)], &geometry_path, "Fixture", &["Fixture.esm".into()]).unwrap();
        assert!(report.is_valid());
        assert!(report.max_coarse_deviation > 90.0);
        let read = crate::btd4::Btd4Reader::open(&geometry_path).unwrap();
        let cell = landscape.sample_cell(0, 0).unwrap();
        for (&source, encoded) in cell.heights.iter().zip(read.cell(0, 0).unwrap().heights.unwrap()) {
            let decoded = read.header().height_min + f32::from(encoded) * read.header().height_scale;
            assert!((decoded - source).abs() <= read.header().height_scale * 0.51 + 0.001);
        }
        let companion = landscape.write_companion(&geometry_path, &json!({"status":"test"})).unwrap();
        let bytes = source_vfs::read(companion).unwrap();
        assert_eq!(&bytes[..8], b"UTRN\x01\0\0\0");
        assert_eq!(u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize, bytes.len());
        let meta: serde_json::Value = serde_json::from_slice(&bytes[88..]).unwrap();
        let component_path = geometry_path.parent().unwrap().join(meta["components"][0]["file"].as_str().unwrap());
        let component = source_vfs::read(component_path).unwrap();
        assert_eq!(&bytes[16..48], &component[16..48]);
        let data_start = u64::from_le_bytes(component[96..104].try_into().unwrap()) as usize;
        let component_meta: serde_json::Value = serde_json::from_slice(&component[112..data_start]).unwrap();
        let heights = &component_meta["grids"]["heights"];
        assert_eq!(heights, &component_meta["grids"]["grass_heights"]);
        let length = heights["length"].as_u64().unwrap() as usize;
        assert_eq!(&component[data_start..data_start + length], &source_vfs::read(root.path().join("0/height.bin")).unwrap());
        assert!(landscape.write_geometry(&[(0, 0), (1, 0)], &root.path().join("bad.btd4"), "Fixture", &["Fixture.esm".into()]).is_err());
        assert!(!root.path().join("bad.btd4").exists());
    }
}
