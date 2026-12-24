//! The world model every LOD stage consumes, and the plugin reader that fills it.

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

#[cfg(feature = "real-esp")]
mod object_lod_overlay;
#[cfg(feature = "real-esp")]
mod reader;
#[cfg(not(feature = "real-esp"))]
mod stub;

#[cfg(feature = "real-esp")]
pub use object_lod_overlay::persisted_path as persisted_object_lod_overlay;
#[cfg(feature = "real-esp")]
pub use reader::load_order::{LoadOrderPlugins, LoadOrderWorld, MergedWorld};
#[cfg(feature = "real-esp")]
pub use reader::{
    EspHandle, LOD_RECORD_GROUPS, decode_distant_lod, decode_refr_data, decode_refr_scale, decode_vclr, decode_vhgt_heights,
    decode_vtxt_alpha, discover_worldspaces, enumerate_worldspace, lod_eligible_worldspaces, plugin_contains_wrld,
    scan_for_wrld_plugin, worldspace_declared_cell_bounds,
};
#[cfg(not(feature = "real-esp"))]
pub use stub::{EspHandle, discover_worldspaces, enumerate_worldspace};

#[derive(Clone, Debug)]
pub struct CellInput {
    pub x: i32,
    pub y: i32,
    pub heights: Vec<f32>,
    pub vertex_colors: Vec<[u8; 3]>,
    pub layers: Vec<LayerTexture>,
    pub hidden_quadrants: [bool; 4],
    pub water_height: f32,
}

#[derive(Clone, Debug)]
pub struct LayerTexture {
    pub diffuse: String,
    pub normal: String,
    pub quadrant: u8,
    pub alpha: Vec<f32>,
}

#[derive(Clone, Debug)]
pub struct RefInput {
    pub ref_id: String,
    pub ref_flags: u32,
    pub enable_parent: u32,
    pub cell: (i32, i32),
    pub pos: [f32; 3],
    pub rot: [f32; 3],
    pub scale: f32,
    pub color: f32,
    pub alpha_threshold: u8,
    pub is_billboard: bool,
    pub is_grass: bool,
    pub base_name: String,
    pub base_flags: u32,
    pub material_name: String,
    pub full_model: String,
    pub lod_models: [Option<String>; 4],
    pub part_transform: [[f32; 4]; 4],
    pub part_scale: f32,
    pub material_swap: BTreeMap<String, String>,
    pub hideable_by_id: bool,
}

pub type StaticDesc = RefInput;

#[derive(Clone, Debug)]
pub struct WorldspaceInput {
    pub editor_id: String,
    pub sw_cell: (i32, i32),
    pub ne_cell: (i32, i32),
    pub water_height: f32,
    pub no_lod_water: bool,
    pub default_diffuse: String,
    pub default_normal: String,
    cell_list: Vec<CellInput>,
    pub refs: Vec<RefInput>,
    cell_index: OnceLock<HashMap<(i32, i32), usize>>,
}

impl WorldspaceInput {
    pub fn cells(&self) -> &[CellInput] {
        &self.cell_list
    }

    pub fn cells_mut(&mut self) -> &mut Vec<CellInput> {
        self.cell_index = OnceLock::new();
        &mut self.cell_list
    }

    pub fn cell(&self, x: i32, y: i32) -> Option<&CellInput> {
        let index = self.cell_index.get_or_init(|| {
            let mut index = HashMap::with_capacity(self.cell_list.len());
            for (i, cell) in self.cell_list.iter().enumerate() {
                index.entry((cell.x, cell.y)).or_insert(i);
            }
            index
        });
        index.get(&(x, y)).map(|&i| &self.cell_list[i])
    }

    pub fn land_cell_bounds(&self) -> Option<(i32, i32, i32, i32)> {
        let first = self.cell_list.first()?;
        Some(self.cell_list.iter().fold((first.x, first.y, first.x, first.y), |(a, b, c, d), cell| {
            (a.min(cell.x), b.min(cell.y), c.max(cell.x), d.max(cell.y))
        }))
    }

    pub fn from_cells(editor_id: impl Into<String>, cells: Vec<CellInput>) -> Self {
        let mut world = Self {
            editor_id: editor_id.into(),
            sw_cell: (0, 0),
            ne_cell: (0, 0),
            water_height: 0.0,
            no_lod_water: false,
            default_diffuse: String::new(),
            default_normal: String::new(),
            cell_list: cells,
            refs: Vec::new(),
            cell_index: OnceLock::new(),
        };
        if let Some((min_x, min_y, max_x, max_y)) = world.land_cell_bounds() {
            world.sw_cell = (min_x, min_y);
            world.ne_cell = (max_x, max_y);
        }
        world
    }
}

pub fn identity_part_transform() -> [[f32; 4]; 4] {
    [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]]
}

pub fn decode_hidden_quadrants(land_flags: i32) -> [bool; 4] {
    std::array::from_fn(|k| land_flags & (1 << k) != 0)
}

/// Lossy UTF-8 of the bytes before the first NUL.
pub(crate) fn zstring(data: &[u8]) -> String {
    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    String::from_utf8_lossy(&data[..end]).into_owned()
}

fn normalize_swap_path(text: &str) -> String {
    let path = text.trim().replace('/', "\\");
    let lower = path.to_lowercase();
    let stripped = match lower.rfind("data\\") {
        // The byte offset is only valid in `path` when lower-casing kept the length.
        Some(at) if lower.len() == path.len() => &path[at + "data\\".len()..],
        Some(at) => &lower[at + "data\\".len()..],
        None => &path,
    };
    stripped.to_lowercase()
}

pub fn decode_material_swap<'a, S: AsRef<[u8]>>(subrecords: impl IntoIterator<Item = (S, &'a [u8])>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut pending: Option<String> = None;
    for (signature, data) in subrecords {
        match signature.as_ref() {
            b"BNAM" => pending = Some(normalize_swap_path(&zstring(data))),
            b"SNAM" => {
                let Some(old) = pending.take() else { continue };
                let new = normalize_swap_path(&zstring(data));
                if old.is_empty() || new.is_empty() {
                    continue;
                }
                match old.strip_prefix("materials\\") {
                    Some(bare) => map.insert(bare.to_owned(), new.clone()),
                    None => map.insert(format!("materials\\{old}"), new.clone()),
                };
                map.insert(old, new);
            }
            _ => {}
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn material_swap_maps_both_spellings() {
        let swap = decode_material_swap([
            (b"BNAM".as_slice(), b"Materials/Foo/Bar.BGSM\0".as_slice()),
            (b"SNAM".as_slice(), b"Data\\Materials\\Foo\\Baz.bgsm".as_slice()),
        ]);
        assert_eq!(swap.get("foo\\bar.bgsm").map(String::as_str), Some("materials\\foo\\baz.bgsm"));
        assert_eq!(swap.get("materials\\foo\\bar.bgsm").map(String::as_str), Some("materials\\foo\\baz.bgsm"));
        assert!(decode_material_swap([(b"SNAM".as_slice(), b"X.bgsm".as_slice())]).is_empty());
    }
}
