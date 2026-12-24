//! LAND decoding for the 3D viewer: heights (VHGT), normals (VNML), vertex colours (VCLR) and the per-quadrant
//! texture layers (BTXT base, ATXT + VTXT blended layers) with their LTEX -> TXST texture paths.

use crate::records::{self, subrecord, subrecord_u32, subrecord_zstring};
use esp_authoring_core::land::heightmap::{parse_heightmap, parse_vertex_normals};
use esp_authoring_core::plugin_runtime::{ParsedPlugin, ParsedRecord};
use std::collections::HashMap;

/// Height posts per cell edge.
pub const LAND_GRID: usize = 33;
/// Opacity posts per quadrant edge (VTXT positions are `row * 17 + col` inside the quadrant).
pub const QUAD_GRID: usize = 17;
pub const CELL_UNITS: f32 = 4096.0;
/// What the Creation Kit uses for a LAND without VHGT when the world has no default land height.
pub const DEFAULT_LAND_HEIGHT: f32 = -2048.0;

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct LandTexture {
    pub diffuse: String,
    pub normal: String,
    /// FO4/FO76 smooth-spec map (TXST TX07); empty for the other games.
    pub specular: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LandLayer {
    /// 0 SW, 1 SE, 2 NW, 3 NE.
    pub quadrant: u8,
    /// ATXT layer index; the base (BTXT) is -1.
    pub layer: i16,
    /// `None` when the LTEX did not resolve to a texture.
    pub texture: Option<LandTexture>,
    /// 17x17 opacities for an ATXT layer; `None` for the opaque base.
    pub opacity: Option<Vec<f32>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LandCell {
    pub cell: [i32; 2],
    pub form_key: String,
    /// `LAND_GRID²` world-unit heights, row-major from the south-west post.
    pub heights: Vec<f32>,
    /// `LAND_GRID²` unit normals (computed from the heights when VNML is missing).
    pub normals: Vec<[f32; 3]>,
    /// `LAND_GRID²` linear 0..1 colours as stored (white without VCLR).
    pub colors: Vec<[f32; 3]>,
    /// Bases first, then ATXT layers in layer order, per quadrant.
    pub layers: Vec<LandLayer>,
}

/// LTEX form key -> its textures, through TXST (TNAM) or, for Oblivion, the ICON path under `landscape/`.
pub fn land_textures(plugins: &[ParsedPlugin]) -> HashMap<String, LandTexture> {
    let mut texture_sets = HashMap::new();
    let mut ltex = Vec::new();
    for plugin in plugins {
        let mut all = Vec::new();
        records::all_records(&plugin.root_items, &mut all);
        for record in all {
            match record.signature.as_str() {
                "TXST" => {
                    let path = |sig| subrecord_zstring(record, sig).unwrap_or_default();
                    let texture = LandTexture { diffuse: path("TX00"), normal: path("TX01"), specular: path("TX07") };
                    texture_sets.insert(records::render_form_key(plugin, record.form_id), texture);
                }
                "LTEX" => ltex.push((plugin, record)),
                _ => {}
            }
        }
    }
    let mut out = HashMap::new();
    for (plugin, record) in ltex {
        let texture = match subrecord_u32(record, "TNAM") {
            Some(raw) => texture_sets.get(&records::render_form_key(plugin, raw)).cloned(),
            None => subrecord_zstring(record, "ICON")
                .map(|icon| LandTexture { diffuse: format!("landscape/{icon}"), ..LandTexture::default() }),
        };
        if let Some(texture) = texture.filter(|t| !t.diffuse.is_empty()) {
            out.insert(records::render_form_key(plugin, record.form_id), texture);
        }
    }
    out
}

/// Decodes one LAND record of `plugin`; `default_height` stands in for a missing VHGT.
pub fn decode_land(
    plugin: &ParsedPlugin,
    record: &ParsedRecord,
    cell: [i32; 2],
    textures: &HashMap<String, LandTexture>,
    default_height: f32,
) -> LandCell {
    let posts = LAND_GRID * LAND_GRID;
    let heights = subrecord(record, "VHGT")
        .and_then(|s| decode_heights(&s.data))
        .unwrap_or_else(|| vec![default_height; posts]);
    let normals = subrecord(record, "VNML")
        .and_then(|s| parse_vertex_normals(&s.data).ok())
        .map(|n| {
            n.normals
                .iter()
                .flatten()
                .map(|&(x, y, z)| normalize([f32::from(x), f32::from(y), f32::from(z)]))
                .collect()
        })
        .unwrap_or_else(|| normals_from_heights(&heights));
    let colors = subrecord(record, "VCLR")
        .filter(|s| s.data.len() >= posts * 3)
        .map(|s| s.data.chunks_exact(3).take(posts).map(|c| [c[0], c[1], c[2]].map(|v| f32::from(v) / 255.0)).collect())
        .unwrap_or_else(|| vec![[1.0; 3]; posts]);
    LandCell {
        cell,
        form_key: records::render_form_key(plugin, record.form_id),
        heights,
        normals,
        colors,
        layers: decode_layers(plugin, record, textures),
    }
}

/// VHGT: base offset, then each row starts from the running column-0 value; units are deltas x 8.
pub fn decode_heights(vhgt: &[u8]) -> Option<Vec<f32>> {
    let map = parse_heightmap(vhgt).ok()?;
    let mut heights = Vec::with_capacity(LAND_GRID * LAND_GRID);
    let mut row_start = map.base * 8.0;
    for row in &map.deltas {
        row_start += f32::from(row[0]) * 8.0;
        let mut value = row_start;
        for (col, delta) in row.iter().enumerate() {
            if col > 0 {
                value += f32::from(*delta) * 8.0;
            }
            heights.push(value);
        }
    }
    Some(heights)
}

fn decode_layers(plugin: &ParsedPlugin, record: &ParsedRecord, textures: &HashMap<String, LandTexture>) -> Vec<LandLayer> {
    let texture = |raw: u32| (raw != 0).then(|| textures.get(&records::render_form_key(plugin, raw)).cloned()).flatten();
    let mut bases = Vec::new();
    let mut layers = Vec::new();
    let mut subs = record.subrecords.iter().peekable();
    while let Some(sub) = subs.next() {
        let data = sub.data.as_ref();
        let is_base = sub.signature.as_str() == "BTXT";
        if !(is_base || sub.signature.as_str() == "ATXT") || data.len() < 8 {
            continue;
        }
        let raw = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let quadrant = data[4] & 3;
        if is_base {
            bases.push(LandLayer { quadrant, layer: -1, texture: texture(raw), opacity: None });
            continue;
        }
        let mut opacity = vec![0.0; QUAD_GRID * QUAD_GRID];
        if let Some(vtxt) = subs.next_if(|next| next.signature.as_str() == "VTXT") {
            for entry in vtxt.data.chunks_exact(8) {
                let position = usize::from(u16::from_le_bytes([entry[0], entry[1]]));
                if let Some(slot) = opacity.get_mut(position) {
                    *slot = f32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]).clamp(0.0, 1.0);
                }
            }
        }
        let layer = i16::from_le_bytes([data[6], data[7]]);
        layers.push(LandLayer { quadrant, layer, texture: texture(raw), opacity: Some(opacity) });
    }
    layers.sort_by_key(|l| (l.quadrant, l.layer));
    bases.extend(layers);
    bases
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len < 1e-6 { [0.0, 0.0, 1.0] } else { v.map(|c| c / len) }
}

fn normals_from_heights(heights: &[f32]) -> Vec<[f32; 3]> {
    let step = CELL_UNITS / (LAND_GRID - 1) as f32;
    let at = |row: usize, col: usize| heights[row.min(LAND_GRID - 1) * LAND_GRID + col.min(LAND_GRID - 1)];
    let mut out = Vec::with_capacity(heights.len());
    for row in 0..LAND_GRID {
        for col in 0..LAND_GRID {
            let dx = (at(row, col + 1) - at(row, col.saturating_sub(1))) / step;
            let dy = (at(row + 1, col) - at(row.saturating_sub(1), col)) / step;
            out.push(normalize([-dx, -dy, 2.0]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heights_accumulate_rows_from_the_column_zero_run() {
        let mut vhgt = vec![0u8; 1096];
        vhgt[..4].copy_from_slice(&10.0f32.to_le_bytes());
        vhgt[4] = 1; // row 0 col 0
        vhgt[5] = 2; // row 0 col 1
        vhgt[4 + 33] = 0xFF; // row 1 col 0: -1
        let h = decode_heights(&vhgt).unwrap();
        assert_eq!(h[0], 88.0);
        assert_eq!(h[1], 104.0);
        assert_eq!(h[32], 104.0);
        assert_eq!(h[33], 80.0, "row 1 starts from row 0's column-0 value");
        assert_eq!(h[34], 80.0);
    }
}
