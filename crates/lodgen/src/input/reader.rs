//! The plugin reader: WRLD, CELL + LAND, REFR and their bases, through `esp_authoring_core`.

#[path = "load_order.rs"]
pub mod load_order;

pub(super) use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use esp_authoring_core::plugin_runtime::{RecordsSection, build_records_section};
pub(super) use esp_authoring_core::plugin_runtime::{ParsedGroup, ParsedItem, ParsedPlugin, ParsedRecord, parse_plugin_file};

pub(super) use super::WorldspaceInput;
use super::{CellInput, LayerTexture, RefInput, decode_hidden_quadrants, decode_material_swap, identity_part_transform, zstring};
pub(super) use super::object_lod_overlay::{ObjectLodOverlay, OverlayEntry};
use crate::settings::{GrassSettings, LodSettings};

pub const LOD_RECORD_GROUPS: [[u8; 4]; 11] =
    [*b"WRLD", *b"LTEX", *b"TXST", *b"GRAS", *b"MSWP", *b"STAT", *b"SCOL", *b"MSTT", *b"TREE", *b"FLOR", *b"ACTI"];

pub(super) const EXTERIOR_CELL_BLOCK: i32 = 4;
pub(super) const EXTERIOR_CELL_SUBBLOCK: i32 = 5;
pub(super) const CELL_CHILD_GROUP: i32 = 6;
pub(super) const PERSISTENT_GROUP: i32 = 8;
pub(super) const TEMPORARY_GROUP: i32 = 9;
pub(super) const VISIBLE_DISTANT_GROUP: i32 = 10;
pub(super) const RECORD_FLAG_DELETED: u32 = 0x20;

const RECORD_FLAG_INITIALLY_DISABLED: u32 = 0x800;
const RECORD_FLAG_VISIBLE_DISTANT: u32 = 0x8000;
const RECORD_FLAG_LOD_RESPECTS_ENABLE: u32 = 0x100;
const TREE_SHAPE_FLAG: u32 = 0x1000;
const MULTI_REF_LOD_KEYWORD: u32 = 0x19_5411;
const BASE_SIGNATURES: [&str; 6] = ["STAT", "SCOL", "MSTT", "TREE", "FLOR", "ACTI"];
const WATER_SENTINEL: f32 = 16_777_216.0;

pub(super) fn esp_err_to_anyhow(error: esp_authoring_core::error::EspError) -> anyhow::Error {
    anyhow::anyhow!("esp parse: {}", error.message())
}

struct IndexedPlugin {
    plugin: Arc<ParsedPlugin>,
    index: RecordsSection,
}

impl IndexedPlugin {
    fn new(plugin: Arc<ParsedPlugin>) -> Self {
        let index = build_records_section(&plugin);
        Self { plugin, index }
    }

    fn any(&self, form_id: u32) -> Option<&ParsedRecord> {
        self.index.record(&self.plugin, form_id)
    }

    fn get(&self, form_id: u32, signature: &str) -> Option<&ParsedRecord> {
        self.any(form_id).filter(|r| r.signature == signature)
    }
}

pub struct EspHandle {
    plugin: Option<Arc<ParsedPlugin>>,
    object_lod_overlay: Option<ObjectLodOverlay>,
    light_owners: Vec<bool>,
    /// The main plugin first, then the masters that were found, in header order.
    search: Vec<IndexedPlugin>,
}

impl Default for EspHandle {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_eager(path: &Path, game: &str) -> anyhow::Result<ParsedPlugin> {
    parse_plugin_file(&path.to_string_lossy(), Some(game.to_owned()), true).map_err(esp_err_to_anyhow)
}

impl EspHandle {
    pub fn new() -> Self {
        Self { plugin: None, object_lod_overlay: None, light_owners: Vec::new(), search: Vec::new() }
    }

    pub fn load(plugin_path: &Path, game: &str) -> anyhow::Result<Self> {
        Self::load_with_overlay(plugin_path, game, None, &[])
    }

    pub fn load_with_overlay(plugin_path: &Path, game: &str, overlay_path: Option<&Path>, master_dirs: &[PathBuf]) -> anyhow::Result<Self> {
        let plugin = parse_eager(plugin_path, game)?;
        Self::from_parsed(Arc::new(plugin), plugin_path, game, overlay_path, master_dirs)
    }

    pub fn from_parsed(
        plugin: Arc<ParsedPlugin>,
        plugin_path: &Path,
        game: &str,
        overlay_path: Option<&Path>,
        master_dirs: &[PathBuf],
    ) -> anyhow::Result<Self> {
        let mut search = vec![IndexedPlugin::new(plugin.clone())];
        let own_dir = plugin_path.parent().map(Path::to_path_buf).unwrap_or_default();
        for master in &plugin.header.masters {
            let found = std::iter::once(&own_dir).chain(master_dirs).map(|dir| dir.join(master)).find(|p| source_vfs::is_file(p));
            if let Some(parsed) = found.and_then(|path| parse_eager(&path, game).ok()) {
                search.push(IndexedPlugin::new(Arc::new(parsed)));
            }
        }
        let object_lod_overlay = overlay_path.map(|path| ObjectLodOverlay::load(path, plugin_path)).transpose()?;
        Ok(Self { plugin: Some(plugin), object_lod_overlay, light_owners: Vec::new(), search })
    }

    pub(super) fn from_merged(plugin: ParsedPlugin, light_owners: Vec<bool>, overlay: ObjectLodOverlay) -> EspHandle {
        let plugin = Arc::new(plugin);
        Self { search: vec![IndexedPlugin::new(plugin.clone())], plugin: Some(plugin), object_lod_overlay: Some(overlay), light_owners }
    }

    fn find(&self, form_id: u32, signature: &str) -> Option<&ParsedRecord> {
        self.search.iter().find_map(|p| p.get(form_id, signature))
    }

    fn find_any(&self, form_id: u32) -> Option<&ParsedRecord> {
        self.search.iter().find_map(|p| p.any(form_id))
    }
}

pub(super) struct ScolPart {
    base: u32,
    pos: [f32; 3],
    rot: [f32; 3],
    scale: f32,
}

pub(super) struct ResolvedBase {
    signature: String,
    pub editor_id: String,
    flags: u32,
    full_model: String,
    lod_models: [Option<String>; 4],
    parts: Vec<ScolPart>,
}

pub(super) struct PlacedRef<'a> {
    pub record: &'a ParsedRecord,
    cell: Option<(i32, i32)>,
    visible_distant: bool,
}

pub(super) fn record_editor_id(record: &ParsedRecord) -> Option<String> {
    subrecord(record, "EDID").map(zstring)
}

pub(super) fn subrecord<'a>(record: &'a ParsedRecord, signature: &str) -> Option<&'a [u8]> {
    record.subrecords.iter().find(|s| s.signature == signature).map(|s| s.data.as_ref())
}

fn subrecords<'a>(record: &'a ParsedRecord, signature: &'a str) -> impl Iterator<Item = &'a [u8]> + 'a {
    record.subrecords.iter().filter(move |s| s.signature == signature).map(|s| s.data.as_ref())
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn f32_at(data: &[u8], at: usize) -> Option<f32> {
    Some(f32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn i32_at(data: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

pub(super) fn top_group<'a>(plugin: &'a ParsedPlugin, signature: &str) -> Option<&'a ParsedGroup> {
    plugin.root_items.iter().find_map(|item| match item {
        ParsedItem::Group(g) if g.group_type == 0 && g.label == signature.as_bytes() => Some(g),
        _ => None,
    })
}

pub(super) fn find_world_children_group(plugin: &ParsedPlugin, form_id: u32) -> Option<&ParsedGroup> {
    top_group(plugin, "WRLD")?.children.iter().find_map(|item| match item {
        ParsedItem::Group(g) if g.group_type == 1 && u32::from_le_bytes(g.label) == form_id => Some(g),
        _ => None,
    })
}

pub(super) fn find_world<'a>(plugin: &'a ParsedPlugin, editor_id: &str) -> Option<&'a ParsedRecord> {
    top_group(plugin, "WRLD")?.children.iter().find_map(|item| match item {
        ParsedItem::Record(r) if r.signature == "WRLD" && record_editor_id(r).is_some_and(|e| e.eq_ignore_ascii_case(editor_id)) => Some(r),
        _ => None,
    })
}

pub(super) fn cell_grid(record: &ParsedRecord) -> Option<(i32, i32)> {
    let data = subrecord(record, "XCLC")?;
    (data.len() >= 8).then(|| (i32_at(data, 0).expect("eight bytes"), i32_at(data, 4).expect("eight bytes")))
}

/// The type-6 group right after a CELL in the same item list.
fn cell_children<'a>(items: &'a [ParsedItem], at: usize) -> Option<&'a ParsedGroup> {
    match items.get(at + 1)? {
        ParsedItem::Group(g) if g.group_type == CELL_CHILD_GROUP => Some(g),
        _ => None,
    }
}

fn child_groups(group: &ParsedGroup) -> impl Iterator<Item = &ParsedGroup> {
    group.children.iter().filter_map(|item| match item {
        ParsedItem::Group(g) => Some(g),
        ParsedItem::Record(_) => None,
    })
}

fn child_records<'a>(group: &'a ParsedGroup, signature: &'a str) -> impl Iterator<Item = &'a ParsedRecord> + 'a {
    group.children.iter().filter_map(move |item| match item {
        ParsedItem::Record(r) if r.signature == signature => Some(r),
        _ => None,
    })
}

/// CELL + LAND pairs of a World Children group, in walk order.
fn collect_cell_lands<'a>(items: &'a [ParsedItem], out: &mut Vec<((i32, i32), &'a ParsedRecord, &'a ParsedRecord)>) {
    for (at, item) in items.iter().enumerate() {
        match item {
            ParsedItem::Group(g) if g.group_type == EXTERIOR_CELL_BLOCK || g.group_type == EXTERIOR_CELL_SUBBLOCK => {
                collect_cell_lands(&g.children, out)
            }
            ParsedItem::Record(cell) if cell.signature == "CELL" => {
                let Some(grid) = cell_grid(cell) else { continue };
                let Some(children) = cell_children(items, at) else { continue };
                let land = child_groups(children).filter(|g| g.group_type == TEMPORARY_GROUP).find_map(|g| child_records(g, "LAND").next());
                if let Some(land) = land {
                    out.push((grid, cell, land));
                }
            }
            _ => {}
        }
    }
}

fn collect_refs_in<'a>(items: &'a [ParsedItem], out: &mut Vec<PlacedRef<'a>>) {
    for (at, item) in items.iter().enumerate() {
        match item {
            ParsedItem::Group(g) if g.group_type == EXTERIOR_CELL_BLOCK || g.group_type == EXTERIOR_CELL_SUBBLOCK => collect_refs_in(&g.children, out),
            ParsedItem::Record(cell) if cell.signature == "CELL" => {
                let Some(children) = cell_children(items, at) else { continue };
                let grid = cell_grid(cell);
                for group in child_groups(children) {
                    if !matches!(group.group_type, PERSISTENT_GROUP | TEMPORARY_GROUP | VISIBLE_DISTANT_GROUP) {
                        continue;
                    }
                    for record in child_records(group, "REFR") {
                        out.push(PlacedRef { record, cell: grid, visible_distant: group.group_type == VISIBLE_DISTANT_GROUP });
                    }
                }
            }
            _ => {}
        }
    }
}

pub(super) fn collect_world_refs<'a>(group: &'a ParsedGroup, out: &mut Vec<PlacedRef<'a>>) {
    collect_refs_in(&group.children, out);
}

pub fn decode_distant_lod(mnam: &[u8]) -> [Option<String>; 4] {
    let mut slots: [Option<String>; 4] = Default::default();
    for (i, slot) in slots.iter_mut().enumerate() {
        let Some(bytes) = mnam.get(260 * i..260 * (i + 1)) else { break };
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        if end == 0 {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes[..end]);
        let text = text.trim();
        if !text.is_empty() {
            *slot = Some(text.to_owned());
        }
    }
    slots
}

fn scol_parts(record: &ParsedRecord) -> Vec<ScolPart> {
    let mut parts = Vec::new();
    let mut current = None;
    for sub in &record.subrecords {
        match sub.signature.as_str() {
            "ONAM" => {
                if let Some(base) = u32_at(&sub.data, 0) {
                    current = Some(base);
                }
            }
            "DATA" => {
                let Some(base) = current else { continue };
                for chunk in sub.data.chunks_exact(28) {
                    let f = |i: usize| f32_at(chunk, i * 4).expect("28-byte placement");
                    let scale = if f(6) == 0.0 { 1.0 } else { f(6) };
                    parts.push(ScolPart { base, pos: [f(0), f(1), f(2)], rot: [f(3), f(4), f(5)], scale });
                }
            }
            _ => {}
        }
    }
    parts
}

pub(super) fn resolve_base_record(handle: &EspHandle, form_id: u32) -> Option<ResolvedBase> {
    let record = handle
        .search
        .iter()
        .find_map(|p| p.any(form_id).filter(|r| BASE_SIGNATURES.contains(&r.signature.as_str())))?;
    let signature = record.signature.to_string();
    Some(ResolvedBase {
        editor_id: record_editor_id(record).unwrap_or_default(),
        flags: record.flags,
        full_model: subrecord(record, "MODL").map(zstring).unwrap_or_default(),
        lod_models: subrecord(record, "MNAM").map(decode_distant_lod).unwrap_or_default(),
        parts: if signature == "SCOL" { scol_parts(record) } else { Vec::new() },
        signature,
    })
}

fn ltex_textures(handle: &EspHandle, ltex: u32) -> (String, String) {
    let txst = handle
        .find(ltex, "LTEX")
        .and_then(|r| subrecord(r, "TNAM"))
        .and_then(|tnam| u32_at(tnam, 0))
        .and_then(|txst| handle.find(txst, "TXST"));
    match txst {
        Some(txst) => (
            subrecord(txst, "TX00").map(zstring).unwrap_or_default(),
            subrecord(txst, "TX01").map(zstring).unwrap_or_default(),
        ),
        None => (String::new(), String::new()),
    }
}

struct GrassModel {
    name: String,
    model: String,
    max_slope: f32,
}

fn ltex_grass(handle: &EspHandle, ltex: u32) -> Vec<GrassModel> {
    let Some(record) = handle.find(ltex, "LTEX") else { return Vec::new() };
    let mut seen = Vec::new();
    let mut models = Vec::new();
    for id in subrecords(record, "GNAM").filter_map(|g| u32_at(g, 0)) {
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        let Some(gras) = handle.find(id, "GRAS") else { continue };
        let model = subrecord(gras, "MODL").map(zstring).unwrap_or_default();
        if model.is_empty() {
            continue;
        }
        let max_slope = match subrecord(gras, "DATA") {
            Some(data) if data.len() >= 3 && data[2] > 0 => data[2] as f32,
            _ => 90.0,
        };
        models.push(GrassModel { name: record_editor_id(gras).unwrap_or_default(), model, max_slope });
    }
    models
}

pub fn decode_vhgt_heights(vhgt: &[u8]) -> anyhow::Result<Vec<f32>> {
    let map = esp_authoring_core::land::heightmap::parse_heightmap(vhgt).map_err(|e| anyhow::anyhow!("VHGT decode: {e}"))?;
    let base = map.base * 8.0;
    let mut heights = vec![0.0f32; 33 * 33];
    let mut column0 = base;
    for row in 0..33 {
        column0 += (8 * map.deltas[row][0] as i32) as f32;
        let mut value = column0;
        heights[33 * row] = value;
        for col in 1..33 {
            value += (8 * map.deltas[row][col] as i32) as f32;
            heights[col + 33 * row] = value;
        }
    }
    Ok(heights)
}

pub fn decode_vclr(vclr: &[u8]) -> Vec<[u8; 3]> {
    if vclr.len() < 3 * 1089 {
        return vec![[255; 3]; 1089];
    }
    (0..1089).map(|i| [vclr[3 * i], vclr[3 * i + 1], vclr[3 * i + 2]]).collect()
}

pub fn decode_vtxt_alpha(vtxt: &[u8]) -> Vec<f32> {
    let mut alpha = vec![0.0f32; 289];
    for entry in vtxt.chunks_exact(8) {
        let position = u16::from_le_bytes([entry[0], entry[1]]) as usize;
        let opacity = f32_at(entry, 4).expect("eight-byte entry");
        if position < 289 {
            alpha[position] = opacity.clamp(0.0, 1.0);
        }
    }
    alpha
}

pub fn decode_refr_data(data: &[u8]) -> Option<([f32; 3], [f32; 3])> {
    if data.len() < 24 {
        return None;
    }
    let f = |i: usize| f32_at(data, i * 4).expect("24 bytes");
    Some(([f(0), f(1), f(2)], [f(3), f(4), f(5)]))
}

pub fn decode_refr_scale(data: &[u8]) -> Option<f32> {
    f32_at(data, 0)
}

struct GrassLayer {
    quadrant: u8,
    alpha: Vec<f32>,
    models: Vec<GrassModel>,
}

struct DecodedLand {
    cell: CellInput,
    grass: Vec<GrassLayer>,
}

fn layer_header(data: &[u8]) -> Option<(u32, u8)> {
    (data.len() >= 8).then(|| (u32_at(data, 0).expect("eight bytes"), data[4]))
}

fn decode_land(handle: &EspHandle, grid: (i32, i32), cell: &ParsedRecord, land: &ParsedRecord, world_water: f32) -> anyhow::Result<DecodedLand> {
    let heights = match subrecord(land, "VHGT") {
        Some(vhgt) => decode_vhgt_heights(vhgt)?,
        None => vec![0.0; 1089],
    };
    let vertex_colors = decode_vclr(subrecord(land, "VCLR").unwrap_or_default());
    let hidden_quadrants = match subrecord(land, "DATA").and_then(|d| i32_at(d, 0)) {
        Some(flags) => decode_hidden_quadrants(flags),
        None => [false; 4],
    };
    let mut layers = Vec::new();
    let mut grass = Vec::new();
    let subs = &land.subrecords;
    let mut at = 0;
    while at < subs.len() {
        let sub = &subs[at];
        at += 1;
        let base = sub.signature == "BTXT";
        if !base && sub.signature != "ATXT" {
            continue;
        }
        let Some((ltex, quadrant)) = layer_header(&sub.data) else { continue };
        let alpha = if base {
            Vec::new()
        } else if subs.get(at).is_some_and(|next| next.signature == "VTXT") {
            at += 1;
            decode_vtxt_alpha(&subs[at - 1].data)
        } else {
            vec![0.0; 289]
        };
        let (diffuse, normal) = ltex_textures(handle, ltex);
        let models = ltex_grass(handle, ltex);
        if !models.is_empty() {
            grass.push(GrassLayer { quadrant, alpha: alpha.clone(), models });
        }
        layers.push(LayerTexture { diffuse, normal, quadrant, alpha });
    }
    Ok(DecodedLand {
        cell: CellInput { x: grid.0, y: grid.1, heights, vertex_colors, layers, hidden_quadrants, water_height: cell_water(cell, world_water) },
        grass,
    })
}

fn world_water(wrld: &ParsedRecord) -> f32 {
    let w = match subrecord(wrld, "DNAM") {
        Some(d) if d.len() >= 8 => f32_at(d, 4),
        Some(d) if d.len() >= 4 => f32_at(d, 0),
        _ => None,
    };
    match w {
        Some(w) if w <= WATER_SENTINEL => w,
        _ => f32::MIN,
    }
}

fn cell_water(cell: &ParsedRecord, world: f32) -> f32 {
    match subrecord(cell, "XCLW").and_then(|d| f32_at(d, 0)) {
        Some(w) if w <= WATER_SENTINEL => {
            if w == 0.0 && world > 0.0 {
                world
            } else {
                w
            }
        }
        _ => world,
    }
}

pub fn worldspace_declared_cell_bounds(wrld: &ParsedRecord) -> Option<((i32, i32), (i32, i32))> {
    let corner = |sig: &str| {
        let d = subrecord(wrld, sig).filter(|d| d.len() >= 8)?;
        let (x, y) = (f32_at(d, 0)?, f32_at(d, 4)?);
        Some(((x / 4096.0).floor() as i32, (y / 4096.0).floor() as i32))
    };
    Some((corner("NAM0")?, corner("NAM9")?))
}

/// The most frequent non-empty string; ties go to the byte-wise smallest.
fn most_common<'a>(values: impl Iterator<Item = &'a str>) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for value in values.filter(|v| !v.is_empty()) {
        *counts.entry(value).or_default() += 1;
    }
    let mut best: Option<(&str, usize)> = None;
    for (value, count) in counts {
        if best.is_none_or(|(_, n)| count > n) {
            best = Some((value, count));
        }
    }
    best.map(|(v, _)| v.to_owned()).unwrap_or_default()
}

/// Rows of `a` times columns of `b`, each entry accumulated from +0.0 (it turns a −0 first product into +0).
fn mul3(a: &[[f32; 3]; 3], b: &[[f32; 3]; 3]) -> [[f32; 3]; 3] {
    std::array::from_fn(|i| std::array::from_fn(|j| ((0.0 + a[i][0] * b[0][j]) + a[i][1] * b[1][j]) + a[i][2] * b[2][j]))
}

fn part_transform(rot: [f32; 3], pos: [f32; 3]) -> [[f32; 4]; 4] {
    let (sa, ca) = (-rot[0]).sin_cos();
    let (sb, cb) = (-rot[1]).sin_cos();
    let (sc, cc) = (-rot[2]).sin_cos();
    let rx = [[1.0, 0.0, 0.0], [0.0, ca, -sa], [0.0, sa, ca]];
    let ry = [[cb, 0.0, sb], [0.0, 1.0, 0.0], [-sb, 0.0, cb]];
    let rz = [[cc, -sc, 0.0], [sc, cc, 0.0], [0.0, 0.0, 1.0]];
    let q = mul3(&mul3(&rx, &ry), &rz);
    [
        [q[0][0], q[0][1], q[0][2], pos[0]],
        [q[1][0], q[1][1], q[1][2], pos[1]],
        [q[2][0], q[2][1], q[2][2], pos[2]],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn is_billboard(lod_models: &[Option<String>; 4]) -> bool {
    lod_models.iter().flatten().next().is_some_and(|m| m.to_ascii_lowercase().ends_with(".dds"))
}

fn hideable(handle: &EspHandle, ref_form_id: u32, base_flags: u32) -> bool {
    let Some(plugin) = &handle.plugin else { return false };
    let top = (ref_form_id >> 24) as usize;
    let visible_distant = base_flags & RECORD_FLAG_VISIBLE_DISTANT != 0;
    if let Some(&light_owner) = handle.light_owners.get(top) {
        return visible_distant && !light_owner;
    }
    let light = plugin.header.flags & 0x200 != 0 || plugin.plugin_name.to_ascii_lowercase().ends_with(".esl");
    let own = top >= plugin.header.masters.len();
    visible_distant && !(light && own)
}

/// The toggle id of an enabled ref, or `None` when the ref starts disabled.
fn enable_parent(handle: &EspHandle, refr: &ParsedRecord) -> Option<u32> {
    let Some(xesp) = subrecord(refr, "XESP").filter(|d| d.len() >= 4) else { return Some(0) };
    let parent = u32_at(xesp, 0).expect("four bytes");
    let opposite = xesp.get(4).is_some_and(|b| b & 1 != 0);
    let Some(record) = handle.find_any(parent) else { return Some(0) };
    if record.flags & RECORD_FLAG_LOD_RESPECTS_ENABLE != 0 && !opposite {
        return Some(parent);
    }
    let disabled = (record.flags & RECORD_FLAG_INITIALLY_DISABLED != 0) != opposite;
    (!disabled).then_some(0)
}

struct Placement<'a> {
    form_id: u32,
    flags: u32,
    toggle: u32,
    cell: (i32, i32),
    pos: [f32; 3],
    rot: [f32; 3],
    scale: f32,
    swap: &'a BTreeMap<String, String>,
    hideable: bool,
}

impl Placement<'_> {
    fn emit(&self, suffix: &str, base: &ResolvedBase, lod_models: [Option<String>; 4], transform: [[f32; 4]; 4], part_scale: f32) -> RefInput {
        RefInput {
            ref_id: format!("{:08X}{suffix}", self.form_id),
            ref_flags: self.flags,
            enable_parent: self.toggle,
            cell: self.cell,
            pos: self.pos,
            rot: self.rot,
            scale: self.scale,
            color: 1.0,
            alpha_threshold: 128,
            is_billboard: is_billboard(&lod_models),
            is_grass: false,
            base_name: base.editor_id.clone(),
            base_flags: base.flags | if base.signature == "TREE" { TREE_SHAPE_FLAG } else { 0 },
            material_name: String::new(),
            full_model: base.full_model.clone(),
            lod_models,
            part_transform: transform,
            part_scale,
            material_swap: self.swap.clone(),
            hideable_by_id: self.hideable,
        }
    }
}

fn overlay_models(entry: Option<&OverlayEntry>, signature: &str) -> Option<([Option<String>; 4], bool)> {
    entry.filter(|e| e.base_signature == signature).map(|e| (e.lod_models.clone(), e.force_visible))
}

fn placed_ref_inputs(handle: &EspHandle, placed: &PlacedRef<'_>, out: &mut Vec<RefInput>) {
    let refr = placed.record;
    if refr.flags & (RECORD_FLAG_DELETED | RECORD_FLAG_INITIALLY_DISABLED) != 0 {
        return;
    }
    let Some(toggle) = enable_parent(handle, refr) else { return };
    let Some(base_id) = subrecord(refr, "NAME").and_then(|d| u32_at(d, 0)) else { return };
    let Some(base) = resolve_base_record(handle, base_id) else { return };
    if base.flags & RECORD_FLAG_DELETED != 0 {
        return;
    }
    let overlay = handle.object_lod_overlay.as_ref();
    let parent_entry = overlay_models(overlay.and_then(|o| o.parent(refr.form_id, base_id)), &base.signature);
    let force_visible = parent_entry.as_ref().is_some_and(|(_, f)| *f);
    let multi_ref_link = subrecords(refr, "XLKR").filter_map(|d| u32_at(d, 0)).any(|k| k & 0x00FF_FFFF == MULTI_REF_LOD_KEYWORD);
    let visible = base.signature == "TREE"
        || placed.visible_distant
        || multi_ref_link
        || refr.flags & RECORD_FLAG_VISIBLE_DISTANT != 0
        || base.flags & RECORD_FLAG_VISIBLE_DISTANT != 0;
    let is_scol = base.signature == "SCOL";
    if !(is_scol || visible || force_visible) {
        return;
    }
    let (pos, rot) = subrecord(refr, "DATA").and_then(decode_refr_data).unwrap_or(([0.0; 3], [0.0; 3]));
    let swap = subrecord(refr, "XMSP")
        .and_then(|d| u32_at(d, 0))
        .and_then(|id| handle.find(id, "MSWP"))
        .map(|mswp| decode_material_swap(mswp.subrecords.iter().map(|s| (s.signature.as_bytes(), s.data.as_ref()))))
        .unwrap_or_default();
    let placement = Placement {
        form_id: refr.form_id,
        flags: refr.flags,
        toggle,
        cell: placed.cell.unwrap_or(((pos[0] / 4096.0).floor() as i32, (pos[1] / 4096.0).floor() as i32)),
        pos,
        rot,
        scale: subrecord(refr, "XSCL").and_then(decode_refr_scale).unwrap_or(1.0),
        swap: &swap,
        hideable: hideable(handle, refr.form_id, base.flags),
    };
    if is_scol && let Some((models, _)) = parent_entry {
        if visible || force_visible {
            out.push(placement.emit("", &base, models, identity_part_transform(), 1.0));
        }
        return;
    }
    if is_scol {
        for (i, part) in base.parts.iter().enumerate() {
            let Some(part_base) = resolve_base_record(handle, part.base) else { continue };
            if part_base.flags & RECORD_FLAG_DELETED != 0 {
                continue;
            }
            let component = overlay.and_then(|o| o.component(refr.form_id, base_id, i as u32, part.base));
            let (models, component_visible) =
                overlay_models(component, &part_base.signature).unwrap_or_else(|| (part_base.lod_models.clone(), false));
            let shown = visible || component_visible || part_base.signature == "TREE" || part_base.flags & RECORD_FLAG_VISIBLE_DISTANT != 0;
            if shown && models.iter().any(Option::is_some) {
                out.push(placement.emit(&format!(":{i}"), &part_base, models, part_transform(part.rot, part.pos), part.scale));
            }
        }
        return;
    }
    let models = parent_entry.map(|(m, _)| m).unwrap_or_else(|| base.lod_models.clone());
    if models.iter().any(Option::is_some) {
        out.push(placement.emit("", &base, models, identity_part_transform(), 1.0));
    }
}

fn mix(mut v: u64) -> u64 {
    v = v.wrapping_add(0x9E37_79B9_7F4A_7C15);
    v = (v ^ (v >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    v = (v ^ (v >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    v ^ (v >> 31)
}

fn draw(seed: u64, stream: u64) -> f32 {
    (mix(seed ^ stream) >> 40) as f32 / 16_777_215.0
}

fn alpha_sample(alpha: &[f32], quadrant: u8, u: f32, v: f32) -> f32 {
    let (qu, qv) = match quadrant {
        0 => (2.0 * u, 2.0 * v),
        1 => (2.0 * (u - 0.5), 2.0 * v),
        2 => (2.0 * u, 2.0 * (v - 0.5)),
        3 => (2.0 * (u - 0.5), 2.0 * (v - 0.5)),
        _ => return 0.0,
    };
    if !(0.0..=1.0).contains(&qu) || !(0.0..=1.0).contains(&qv) {
        return 0.0;
    }
    if alpha.len() != 289 {
        return 1.0;
    }
    let fx = qu.clamp(0.0, 1.0) * 16.0;
    let fy = qv.clamp(0.0, 1.0) * 16.0;
    let (x0, y0) = (fx.floor() as usize, fy.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(16), (y0 + 1).min(16));
    let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
    let a = |x: usize, y: usize| alpha[x + 17 * y].clamp(0.0, 1.0);
    let top = a(x0, y0) * (1.0 - tx) + a(x1, y0) * tx;
    let bottom = a(x0, y1) * (1.0 - tx) + a(x1, y1) * tx;
    (top * (1.0 - ty) + bottom * ty).clamp(0.0, 1.0)
}

fn height_and_slope(heights: &[f32], u: f32, v: f32) -> (f32, f32) {
    let fx = u.clamp(0.0, 1.0) * 32.0;
    let fy = v.clamp(0.0, 1.0) * 32.0;
    let (x0, y0) = (fx.floor() as usize, fy.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(32), (y0 + 1).min(32));
    let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
    let h = |x: usize, y: usize| heights[x + 33 * y];
    let (h00, h10, h01, h11) = (h(x0, y0), h(x1, y0), h(x0, y1), h(x1, y1));
    let height = (h00 * (1.0 - tx) + h10 * tx) * (1.0 - ty) + (h01 * (1.0 - tx) + h11 * tx) * ty;
    let dx = ((h10 - h00) * (1.0 - ty) + (h11 - h01) * ty) / 128.0;
    let dy = ((h01 - h00) * (1.0 - tx) + (h11 - h10) * tx) / 128.0;
    (height, (dx * dx + dy * dy).sqrt().atan().to_degrees())
}

fn grass_refs(cell: &CellInput, layers: &[GrassLayer], grass: &GrassSettings, out: &mut Vec<RefInput>) {
    const C: f32 = 4096.0;
    let min_alpha = grass.min_alpha.clamp(0.0, 1.0);
    for (level, &spacing) in grass.spacings.iter().enumerate() {
        if !spacing.is_finite() || spacing <= 0.0 {
            continue;
        }
        let n = ((C / spacing).ceil() as usize).max(1);
        let step = C / n as f32;
        for (j, layer) in layers.iter().enumerate() {
            let q = layer.quadrant as usize;
            if q >= 4 || cell.hidden_quadrants[q] {
                continue;
            }
            for gy in 0..n {
                for gx in 0..n {
                    let seed = [cell.x as u32 as u64, cell.y as u32 as u64, level as u64, j as u64, gx as u64, gy as u64]
                        .into_iter()
                        .fold(0u64, |s, value| mix(s ^ value));
                    let jx = ((draw(seed, 1) - 0.5) * step) * 0.5;
                    let jy = ((draw(seed, 2) - 0.5) * step) * 0.5;
                    let lx = ((gx as f32 + 0.5) * step + jx).clamp(0.0, 4096.0);
                    let ly = ((gy as f32 + 0.5) * step + jy).clamp(0.0, 4096.0);
                    let (u, v) = (lx / C, ly / C);
                    let mut coverage = alpha_sample(&layer.alpha, layer.quadrant, u, v);
                    if layer.alpha.is_empty() {
                        let overlays: f32 = layers
                            .iter()
                            .filter(|other| other.quadrant == layer.quadrant && !other.alpha.is_empty())
                            .map(|other| alpha_sample(&other.alpha, other.quadrant, u, v))
                            .sum();
                        coverage *= 1.0 - overlays.clamp(0.0, 1.0);
                    }
                    if coverage < min_alpha || draw(seed, 3) > coverage || cell.heights.len() != 1089 {
                        continue;
                    }
                    let model = &layer.models[(mix(seed ^ 4) % layer.models.len() as u64) as usize];
                    let (height, slope) = height_and_slope(&cell.heights, u, v);
                    if slope > model.max_slope {
                        continue;
                    }
                    let mut lod_models: [Option<String>; 4] = Default::default();
                    lod_models[level] = Some(model.model.clone());
                    out.push(RefInput {
                        ref_id: format!("GRASS:{}:{}:{level}:{j}:{gx}:{gy}", cell.x, cell.y),
                        ref_flags: 0,
                        enable_parent: 0,
                        cell: (cell.x, cell.y),
                        pos: [cell.x as f32 * 4096.0 + lx, cell.y as f32 * 4096.0 + ly, height],
                        rot: [0.0, 0.0, draw(seed, 5) * std::f32::consts::TAU],
                        scale: 0.85 + draw(seed, 6) * 0.3,
                        color: 1.0,
                        alpha_threshold: 128,
                        is_billboard: false,
                        is_grass: true,
                        base_name: model.name.clone(),
                        base_flags: 0,
                        material_name: String::new(),
                        full_model: model.model.clone(),
                        lod_models,
                        part_transform: identity_part_transform(),
                        part_scale: 1.0,
                        material_swap: BTreeMap::new(),
                        hideable_by_id: false,
                    });
                }
            }
        }
    }
}

pub fn enumerate_worldspace(handle: &EspHandle, world_editor_id: &str, settings: &LodSettings) -> anyhow::Result<WorldspaceInput> {
    let Some(plugin) = &handle.plugin else { anyhow::bail!("EspHandle has no plugin loaded") };
    let Some(wrld) = find_world(plugin, world_editor_id) else { anyhow::bail!("worldspace '{world_editor_id}' not found in plugin") };
    let Some(children) = find_world_children_group(plugin, wrld.form_id) else {
        anyhow::bail!("worldspace '{world_editor_id}' has no World Children group")
    };
    let mut pairs = Vec::new();
    collect_cell_lands(&children.children, &mut pairs);
    if pairs.is_empty() {
        anyhow::bail!("worldspace '{world_editor_id}' has no exterior CELL+LAND records");
    }
    let water = world_water(wrld);
    let lands = pairs.iter().map(|&(grid, cell, land)| decode_land(handle, grid, cell, land, water)).collect::<anyhow::Result<Vec<_>>>()?;

    let mut placed = Vec::new();
    collect_world_refs(children, &mut placed);
    let mut refs = Vec::new();
    for p in &placed {
        placed_ref_inputs(handle, p, &mut refs);
    }
    if settings.grass.enabled {
        for land in &lands {
            if !land.grass.is_empty() {
                grass_refs(&land.cell, &land.grass, &settings.grass, &mut refs);
            }
        }
    }

    let cells: Vec<CellInput> = lands.into_iter().map(|l| l.cell).collect();
    let mut world = WorldspaceInput::from_cells(world_editor_id, cells);
    if let Some((sw, ne)) = worldspace_declared_cell_bounds(wrld) {
        world.sw_cell = (world.sw_cell.0.min(sw.0), world.sw_cell.1.min(sw.1));
        world.ne_cell = (world.ne_cell.0.max(ne.0), world.ne_cell.1.max(ne.1));
    }
    world.water_height = water;
    world.no_lod_water = subrecord(wrld, "DATA").and_then(|d| d.first()).is_some_and(|b| b & 0x08 != 0);
    world.default_diffuse = subrecord(wrld, "TNAM").map(zstring).unwrap_or_default();
    world.default_normal = subrecord(wrld, "UNAM").map(zstring).unwrap_or_default();
    let layers = || world.cells().iter().flat_map(|c| c.layers.iter());
    let diffuse = most_common(layers().map(|l| l.diffuse.as_str()));
    let normal = most_common(layers().map(|l| l.normal.as_str()));
    if world.default_diffuse.is_empty() {
        world.default_diffuse = diffuse;
    }
    if world.default_normal.is_empty() {
        world.default_normal = normal;
    }
    world.refs = refs;
    Ok(world)
}

fn has_cell_land(group: &ParsedGroup) -> bool {
    let mut pairs = Vec::new();
    collect_cell_lands(&group.children, &mut pairs);
    !pairs.is_empty()
}

pub fn lod_eligible_worldspaces(plugin: &ParsedPlugin) -> Vec<String> {
    let Some(top) = top_group(plugin, "WRLD") else { return Vec::new() };
    let mut worlds = Vec::new();
    for record in top.children.iter().filter_map(|item| match item {
        ParsedItem::Record(r) if r.signature == "WRLD" => Some(r),
        _ => None,
    }) {
        let Some(editor_id) = record_editor_id(record).filter(|e| !e.is_empty()) else { continue };
        if find_world_children_group(plugin, record.form_id).is_some_and(has_cell_land) {
            worlds.push(editor_id);
        }
    }
    worlds
}

pub fn discover_worldspaces(plugin_path: &Path, game: &str) -> anyhow::Result<Vec<String>> {
    Ok(lod_eligible_worldspaces(&parse_eager(plugin_path, game)?))
}

pub fn scan_for_wrld_plugin(dir: &Path, world_id: &str) -> Option<PathBuf> {
    // A folder that exists only inside a mounted archive is not scanned.
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            source_vfs::is_file(path)
                && path.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "esm" | "esp"))
        })
        .collect();
    candidates.sort();
    candidates.into_iter().rev().find(|path| {
        parse_plugin_file(&path.to_string_lossy(), Some("fo4".to_owned()), false).is_ok_and(|plugin| plugin_contains_wrld(&plugin, world_id))
    })
}

pub fn plugin_contains_wrld(plugin: &ParsedPlugin, editor_id: &str) -> bool {
    find_world(plugin, editor_id).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vhgt_accumulates_rows_then_columns() {
        let mut bytes = 10.0f32.to_le_bytes().to_vec();
        bytes.extend([0u8; 1092]);
        assert!(decode_vhgt_heights(&bytes).unwrap().iter().all(|&h| h == 80.0));
        let mut bytes = 0.0f32.to_le_bytes().to_vec();
        bytes.extend([1u8; 1089]);
        bytes.extend([0u8; 3]);
        let h = decode_vhgt_heights(&bytes).unwrap();
        assert_eq!((h[0], h[1], h[33], h[34]), (8.0, 16.0, 16.0, 24.0));
        assert!(decode_vhgt_heights(&[0; 10]).unwrap_err().to_string().contains("VHGT truncated: need 1096 bytes, have 10"));
    }

    #[test]
    fn record_decoders() {
        let mut vclr = vec![0u8; 3267];
        vclr[..3].copy_from_slice(&[10, 20, 30]);
        assert_eq!(decode_vclr(&vclr)[0], [10, 20, 30]);
        assert_eq!(decode_vclr(&[1, 2, 3])[0], [255, 255, 255]);
        let mut vtxt = vec![5u8, 0, 0, 0];
        vtxt.extend(0.5f32.to_le_bytes());
        let alpha = decode_vtxt_alpha(&vtxt);
        assert_eq!((alpha.len(), alpha[5], alpha[0]), (289, 0.5, 0.0));
        let data: Vec<u8> = [10.0f32, 20.0, 30.0, 0.1, 0.2, 0.3].iter().flat_map(|f| f.to_le_bytes()).collect();
        assert_eq!(decode_refr_data(&data), Some(([10.0, 20.0, 30.0], [0.1, 0.2, 0.3])));
        assert_eq!(decode_refr_data(&data[..20]), None);
        assert_eq!(decode_refr_scale(&2.5f32.to_le_bytes()), Some(2.5));
        assert_eq!(decode_refr_scale(&[0, 0]), None);
        let mut mnam = vec![0u8; 1040];
        mnam[..9].copy_from_slice(b"a_LOD.nif");
        mnam[520..531].copy_from_slice(b"a_LOD_2.nif");
        mnam[780..787].copy_from_slice(b"foo.dds");
        let slots = decode_distant_lod(&mnam);
        assert_eq!(slots, [Some("a_LOD.nif".into()), None, Some("a_LOD_2.nif".into()), Some("foo.dds".into())]);
        assert_eq!(decode_distant_lod(&mnam[..520]), [Some("a_LOD.nif".into()), None, None, None]);
    }

    #[test]
    fn splitmix_check_values_and_ties() {
        assert_eq!(mix(0), 0xE220_A839_7B1D_CDAF);
        assert_eq!(mix(1), 0x910A_2DEC_8902_5CC1);
        assert_eq!(most_common(["b", "a", "b", "a", "c"].into_iter()), "a");
        assert_eq!(most_common(["", ""].into_iter()), "");
    }

    #[test]
    fn grass_known_answer() {
        let cell = CellInput {
            x: 2,
            y: -3,
            heights: vec![100.0; 1089],
            vertex_colors: vec![[255; 3]; 1089],
            layers: Vec::new(),
            hidden_quadrants: [false; 4],
            water_height: f32::MIN,
        };
        let layers = [GrassLayer {
            quadrant: 0,
            alpha: Vec::new(),
            models: vec![GrassModel { name: "TestGrass".into(), model: "Landscape\\Grass\\TestGrass.nif".into(), max_slope: 90.0 }],
        }];
        let settings = GrassSettings { enabled: true, spacings: [1024.0, 0.0, 0.0, 0.0], min_alpha: 0.35 };
        let mut refs = Vec::new();
        grass_refs(&cell, &layers, &settings, &mut refs);
        let ids: Vec<&str> = refs.iter().map(|r| r.ref_id.as_str()).collect();
        assert_eq!(ids, ["GRASS:2:-3:0:0:0:0", "GRASS:2:-3:0:0:1:0", "GRASS:2:-3:0:0:0:1", "GRASS:2:-3:0:0:1:1"]);
        assert!(refs.iter().all(|r| r.is_grass && r.pos[2] == 100.0 && r.lod_models[1..].iter().all(Option::is_none)));
    }

    #[test]
    fn hideable_rules() {
        let plugin = |masters: usize, flags: u32| {
            let mut handle = EspHandle::new();
            let header = esp_authoring_core::plugin_runtime::ParsedPluginHeader {
                version: 1.0,
                num_records: 0,
                next_object_id: 0,
                author: String::new(),
                description: String::new(),
                masters: (0..masters).map(|i| format!("M{i}.esm")).collect(),
                master_sizes: Vec::new(),
                overridden_forms: Vec::new(),
                flags,
                extra_subrecords: Vec::new(),
                version_control: 0,
                form_version: None,
                version2: None,
                hedr_raw: None,
                raw_subrecords: Vec::new(),
            };
            handle.plugin = Some(Arc::new(ParsedPlugin {
                plugin_name: "P.esp".into(),
                file_path: String::new(),
                header_size: 24,
                header,
                root_items: Vec::new(),
                game: None,
            }));
            handle
        };
        assert!(hideable(&plugin(2, 0), 0x0200_1234, 0x8000));
        assert!(!hideable(&plugin(2, 0), 0x0200_1234, 0));
        assert!(!hideable(&plugin(2, 0x200), 0x0200_1234, 0x8000));
        assert!(hideable(&plugin(2, 0x200), 0x0100_1234, 0x8000));
    }
}
