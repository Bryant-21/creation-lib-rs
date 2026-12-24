//! LOD over a whole load order: every plugin applied in order, so a world several plugins edit gets
//! one LOD with each plugin's added, moved and deleted refs and LAND.
//!
//! The records lodgen reads are copied into one merged plugin whose masters are the load order
//! (full plugins first, by their runtime index, then light plugins), with every form id lodgen
//! follows remapped into that space. A record later in the load order replaces an earlier one with
//! the same form, as in game. Lodgen then enumerates the merged plugin like any single plugin.

use super::*;
use std::path::PathBuf;
use std::sync::Mutex;

/// The base-record groups lodgen resolves by form id (every LOD group but the world tree).
fn base_groups() -> impl Iterator<Item = [u8; 4]> {
    LOD_RECORD_GROUPS.into_iter().filter(|sig| sig != b"WRLD")
}

/// Subrecords holding a form id in their first four bytes that lodgen follows, per record type.
fn form_id_fields(record_signature: &str) -> &'static [&'static str] {
    match record_signature {
        "REFR" => &["NAME", "XESP", "XMSP", "XLKR"],
        "LAND" => &["BTXT", "ATXT"],
        "LTEX" => &["TNAM", "GNAM"],
        "SCOL" => &["ONAM"],
        _ => &[],
    }
}

struct OrderedPlugin {
    path: PathBuf,
    name: String,
    masters: Vec<String>,
    /// Index of this plugin in the merged plugin's master list.
    unified: u32,
    /// Base records and WRLD records, read without the world trees.
    projection: ParsedPlugin,
    /// The object LOD overlay its conversion kept beside it (virtual LOD bases for its refs).
    overlay: Vec<OverlayEntry>,
}

/// A worldspace of the load order and the plugins that carry its WRLD record, in load order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadOrderWorld {
    pub editor_id: String,
    pub plugins: Vec<String>,
}

pub struct LoadOrderPlugins {
    plugins: Vec<OrderedPlugin>,
    /// The merged plugin's masters: full plugins in load order, then light plugins.
    unified_names: Vec<String>,
    unified_light: Vec<bool>,
}

fn is_light(plugin: &ParsedPlugin) -> bool {
    plugin.header.flags & 0x200 != 0 || plugin.plugin_name.to_ascii_lowercase().ends_with(".esl")
}

impl LoadOrderPlugins {
    /// Reads every plugin's base records and WRLD headers, in load order.
    pub fn open(plugins: &[PathBuf]) -> anyhow::Result<Self> {
        let signatures: Vec<[u8; 4]> = LOD_RECORD_GROUPS.to_vec();
        let mut opened = Vec::with_capacity(plugins.len());
        for path in plugins {
            let projection = esp_authoring_core::plugin_runtime::parse_plugin_file_projection_decompressed(
                &path.to_string_lossy(),
                Some("fo4".into()),
                &signatures,
            )
            .map_err(esp_err_to_anyhow)
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
            opened.push((path.clone(), projection));
        }
        let mut order = Self::from_projections(opened)?;
        for plugin in &mut order.plugins {
            let overlay = super::super::object_lod_overlay::persisted_path(&plugin.path);
            if source_vfs::is_file(&overlay) {
                plugin.overlay = ObjectLodOverlay::load_persisted(&overlay, &plugin.name)?;
            }
        }
        Ok(order)
    }

    fn from_projections(opened: Vec<(PathBuf, ParsedPlugin)>) -> anyhow::Result<Self> {
        if opened.len() > 255 {
            anyhow::bail!("{} plugins: the merged LOD plugin indexes at most 255", opened.len());
        }
        let light: Vec<bool> = opened.iter().map(|(_, p)| is_light(p)).collect();
        let order: Vec<usize> = (0..opened.len()).filter(|i| !light[*i]).chain((0..opened.len()).filter(|i| light[*i])).collect();
        let mut unified = vec![0u32; opened.len()];
        for (slot, index) in order.iter().enumerate() {
            unified[*index] = slot as u32;
        }
        let unified_names = order.iter().map(|i| opened[*i].1.plugin_name.clone()).collect();
        let unified_light = order.iter().map(|i| light[*i]).collect();
        let plugins = opened
            .into_iter()
            .zip(unified)
            .map(|((path, projection), unified)| OrderedPlugin {
                path,
                name: projection.plugin_name.clone(),
                masters: projection.header.masters.clone(),
                unified,
                projection,
                overlay: Vec::new(),
            })
            .collect();
        Ok(Self { plugins, unified_names, unified_light })
    }

    fn plugin_index(&self, name: &str) -> Option<usize> {
        self.plugins.iter().position(|p| p.name.eq_ignore_ascii_case(name))
    }

    /// `raw`, read from `plugin`, as a form id of the merged plugin. `None` = a master not loaded.
    fn remap(&self, plugin: usize, raw: u32) -> Option<u32> {
        if raw == 0 {
            return Some(0);
        }
        let source = &self.plugins[plugin];
        let index = (raw >> 24) as usize;
        let owner = match source.masters.get(index) {
            Some(master) => self.plugin_index(master)?,
            None => plugin,
        };
        Some((self.plugins[owner].unified << 24) | (raw & 0x00FF_FFFF))
    }

    fn remap_record(&self, plugin: usize, record: &ParsedRecord) -> Option<ParsedRecord> {
        let mut record = record.clone();
        record.form_id = self.remap(plugin, record.form_id)?;
        let fields = form_id_fields(record.signature.as_str());
        for sub in record.subrecords.iter_mut().filter(|s| fields.contains(&s.signature.as_str()) && s.data.len() >= 4) {
            let raw = u32::from_le_bytes([sub.data[0], sub.data[1], sub.data[2], sub.data[3]]);
            let remapped = self.remap(plugin, raw).unwrap_or(0);
            if remapped != raw {
                let mut data = sub.data.to_vec();
                data[..4].copy_from_slice(&remapped.to_le_bytes());
                sub.data = data.into();
            }
        }
        Some(record)
    }

    /// Every plugin's overlay entries in the merged plugin's form ids, in load order (a later one wins its key).
    fn merged_overlay(&self) -> Vec<OverlayEntry> {
        let mut merged = Vec::new();
        for (index, plugin) in self.plugins.iter().enumerate() {
            for entry in &plugin.overlay {
                let remap = |id: u32| self.remap(index, id).filter(|id| *id != 0);
                let (Some(reference), Some(base)) = (remap(entry.reference_form_id), remap(entry.placed_base_form_id)) else { continue };
                let component_base = match entry.component_base_form_id {
                    Some(id) => match remap(id) {
                        Some(id) => Some(id),
                        None => continue,
                    },
                    None => None,
                };
                merged.push(OverlayEntry {
                    reference_form_id: reference,
                    placed_base_form_id: base,
                    component_base_form_id: component_base,
                    ..entry.clone()
                });
            }
        }
        merged
    }

    fn projection_records<'a>(&'a self, plugin: usize, sig: &'a [u8; 4]) -> impl Iterator<Item = &'a ParsedRecord> + 'a {
        self.plugins[plugin].projection.root_items.iter().filter_map(move |item| match item {
            ParsedItem::Record(r) if r.signature.as_bytes() == sig => Some(r),
            _ => None,
        })
    }

    /// Every worldspace any plugin carries a WRLD record for, in order of first appearance.
    pub fn worlds(&self) -> Vec<LoadOrderWorld> {
        let mut worlds: Vec<(u32, LoadOrderWorld)> = Vec::new();
        for index in 0..self.plugins.len() {
            for wrld in self.projection_records(index, b"WRLD") {
                let (Some(id), Some(editor_id)) = (self.remap(index, wrld.form_id), record_editor_id(wrld)) else {
                    continue;
                };
                let name = self.plugins[index].name.clone();
                match worlds.iter_mut().find(|(known, _)| *known == id) {
                    Some((_, world)) => {
                        world.editor_id = editor_id;
                        world.plugins.push(name);
                    }
                    None => worlds.push((id, LoadOrderWorld { editor_id, plugins: vec![name] })),
                }
            }
        }
        worlds.into_iter().map(|(_, world)| world).collect()
    }

    /// The world `editor_id` (the load order's last WRLD with it) merged across the load order.
    pub fn world(&self, editor_id: &str) -> anyhow::Result<MergedWorld> {
        let mut winner = None;
        for index in 0..self.plugins.len() {
            for wrld in self.projection_records(index, b"WRLD") {
                if record_editor_id(wrld).is_some_and(|e| e.eq_ignore_ascii_case(editor_id)) {
                    if let Some(id) = self.remap(index, wrld.form_id) {
                        winner = Some(id);
                    }
                }
            }
        }
        let world_id = winner.ok_or_else(|| anyhow::anyhow!("no plugin in the load order has worldspace '{editor_id}'"))?;
        let mut trees = Vec::new();
        for index in 0..self.plugins.len() {
            let has_world = self
                .projection_records(index, b"WRLD")
                .any(|wrld| self.remap(index, wrld.form_id) == Some(world_id));
            if has_world {
                let path = self.plugins[index].path.to_string_lossy().into_owned();
                let full = parse_plugin_file(&path, Some("fo4".into()), true).map_err(esp_err_to_anyhow)?;
                trees.push((index, full));
            }
        }
        self.merge_world(world_id, &trees)
    }

    fn merge_world(&self, world_id: u32, trees: &[(usize, ParsedPlugin)]) -> anyhow::Result<MergedWorld> {
        let mut wrld_record = None;
        let mut cells = MergedCells::default();
        let mut refs_by_plugin = Vec::new();
        for (contribution, (index, plugin)) in trees.iter().enumerate() {
            let local_id = top_group(plugin, "WRLD")
                .into_iter()
                .flat_map(|g| g.children.iter())
                .find_map(|item| match item {
                    ParsedItem::Record(r) if r.signature.as_str() == "WRLD" && self.remap(*index, r.form_id) == Some(world_id) => Some(r),
                    _ => None,
                });
            let Some(wrld) = local_id else { continue };
            wrld_record = self.remap_record(*index, wrld);
            if let Some(children) = find_world_children_group(plugin, wrld.form_id) {
                let refs = cells.add(self, *index, contribution > 0, children);
                refs_by_plugin.push((self.plugins[*index].name.clone(), refs));
            }
        }
        let wrld_record = wrld_record.ok_or_else(|| anyhow::anyhow!("worldspace {world_id:08X} has no WRLD record"))?;
        let mut root_items = Vec::new();
        for sig in base_groups() {
            let mut records: BTreeMap<u32, ParsedRecord> = BTreeMap::new();
            for index in 0..self.plugins.len() {
                for record in self.projection_records(index, &sig) {
                    if let Some(record) = self.remap_record(index, record) {
                        records.insert(record.form_id, record);
                    }
                }
            }
            root_items.push(ParsedItem::Group(group(sig, 0, records.into_values().map(ParsedItem::Record).collect())));
        }
        let overlay = self.merged_overlay();
        let overlay_entries = overlay.len();
        let edits_land = cells.later_land;
        let world_children = group(world_id.to_le_bytes(), 1, cells.into_items());
        root_items.push(ParsedItem::Group(group(*b"WRLD", 0, vec![ParsedItem::Record(wrld_record), ParsedItem::Group(world_children)])));
        let mut header = trees.last().map(|(_, p)| p.header.clone()).ok_or_else(|| anyhow::anyhow!("no world tree"))?;
        header.masters = self.unified_names.clone();
        header.master_sizes = vec![0; self.unified_names.len()];
        header.flags = 0;
        let plugin = ParsedPlugin {
            plugin_name: "LoadOrderLOD.esp".into(),
            file_path: String::new(),
            header_size: trees[0].1.header_size,
            header,
            root_items,
            game: Some("fo4".into()),
        };
        let fingerprint = {
            let mut hasher = blake3::Hasher::new();
            for p in &self.plugins {
                hasher.update(&regen_core::jobs::input_fingerprint(&p.path));
            }
            *hasher.finalize().as_bytes()
        };
        Ok(MergedWorld {
            handle: Mutex::new(EspHandle::from_merged(plugin, self.unified_light.clone(), ObjectLodOverlay::from_entries(overlay))),
            edits_land,
            overlay_entries,
            refs_by_plugin,
            fingerprint,
        })
    }
}

fn group(label: [u8; 4], group_type: i32, children: Vec<ParsedItem>) -> ParsedGroup {
    ParsedGroup { label, group_type, tail: Vec::new().into(), children }
}

type CellKey = Option<(i32, i32)>;

struct MergedCell {
    cell: ParsedRecord,
    land: Option<ParsedRecord>,
}

/// A world's cells and refs, later plugins replacing earlier ones form by form.
#[derive(Default)]
struct MergedCells {
    cells: Vec<(CellKey, MergedCell)>,
    cell_slots: HashMap<CellKey, usize>,
    refs: Vec<(u32, CellKey, i32, ParsedRecord)>,
    ref_slots: HashMap<u32, usize>,
    /// A plugin after the world's first carries LAND in it, so its terrain changes.
    later_land: bool,
}

impl MergedCells {
    /// Returns how many REFRs `plugin` places, moves or deletes in the world.
    fn add(&mut self, order: &LoadOrderPlugins, plugin: usize, later: bool, children: &ParsedGroup) -> usize {
        let mut refs = 0;
        let mut found = Vec::new();
        collect_cells(children, &mut found);
        for (cell, child) in found {
            let Some(cell) = order.remap_record(plugin, cell) else { continue };
            let key = cell_grid(&cell);
            let slot = match self.cell_slots.get(&key) {
                Some(slot) => {
                    self.cells[*slot].1.cell = cell;
                    *slot
                }
                None => {
                    self.cell_slots.insert(key, self.cells.len());
                    self.cells.push((key, MergedCell { cell, land: None }));
                    self.cells.len() - 1
                }
            };
            let Some(child) = child else { continue };
            for sub in &child.children {
                let ParsedItem::Group(g) = sub else { continue };
                for item in &g.children {
                    let ParsedItem::Record(r) = item else { continue };
                    let Some(record) = (matches!(r.signature.as_str(), "REFR" | "LAND")).then(|| order.remap_record(plugin, r)).flatten() else {
                        continue;
                    };
                    if record.signature.as_str() == "LAND" {
                        self.later_land |= later;
                        self.cells[slot].1.land = Some(record);
                        continue;
                    }
                    refs += 1;
                    let entry = (record.form_id, key, g.group_type, record);
                    match self.ref_slots.get(&entry.0) {
                        Some(at) => self.refs[*at] = entry,
                        None => {
                            self.ref_slots.insert(entry.0, self.refs.len());
                            self.refs.push(entry);
                        }
                    }
                }
            }
        }
        refs
    }

    /// CELL, then its children group (LAND and temporary refs, persistent refs, visible-when-distant refs).
    fn into_items(self) -> Vec<ParsedItem> {
        let mut by_cell: HashMap<CellKey, [Vec<ParsedItem>; 3]> = HashMap::new();
        for (_, key, group_type, record) in self.refs {
            let slot = match group_type {
                PERSISTENT_GROUP => 1,
                VISIBLE_DISTANT_GROUP => 2,
                _ => 0,
            };
            by_cell.entry(key).or_default()[slot].push(ParsedItem::Record(record));
        }
        let mut items = Vec::with_capacity(self.cells.len() * 2);
        for (key, merged) in self.cells {
            let [mut temporary, persistent, distant] = by_cell.remove(&key).unwrap_or_default();
            if let Some(land) = merged.land {
                temporary.insert(0, ParsedItem::Record(land));
            }
            let label = merged.cell.form_id.to_le_bytes();
            let groups = [(TEMPORARY_GROUP, temporary), (PERSISTENT_GROUP, persistent), (VISIBLE_DISTANT_GROUP, distant)]
                .into_iter()
                .filter(|(_, children)| !children.is_empty())
                .map(|(group_type, children)| ParsedItem::Group(group(label, group_type, children)))
                .collect();
            items.push(ParsedItem::Record(merged.cell));
            items.push(ParsedItem::Group(group(label, CELL_CHILD_GROUP, groups)));
        }
        items
    }
}

/// Every CELL under a world's children group (any block depth) with its children group.
fn collect_cells<'a>(group: &'a ParsedGroup, out: &mut Vec<(&'a ParsedRecord, Option<&'a ParsedGroup>)>) {
    let items = &group.children;
    for (i, item) in items.iter().enumerate() {
        match item {
            ParsedItem::Group(g) if g.group_type == EXTERIOR_CELL_BLOCK || g.group_type == EXTERIOR_CELL_SUBBLOCK => collect_cells(g, out),
            ParsedItem::Record(r) if r.signature.as_str() == "CELL" => {
                let child = items.get(i + 1).and_then(|next| match next {
                    ParsedItem::Group(g) if g.group_type == CELL_CHILD_GROUP => Some(g),
                    _ => None,
                });
                out.push((r, child));
            }
            _ => {}
        }
    }
}

/// One world of a load order, merged; a [`crate::LodWorldSource`] for it.
pub struct MergedWorld {
    handle: Mutex<EspHandle>,
    /// A plugin after the one defining the world changes its LAND.
    pub edits_land: bool,
    /// Object LOD overlay entries (virtual LOD bases) the load order's conversions kept, all worlds.
    pub overlay_entries: usize,
    /// Per plugin carrying the world, in load order: the REFRs it places, moves or deletes there.
    pub refs_by_plugin: Vec<(String, usize)>,
    fingerprint: [u8; 32],
}

impl MergedWorld {
    pub fn enumerate(&self, world_id: &str, settings: &crate::settings::LodSettings) -> anyhow::Result<WorldspaceInput> {
        let handle = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        enumerate_worldspace(&handle, world_id, settings)
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use esp_authoring_core::plugin_runtime::ParsedSubrecord;

    fn sub(sig: &str, data: Vec<u8>) -> ParsedSubrecord {
        ParsedSubrecord { signature: sig.into(), data: data.into(), semantic_type: None }
    }

    fn rec(sig: &str, form_id: u32, flags: u32, subs: Vec<ParsedSubrecord>) -> ParsedRecord {
        ParsedRecord {
            signature: sig.into(),
            form_id,
            flags,
            version_control: 0,
            form_version: None,
            version2: None,
            subrecords: subs,
            raw_payload: None,
            parse_error: None,
        }
    }

    fn edid(name: &str) -> ParsedSubrecord {
        sub("EDID", [name.as_bytes(), &[0]].concat())
    }

    fn refr(form_id: u32, base: u32, x: f32, flags: u32) -> ParsedRecord {
        let data: Vec<u8> = [x, 0.0, 0.0, 0.0, 0.0, 0.0].iter().flat_map(|f| f.to_le_bytes()).collect();
        rec("REFR", form_id, flags, vec![sub("NAME", base.to_le_bytes().to_vec()), sub("DATA", data)])
    }

    fn plugin(name: &str, masters: &[&str], root_items: Vec<ParsedItem>) -> ParsedPlugin {
        let header = esp_authoring_core::plugin_runtime::ParsedPluginHeader {
            version: 1.0,
            num_records: 0,
            next_object_id: 0x800,
            author: String::new(),
            description: String::new(),
            masters: masters.iter().map(|m| m.to_string()).collect(),
            master_sizes: Vec::new(),
            overridden_forms: Vec::new(),
            flags: 0,
            extra_subrecords: Vec::new(),
            version_control: 0,
            form_version: None,
            version2: None,
            hedr_raw: None,
            raw_subrecords: Vec::new(),
        };
        ParsedPlugin { plugin_name: name.into(), file_path: String::new(), header_size: 24, header, root_items, game: Some("fo4".into()) }
    }

    /// A world tree: WRLD + children with one exterior cell (0,0) holding `land` and `refs`.
    fn world_tree(wrld: u32, cell: u32, land: Option<ParsedRecord>, refs: Vec<ParsedRecord>) -> ParsedItem {
        let grid: Vec<u8> = [0i32, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut temporary: Vec<ParsedItem> = land.into_iter().map(ParsedItem::Record).collect();
        temporary.extend(refs.into_iter().map(ParsedItem::Record));
        let child = group(cell.to_le_bytes(), CELL_CHILD_GROUP, vec![ParsedItem::Group(group(cell.to_le_bytes(), TEMPORARY_GROUP, temporary))]);
        let children = group(wrld.to_le_bytes(), 1, vec![ParsedItem::Record(rec("CELL", cell, 0, vec![sub("XCLC", grid)])), ParsedItem::Group(child)]);
        ParsedItem::Group(group(*b"WRLD", 0, vec![ParsedItem::Record(rec("WRLD", wrld, 0, vec![edid("Wasteland")])), ParsedItem::Group(children)]))
    }

    fn stat(form_id: u32, name: &str) -> ParsedRecord {
        rec("STAT", form_id, 0, vec![edid(name)])
    }

    fn projection(full: &ParsedPlugin) -> ParsedPlugin {
        let mut items = Vec::new();
        fn walk(items: &[ParsedItem], out: &mut Vec<ParsedItem>) {
            for item in items {
                match item {
                    ParsedItem::Record(r) if LOD_RECORD_GROUPS.iter().any(|s| r.signature.as_bytes() == s) => out.push(item.clone()),
                    ParsedItem::Group(g) => walk(&g.children, out),
                    _ => {}
                }
            }
        }
        walk(&full.root_items, &mut items);
        ParsedPlugin { root_items: items, ..full.clone() }
    }

    fn order(plugins: &[&ParsedPlugin]) -> LoadOrderPlugins {
        LoadOrderPlugins::from_projections(plugins.iter().map(|p| (PathBuf::from(&p.plugin_name), projection(p))).collect()).unwrap()
    }

    fn merged_refs(world: &MergedWorld) -> Vec<(u32, u32, f32)> {
        let handle = world.handle.lock().unwrap();
        let plugin = handle.plugin.as_ref().unwrap();
        let wrld = find_world(plugin, "Wasteland").unwrap();
        let mut placed = Vec::new();
        collect_world_refs(find_world_children_group(plugin, wrld.form_id).unwrap(), &mut placed);
        placed
            .iter()
            .filter(|p| p.record.flags & RECORD_FLAG_DELETED == 0)
            .map(|p| {
                let name = subrecord(p.record, "NAME").unwrap();
                let (pos, _) = decode_refr_data(subrecord(p.record, "DATA").unwrap()).unwrap();
                (p.record.form_id, u32::from_le_bytes(name.try_into().unwrap()), pos[0])
            })
            .collect()
    }

    /// Base.esm defines the world, a STAT and two refs; Mod.esp (masters differ in order: a light
    /// Patch.esl loads between) moves one ref, deletes the other, adds its own on its own STAT.
    fn fixture() -> (ParsedPlugin, ParsedPlugin, ParsedPlugin) {
        let base = plugin(
            "Base.esm",
            &[],
            vec![
                ParsedItem::Group(group(*b"STAT", 0, vec![ParsedItem::Record(stat(0x0000_0900, "Rock"))])),
                world_tree(0x0000_0100, 0x0000_0200, Some(rec("LAND", 0x0000_0300, 0, vec![])), vec![refr(0x0000_0A00, 0x0000_0900, 1.0, 0), refr(0x0000_0A01, 0x0000_0900, 2.0, 0)]),
            ],
        );
        let mut patch = plugin("Patch.esl", &["Base.esm"], vec![ParsedItem::Group(group(*b"STAT", 0, vec![ParsedItem::Record(stat(0x0100_0800, "Bush"))]))]);
        patch.header.flags = 0x200;
        let deleted = refr(0x0000_0A01, 0x0000_0900, 2.0, RECORD_FLAG_DELETED);
        let modded = plugin(
            "Mod.esp",
            &["Base.esm", "Patch.esl"],
            vec![
                ParsedItem::Group(group(*b"STAT", 0, vec![ParsedItem::Record(stat(0x0200_0900, "Cactus"))])),
                world_tree(0x0000_0100, 0x0000_0200, None, vec![refr(0x0000_0A00, 0x0000_0900, 5.0, 0), deleted, refr(0x0200_0A00, 0x0200_0900, 7.0, 0), refr(0x0200_0A01, 0x0100_0800, 8.0, 0)]),
            ],
        );
        (base, patch, modded)
    }

    #[test]
    fn later_plugins_move_delete_and_add_refs_in_one_world() {
        let (base, patch, modded) = fixture();
        let order = order(&[&base, &patch, &modded]);
        let indexed: Vec<(usize, ParsedPlugin)> = vec![(0, base), (2, modded)];
        let world = order.merge_world(0x0000_0100, &indexed).unwrap();
        // Full plugins take the runtime indexes 0 (Base) and 1 (Mod); the light Patch.esl comes after.
        assert_eq!(
            merged_refs(&world),
            vec![(0x0000_0A00, 0x0000_0900, 5.0), (0x0100_0A00, 0x0100_0900, 7.0), (0x0100_0A01, 0x0200_0800, 8.0)]
        );
        assert!(!world.edits_land, "only the defining plugin has LAND");
        assert_eq!(world.refs_by_plugin, [("Base.esm".to_string(), 2), ("Mod.esp".to_string(), 4)]);
        let handle = world.handle.lock().unwrap();
        assert_eq!(handle.plugin.as_ref().unwrap().header.masters, ["Base.esm", "Mod.esp", "Patch.esl"]);
        assert!(resolve_base_record(&handle, 0x0200_0800).is_some_and(|b| b.editor_id == "Bush"));
        assert!(resolve_base_record(&handle, 0x0100_0900).is_some_and(|b| b.editor_id == "Cactus"));
    }

    #[test]
    fn the_last_plugin_in_load_order_wins_a_base_record() {
        let (base, _, _) = fixture();
        let over = plugin("Over.esp", &["Base.esm"], vec![ParsedItem::Group(group(*b"STAT", 0, vec![ParsedItem::Record(stat(0x0000_0900, "RockLOD"))]))]);
        let world = order(&[&base, &over]).merge_world(0x0000_0100, &[(0, base.clone())]).unwrap();
        let handle = world.handle.lock().unwrap();
        assert_eq!(resolve_base_record(&handle, 0x0000_0900).unwrap().editor_id, "RockLOD");
        drop(handle);
        let world = order(&[&over, &base]).merge_world(0x0100_0100, &[(1, base.clone())]).unwrap();
        let handle = world.handle.lock().unwrap();
        assert_eq!(resolve_base_record(&handle, 0x0100_0900).unwrap().editor_id, "Rock", "Over.esp loads first here");
    }

    #[test]
    fn land_from_a_later_plugin_changes_the_terrain() {
        let (base, _, _) = fixture();
        let land = plugin("Land.esp", &["Base.esm"], vec![world_tree(0x0000_0100, 0x0000_0200, Some(rec("LAND", 0x0000_0300, 0, vec![sub("VHGT", vec![1])])), vec![])]);
        let order = order(&[&base, &land]);
        let world = order.merge_world(0x0000_0100, &[(0, base), (1, land)]).unwrap();
        assert!(world.edits_land);
    }

    #[test]
    fn a_kept_overlay_follows_its_plugin_into_the_merged_form_ids() {
        let (base, patch, modded) = fixture();
        let mut order = order(&[&base, &patch, &modded]);
        let entry = |reference: u32, base: u32| OverlayEntry {
            reference_form_id: reference,
            placed_base_form_id: base,
            component_index: None,
            component_base_form_id: None,
            base_signature: "ACTI".into(),
            lod_models: [Some(r"meshes\lod\x.nif".into()), None, None, None],
            force_visible: false,
        };
        // Mod.esp's own ref on Patch.esl's base, in Mod.esp's master indexes.
        order.plugins[2].overlay = vec![entry(0x0200_0A01, 0x0100_0800)];
        let world = order.merge_world(0x0000_0100, &[(0, base), (2, modded)]).unwrap();
        assert_eq!(world.overlay_entries, 1);
        let handle = world.handle.lock().unwrap();
        assert!(handle.object_lod_overlay.as_ref().unwrap().parent(0x0100_0A01, 0x0200_0800).is_some());
    }

    #[test]
    fn worlds_list_every_plugin_carrying_the_world_record() {
        let (base, patch, modded) = fixture();
        assert_eq!(
            order(&[&base, &patch, &modded]).worlds(),
            vec![LoadOrderWorld { editor_id: "Wasteland".into(), plugins: vec!["Base.esm".into(), "Mod.esp".into()] }]
        );
    }
}
