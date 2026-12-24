use crate::model::{
    BatchKind, CellBounds, MarkerPacket, MaterialDescriptor, TerrainTile, WaterSurface,
    WorldInstance, WorldScene,
};
use serde_json::json;
use std::collections::BTreeMap;

pub fn tiny_scene() -> WorldScene {
    let mut buffers = BTreeMap::new();
    buffers.insert("mesh:terrain:0".to_string(), vec![0, 1, 2, 3]);
    buffers.insert("instances:terrain:0".to_string(), vec![0, 0, 0, 0]);
    buffers.insert("mesh:static:0".to_string(), vec![1, 2, 3, 4]);
    buffers.insert("instances:static:0".to_string(), vec![1, 0, 0, 0]);
    buffers.insert("mesh:water:0".to_string(), vec![2, 3, 4, 5]);
    buffers.insert("instances:water:0".to_string(), vec![2, 0, 0, 0]);
    buffers.insert("mesh:marker:0".to_string(), vec![3, 4, 5, 6]);
    buffers.insert("instances:marker:0".to_string(), vec![3, 0, 0, 0]);
    buffers.insert("debug:form_id".to_string(), vec![1, 2, 3, 4]);
    buffers.insert("debug:depth".to_string(), vec![0, 0, 0, 255]);
    buffers.insert("debug:normal".to_string(), vec![127, 127, 255, 255]);
    buffers.insert("debug:material".to_string(), vec![16, 32, 48, 255]);
    buffers.insert("debug:diffuse".to_string(), vec![128, 128, 128, 255]);
    buffers.insert("debug:light".to_string(), vec![255, 255, 255, 255]);

    WorldScene {
        worldspace: "TinyWorld".to_string(),
        bounds: CellBounds::default(),
        instances: vec![
            WorldInstance {
                instance_id: 1,
                kind: BatchKind::Terrain,
                disabled: false,
                form_key: "Tiny.esm:000800".to_string(),
                base_form_key: "Tiny.esm:000800".to_string(),
                signature: "LAND".to_string(),
                source_plugin: "Tiny.esm".to_string(),
                cell: [0, 0],
                model_path: String::new(),
                position: [0.0, 0.0, 0.0],
                rotation_degrees: [0.0, 0.0, 0.0],
                scale: 1.0,
                layer_form_key: None,
                static_collection_parent: None,
            },
            WorldInstance {
                instance_id: 2,
                kind: BatchKind::Static,
                disabled: false,
                form_key: "Tiny.esm:000801".to_string(),
                base_form_key: "Tiny.esm:000100".to_string(),
                signature: "STAT".to_string(),
                source_plugin: "Tiny.esm".to_string(),
                cell: [0, 0],
                model_path: "meshes/tiny/crate.nif".to_string(),
                position: [128.0, 0.0, 0.0],
                rotation_degrees: [0.0, 0.0, 45.0],
                scale: 1.0,
                layer_form_key: None,
                static_collection_parent: None,
            },
            WorldInstance {
                instance_id: 3,
                kind: BatchKind::Water,
                disabled: false,
                form_key: "Tiny.esm:000802".to_string(),
                base_form_key: "Tiny.esm:000200".to_string(),
                signature: "WATR".to_string(),
                source_plugin: "Tiny.esm".to_string(),
                cell: [0, 0],
                model_path: String::new(),
                position: [0.0, 0.0, -16.0],
                rotation_degrees: [0.0, 0.0, 0.0],
                scale: 1.0,
                layer_form_key: None,
                static_collection_parent: None,
            },
            WorldInstance {
                instance_id: 4,
                kind: BatchKind::Marker,
                disabled: false,
                form_key: "Tiny.esm:000803".to_string(),
                base_form_key: "Tiny.esm:000300".to_string(),
                signature: "REFR".to_string(),
                source_plugin: "Tiny.esm".to_string(),
                cell: [0, 0],
                model_path: "marker:xmarker".to_string(),
                position: [0.0, 128.0, 0.0],
                rotation_degrees: [0.0, 0.0, 0.0],
                scale: 1.0,
                layer_form_key: None,
                static_collection_parent: None,
            },
            WorldInstance {
                instance_id: 5,
                kind: BatchKind::Static,
                disabled: true,
                form_key: "Tiny.esm:000804".to_string(),
                base_form_key: "Tiny.esm:000101".to_string(),
                signature: "STAT".to_string(),
                source_plugin: "Tiny.esm".to_string(),
                cell: [0, 0],
                model_path: "meshes/tiny/disabled.nif".to_string(),
                position: [-128.0, 0.0, 0.0],
                rotation_degrees: [0.0, 0.0, 0.0],
                scale: 1.0,
                layer_form_key: Some("Tiny.esm:000900".to_string()),
                static_collection_parent: None,
            },
        ],
        buffers,
        mesh_packets: Vec::new(),
        materials: vec![MaterialDescriptor {
            material_id: "static:default".to_string(),
            shader_model: "spec-gloss".to_string(),
            alpha_mode: "opaque".to_string(),
            diffuse_texture: None,
            normal_texture: None,
            specular_texture: None,
            env_texture: None,
        }],
        terrain_tiles: vec![TerrainTile {
            tile_id: "terrain:0:0".to_string(),
            cell: [0, 0],
            height_buffer: "mesh:terrain:0".to_string(),
            blend_buffer: "instances:terrain:0".to_string(),
            material_layers: vec!["default_land".to_string()],
        }],
        water_surfaces: vec![WaterSurface {
            water_id: "water:0:0".to_string(),
            cell: [0, 0],
            height: -16.0,
            material_id: "water:default".to_string(),
            color_rgba: [0.15, 0.25, 0.33, 0.65],
        }],
        markers: vec![MarkerPacket {
            marker_id: "marker:4".to_string(),
            instance_id: 4,
            marker_type: "xmarker".to_string(),
            position: [0.0, 128.0, 0.0],
        }],
        land: Vec::new(),
        load_report: crate::model::Report::ok(json!({ "worldspace": "TinyWorld" })),
    }
}

/// A procedural landscape plugin over real game assets, for viewer tests and screenshots: rolling LAND with a
/// base texture and blended layers in every quadrant, statics scattered on the ground and a world water level.
pub struct LandscapeFixture<'a> {
    pub worldspace: &'a str,
    /// Record header form version and TES4 HEDR version of the target game.
    pub form_version: u16,
    pub hedr_version: f32,
    pub cells: CellBounds,
    /// TXST diffuse, normal and smooth-spec paths; the first is every quadrant's base, the rest blend over it.
    pub land_textures: &'a [[&'a str; 3]],
    /// MODL paths (relative to `meshes/`) of the scattered statics.
    pub models: &'a [&'a str],
    pub refs_per_cell: usize,
    /// WRLD DNAM default water height; cells carry the Has Water flag and no XCLW.
    pub water_height: f32,
}

/// The fixture terrain height at a world position, on the 8-unit VHGT step so neighbouring cells agree.
pub fn fixture_height(x: f32, y: f32) -> f32 {
    let h = 600.0 * (x / 2900.0).sin() * (y / 3700.0).cos() + 350.0 * ((x + y) / 1700.0).sin() + 150.0;
    (h / 8.0).round() * 8.0
}

/// Opacity of blended layer `layer` (1-based) at a world position.
fn fixture_layer_weight(layer: usize, x: f32, y: f32) -> f32 {
    let w = match layer {
        1 => (250.0 - fixture_height(x, y)) / 300.0,
        _ => (x / (700.0 + 300.0 * layer as f32)).sin() * (y / 900.0).cos() * 1.5,
    };
    w.clamp(0.0, 1.0)
}

type Sub<'a> = (&'a [u8; 4], Vec<u8>);

fn fixture_record(signature: &[u8; 4], form_id: u32, form_version: u16, subrecords: &[Sub]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, data) in subrecords {
        body.extend(*name);
        body.extend((data.len() as u16).to_le_bytes());
        body.extend(data);
    }
    let mut out = signature.to_vec();
    out.extend((body.len() as u32).to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend(form_id.to_le_bytes());
    out.extend([0u8; 4]);
    out.extend(form_version.to_le_bytes());
    out.extend([0u8; 2]);
    out.extend(body);
    out
}

fn fixture_group(label: [u8; 4], group_type: i32, children: Vec<Vec<u8>>) -> Vec<u8> {
    let body = children.concat();
    let mut out = b"GRUP".to_vec();
    out.extend(((24 + body.len()) as u32).to_le_bytes());
    out.extend(label);
    out.extend(group_type.to_le_bytes());
    out.extend([0u8; 8]);
    out.extend(body);
    out
}

fn zstr(text: &str) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    bytes
}

fn f32s(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn fixture_land(f: &LandscapeFixture, form_id: u32, cell: [i32; 2], ltex: &[u32]) -> Vec<u8> {
    use crate::land::{CELL_UNITS, LAND_GRID, QUAD_GRID};
    let step = CELL_UNITS / (LAND_GRID - 1) as f32;
    let world = |row: usize, col: usize| {
        (cell[0] as f32 * CELL_UNITS + col as f32 * step, cell[1] as f32 * CELL_UNITS + row as f32 * step)
    };
    let height = |row: usize, col: usize| {
        let (x, y) = world(row, col);
        fixture_height(x, y)
    };
    // The offset carries the first post; each row starts from the previous row's first post.
    let mut vhgt = (height(0, 0) / 8.0).to_le_bytes().to_vec();
    let mut row_start = height(0, 0);
    for row in 0..LAND_GRID {
        let mut previous = row_start;
        for col in 0..LAND_GRID {
            let h = height(row, col);
            vhgt.push((((h - previous) / 8.0) as i8) as u8);
            previous = h;
            if col == 0 {
                row_start = h;
            }
        }
    }
    vhgt.extend([0u8; 3]);
    let mut subrecords: Vec<Sub> = vec![(b"DATA", vec![0x1F, 0, 0, 0]), (b"VHGT", vhgt)];
    for quadrant in 0..4u8 {
        let row0 = usize::from(quadrant >> 1) * (QUAD_GRID - 1);
        let col0 = usize::from(quadrant & 1) * (QUAD_GRID - 1);
        let header = |texture: u32, layer: i16| [texture.to_le_bytes().to_vec(), vec![quadrant, 0], layer.to_le_bytes().to_vec()].concat();
        subrecords.push((b"BTXT", header(ltex[0], -1)));
        for (index, &texture) in ltex.iter().enumerate().skip(1) {
            let mut vtxt = Vec::new();
            for position in 0..QUAD_GRID * QUAD_GRID {
                let (x, y) = world(row0 + position / QUAD_GRID, col0 + position % QUAD_GRID);
                let weight = fixture_layer_weight(index, x, y);
                if weight > 0.0 {
                    vtxt.extend((position as u16).to_le_bytes());
                    vtxt.extend([0u8, 0]);
                    vtxt.extend(weight.to_le_bytes());
                }
            }
            subrecords.push((b"ATXT", header(texture, (index - 1) as i16)));
            subrecords.push((b"VTXT", vtxt));
        }
    }
    fixture_record(b"LAND", form_id, f.form_version, &subrecords)
}

pub fn landscape_plugin(f: &LandscapeFixture) -> Vec<u8> {
    let fv = f.form_version;
    let hedr = [f32s(&[f.hedr_version]), 0u32.to_le_bytes().to_vec(), 0x800u32.to_le_bytes().to_vec()].concat();
    let header = fixture_record(b"TES4", 0, fv, &[(b"HEDR", hedr)]);
    let txst = f
        .land_textures
        .iter()
        .enumerate()
        .map(|(i, [diffuse, normal, spec])| {
            let mut subs: Vec<Sub> =
                vec![(b"EDID", zstr(&format!("FixtureLandTXST{i}"))), (b"TX00", zstr(diffuse)), (b"TX01", zstr(normal))];
            if !spec.is_empty() {
                subs.push((b"TX07", zstr(spec)));
            }
            fixture_record(b"TXST", 0x900 + i as u32, fv, &subs)
        })
        .collect();
    let ltex_ids: Vec<u32> = (0..f.land_textures.len() as u32).map(|i| 0xA00 + i).collect();
    let ltex = ltex_ids
        .iter()
        .enumerate()
        .map(|(i, &id)| {
            let subs: [Sub; 2] = [(b"EDID", zstr(&format!("FixtureLand{i}"))), (b"TNAM", (0x900 + i as u32).to_le_bytes().to_vec())];
            fixture_record(b"LTEX", id, fv, &subs)
        })
        .collect();
    let stats = f
        .models
        .iter()
        .enumerate()
        .map(|(i, model)| {
            let subs: [Sub; 2] = [(b"EDID", zstr(&format!("FixtureStatic{i}"))), (b"MODL", zstr(model))];
            fixture_record(b"STAT", 0xB00 + i as u32, fv, &subs)
        })
        .collect();

    let world_id = 0xC00u32;
    let mut world_children = Vec::new();
    let mut next_id = 0x1000u32;
    let mut seed = 0x2545_F491u32;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        (seed % 10_000) as f32 / 10_000.0
    };
    let refs_per_cell = if f.models.is_empty() { 0 } else { f.refs_per_cell };
    for y in f.cells.min_y..=f.cells.max_y {
        for x in f.cells.min_x..=f.cells.max_x {
            let (cell_id, land_id) = (next_id, next_id + 1);
            next_id += 2;
            let grid = [x.to_le_bytes(), y.to_le_bytes()].concat();
            let cell_subs: [Sub; 2] = [(b"DATA", vec![0x02, 0]), (b"XCLC", [grid, vec![0; 4]].concat())];
            world_children.push(fixture_record(b"CELL", cell_id, fv, &cell_subs));
            let mut children = vec![fixture_land(f, land_id, [x, y], &ltex_ids)];
            for _ in 0..refs_per_cell {
                let px = (x as f32 + 0.05 + 0.9 * random()) * 4096.0;
                let py = (y as f32 + 0.05 + 0.9 * random()) * 4096.0;
                let model = 0xB00 + ((random() * f.models.len() as f32) as u32).min(f.models.len() as u32 - 1);
                let data = f32s(&[px, py, fixture_height(px, py) - 8.0, 0.0, 0.0, random() * std::f32::consts::TAU]);
                let subs: [Sub; 3] =
                    [(b"NAME", model.to_le_bytes().to_vec()), (b"XSCL", f32s(&[0.8 + 0.5 * random()])), (b"DATA", data)];
                children.push(fixture_record(b"REFR", next_id, fv, &subs));
                next_id += 1;
            }
            let temporary = fixture_group(cell_id.to_le_bytes(), crate::records::TEMPORARY_GROUP, children);
            world_children.push(fixture_group(cell_id.to_le_bytes(), crate::records::CELL_CHILD_GROUP, vec![temporary]));
        }
    }
    let world_subs: [Sub; 2] = [(b"EDID", zstr(f.worldspace)), (b"DNAM", f32s(&[-2048.0, f.water_height]))];
    let world = fixture_record(b"WRLD", world_id, fv, &world_subs);
    let children = fixture_group(world_id.to_le_bytes(), crate::records::WORLD_CHILD_GROUP, world_children);
    let wrld = fixture_group(*b"WRLD", 0, vec![world, children]);
    [header, fixture_group(*b"TXST", 0, txst), fixture_group(*b"LTEX", 0, ltex), fixture_group(*b"STAT", 0, stats), wrld]
        .concat()
}

#[cfg(test)]
mod landscape_tests {
    use super::*;
    use crate::land::LAND_GRID;
    use crate::model::{RenderSettings, SupportedGame, WorldSession};

    #[test]
    fn landscape_fixture_round_trips_through_extraction() {
        let dir = std::env::temp_dir().join(format!("wr_landscape_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Landscape.esm");
        let cells = CellBounds { min_x: 0, min_y: -1, max_x: 1, max_y: 0 };
        let fixture = LandscapeFixture {
            worldspace: "FixtureLandscape",
            form_version: 131,
            hedr_version: 1.0,
            cells,
            land_textures: &[["a_d.dds", "a_n.dds", "a_s.dds"], ["b_d.dds", "b_n.dds", ""]],
            models: &["Rocks\\Rock01.nif"],
            refs_per_cell: 3,
            water_height: 0.0,
        };
        std::fs::write(&path, landscape_plugin(&fixture)).unwrap();
        let session = WorldSession {
            game: SupportedGame::Fo4,
            plugin_paths: vec![path.to_string_lossy().into_owned()],
            data_paths: Vec::new(),
            archive_paths: Vec::new(),
        };
        let scene =
            crate::extract::load_worldspace(&session, "FixtureLandscape", cells, RenderSettings::default()).unwrap();
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(scene.land.len(), 4);
        assert_eq!(scene.water_surfaces.len(), 4, "DNAM water through the Has Water flag");
        assert_eq!(scene.instances.iter().filter(|i| i.model_path == "Rocks\\Rock01.nif").count(), 12);
        let land = scene.land.iter().find(|l| l.cell == [1, 0]).unwrap();
        for (i, h) in land.heights.iter().enumerate() {
            let (row, col) = (i / LAND_GRID, i % LAND_GRID);
            assert_eq!(*h, fixture_height(4096.0 + col as f32 * 128.0, row as f32 * 128.0), "post {row},{col}");
        }
        let base = &land.layers[0];
        assert_eq!(base.opacity, None);
        assert_eq!(base.texture.as_ref().unwrap().specular, "a_s.dds");
        assert!(land.layers.iter().any(|l| l.opacity.as_ref().is_some_and(|o| o.iter().any(|w| *w > 0.0))));
    }
}
