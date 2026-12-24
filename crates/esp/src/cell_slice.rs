use super::*;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

#[derive(Default, Serialize)]
struct WorldspaceTerrainIdsPayload {
    world_form_id: Option<u32>,
    world_editor_id: String,
    cells: Vec<WorldspaceTerrainCellIds>,
    warnings: Vec<String>,
    timing: BTreeMap<String, u128>,
}

#[derive(Serialize)]
struct WorldspaceTerrainCellIds {
    x: i32,
    y: i32,
    cell_form_id: u32,
    cell_editor_id: String,
    land_form_id: Option<u32>,
}

#[derive(Default, Serialize)]
struct WaterManifestPayload {
    default_water_object_id: u32,
    cells: Vec<WaterManifestCell>,
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct WaterManifestCell {
    x: i32,
    y: i32,
    height: f32,
}

const VALID_WATER_HEIGHT_LIMIT: f32 = 1.0e8;

fn render_form_key(plugin: &ParsedPlugin, raw_form_id: u32) -> String {
    let own_name: Arc<str> = Arc::from(plugin.plugin_name.as_str());
    resolve_form_id_to_form_key(raw_form_id, &own_name, &plugin.header.masters).render()
}

fn subrecord_data(record: &ParsedRecord, signature: &str) -> Option<Bytes> {
    effective_subrecords_for_record(record)
        .iter()
        .find(|sub| sub.signature.as_str() == signature)
        .map(|sub| sub.data.clone())
}

fn editor_id(record: &ParsedRecord) -> String {
    editor_id_from_effective_subrecords(&effective_subrecords_for_record(record))
}

fn cell_grid(record: &ParsedRecord) -> Option<(i32, i32)> {
    let xclc = subrecord_data(record, "XCLC")?;
    if xclc.len() < 8 {
        return None;
    }
    let x = i32::from_le_bytes([xclc[0], xclc[1], xclc[2], xclc[3]]);
    let y = i32::from_le_bytes([xclc[4], xclc[5], xclc[6], xclc[7]]);
    Some((x, y))
}

fn inside_bounds(x: i32, y: i32, min_x: i32, min_y: i32, max_x: i32, max_y: i32) -> bool {
    min_x <= x && x <= max_x && min_y <= y && y <= max_y
}

fn decode_group_form_id(group: &ParsedGroup) -> Option<u32> {
    Some(u32::from_le_bytes(group.label))
}

fn collect_group_records<'a>(
    group: &'a ParsedGroup,
    signature: &str,
    records: &mut Vec<&'a ParsedRecord>,
) {
    for child in &group.children {
        match child {
            ParsedItem::Record(record) if record.signature.as_str() == signature => {
                records.push(record);
            }
            ParsedItem::Group(child_group) => {
                collect_group_records(child_group, signature, records);
            }
            _ => {}
        }
    }
}

fn top_group<'a>(plugin: &'a ParsedPlugin, signature: &str) -> Option<&'a ParsedGroup> {
    let wanted = signature.as_bytes();
    if wanted.len() != 4 {
        return None;
    }
    plugin.root_items.iter().find_map(|item| {
        let ParsedItem::Group(group) = item else {
            return None;
        };
        if group.group_type == 0 && group.label == [wanted[0], wanted[1], wanted[2], wanted[3]] {
            Some(group)
        } else {
            None
        }
    })
}

fn find_world<'a>(
    plugin: &'a ParsedPlugin,
    worldspace_editor_id: &str,
) -> (Option<&'a ParsedRecord>, Vec<String>) {
    let mut warnings = Vec::new();
    let Some(wrld_group) = top_group(plugin, "WRLD") else {
        warnings.push("WRLD top group not found".to_string());
        return (None, warnings);
    };
    for item in &wrld_group.children {
        let ParsedItem::Record(record) = item else {
            continue;
        };
        if record.signature.as_str() != "WRLD" {
            continue;
        }
        if editor_id(record).eq_ignore_ascii_case(worldspace_editor_id) {
            return (Some(record), warnings);
        }
    }
    warnings.push(format!("worldspace not found: {worldspace_editor_id}"));
    (None, warnings)
}

fn find_world_children_group<'a>(
    wrld_group: &'a ParsedGroup,
    world_form_id: u32,
) -> Option<&'a ParsedGroup> {
    wrld_group.children.iter().find_map(|item| {
        let ParsedItem::Group(group) = item else {
            return None;
        };
        if group.group_type == 1 && decode_group_form_id(group) == Some(world_form_id) {
            Some(group)
        } else {
            None
        }
    })
}

fn top_group_mut<'a>(plugin: &'a mut ParsedPlugin, signature: &str) -> Option<&'a mut ParsedGroup> {
    let wanted = signature.as_bytes();
    if wanted.len() != 4 {
        return None;
    }
    plugin.root_items.iter_mut().find_map(|item| {
        let ParsedItem::Group(group) = item else {
            return None;
        };
        if group.group_type == 0 && group.label == [wanted[0], wanted[1], wanted[2], wanted[3]] {
            Some(group)
        } else {
            None
        }
    })
}

fn direct_world_persistent_cell_id(world_children: &ParsedGroup) -> Option<u32> {
    world_children.children.iter().find_map(|item| {
        let ParsedItem::Record(record) = item else {
            return None;
        };
        (record.signature.as_str() == "CELL").then_some(record.form_id)
    })
}

fn collect_cell_child_groups<'a>(group: &'a ParsedGroup, out: &mut BTreeMap<u32, &'a ParsedGroup>) {
    if group.group_type == CELL_CHILD_GROUP {
        if let Some(cell_form_id) = decode_group_form_id(group) {
            out.entry(cell_form_id).or_insert(group);
        }
    }
    for item in &group.children {
        if let ParsedItem::Group(child_group) = item {
            collect_cell_child_groups(child_group, out);
        }
    }
}

/// Every record nested under a cell's child group (group type 6), across persistent (8) and temporary (9)
/// subgroups, as `{form_key, signature, group_type}`. Works for interior (under CELL) and exterior (under WRLD)
/// cells: the child group walker is keyed by cell form id. Base/transform resolution is left to the caller.
pub fn plugin_handle_collect_cell_children_json(
    handle_id: u64,
    cell_form_id: u32,
) -> EspResult<String> {
    #[derive(serde::Serialize)]
    struct ChildEntry {
        form_id: u32,
        form_key: String,
        signature: String,
        group_type: i32,
    }

    fn walk(plugin: &ParsedPlugin, group: &ParsedGroup, out: &mut Vec<ChildEntry>) {
        for item in &group.children {
            match item {
                ParsedItem::Record(record) => out.push(ChildEntry {
                    form_id: record.form_id,
                    form_key: render_form_key(plugin, record.form_id),
                    signature: record.signature.to_string(),
                    group_type: group.group_type,
                }),
                ParsedItem::Group(child) => walk(plugin, child, out),
            }
        }
    }

    let store = plugin_handle_store_ref().lock().unwrap();
    let slot = store
        .get(&handle_id)
        .ok_or_else(|| EspError::key(format!("unknown plugin handle: {handle_id}")))?;
    let plugin = &slot.parsed;

    if slot.is_lazy() {
        let out: Vec<ChildEntry> = slot
            .lazy_cell_children(cell_form_id)
            .map_err(EspError::value)?
            .into_iter()
            .map(|(group_type, record)| ChildEntry {
                form_id: record.form_id,
                form_key: render_form_key(plugin, record.form_id),
                signature: record.signature.to_string(),
                group_type,
            })
            .collect();
        return serde_json::to_string(&out).map_err(|err| {
            EspError::value(format!("failed to encode cell children: {err}"))
        });
    }

    let mut child_groups_by_cell = BTreeMap::new();
    for item in &plugin.root_items {
        if let ParsedItem::Group(group) = item {
            collect_cell_child_groups(group, &mut child_groups_by_cell);
        }
    }

    let target = cell_form_id & 0x00FF_FFFF;
    let exact_target = (cell_form_id > 0x00FF_FFFF).then_some(cell_form_id);
    let mut out: Vec<ChildEntry> = Vec::new();
    if let Some((_, child_group)) = child_groups_by_cell
        .iter()
        .find(|(key, _)| exact_target.map_or((**key & 0x00FF_FFFF) == target, |raw| **key == raw))
    {
        walk(plugin, child_group, &mut out);
    }
    serde_json::to_string(&out)
        .map_err(|err| EspError::value(format!("failed to encode cell children: {err}")))
}

pub fn plugin_handle_collect_worldspace_terrain_ids_json(
    handle_id: u64,
    worldspace_editor_id: &str,
    min_x: i32,
    min_y: i32,
    max_x: i32,
    max_y: i32,
) -> Result<String, String> {
    let total_start = Instant::now();
    let mut payload = WorldspaceTerrainIdsPayload::default();
    let store = plugin_handle_store_ref()
        .lock()
        .map_err(|e| format!("plugin handle store lock poisoned: {e}"))?;
    let slot = store
        .get(&handle_id)
        .ok_or_else(|| format!("unknown plugin handle: {handle_id}"))?;
    let plugin = &slot.parsed;

    let lookup_start = Instant::now();
    let Some(wrld_group) = top_group(plugin, "WRLD") else {
        payload
            .warnings
            .push(format!("WRLD top group not found: {worldspace_editor_id}"));
        payload.timing.insert(
            "world_lookup_ms".to_string(),
            lookup_start.elapsed().as_millis(),
        );
        payload
            .timing
            .insert("total_ms".to_string(), total_start.elapsed().as_millis());
        return serde_json::to_string(&payload)
            .map_err(|err| format!("failed to encode terrain ids: {err}"));
    };
    let (world_record, warnings) = find_world(plugin, worldspace_editor_id);
    payload.warnings.extend(warnings);
    let Some(world_record) = world_record else {
        payload.timing.insert(
            "world_lookup_ms".to_string(),
            lookup_start.elapsed().as_millis(),
        );
        payload
            .timing
            .insert("total_ms".to_string(), total_start.elapsed().as_millis());
        return serde_json::to_string(&payload)
            .map_err(|err| format!("failed to encode terrain ids: {err}"));
    };
    payload.world_form_id = Some(world_record.form_id & 0x00FF_FFFF);
    payload.world_editor_id = editor_id(world_record);
    let Some(world_children) = find_world_children_group(wrld_group, world_record.form_id) else {
        payload.warnings.push(format!(
            "world children group not found: {worldspace_editor_id}"
        ));
        payload.timing.insert(
            "world_lookup_ms".to_string(),
            lookup_start.elapsed().as_millis(),
        );
        payload
            .timing
            .insert("total_ms".to_string(), total_start.elapsed().as_millis());
        return serde_json::to_string(&payload)
            .map_err(|err| format!("failed to encode terrain ids: {err}"));
    };
    payload.timing.insert(
        "world_lookup_ms".to_string(),
        lookup_start.elapsed().as_millis(),
    );

    let traversal_start = Instant::now();
    // A whole-worldspace regen passes the full-extent sentinel (max == -1). The terrain emit resolves it from the BTD
    // header bounds, but this collector runs earlier with no header, so honor the sentinel here: applying inside_bounds
    // literally evaluates `min <= x <= -1`, drops every cell and preserves no exterior CELL FormID/EDID.
    let full_extent = max_x == -1 && max_y == -1;
    let persistent_cell_id = direct_world_persistent_cell_id(world_children);
    let mut child_groups_by_cell = BTreeMap::new();
    collect_cell_child_groups(world_children, &mut child_groups_by_cell);
    let mut cells = Vec::new();
    collect_group_records(world_children, "CELL", &mut cells);
    for cell in cells {
        if persistent_cell_id == Some(cell.form_id) {
            continue;
        }
        let Some((grid_x, grid_y)) = cell_grid(cell) else {
            continue;
        };
        if !full_extent && !inside_bounds(grid_x, grid_y, min_x, min_y, max_x, max_y) {
            continue;
        }
        let land_form_id = child_groups_by_cell
            .get(&cell.form_id)
            .and_then(|child_group| {
                let mut lands = Vec::new();
                collect_group_records(child_group, "LAND", &mut lands);
                lands.first().map(|land| land.form_id & 0x00FF_FFFF)
            });
        payload.cells.push(WorldspaceTerrainCellIds {
            x: grid_x,
            y: grid_y,
            cell_form_id: cell.form_id & 0x00FF_FFFF,
            cell_editor_id: editor_id(cell),
            land_form_id,
        });
    }
    payload.timing.insert(
        "cell_traversal_ms".to_string(),
        traversal_start.elapsed().as_millis(),
    );
    payload
        .timing
        .insert("total_ms".to_string(), total_start.elapsed().as_millis());
    serde_json::to_string(&payload).map_err(|err| format!("failed to encode terrain ids: {err}"))
}

/// Result of grafting reused terrain + navmesh from a prior FO4 output ESM.
#[derive(Default)]
pub struct GraftTerrainReport {
    pub cells: usize,
    pub lands: usize,
    pub navms: usize,
    pub txst: usize,
    pub ltex: usize,
    pub gras: usize,
    /// All grafted OWN object-ids (CELL/LAND/NAVM/TXST/LTEX/GRAS), masked to 24 bits. The `graft_terrain` phase reserves
    /// them in the run mapper so no later phase re-allocates one.
    pub object_ids: Vec<u32>,
    pub warnings: Vec<String>,
}

struct GraftedWorldBlocks {
    editor_id: String,
    blocks: Vec<ParsedItem>,
}

struct TerrainGraftSource {
    worlds: Vec<GraftedWorldBlocks>,
    terrain_records: Vec<ParsedRecord>,
    masters: Vec<String>,
    report: GraftTerrainReport,
    reservation_object_ids: Vec<u32>,
}

/// Recursively clones a worldspace group keeping only terrain records (CELL/LAND/NAVM) and structural group shells.
/// Placed children (REFR/ACHR/...) and the per-cell PERSISTENT group are dropped so the normal record phases
/// repopulate them; empty group shells are pruned. Counts and object-ids accumulate into `report`.
fn clone_terrain_only_group(group: &ParsedGroup, report: &mut GraftTerrainReport) -> ParsedGroup {
    let mut out = ParsedGroup {
        label: group.label,
        group_type: group.group_type,
        tail: group.tail.clone(),
        children: Vec::new(),
    };
    for child in &group.children {
        match child {
            ParsedItem::Record(record) => match record.signature.as_str() {
                "CELL" => {
                    report.cells += 1;
                    report.object_ids.push(record.form_id & 0x00FF_FFFF);
                    out.children.push(ParsedItem::Record(record.clone()));
                }
                "LAND" => {
                    report.lands += 1;
                    report.object_ids.push(record.form_id & 0x00FF_FFFF);
                    out.children.push(ParsedItem::Record(record.clone()));
                }
                "NAVM" => {
                    report.navms += 1;
                    report.object_ids.push(record.form_id & 0x00FF_FFFF);
                    out.children.push(ParsedItem::Record(record.clone()));
                }
                _ => {}
            },
            ParsedItem::Group(child_group) => {
                if child_group.group_type == PERSISTENT_GROUP {
                    continue;
                }
                let cloned = clone_terrain_only_group(child_group, report);
                if !cloned.children.is_empty() {
                    out.children.push(ParsedItem::Group(cloned));
                }
            }
        }
    }
    out
}

fn extract_terrain_graft_source(plugin: &ParsedPlugin) -> Result<TerrainGraftSource, String> {
    let mut report = GraftTerrainReport::default();
    let wrld_group =
        top_group(plugin, "WRLD").ok_or_else(|| "cache: WRLD top group not found".to_string())?;

    let mut worlds = Vec::new();
    for item in &wrld_group.children {
        let ParsedItem::Record(world_record) = item else {
            continue;
        };
        if world_record.signature.as_str() != "WRLD" {
            continue;
        }
        let Some(world_children) = find_world_children_group(wrld_group, world_record.form_id)
        else {
            continue;
        };
        let mut blocks = Vec::new();
        for child in &world_children.children {
            if let ParsedItem::Group(group) = child {
                if group.group_type == EXTERIOR_CELL_BLOCK {
                    blocks.push(ParsedItem::Group(clone_terrain_only_group(
                        group,
                        &mut report,
                    )));
                }
            }
        }
        if !blocks.is_empty() {
            worlds.push(GraftedWorldBlocks {
                editor_id: editor_id(world_record),
                blocks,
            });
        }
    }

    let mut terrain_records = Vec::new();
    for sig in ["TXST", "LTEX", "GRAS"] {
        if let Some(group) = top_group(plugin, sig) {
            let mut records = Vec::new();
            collect_group_records(group, sig, &mut records);
            terrain_records.extend(records.into_iter().cloned());
        }
    }

    let mut reservation_object_ids = report.object_ids.clone();
    reservation_object_ids.extend(
        terrain_records
            .iter()
            .map(|record| record.form_id & 0x00FF_FFFF),
    );
    reservation_object_ids.retain(|object_id| *object_id != 0);
    reservation_object_ids.sort_unstable();
    reservation_object_ids.dedup();

    Ok(TerrainGraftSource {
        worlds,
        terrain_records,
        masters: plugin.header.masters.clone(),
        report,
        reservation_object_ids,
    })
}

/// Return every object-id the terrain graft may introduce so generated record
/// allocation can reserve the graft's namespace before translation starts.
pub fn graft_terrain_navmesh_object_ids_from_handle(
    cache_handle_id: u64,
) -> Result<Vec<u32>, String> {
    let store = plugin_handle_store_ref()
        .lock()
        .map_err(|e| format!("plugin handle store lock poisoned: {e}"))?;
    let cache = store
        .get(&cache_handle_id)
        .ok_or_else(|| format!("unknown cache plugin handle: {cache_handle_id}"))?;
    Ok(extract_terrain_graft_source(&cache.parsed)?.reservation_object_ids)
}

fn recontextualize_grafted_master_context(
    worlds: &mut [GraftedWorldBlocks],
    terrain_records: &mut [ParsedRecord],
    cache_masters: &[String],
    target_masters: &[String],
) {
    if cache_masters == target_masters {
        return;
    }
    let source_own_index = cache_masters.len() as u8;
    let target_own_index = target_masters.len() as u8;
    for world in worlds {
        remap_formids_in_items(
            &mut world.blocks,
            cache_masters,
            target_masters,
            source_own_index,
            target_own_index,
        );
    }
    for record in terrain_records {
        remap_formids_in_record(
            record,
            cache_masters,
            target_masters,
            source_own_index,
            target_own_index,
        );
    }
}

/// Grafts exterior terrain (CELL shells + LAND), navmesh (NAVM) and terrain-texture records (TXST/LTEX/GRAS) from a
/// prior FO4 output ESM (`cache_handle_id`) into a freshly built FO4 target plugin (`target_handle_id`), preserving
/// FormIDs. Cloned records are recontextualized when master lists differ; placed children are stripped from each
/// cell child group so the normal record phases repopulate them.
pub fn graft_terrain_navmesh_from_handle(
    cache_handle_id: u64,
    target_handle_id: u64,
) -> Result<GraftTerrainReport, String> {
    let mut store = plugin_handle_store_ref()
        .lock()
        .map_err(|e| format!("plugin handle store lock poisoned: {e}"))?;

    let TerrainGraftSource {
        mut worlds,
        terrain_records: mut cache_terrain_records,
        masters: cache_masters,
        mut report,
        ..
    } = {
        let cache = store
            .get(&cache_handle_id)
            .ok_or_else(|| format!("unknown cache plugin handle: {cache_handle_id}"))?;
        extract_terrain_graft_source(&cache.parsed)?
    };

    let target = store
        .get_mut(&target_handle_id)
        .ok_or_else(|| format!("unknown target plugin handle: {target_handle_id}"))?;
    let target_masters = target.parsed.header.masters.clone();
    if target_masters != cache_masters {
        let missing_masters: Vec<&str> = cache_masters
            .iter()
            .filter(|master| {
                !target_masters
                    .iter()
                    .any(|candidate| candidate.eq_ignore_ascii_case(master))
            })
            .map(String::as_str)
            .collect();
        if !missing_masters.is_empty() {
            report.warnings.push(format!(
                "cache masters absent from target: {}",
                missing_masters.join(", ")
            ));
        }
        recontextualize_grafted_master_context(
            &mut worlds,
            &mut cache_terrain_records,
            &cache_masters,
            &target_masters,
        );
    }
    let header_size = target.parsed.header_size;
    let game = target.parsed.game.clone();

    // Existing top-level terrain-texture ids: skip grafting any the target already
    // has (the translator may emit non-terrain TXST); only terrain records are added.
    let mut existing_texture_ids: BTreeSet<u32> = BTreeSet::new();
    for sig in ["TXST", "LTEX", "GRAS"] {
        if let Some(group) = top_group(&target.parsed, sig) {
            let mut recs = Vec::new();
            collect_group_records(group, sig, &mut recs);
            existing_texture_ids.extend(recs.iter().map(|r| r.form_id));
        }
    }

    for world in worlds {
        let world_form_id = {
            let (world_record, warnings) = find_world(&target.parsed, &world.editor_id);
            report.warnings.extend(warnings);
            match world_record {
                Some(record) => record.form_id,
                None => {
                    report.warnings.push(format!(
                        "target: worldspace not found, terrain graft skipped: {}",
                        world.editor_id
                    ));
                    continue;
                }
            }
        };
        let wrld_group = top_group_mut(&mut target.parsed, "WRLD")
            .ok_or_else(|| "target: WRLD top group not found".to_string())?;
        let world_children =
            ensure_world_children_group(&mut wrld_group.children, world_form_id, header_size);
        let new_labels: BTreeSet<[u8; 4]> = world
            .blocks
            .iter()
            .filter_map(|item| match item {
                ParsedItem::Group(g) => Some(g.label),
                _ => None,
            })
            .collect();
        world_children.children.retain(|item| {
            !matches!(item, ParsedItem::Group(g)
                if g.group_type == EXTERIOR_CELL_BLOCK && new_labels.contains(&g.label))
        });
        world_children.children.extend(world.blocks);
    }

    for record in cache_terrain_records {
        if existing_texture_ids.contains(&record.form_id) {
            continue;
        }
        match record.signature.as_str() {
            "TXST" => report.txst += 1,
            "LTEX" => report.ltex += 1,
            "GRAS" => report.gras += 1,
            _ => {}
        }
        report.object_ids.push(record.form_id & 0x00FF_FFFF);
        ensure_top_group_and_add(
            &mut target.parsed.root_items,
            record,
            header_size,
            game.as_deref(),
        );
    }

    // Grafted records bypass the run mapper, so raise the on-disk object-id
    // counter past every grafted id, or build_esp/CK could re-hand a
    // grafted id to a new record.
    if let Some(max_local) = report.object_ids.iter().copied().max() {
        target.parsed.header.next_object_id =
            target.parsed.header.next_object_id.max(max_local + 1);
    }

    target.record_count_cache = None;
    target.invalidate_index_sections();
    Ok(report)
}

pub fn plugin_handle_collect_water_manifest_json(
    handle_id: u64,
    worldspace_editor_id: &str,
) -> EspResult<String> {
    let mut payload = WaterManifestPayload {
        default_water_object_id: 0x0C8633,
        ..WaterManifestPayload::default()
    };

    let store = plugin_handle_store_ref().lock().unwrap();
    let slot = store
        .get(&handle_id)
        .ok_or_else(|| EspError::key(format!("unknown plugin handle: {handle_id}")))?;
    let (world_record, warnings) = find_world(&slot.parsed, worldspace_editor_id);
    payload.warnings.extend(warnings);
    if let Some(world_record) = world_record {
        if let Some(wrld_group) = top_group(&slot.parsed, "WRLD") {
            if let Some(world_children) =
                find_world_children_group(wrld_group, world_record.form_id)
            {
                collect_exterior_cell_water_manifest_cells(world_children, &mut payload);
            } else {
                payload.warnings.push(format!(
                    "world children group not found: {worldspace_editor_id}"
                ));
            }
        }
    }

    serde_json::to_string(&payload)
        .map_err(|err| EspError::value(format!("failed to encode water manifest: {err}")))
}

fn collect_exterior_cell_water_manifest_cells(
    world_children: &ParsedGroup,
    payload: &mut WaterManifestPayload,
) {
    let persistent_cell_id = direct_world_persistent_cell_id(world_children);
    let mut exterior_cells = Vec::new();
    collect_group_records(world_children, "CELL", &mut exterior_cells);
    let mut cells = BTreeMap::new();
    for cell in exterior_cells {
        if persistent_cell_id == Some(cell.form_id) {
            continue;
        }
        let Some((x, y)) = cell_grid(cell) else {
            continue;
        };
        let Some(data) = subrecord_data(cell, "XCLW") else {
            continue;
        };
        if data.len() < 4 {
            payload.warnings.push(format!(
                "CELL XCLW is shorter than 4 bytes: {:06X}",
                cell.form_id & 0x00FF_FFFF
            ));
            continue;
        }
        let height = f32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        if !is_valid_water_height(height) {
            continue;
        }
        let entry = cells.entry((x, y)).or_insert(height);
        *entry = f32::max(*entry, height);
    }
    payload.cells = cells
        .into_iter()
        .map(|((x, y), height)| WaterManifestCell { x, y, height })
        .collect();
}

fn is_valid_water_height(value: f32) -> bool {
    value.is_finite() && value.abs() < VALID_WATER_HEIGHT_LIMIT
}

#[cfg(test)]
mod tests {
    fn find_world_children_group_mut<'a>(
        wrld_group: &'a mut ParsedGroup,
        world_form_id: u32,
    ) -> Option<&'a mut ParsedGroup> {
        wrld_group.children.iter_mut().find_map(|item| {
            let ParsedItem::Group(group) = item else {
                return None;
            };
            if group.group_type == 1 && decode_group_form_id(group) == Some(world_form_id) {
                Some(group)
            } else {
                None
            }
        })
    }

    use super::*;

    fn subrecord(signature: &str, data: Vec<u8>) -> ParsedSubrecord {
        ParsedSubrecord {
            signature: SmolStr::new(signature),
            data: Bytes::from(data),
            semantic_type: None,
        }
    }

    fn plain_group(group_type: i32, label: [u8; 4], children: Vec<ParsedItem>) -> ParsedGroup {
        ParsedGroup {
            label,
            group_type,
            tail: Bytes::new(),
            children,
        }
    }

    #[test]
    fn clone_terrain_only_keeps_land_navm_drops_placed() {
        let cell_id = 0x000801u32;
        let temp = plain_group(
            TEMPORARY_GROUP,
            cell_id.to_le_bytes(),
            vec![
                ParsedItem::Record(record("LAND", 0x000803, None)),
                ParsedItem::Record(record("NAVM", 0x000804, None)),
                ParsedItem::Record(record("REFR", 0x000805, None)),
            ],
        );
        let persistent = plain_group(
            PERSISTENT_GROUP,
            cell_id.to_le_bytes(),
            vec![ParsedItem::Record(record("REFR", 0x000806, None))],
        );
        let child_group = plain_group(
            CELL_CHILD_GROUP,
            cell_id.to_le_bytes(),
            vec![ParsedItem::Group(persistent), ParsedItem::Group(temp)],
        );
        let subblock = plain_group(
            EXTERIOR_CELL_SUBBLOCK,
            [0, 0, 0, 0],
            vec![
                ParsedItem::Record(cell_record(cell_id, "TestCell", 3, -2)),
                ParsedItem::Group(child_group),
            ],
        );
        let block = plain_group(
            EXTERIOR_CELL_BLOCK,
            [0, 0, 0, 0],
            vec![ParsedItem::Group(subblock)],
        );

        let mut report = GraftTerrainReport::default();
        let cloned = clone_terrain_only_group(&block, &mut report);

        assert_eq!(report.cells, 1);
        assert_eq!(report.lands, 1);
        assert_eq!(report.navms, 1);

        let mut lands = Vec::new();
        collect_group_records(&cloned, "LAND", &mut lands);
        assert_eq!(lands.len(), 1);
        let mut navms = Vec::new();
        collect_group_records(&cloned, "NAVM", &mut navms);
        assert_eq!(navms.len(), 1);
        let mut refrs = Vec::new();
        collect_group_records(&cloned, "REFR", &mut refrs);
        assert!(refrs.is_empty(), "placed children must be stripped");
        let mut cells = Vec::new();
        collect_group_records(&cloned, "CELL", &mut cells);
        assert_eq!(cells.len(), 1);

        fn has_group_type(group: &ParsedGroup, group_type: i32) -> bool {
            group.group_type == group_type
                || group.children.iter().any(
                    |child| matches!(child, ParsedItem::Group(g) if has_group_type(g, group_type)),
                )
        }
        assert!(
            !has_group_type(&cloned, PERSISTENT_GROUP),
            "per-cell persistent group must be dropped"
        );
        assert!(
            has_group_type(&cloned, TEMPORARY_GROUP),
            "temporary group (holding LAND/NAVM) must be kept"
        );

        for id in [0x000801u32, 0x000803, 0x000804] {
            assert!(
                report.object_ids.contains(&id),
                "object_ids must include {id:06X}"
            );
        }
        assert!(
            !report.object_ids.contains(&0x000805),
            "stripped placed child id must not be reserved"
        );
    }

    #[test]
    fn graft_master_context_rebases_navmesh_and_terrain_ids() {
        let cache_masters = vec![
            "Fallout4.esm".to_string(),
            "DLCRobot.esm".to_string(),
            "DLCworkshop01.esm".to_string(),
            "DLCCoast.esm".to_string(),
            "DLCworkshop02.esm".to_string(),
            "DLCworkshop03.esm".to_string(),
            "DLCNukaWorld.esm".to_string(),
        ];
        let mut target_masters = cache_masters.clone();
        target_masters.push("XDI.esm".to_string());

        let source_world_id: u32 = 0x0725DA15;
        let source_cell_id: u32 = 0x07263D52;
        let source_navm_id: u32 = 0x07606004;
        let source_linked_navm_id: u32 = 0x07606005;
        let source_door_id: u32 = 0x07012345;
        let mut edge_row = [0u8; 11];
        edge_row[4..8].copy_from_slice(&source_linked_navm_id.to_le_bytes());
        let nvnm = crate::nvnm::NvnmPayload {
            version: 15,
            flags: 0,
            parent: crate::nvnm::NvnmParent::Exterior {
                world: source_world_id,
                grid_x: -26,
                grid_y: 22,
            },
            vertices: Vec::new(),
            triangles: Vec::new(),
            edge_links: vec![crate::nvnm::NvnmEdgeLink { row: edge_row }],
            door_refs: vec![crate::nvnm::NvnmDoorRef {
                triangle_index: 0,
                padding: [0; 4],
                door_ref_form_id: source_door_id,
            }],
            cover_array: Vec::new(),
            cover_triangle_mappings: Vec::new(),
            waypoints: Vec::new(),
            grid: crate::nvnm::NvnmGrid::default(),
        };
        let mut navm = record("NAVM", source_navm_id, None);
        navm.subrecords
            .push(subrecord("NVNM", crate::nvnm::write_nvnm(&nvnm)));
        let temporary = plain_group(
            TEMPORARY_GROUP,
            source_cell_id.to_le_bytes(),
            vec![ParsedItem::Record(navm)],
        );
        let cell_children = plain_group(
            CELL_CHILD_GROUP,
            source_cell_id.to_le_bytes(),
            vec![ParsedItem::Group(temporary)],
        );
        let subblock = plain_group(
            EXTERIOR_CELL_SUBBLOCK,
            [0; 4],
            vec![
                ParsedItem::Record(cell_record(source_cell_id, "Vault76Ext", -26, 22)),
                ParsedItem::Group(cell_children),
            ],
        );
        let block = plain_group(
            EXTERIOR_CELL_BLOCK,
            [0; 4],
            vec![ParsedItem::Group(subblock)],
        );
        let mut worlds = vec![GraftedWorldBlocks {
            editor_id: "Appalachia".to_string(),
            blocks: vec![ParsedItem::Group(block)],
        }];
        let mut terrain_records = vec![record("TXST", 0x07000800, None)];

        recontextualize_grafted_master_context(
            &mut worlds,
            &mut terrain_records,
            &cache_masters,
            &target_masters,
        );

        assert_eq!(terrain_records[0].form_id, 0x08000800);
        let ParsedItem::Group(block) = &worlds[0].blocks[0] else {
            panic!("exterior block");
        };
        let ParsedItem::Group(subblock) = &block.children[0] else {
            panic!("exterior subblock");
        };
        let ParsedItem::Group(cell_children) = &subblock.children[1] else {
            panic!("cell children");
        };
        assert_eq!(u32::from_le_bytes(cell_children.label), 0x08263D52);
        let ParsedItem::Group(temporary) = &cell_children.children[0] else {
            panic!("temporary children");
        };
        assert_eq!(u32::from_le_bytes(temporary.label), 0x08263D52);
        assert!(find_record_by_form_id(&worlds[0].blocks, 0x08263D52).is_some());
        let navm = find_record_by_form_id(&worlds[0].blocks, 0x08606004).expect("NAVM");
        let payload = crate::nvnm::parse_nvnm(
            navm.subrecords
                .iter()
                .find(|subrecord| subrecord.signature.as_str() == "NVNM")
                .expect("NVNM")
                .data
                .as_ref(),
        )
        .expect("parse remapped NVNM");
        assert_eq!(
            payload.parent,
            crate::nvnm::NvnmParent::Exterior {
                world: 0x0825DA15,
                grid_x: -26,
                grid_y: 22,
            }
        );
        assert_eq!(
            u32::from_le_bytes(payload.edge_links[0].row[4..8].try_into().unwrap()),
            0x08606005
        );
        assert_eq!(payload.door_refs[0].door_ref_form_id, 0x08012345);
    }

    fn record(signature: &str, form_id: u32, editor_id: Option<&str>) -> ParsedRecord {
        let mut subrecords = Vec::new();
        if let Some(editor_id) = editor_id {
            let mut data = editor_id.as_bytes().to_vec();
            data.push(0);
            subrecords.push(subrecord("EDID", data));
        }
        ParsedRecord {
            signature: SmolStr::new(signature),
            form_id,
            flags: 0,
            version_control: 0,
            form_version: Some(131),
            version2: Some(1),
            subrecords,
            raw_payload: None,
            parse_error: None,
        }
    }

    fn cell_record(form_id: u32, editor_id: &str, x: i32, y: i32) -> ParsedRecord {
        let mut record = record("CELL", form_id, Some(editor_id));
        let mut grid = Vec::new();
        grid.extend_from_slice(&x.to_le_bytes());
        grid.extend_from_slice(&y.to_le_bytes());
        grid.extend_from_slice(&[0, 0, 0, 0]);
        record.subrecords.push(subrecord("XCLC", grid));
        record
    }

    fn top_group(signature: &str, children: Vec<ParsedItem>) -> ParsedItem {
        let bytes = signature.as_bytes();
        ParsedItem::Group(ParsedGroup {
            label: [bytes[0], bytes[1], bytes[2], bytes[3]],
            group_type: 0,
            tail: Bytes::new(),
            children,
        })
    }

    fn plugin(root_items: Vec<ParsedItem>) -> ParsedPlugin {
        ParsedPlugin {
            plugin_name: "SeventySix.esm".to_string(),
            file_path: String::new(),
            header_size: MODERN_HEADER_SIZE,
            header: ParsedPluginHeader::default_for_test(),
            root_items,
            game: Some("fo76".to_string()),
        }
    }

    #[test]
    fn water_manifest_ignores_wrld_height_for_inherited_cell() {
        let mut xclw = Vec::new();
        for (x, y) in [(-58_i16, -30_i16), (-29, 28)] {
            xclw.extend_from_slice(&y.to_le_bytes());
            xclw.extend_from_slice(&x.to_le_bytes());
        }
        let mut whgt = Vec::new();
        for height in [23_744.0_f32, 196.0] {
            whgt.extend_from_slice(&height.to_le_bytes());
        }

        let mut inherited_cell = cell_record(0x2656A6, "", -58, -30);
        inherited_cell
            .subrecords
            .push(subrecord("XCLW", f32::MAX.to_le_bytes().to_vec()));
        let mut explicit_cell = cell_record(0x2656A7, "", -29, 28);
        explicit_cell
            .subrecords
            .push(subrecord("XCLW", 196.0_f32.to_le_bytes().to_vec()));
        let root_items = projected_world_with_cell(0x25DA15, inherited_cell);
        let mut source = plugin(root_items);
        let Some(ParsedItem::Group(wrld_group)) = source.root_items.first_mut() else {
            panic!("WRLD group");
        };
        let Some(ParsedItem::Record(world)) = wrld_group.children.first_mut() else {
            panic!("WRLD record");
        };
        world.subrecords.push(subrecord("XCLW", xclw));
        world.subrecords.push(subrecord("WHGT", whgt));
        let Some(world_children) = find_world_children_group_mut(wrld_group, 0x25DA15) else {
            panic!("world children");
        };
        let Some(ParsedItem::Group(exterior_block)) = world_children.children.first_mut() else {
            panic!("exterior block");
        };
        let Some(ParsedItem::Group(exterior_subblock)) = exterior_block.children.first_mut() else {
            panic!("exterior subblock");
        };
        exterior_subblock
            .children
            .push(ParsedItem::Record(explicit_cell));
        let Some(world_children) = find_world_children_group(wrld_group, 0x25DA15) else {
            panic!("world children");
        };

        let mut payload = WaterManifestPayload {
            default_water_object_id: 0x0C8633,
            ..WaterManifestPayload::default()
        };
        collect_exterior_cell_water_manifest_cells(world_children, &mut payload);

        assert_eq!(payload.cells.len(), 1);
        assert_eq!(payload.cells[0].x, -29);
        assert_eq!(payload.cells[0].y, 28);
        assert_eq!(payload.cells[0].height, 196.0);
        assert!(payload.warnings.is_empty());
    }

    fn projected_world_with_cell(world_form_id: u32, cell: ParsedRecord) -> Vec<ParsedItem> {
        let world = record("WRLD", world_form_id, Some("APPALACHIA"));
        let cell_form_id = cell.form_id;
        let exterior_block = ParsedItem::Group(ParsedGroup {
            label: [0, 0, 0, 0],
            group_type: EXTERIOR_CELL_BLOCK,
            tail: Bytes::new(),
            children: vec![ParsedItem::Group(ParsedGroup {
                label: [0, 0, 0, 0],
                group_type: EXTERIOR_CELL_SUBBLOCK,
                tail: Bytes::new(),
                children: vec![
                    ParsedItem::Record(cell),
                    ParsedItem::Group(ParsedGroup {
                        label: cell_form_id.to_le_bytes(),
                        group_type: CELL_CHILD_GROUP,
                        tail: Bytes::new(),
                        children: Vec::new(),
                    }),
                ],
            })],
        });
        let world_children = ParsedItem::Group(ParsedGroup {
            label: world_form_id.to_le_bytes(),
            group_type: 1,
            tail: Bytes::new(),
            children: vec![exterior_block],
        });
        vec![top_group(
            "WRLD",
            vec![ParsedItem::Record(world), world_children],
        )]
    }

    fn find_record_by_form_id<'a>(
        items: &'a [ParsedItem],
        form_id: u32,
    ) -> Option<&'a ParsedRecord> {
        for item in items {
            match item {
                ParsedItem::Record(record) if record.form_id == form_id => return Some(record),
                ParsedItem::Group(group) => {
                    if let Some(record) = find_record_by_form_id(&group.children, form_id) {
                        return Some(record);
                    }
                }
                _ => {}
            }
        }
        None
    }
}
