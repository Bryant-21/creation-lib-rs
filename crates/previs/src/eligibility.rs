//! The plugin-visible half of the engine's precombine predicate (`TESObjectREFR::CanCollectObject`), shared by
//! planning and detection: reference fields, base fields, links and workshop recipes. Mesh content is checked
//! where models load.

use std::hash::Hash;

use esp_authoring_core::plugin_runtime::record_form_ids;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::load_order::{GlobalId, LoadOrderIndex};
use crate::plugin::{LoadOrder, Plugin, RecordRef, Subrecords, read_f32, read_u32, zstring};
use crate::records::{BASE_FLAG_IS_MARKER, RECORD_FLAG_DELETED};

/// Fallout4.esm `MultirefLOD`, the engine's `LODLinkDO`: the one link keyword
/// that leaves a reference combinable (`HasSafeLinkData`).
pub const MULTIREF_LOD_KEYWORD: u32 = 0x0019_5411;
const EXTERIOR_CELL_SIZE: f32 = 4096.0;
/// shortcut: the engine takes the nearest loaded workshop whose build-area
/// primitives (or location radius) hold the reference; any workshop within
/// this many cells counts here, which over-excludes near settlement borders.
/// Tighten by testing `WorkshopLinkedPrimitive` volumes
/// (`Workshop::IsLocationWithinBuildableArea`).
const WORKSHOP_REACH_CELLS: i32 = 2;
const MAX_LIST_DEPTH: usize = 8;

pub trait FormSpace: Sync {
    type Id: Copy + Eq + Hash + Send + Sync;
    fn plugins(&self) -> &[Plugin];
    fn id(&self, plugin: usize, raw: u32) -> Option<Self::Id>;
    fn winner(&self, id: Self::Id) -> Option<(usize, RecordRef)>;
}

impl FormSpace for LoadOrderIndex {
    type Id = GlobalId;

    fn plugins(&self) -> &[Plugin] {
        &self.plugins
    }

    fn id(&self, plugin: usize, raw: u32) -> Option<GlobalId> {
        Some(self.resolve(plugin, raw))
    }

    fn winner(&self, id: GlobalId) -> Option<(usize, RecordRef)> {
        self.record(id)
    }
}

/// A target plugin and its masters, with ids spelled as the target spells them.
pub struct TargetSpace<'a> {
    load_order: &'a LoadOrder,
    /// Per plugin: local master byte (its own index last) to the target's byte.
    bytes: Vec<Vec<Option<u32>>>,
}

impl<'a> TargetSpace<'a> {
    pub fn new(load_order: &'a LoadOrder) -> Self {
        let target = load_order.target();
        let bytes = load_order
            .plugins
            .iter()
            .map(|plugin| {
                plugin
                    .masters
                    .iter()
                    .map(String::as_str)
                    .chain([plugin.name.as_str()])
                    .map(|owner| target.raw_for(owner, 0).map(|raw| raw >> 24))
                    .collect()
            })
            .collect();
        Self { load_order, bytes }
    }
}

impl FormSpace for TargetSpace<'_> {
    type Id = u32;

    fn plugins(&self) -> &[Plugin] {
        &self.load_order.plugins
    }

    fn id(&self, plugin: usize, raw: u32) -> Option<u32> {
        let bytes = &self.bytes[plugin];
        let byte = ((raw >> 24) as usize).min(bytes.len() - 1);
        bytes[byte].map(|b| (b << 24) | (raw & 0x00FF_FFFF))
    }

    fn winner(&self, id: u32) -> Option<(usize, RecordRef)> {
        let (owner, object_id) = self.load_order.target().owner_of(id);
        self.load_order.plugins.iter().enumerate().rev().find_map(|(p, plugin)| {
            let raw = plugin.raw_for(owner, object_id)?;
            plugin.record(raw).map(|record| (p, record))
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Place<Id> {
    Interior(Id),
    Exterior(Id, i32, i32),
}

pub fn grid_of(data: &[u8]) -> Option<(i32, i32)> {
    let cell = |offset| read_f32(data, offset).map(|v| (v / EXTERIOR_CELL_SIZE).floor() as i32);
    Some((cell(0)?, cell(4)?))
}

pub fn reference_block(fields: &Subrecords, is_lod_link: impl Fn(u32) -> bool) -> Option<&'static str> {
    fields.iter().find_map(|(signature, data)| match &signature {
        b"VMAD" => Some("scripted"),
        b"XESP" => Some("enable parented"),
        b"XATR" => Some("attach ref"),
        b"XEMI" => Some("external emittance"),
        b"XLRT" => Some("loc ref type"),
        b"XPRM" => Some("primitive"),
        b"XLKR" if !read_u32(data, 0).is_some_and(&is_lod_link) => Some("linked to/from"),
        _ => None,
    })
}

pub fn base_block(base: &RecordRef, fields: &Subrecords) -> Option<&'static str> {
    if base.flags & BASE_FLAG_IS_MARKER != 0 {
        return Some("marker");
    }
    fields.iter().find_map(|(signature, _)| match &signature {
        b"DEST" => Some("destructible"),
        b"FTYP" => Some("forced location type"),
        _ => None,
    })
}

#[derive(Default)]
pub struct Eligibility<Id> {
    pub lod_link: Option<Id>,
    /// References another reference links to by a keyword other than
    /// MultirefLOD, from any plugin.
    pub linked: FxHashSet<Id>,
    /// Every form a script property of any plugin names. A merged reference has no 3D of its own, so a script that
    /// disables, moves or retextures one changes nothing the player sees or walks into.
    pub scripted: FxHashSet<Id>,
    /// STAT/SCOL bases a COBJ builds, directly or through a FLST (movable,
    /// storable or scrappable in workshop mode), with the plugins whose
    /// COBJ/FLST copies say so.
    pub recipes: FxHashMap<Id, FxHashSet<usize>>,
    /// Places holding a reference whose base has `WorkshopKeyword`, with the
    /// plugins placing them.
    pub workshops: FxHashMap<Place<Id>, FxHashSet<usize>>,
}

impl<Id: Copy + Eq + Hash + Send + Sync> Eligibility<Id> {
    pub fn build<S: FormSpace<Id = Id>>(space: &S) -> Self {
        let plugins = space.plugins();
        let fallout4 = plugins.iter().position(|p| p.name.eq_ignore_ascii_case("Fallout4.esm"));
        let lod_link = fallout4.and_then(|p| space.id(p, (plugins[p].self_index() << 24) | MULTIREF_LOD_KEYWORD));
        let workshop_keyword = plugins.iter().enumerate().find_map(|(p, plugin)| {
            let keyword = plugin.records_of(b"KYWD").find(|r| {
                plugin.subrecords_at(r).ok().and_then(|s| s.first(b"EDID").map(zstring)).is_some_and(|e| e.eq_ignore_ascii_case("WorkshopKeyword"))
            })?;
            space.id(p, keyword.form_id)
        });
        let per_plugin: Vec<(FxHashSet<Id>, FxHashSet<Id>, Vec<(Place<Id>, usize)>)> = (0..plugins.len())
            .into_par_iter()
            .map(|p| (linked_in(space, p, lod_link), scripted_in(space, p), workshop_refs_in(space, p, workshop_keyword)))
            .collect();
        let mut linked = FxHashSet::default();
        let mut scripted = FxHashSet::default();
        let mut workshops: FxHashMap<Place<Id>, FxHashSet<usize>> = FxHashMap::default();
        for (targets, named, sites) in per_plugin {
            linked.extend(targets);
            scripted.extend(named);
            for (place, p) in sites {
                workshops.entry(place).or_default().insert(p);
            }
        }
        Self { lod_link, linked, scripted, recipes: recipes(space), workshops }
    }

    pub fn is_lod_link(&self, keyword: Option<Id>) -> bool {
        keyword.is_some() && keyword == self.lod_link
    }

    pub fn workshops_near(&self, place: Place<Id>) -> impl Iterator<Item = &FxHashSet<usize>> {
        let candidates: Vec<Place<Id>> = match place {
            Place::Interior(_) => vec![place],
            Place::Exterior(world, x, y) => (-WORKSHOP_REACH_CELLS..=WORKSHOP_REACH_CELLS)
                .flat_map(|dx| (-WORKSHOP_REACH_CELLS..=WORKSHOP_REACH_CELLS).map(move |dy| Place::Exterior(world, x + dx, y + dy)))
                .collect(),
        };
        candidates.into_iter().filter_map(move |c| self.workshops.get(&c))
    }

    /// `Workshop::HasRecipe && Workshop::FindNearestValidWorkshop`: settlement
    /// players can move, store or scrap the reference, so it stays live.
    pub fn workshop_owned(&self, base: Id, place: Place<Id>) -> bool {
        self.recipes.contains_key(&base) && self.workshops_near(place).next().is_some()
    }
}

fn linked_in<S: FormSpace>(space: &S, p: usize, lod_link: Option<S::Id>) -> FxHashSet<S::Id> {
    let plugin = &space.plugins()[p];
    let mut targets = FxHashSet::default();
    for signature in [b"REFR", b"ACHR"] {
        for record in plugin.records_of(signature) {
            let Ok(fields) = plugin.subrecords_at(&record) else { continue };
            for (field, data) in fields.iter() {
                if &field != b"XLKR" {
                    continue;
                }
                let keyword = read_u32(data, 0).and_then(|raw| space.id(p, raw));
                if keyword.is_none() || keyword != lod_link {
                    targets.extend(read_u32(data, 4).and_then(|raw| space.id(p, raw)));
                }
            }
        }
    }
    targets
}

fn scripted_in<S: FormSpace>(space: &S, p: usize) -> FxHashSet<S::Id> {
    let plugin = &space.plugins()[p];
    plugin
        .record_order
        .par_iter()
        .filter_map(|&id| plugin.record(id))
        // Never scripted, and most of a plugin.
        .filter(|record| !matches!(&record.signature, b"CELL" | b"LAND" | b"NAVM"))
        .filter_map(|record| {
            let fields = plugin.subrecords_at(&record).ok()?;
            let scripts = fields.first(b"VMAD")?;
            // The record's signature picks the fragment layout; the FormID stays 0 so that only the scripts' own come back.
            let mut raw = record.signature.to_vec();
            raw.extend((16 + scripts.len() as u32).to_le_bytes());
            raw.extend([0; 12]);
            raw.extend([131, 0, 0, 0]);
            raw.extend(b"XXXX\x04\0");
            raw.extend((scripts.len() as u32).to_le_bytes());
            raw.extend(b"VMAD\0\0");
            raw.extend(scripts);
            record_form_ids(&raw, "fo4").ok()
        })
        .flatten_iter()
        .filter_map(|raw| space.id(p, raw))
        .collect()
}

fn workshop_refs_in<S: FormSpace>(space: &S, p: usize, keyword: Option<S::Id>) -> Vec<(Place<S::Id>, usize)> {
    let Some(keyword) = keyword else { return Vec::new() };
    let plugin = &space.plugins()[p];
    let mut is_workshop: FxHashMap<S::Id, bool> = FxHashMap::default();
    let mut sites = Vec::new();
    for (&cell, topology) in &plugin.cells {
        for record in topology.temporary.iter().chain(&topology.persistent).filter(|r| &r.signature == b"REFR") {
            let Ok(fields) = plugin.subrecords_at(record) else { continue };
            let Some(base) = fields.first(b"NAME").and_then(|d| read_u32(d, 0)).and_then(|raw| space.id(p, raw)) else { continue };
            let workshop = *is_workshop.entry(base).or_insert_with(|| has_keyword(space, base, keyword));
            if !workshop {
                continue;
            }
            let place = match topology.world {
                None => space.id(p, cell).map(Place::Interior),
                Some(world) => space.id(p, world).zip(fields.first(b"DATA").and_then(grid_of)).map(|(w, (x, y))| Place::Exterior(w, x, y)),
            };
            sites.extend(place.map(|place| (place, p)));
        }
    }
    sites
}

fn has_keyword<S: FormSpace>(space: &S, base: S::Id, keyword: S::Id) -> bool {
    let Some((p, record)) = space.winner(base) else { return false };
    let Ok(fields) = space.plugins()[p].subrecords_at(&record) else { return false };
    fields
        .first(b"KWDA")
        .is_some_and(|data| data.chunks_exact(4).any(|raw| space.id(p, u32::from_le_bytes(raw.try_into().unwrap())) == Some(keyword)))
}

/// Mirrors `Workshop::InitItemRecipeMaps`: every live COBJ's created item,
/// a FLST's entries expanded.
fn recipes<S: FormSpace>(space: &S) -> FxHashMap<S::Id, FxHashSet<usize>> {
    let plugins = space.plugins();
    let mut seen = FxHashSet::default();
    let mut found: FxHashMap<S::Id, FxHashSet<usize>> = FxHashMap::default();
    for (p, plugin) in plugins.iter().enumerate() {
        for record in plugin.records_of(b"COBJ") {
            let Some(id) = space.id(p, record.form_id).filter(|id| seen.insert(*id)) else { continue };
            let Some((winner_plugin, winner)) = space.winner(id).filter(|(_, r)| r.flags & RECORD_FLAG_DELETED == 0) else { continue };
            let Ok(fields) = plugins[winner_plugin].subrecords_at(&winner) else { continue };
            let Some(created) = fields.first(b"CNAM").and_then(|d| read_u32(d, 0)).and_then(|raw| space.id(winner_plugin, raw)) else { continue };
            add_created(space, created, &mut vec![winner_plugin], &mut found);
        }
    }
    found
}

fn add_created<S: FormSpace>(space: &S, id: S::Id, sources: &mut Vec<usize>, found: &mut FxHashMap<S::Id, FxHashSet<usize>>) {
    let Some((p, record)) = space.winner(id) else { return };
    match &record.signature {
        b"STAT" | b"SCOL" => found.entry(id).or_default().extend(sources.iter().copied()),
        b"FLST" if sources.len() < MAX_LIST_DEPTH => {
            let Ok(fields) = space.plugins()[p].subrecords_at(&record) else { return };
            sources.push(p);
            for (field, data) in fields.iter() {
                if &field == b"LNAM" {
                    if let Some(entry) = read_u32(data, 0).and_then(|raw| space.id(p, raw)) {
                        add_created(space, entry, sources, found);
                    }
                }
            }
            sources.pop();
        }
        _ => {}
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::load_order::tests::{PluginBuilder, group, record, subrecord};
    use crate::load_order::{PLUGIN_FLAG_ESM, global_id};

    const WORLD: u32 = 0x3C;
    const PERSISTENT_CELL: u32 = 0x40;

    fn top(signature: &[u8; 4], records: &[Vec<u8>]) -> Vec<u8> {
        group(u32::from_le_bytes(*signature), 0, records)
    }

    fn placed(form_id: u32, base: u32, position: [f32; 2]) -> Vec<u8> {
        let mut data = position.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
        data.resize(24, 0);
        record(b"REFR", form_id, 0, 0, &[subrecord(b"NAME", &base.to_le_bytes()), subrecord(b"DATA", &data)])
    }

    /// Fallout4.esm stand-in: `WorkshopKeyword` 0x100, a workbench FURN 0x200
    /// placed persistent at grid (0, 0) of world 0x3C, statics 0x300-0x302.
    pub(crate) fn master() -> PluginBuilder {
        let world_children = group(WORLD, 1, &[
            record(b"CELL", PERSISTENT_CELL, 0, 0, &[subrecord(b"DATA", &[0, 0])]),
            group(PERSISTENT_CELL, 8, &[placed(0x500, 0x200, [100.0, 100.0])]),
        ]);
        PluginBuilder::new(PLUGIN_FLAG_ESM, &[])
            .push(top(b"KYWD", &[
                record(b"KYWD", 0x100, 0, 0, &[subrecord(b"EDID", b"WorkshopKeyword\0")]),
                record(b"KYWD", MULTIREF_LOD_KEYWORD, 0, 0, &[subrecord(b"EDID", b"MultirefLOD\0")]),
            ]))
            .push(top(b"STAT", &[0x300, 0x301, 0x302].map(|id| record(b"STAT", id, 0, 0, &[])).to_vec()))
            .push(top(b"FURN", &[record(b"FURN", 0x200, 0, 0, &[subrecord(b"KWDA", &0x100u32.to_le_bytes())])]))
            .push(top(b"WRLD", &[record(b"WRLD", WORLD, 0, 0, &[]), world_children]))
    }

    /// A settlement mod: a scrap recipe for 0x300 through a FormList, a
    /// build recipe for 0x301, a deleted one for 0x302, and links.
    fn settlement_mod() -> PluginBuilder {
        PluginBuilder::new(0, &["Fallout4.esm"])
            .push(top(b"FLST", &[record(b"FLST", 0x0100_0800, 0, 0, &[subrecord(b"LNAM", &0x300u32.to_le_bytes())])]))
            .push(top(b"COBJ", &[
                record(b"COBJ", 0x0100_0810, 0, 0, &[subrecord(b"CNAM", &0x0100_0800u32.to_le_bytes())]),
                record(b"COBJ", 0x0100_0811, 0, 0, &[subrecord(b"CNAM", &0x301u32.to_le_bytes())]),
                record(b"COBJ", 0x0100_0812, RECORD_FLAG_DELETED, 0, &[subrecord(b"CNAM", &0x302u32.to_le_bytes())]),
            ]))
            .push(top(b"REFR", &[
                record(b"REFR", 0x0100_0820, 0, 0, &[subrecord(b"XLKR", &[0x100u32.to_le_bytes(), 0x630u32.to_le_bytes()].concat())]),
                record(b"REFR", 0x0100_0821, 0, 0, &[subrecord(b"XLKR", &[MULTIREF_LOD_KEYWORD.to_le_bytes(), 0x631u32.to_le_bytes()].concat())]),
            ]))
    }

    #[test]
    fn recipes_lists_and_workshops_follow_the_whole_load_order() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [master().write(dir.path(), "Fallout4.esm"), settlement_mod().write(dir.path(), "Settle.esp")];
        let index = LoadOrderIndex::open(&paths).unwrap();
        let rules = Eligibility::build(&index);
        assert_eq!(rules.recipes.keys().copied().collect::<FxHashSet<_>>(), [global_id(0, 0x300), global_id(0, 0x301)].into_iter().collect());
        assert_eq!(rules.recipes[&global_id(0, 0x300)], [1].into_iter().collect(), "the COBJ and FLST plugin");
        assert!(rules.linked.contains(&global_id(0, 0x630)), "a workshop link keeps its target live");
        assert!(!rules.linked.contains(&global_id(0, 0x631)), "a MultirefLOD link does not");
        let world = global_id(0, WORLD);
        assert!(rules.workshop_owned(global_id(0, 0x300), Place::Exterior(world, 2, -2)));
        assert!(!rules.workshop_owned(global_id(0, 0x300), Place::Exterior(world, 3, 0)), "out of the workshop's reach");
        assert!(!rules.workshop_owned(global_id(0, 0x302), Place::Exterior(world, 0, 0)), "a deleted recipe builds nothing");
        assert_eq!(rules.lod_link, Some(global_id(0, MULTIREF_LOD_KEYWORD)));
    }

    #[test]
    fn a_reference_a_script_property_names_is_scripted() {
        let text = |value: &[u8]| [&(value.len() as u16).to_le_bytes()[..], value].concat();
        let vmad = [
            &[6, 0, 2, 0, 1, 0][..],
            &text(b"GateScript"),
            &[0, 1, 0],
            &text(b"Gate"),
            &[1, 1, 0, 0, 0xFF, 0xFF],
            &0x640u32.to_le_bytes(),
        ]
        .concat();
        let dir = tempfile::tempdir().unwrap();
        let paths = [
            master().write(dir.path(), "Fallout4.esm"),
            PluginBuilder::new(0, &["Fallout4.esm"])
                .push(top(b"QUST", &[record(b"ACTI", 0x0100_0800, 0, 0, &[subrecord(b"VMAD", &vmad), subrecord(b"SNAM", &0x641u32.to_le_bytes())])]))
                .write(dir.path(), "Gate.esp"),
        ];
        let rules = Eligibility::build(&LoadOrderIndex::open(&paths).unwrap());
        assert_eq!(rules.scripted, [global_id(0, 0x640)].into_iter().collect());
    }

    #[test]
    fn a_target_space_spells_ids_as_the_target_does() {
        let dir = tempfile::tempdir().unwrap();
        master().write(dir.path(), "Fallout4.esm");
        let target = settlement_mod().write(dir.path(), "Settle.esp");
        let load_order = LoadOrder::open(&target, &[dir.path().to_path_buf()]).unwrap();
        let rules = Eligibility::build(&TargetSpace::new(&load_order));
        assert!(rules.recipes.contains_key(&0x300) && rules.recipes.contains_key(&0x301));
        assert!(rules.workshop_owned(0x301, Place::Exterior(WORLD, 0, 1)));
        assert!(rules.linked.contains(&0x630));
    }

    #[test]
    fn reference_and_base_fields_name_their_reasons() {
        let fields = Subrecords::from_bytes;
        let lod = |raw: u32| raw == MULTIREF_LOD_KEYWORD;
        let link = |keyword: u32| subrecord(b"XLKR", &[keyword.to_le_bytes(), 0x900u32.to_le_bytes()].concat());
        assert_eq!(reference_block(&fields(link(MULTIREF_LOD_KEYWORD)), lod), None);
        assert_eq!(reference_block(&fields(link(0x100)), lod), Some("linked to/from"));
        assert_eq!(reference_block(&fields(subrecord(b"XESP", &[0; 8])), lod), Some("enable parented"));
        let base = RecordRef { signature: *b"STAT", offset: 0, form_id: 0x300, flags: 0 };
        assert_eq!(base_block(&base, &fields(subrecord(b"DEST", &[0; 8]))), Some("destructible"));
        assert_eq!(base_block(&base, &fields(subrecord(b"FTYP", &[0; 4]))), Some("forced location type"));
        assert_eq!(base_block(&RecordRef { flags: BASE_FLAG_IS_MARKER, ..base }, &fields(Vec::new())), Some("marker"));
        assert_eq!(base_block(&base, &fields(subrecord(b"MODL", b"a.nif\0"))), None);
    }
}
