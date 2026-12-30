//! Plugin-driven previs planning.
//!
//! Inputs inside the CK-verified record subset produce CK byte-identical scenes. Anything else that can still be
//! modelled correctly is planned too and recorded in [`NonParity`]: the scene is then conservative geometry for
//! the clean-room solver (occluders only where certainly static and opaque, targets only where culling is
//! safe), not CK's bytes. Only inputs that would give wrong geometry are refused.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use crate::assets::{AssetResolver, mesh_path};
use crate::error::{PrevisError, Result};
use crate::f32ops::{Transform, Vec3};
use nif_core_native::model::NifFile;

use crate::combined::{CombinedRow, PsgEntry, PsgSource, group_rows, no_combined_geometry, uses_shared_geometry};
use crate::csg::SharedGeometry;
use crate::eligibility::{Eligibility, Place};
use crate::group::{animates, moved_by_physics};
use crate::metadata::{CellMetadata, Xcri};
use crate::nif::direct_shapes;
use crate::plugin::{LoadOrder, Plugin, RecordRef, read_u32};
use crate::precombine::{BASE_FLAG_NON_OCCLUDER, NON_OCCLUDER_GROUP_BIT, REFERENCE_FLAG_INITIALLY_DISABLED, linked_references};
use crate::precombine_stage::{geometry_file_name, sidecar_dir};
use crate::records::{self, LandHeights, Reference, ReferencePolicy};
use crate::scene::{
    self, DirectFormFlags, DirectShape, Geometry, Instance, INSTANCE_GATE, INSTANCE_OCCLUDER, INSTANCE_TARGET, INSTANCE_UNLISTED, LandSurface, MODEL_ID_BASE, SMALL_MODEL_DISTANCE,
    Scene, SceneSink, ShapeBox, exterior_volume, flat_heights, snapped_volume, vhgt_heights, vhgt_minimum_height,
};
use crate::umbra_solve::{Aabb, Occupancy, SolveParams, estimated_working_bytes, occupied_working_bytes, shape_box, target_bounds};

pub(crate) const NO_LANDSCAPE_MINIMUM_Z: f32 = -128.0;
pub(crate) const DIRECT_BASE_SIGNATURES: [&[u8; 4]; 2] = [b"ACTI", b"STAT"];
/// Further bases whose references retail CK tomes list as previs targets (census of the 307 Fallout4.esm
/// interiors with shipped tomes). Everything else (doors, lights, loose items) can open, move or be picked up
/// and is left out of visibility. Interior doors CK makes gates of are gates instead (see [`gate_candidate`]).
pub(crate) const RELAXED_BASE_SIGNATURES: [&[u8; 4]; 7] = [b"MSTT", b"CONT", b"FURN", b"SCOL", b"TERM", b"TACT", b"FLOR"];
/// Exterior group-shape object IDs keep 14 bits for the shape index.
pub(crate) const EXTERIOR_COMBINED_INDEX_LIMIT: usize = 1 << 14;
/// CK's exterior tomes also list the targets of the CELLs around the cluster whose boxes come within this of
/// it. A target listed only in its own cluster's tome is culled whenever the camera sees just its part across
/// the border.
const NEIGHBOUR_REACH: f32 = 32.0;

/// Parsed direct shapes per model path, shared across references, and
/// everything else planning reads again for other clusters.
pub struct ModelCache {
    /// Failures are cached too (as `(unsupported, message)`): SeventySix places
    /// some unusable models thousands of times.
    models: Mutex<DecodedModels>,
    neighbour_shapes: Mutex<ClockCache<u32, Arc<Option<Vec<ShapeBox>>>>>,
    xcri: Mutex<ClockCache<(u64, u32), Option<Arc<PreparedXcri>>>>,
    xcri_loaders: [Mutex<()>; 16],
    shared_geometry: Mutex<FxHashMap<String, Arc<SharedGeometry>>>,
    geometry_chunks: Mutex<ClockCache<(u64, usize), Arc<Vec<u8>>>>,
    linked: Mutex<Option<Arc<FxHashSet<u32>>>>,
    motions: Mutex<FxHashMap<String, Motion>>,
}

impl Default for ModelCache {
    fn default() -> Self {
        Self::with_budget(512 << 20)
    }
}

type CachedShapes = std::result::Result<Arc<Vec<DirectShape>>, (bool, String)>;

struct PreparedXcri {
    table: Xcri,
    references: FxHashSet<u32>,
}

impl PreparedXcri {
    fn new(table: Xcri) -> Self {
        let references = table.reference_mesh_pairs.iter().map(|&(id, _)| id).collect();
        Self { table, references }
    }

    fn retained_bytes(&self) -> usize {
        let buckets = self.references.capacity().next_power_of_two();
        std::mem::size_of::<Self>() + 2 * std::mem::size_of::<usize>()
            + self.table.mesh_ids.capacity() * std::mem::size_of::<u32>()
            + self.table.reference_mesh_pairs.capacity() * std::mem::size_of::<(u32, u32)>()
            + buckets * (std::mem::size_of::<u32>() + 1) + 16
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    fn shape() -> CachedShapes {
        Ok(Arc::new(vec![DirectShape { positions: vec![[1.0, 2.0, 3.0]; 32], indices: vec![0, 1, 2], transforms: vec![], bound_center: [0.0; 3], bound_radius: 1.0, occludes: true, billboard: false }]))
    }

    #[test]
    fn bounded_cache_evicts_without_changing_in_flight_geometry() {
        let mut cache = DecodedModels::new(1200);
        let original = shape();
        let retained = original.as_ref().unwrap().clone();
        cache.insert_shapes("a".into(), original);
        cache.insert_shapes("b".into(), shape());
        assert!(cache.get("b").is_some());
        cache.insert_shapes("c".into(), shape());
        assert!(cache.get("a").is_none());
        assert!(cache.get("b").is_some());
        assert_eq!(retained[0].positions, vec![[1.0, 2.0, 3.0]; 32]);
        for i in 0..100 { cache.insert_shapes(i.to_string(), shape()); }
        assert!(cache.stats.peak_retained_bytes <= cache.stats.limit_bytes);
        assert!(cache.stats.evictions > 0);
        let bytes = cache.stats.retained_bytes;
        cache.insert_shapes("99".into(), shape());
        assert_eq!(cache.stats.retained_bytes, bytes);
    }

    #[test]
    fn geometry_chunks_share_overlapping_rows_and_keep_sidecars_separate() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar = |name: &str, value| {
            let path = dir.path().join(name);
            let layout = crate::psg::Layout { rows: vec![], data: vec![value; 65_540] };
            std::fs::write(&path, crate::csg::from_layout(&layout)).unwrap();
            SharedGeometry::open(&path).unwrap()
        };
        let a = sidecar("a.csg", 17);
        let b = sidecar("b.csg", 29);
        let cache = ModelCache::with_budget(64 * (65_536 + 256));
        let row = |offset, vertex_count| crate::psg::Row { offset, vertex_desc: 1, vertex_count, index_count: 0 };
        let read = |owner, sidecar: &SharedGeometry, row: &crate::psg::Row| {
            sidecar.read_with_chunks(row, |i| cache.geometry_chunk(owner, sidecar, i))
        };
        let first = cache.geometry_chunk(1, &a, 0).unwrap();
        assert!(Arc::ptr_eq(&first, &cache.geometry_chunk(1, &a, 0).unwrap()));
        assert_eq!(read(2, &b, &row(0, 2)).unwrap(), [29; 8]);
        assert_eq!(read(1, &a, &row(65_532, 2)).unwrap(), [17; 8]);
        assert_eq!(read(1, &a, &row(65_536, 2)).unwrap_err().to_string(), a.read(&row(65_536, 2)).unwrap_err().to_string());
        assert!(cache.geometry_chunk(1, &a, 2).is_err());
        assert_eq!(first[0], 17);
        let stats = cache.geometry_chunk_stats();
        assert!(stats.hits >= 2 && stats.evictions >= 2);
        assert!(stats.peak_retained_bytes <= stats.limit_bytes);
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ModelCacheStats {
    pub limit_bytes: usize,
    pub retained_bytes: usize,
    pub peak_retained_bytes: usize,
    pub hits: usize,
    pub misses: usize,
    pub evictions: usize,
    pub oversized: usize,
}

struct Cached<V> {
    value: V,
    bytes: usize,
    referenced: bool,
}

struct ClockCache<K, V> {
    entries: FxHashMap<K, Cached<V>>,
    clock: VecDeque<K>,
    stats: ModelCacheStats,
}

impl<K: Clone + Eq + std::hash::Hash, V: Clone> ClockCache<K, V> {
    fn new(limit_bytes: usize) -> Self {
        Self { entries: FxHashMap::default(), clock: VecDeque::new(), stats: ModelCacheStats { limit_bytes, ..ModelCacheStats::default() } }
    }

    fn get<Q: std::hash::Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
    {
        match self.entries.get_mut(key) {
            Some(entry) => {
                entry.referenced = true;
                self.stats.hits += 1;
                Some(entry.value.clone())
            }
            None => { self.stats.misses += 1; None }
        }
    }

    fn contains(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    fn insert(&mut self, key: K, value: V, bytes: usize) {
        if self.entries.contains_key(&key) { return; }
        if bytes > self.stats.limit_bytes { self.stats.oversized += 1; return; }
        while self.stats.retained_bytes + bytes > self.stats.limit_bytes {
            let oldest = self.clock.pop_front().unwrap();
            let entry = self.entries.get_mut(&oldest).unwrap();
            if entry.referenced {
                entry.referenced = false;
                self.clock.push_back(oldest);
            } else {
                self.stats.retained_bytes -= entry.bytes;
                self.entries.remove(&oldest);
                self.stats.evictions += 1;
            }
        }
        self.stats.retained_bytes += bytes;
        self.stats.peak_retained_bytes = self.stats.peak_retained_bytes.max(self.stats.retained_bytes);
        self.clock.push_back(key.clone());
        self.entries.insert(key, Cached { value, bytes, referenced: false });
    }
}

type DecodedModels = ClockCache<String, CachedShapes>;

impl DecodedModels {
    fn insert_shapes(&mut self, key: String, shapes: CachedShapes) {
        let bytes = 2 * key.capacity() + std::mem::size_of::<Cached<CachedShapes>>() + match &shapes {
            Ok(shapes) => shapes.capacity() * std::mem::size_of::<DirectShape>() + shapes.iter().map(|shape| {
                shape.positions.capacity() * std::mem::size_of::<Vec3>()
                    + shape.indices.capacity() * std::mem::size_of::<u16>()
                    + shape.transforms.capacity() * std::mem::size_of::<Transform>()
            }).sum::<usize>(),
            Err((_, message)) => message.capacity(),
        };
        self.insert(key, shapes, bytes);
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Motion {
    pub(crate) physics: bool,
    pub(crate) animation: bool,
}

impl ModelCache {
    /// Neighbour shape boxes get an eighth of the budget, decoded XCRI a sixteenth, and CSG chunks a sixty-fourth.
    pub fn with_budget(bytes: usize) -> Self {
        Self {
            models: Mutex::new(DecodedModels::new(bytes - bytes / 8 - bytes / 16 - bytes / 64)),
            neighbour_shapes: Mutex::new(ClockCache::new(bytes / 8)),
            xcri: Mutex::new(ClockCache::new(bytes / 16)),
            xcri_loaders: Default::default(),
            shared_geometry: Mutex::default(),
            geometry_chunks: Mutex::new(ClockCache::new(bytes / 64)),
            linked: Mutex::default(),
            motions: Mutex::default(),
        }
    }

    pub fn stats(&self) -> ModelCacheStats { self.models.lock().unwrap().stats.clone() }

    pub fn neighbour_stats(&self) -> ModelCacheStats { self.neighbour_shapes.lock().unwrap().stats.clone() }

    pub(crate) fn xcri_stats(&self) -> ModelCacheStats { self.xcri.lock().unwrap().stats.clone() }

    pub(crate) fn geometry_chunk_stats(&self) -> ModelCacheStats { self.geometry_chunks.lock().unwrap().stats.clone() }

    fn geometry_chunk(&self, owner: u64, geometry: &SharedGeometry, chunk: usize) -> Result<Arc<Vec<u8>>> {
        let key = (owner, chunk);
        if let Some(bytes) = self.geometry_chunks.lock().unwrap().get(&key) {
            return Ok(bytes);
        }
        let bytes = Arc::new(geometry.inflate_chunk(chunk)?);
        let retained = bytes.capacity() + std::mem::size_of::<Vec<u8>>() + 2 * std::mem::size_of::<usize>()
            + 2 * (2 * std::mem::size_of_val(&key) + std::mem::size_of::<Cached<Arc<Vec<u8>>>>() + 1);
        self.geometry_chunks.lock().unwrap().insert(key, Arc::clone(&bytes), retained);
        Ok(bytes)
    }

    fn cell_xcri(&self, plugin: &Plugin, cell: u32) -> Result<Option<Arc<PreparedXcri>>> {
        let key = (plugin.snapshot_id, cell);
        // Concurrent clusters can first reach the same CELL. Other stripes can still decompress in parallel.
        let _loader = self.xcri_loaders[cell as usize % self.xcri_loaders.len()].lock().unwrap();
        if let Some(table) = self.xcri.lock().unwrap().get(&key) {
            return Ok(table);
        }
        let table = cell_xcri(plugin, cell)?.map(|table| Arc::new(PreparedXcri::new(table)));
        let bytes = 2 * (std::mem::size_of_val(&key) * 2 + std::mem::size_of::<Cached<Option<Arc<PreparedXcri>>>>() + 1)
            + table.as_ref().map_or(0, |x| x.retained_bytes());
        self.xcri.lock().unwrap().insert(key, table.clone(), bytes);
        Ok(table)
    }

    /// The plugin's sidecar CSG, opened once for every combined CELL.
    fn shared_geometry(&self, plugin: &Plugin) -> Result<Arc<SharedGeometry>> {
        let mut opened = self.shared_geometry.lock().unwrap();
        if let Some(geometry) = opened.get(&plugin.name) {
            return Ok(geometry.clone());
        }
        let path = sidecar_dir(&plugin.path).join(geometry_file_name(&plugin.name));
        let geometry = match SharedGeometry::open(&path) {
            Ok(geometry) => Arc::new(geometry),
            Err(PrevisError::Io { .. }) => {
                return Err(PrevisError::unsupported(format!("precombined geometry not found: {}", path.display())));
            }
            Err(error) => return Err(error),
        };
        opened.insert(plugin.name.clone(), geometry.clone());
        Ok(geometry)
    }

    /// References some `XLKR` in the plugin points at; a script can reach and
    /// disable or move them through the link.
    fn linked(&self, plugin: &Plugin) -> Result<Arc<FxHashSet<u32>>> {
        let mut slot = self.linked.lock().unwrap();
        if let Some(linked) = slot.as_ref() {
            return Ok(linked.clone());
        }
        let linked = Arc::new(linked_references(plugin)?);
        *slot = Some(linked.clone());
        Ok(linked)
    }

    pub(crate) fn shapes(&self, model: &str, assets: &AssetResolver) -> Result<Arc<Vec<DirectShape>>> {
        let relative = mesh_path(model)?;
        let key = relative.to_ascii_lowercase();
        let rebuild = |cached: &std::result::Result<Arc<Vec<DirectShape>>, (bool, String)>| match cached {
            Ok(shapes) => Ok(shapes.clone()),
            Err((true, message)) => Err(PrevisError::Unsupported(message.clone())),
            Err((false, message)) => Err(PrevisError::Invalid(message.clone())),
        };
        if let Some(cached) = self.models.lock().unwrap().get(&key) {
            return rebuild(&cached);
        }
        let loaded = match assets.read(&relative) {
            Ok(Some(bytes)) => direct_shapes(&bytes, assets).map(Arc::new).map_err(|e| e.with_context(&relative)),
            Ok(None) => Err(PrevisError::unsupported(format!("model not found: {relative}"))),
            Err(error) => Err(error),
        };
        let cached = loaded.map_err(|error| match error {
            PrevisError::Unsupported(message) => (true, message),
            PrevisError::Invalid(message) => (false, message),
            other => (false, other.to_string()),
        });
        let result = rebuild(&cached);
        self.models.lock().unwrap().insert_shapes(key, cached);
        result
    }

    #[cfg(test)]
    pub(crate) fn insert_shapes_for_test(&self, model: &str, shapes: Vec<DirectShape>) {
        let key = mesh_path(model).unwrap().to_ascii_lowercase();
        self.models.lock().unwrap().insert_shapes(key, Ok(Arc::new(shapes)));
    }

    /// A model that cannot be read counts as still (planning it fails and
    /// notes why anyway).
    pub(crate) fn motion(&self, model: &str, assets: &AssetResolver) -> Motion {
        let Ok(relative) = mesh_path(model) else { return Motion::default() };
        let key = relative.to_ascii_lowercase();
        if let Some(&motion) = self.motions.lock().unwrap().get(&key) {
            return motion;
        }
        let motion = match assets.read(&relative) {
            Ok(Some(bytes)) => NifFile::from_bytes_raw_arrays(&bytes, None)
                .map_or(Motion::default(), |nif| Motion { physics: moved_by_physics(&nif), animation: animates(&nif) }),
            _ => Motion::default(),
        };
        self.motions.lock().unwrap().insert(key, motion);
        motion
    }
}

pub struct Context<'a> {
    pub load_order: &'a LoadOrder,
    pub assets: &'a AssetResolver,
    pub models: &'a ModelCache,
    /// Needed by the planners only; merged geometry and gates never read it.
    pub eligibility: &'a Eligibility<u32>,
    pub policy: ReferencePolicy,
    pub small_model_cull: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct PlannedReference {
    pub form_id: u32,
    pub base_form_key: String,
    pub model: String,
}

/// Deviations from the CK-verified subset, by kind. A plan with any entry is
/// `non_parity`: correct visibility geometry, but not CK byte-identical.
#[derive(Default)]
pub struct NonParity(BTreeMap<String, (usize, String)>);

impl NonParity {
    pub fn note(&mut self, kind: impl Into<String>, example: impl Into<String>) {
        let entry = self.0.entry(kind.into()).or_insert_with(|| (0, example.into()));
        entry.0 += 1;
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn into_notes(self) -> Vec<String> {
        self.0
            .into_iter()
            .map(|(kind, (count, example))| {
                if example.is_empty() {
                    format!("{kind} (x{count})")
                } else {
                    format!("{kind} (x{count}, e.g. {example})")
                }
            })
            .collect()
    }
}

pub struct ClusterPlan {
    pub root_cell: u32,
    pub root_grid: Option<(i32, i32)>,
    pub scene_name: String,
    /// The scene's view volume; `None` when CK emits no visibility files for
    /// the cluster.
    pub volume: Option<[f32; 12]>,
    pub task_bounds: Option<[f32; 6]>,
    /// Whether small models keep CK's 4096-unit cull distance. Only when the request asks for it; interiors whose
    /// view volume reaches farther still drop it, and exterior clusters keep it, as CK does.
    pub small_model_cull: bool,
    pub cells: Vec<(u32, CellMetadata)>,
    pub references: Vec<PlannedReference>,
    pub non_parity: Vec<String>,
}

fn clean_editor_id(value: &str) -> String {
    value.chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

fn base_form_key(plugin: &Plugin, raw: u32) -> String {
    let (owner, object_id) = plugin.owner_of(raw);
    format!("{owner}:{object_id:06X}")
}

fn signature_text(signature: &[u8; 4]) -> String {
    String::from_utf8_lossy(signature).into_owned()
}

pub(crate) struct DirectCandidate {
    form_id: u32,
    base_signature: [u8; 4],
    model_key: String,
    model: String,
    transform: Transform,
    non_occluder: bool,
    is_water: bool,
}

/// Resolves one REFR; `None` when it contributes no visibility geometry.
///
/// Parity path: ACTI/STAT bases with verified fields. The rest is `non_parity` and noted. A dropped reference
/// still culls in game: the engine registers every REFR missing from its CELL's XPRI as an Umbra dynamic object
/// tested against the tome (`RegisterWithPrecomputedVisibility`).
fn direct_candidate(
    context: &Context,
    plugin: &Plugin,
    form_id: u32,
    place: Place<u32>,
    notes: &mut NonParity,
) -> Result<Option<DirectCandidate>> {
    let record = plugin
        .record(form_id)
        .ok_or_else(|| PrevisError::invalid(format!("REFR {form_id:08X} is not indexed")))?;
    let reference = match records::read_reference(plugin, &record, context.policy) {
        Ok(reference) => reference,
        Err(error) => {
            notes.note("unreadable reference dropped", error.to_string());
            return Ok(None);
        }
    };
    let (base, transform, non_occluder) = match reference {
        Reference::Primitive => return Ok(None),
        Reference::Excluded("initially disabled") => return Ok(None),
        Reference::Excluded(reason) => {
            notes.note(format!("{reason} reference left out of visibility"), format!("{form_id:08X}"));
            return Ok(None);
        }
        Reference::Placed { base, transform, unverified_field, non_occluder } => {
            if let Some(field) = unverified_field {
                notes.note(format!("REFR field {field} ignored"), format!("{form_id:08X}"));
            }
            if let Some(reason) = non_occluder {
                notes.note(format!("{reason} reference never occludes"), format!("{form_id:08X}"));
            }
            (base, transform, non_occluder.is_some())
        }
    };
    if context.models.linked(plugin)?.contains(&form_id) {
        notes.note("linked-to reference left out of visibility", format!("{form_id:08X}"));
        return Ok(None);
    }
    if context.eligibility.scripted.contains(&form_id) {
        notes.note("reference named by a script left out of visibility", format!("{form_id:08X}"));
        return Ok(None);
    }
    // A wall the player scraps must not go on hiding what stood behind it.
    if context.eligibility.workshop_owned(base, place) {
        notes.note("workshop-owned reference left out of visibility", format!("{form_id:08X}"));
        return Ok(None);
    }
    let Some((base_plugin, base_record)) = context.load_order.resolve(plugin, base) else {
        notes.note("reference with unresolved base dropped", format!("{form_id:08X} -> {base:08X}"));
        return Ok(None);
    };
    let base_info = match records::read_base(base_plugin, &base_record) {
        Ok(info) => info,
        Err(error) => {
            notes.note("reference with unreadable base dropped", format!("{form_id:08X}: {error}"));
            return Ok(None);
        }
    };
    if base_info.is_marker {
        return Ok(None);
    }
    let signature = base_info.signature;
    // Harvesting or wind changes a tree's shape, so it is hidden behind others but hides nothing.
    let tree = &signature == b"TREE";
    if !DIRECT_BASE_SIGNATURES.contains(&&signature) {
        if !tree && !RELAXED_BASE_SIGNATURES.contains(&&signature) {
            notes.note(format!("{} base left out of visibility", signature_text(&signature)), format!("{form_id:08X}"));
            return Ok(None);
        }
        notes.note(format!("{} base included", signature_text(&signature)), format!("{form_id:08X}"));
    }
    if let Some(reason) = base_info.dynamic {
        notes.note(format!("reference to a {reason} base left out of visibility"), format!("{form_id:08X}"));
        return Ok(None);
    }
    let Some(model) = base_info.model else {
        notes.note("base without a model path ignored", base_form_key(plugin, base));
        return Ok(None);
    };
    let motion = context.models.motion(&model, context.assets);
    if !matches!(&signature, b"STAT" | b"SCOL") && motion.physics {
        notes.note(format!("physics-driven {} reference left out of visibility", signature_text(&signature)), format!("{form_id:08X}"));
        return Ok(None);
    }
    if motion.animation && !non_occluder {
        notes.note("animated reference never occludes", format!("{form_id:08X}"));
    }
    Ok(Some(DirectCandidate {
        form_id,
        base_signature: signature,
        model_key: base_form_key(plugin, base),
        model,
        transform,
        non_occluder: non_occluder || tree || motion.animation || base_record.flags & BASE_FLAG_NON_OCCLUDER != 0,
        is_water: base_info.is_water,
    }))
}

/// DOOR record flag that keeps CK from making the door a gate.
const DOOR_FLAG_NOT_A_GATE: u32 = 0x10;

const REFERENCE_FLAG_PERSISTENT: u32 = 0x400;

/// A REFR that CK plans as a gate: a placed DOOR whose base lacks [`DOOR_FLAG_NOT_A_GATE`], temporary or
/// persistent, but never a load door (XTEL) or a persistent door in a reference group (XRFG). Anything else,
/// including a scripted door, stays out of visibility: an open doorway never culls.
pub(crate) fn gate_candidate(context: &Context, plugin: &Plugin, form_id: u32) -> Option<DirectCandidate> {
    let record = plugin.record(form_id)?;
    let Ok(Reference::Placed { base, transform, .. }) = records::read_reference(plugin, &record, context.policy) else {
        return None;
    };
    let (base_plugin, base_record) = context.load_order.resolve(plugin, base)?;
    if &base_record.signature != b"DOOR" || base_record.flags & DOOR_FLAG_NOT_A_GATE != 0 {
        return None;
    }
    let subrecords = plugin.subrecords_at(&record).ok()?;
    if subrecords.first(b"XTEL").is_some() || (record.flags & REFERENCE_FLAG_PERSISTENT != 0 && subrecords.first(b"XRFG").is_some()) {
        return None;
    }
    let base_info = records::read_base(base_plugin, &base_record).ok().filter(|b| !b.is_marker)?;
    Some(DirectCandidate {
        form_id,
        base_signature: base_info.signature,
        model_key: base_form_key(plugin, base),
        model: base_info.model?,
        transform,
        non_occluder: true,
        is_water: false,
    })
}

/// Pools each gate's whole model as one gate instance, `0xFE` above the
/// door's object index as CK numbers them. Doors whose model cannot be read
/// are dropped and noted: without the gate the doorway is simply open.
fn stream_gates(context: &Context, gates: Vec<DirectCandidate>, sink: &mut dyn SceneSink, notes: &mut NonParity) {
    for gate in gates {
        match direct_scene_for(context, &gate) {
            Ok((mut direct, _)) => {
                let instance = &mut direct.instances[0];
                instance.flags = INSTANCE_GATE;
                instance.object_id = 0xFE00_0000 | (gate.form_id & 0x00FF_FFFF);
                sink.pooled(&gate.model_key, direct);
            }
            Err(error) => notes.note("gate with unusable model dropped", format!("{:08X}: {error}", gate.form_id)),
        }
    }
}

fn direct_scene_for(context: &Context, candidate: &DirectCandidate) -> Result<(Scene, Vec<Vec3>)> {
    let shapes = context.models.shapes(&candidate.model, context.assets)?;
    let reference = (!candidate.transform.is_identity()).then_some(&candidate.transform);
    let form = DirectFormFlags {
        non_occluder: candidate.non_occluder,
        is_water: candidate.is_water,
    };
    scene::direct_scene(&shapes, candidate.form_id, reference, form)
}

pub(crate) struct Bounds {
    min: Vec3,
    max: Vec3,
}

impl Default for Bounds {
    fn default() -> Self {
        Bounds {
            min: [f32::INFINITY; 3],
            max: [f32::NEG_INFINITY; 3],
        }
    }
}

impl Bounds {
    fn extend(&mut self, points: &[Vec3]) {
        for point in points {
            for axis in 0..3 {
                self.min[axis] = self.min[axis].min(point[axis]);
                self.max[axis] = self.max[axis].max(point[axis]);
            }
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.min[0] > self.max[0]
    }

    pub(crate) fn corners(&self) -> [Vec3; 2] {
        [self.min, self.max]
    }

    fn include(&mut self, other: &Bounds) {
        if !other.is_empty() {
            self.extend(&other.corners());
        }
    }
}

/// Streams each candidate's scene into `sink` in order, returning the planned ones. Candidates whose model
/// cannot be read are dropped and noted; the engine culls them as dynamic objects (see [`direct_candidate`]).
fn stream_directs(
    context: &Context,
    candidates: Vec<DirectCandidate>,
    sink: &mut dyn SceneSink,
    bounds: &mut Bounds,
    notes: &mut NonParity,
) -> Vec<DirectCandidate> {
    let mut planned = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        match direct_scene_for(context, &candidate) {
            Ok((direct, world)) => {
                bounds.extend(&world);
                sink.pooled(&candidate.model_key, direct);
                planned.push(candidate);
            }
            Err(error) => {
                notes.note("reference with unusable model dropped", format!("{:08X}: {error}", candidate.form_id));
            }
        }
    }
    planned
}

/// Keeps only the occluding part of a scene, for a reference the engine draws as part of a group mesh: it can
/// occlude but must not be a target.
pub(crate) fn occluder_only(mut scene: Scene) -> Scene {
    scene.instances.retain_mut(|instance| {
        instance.flags &= INSTANCE_OCCLUDER;
        instance.flags != 0
    });
    scene
}

fn planned(candidate: &DirectCandidate) -> PlannedReference {
    PlannedReference {
        form_id: candidate.form_id,
        base_form_key: candidate.model_key.clone(),
        model: candidate.model.clone(),
    }
}

fn floor_to_128(value: f64) -> f32 {
    ((value / 128.0).floor() * 128.0) as f32
}

/// CK's object ID for group shape `index` of an exterior CELL. Retail tomes
/// pack the CELL grid, modulo 32, above a 14-bit shape index; interiors use
/// grid (0, 0), i.e. `MODEL_ID_BASE + index`.
pub(crate) fn exterior_combined_object_id(x: i32, y: i32, index: usize) -> u32 {
    MODEL_ID_BASE | (((x & 0x1F) as u32) << 19) | (((y & 0x1F) as u32) << 14) | index as u32
}

struct PsgRows<'a> {
    geometry: Arc<SharedGeometry>,
    owner: u64,
    models: &'a ModelCache,
    rows: FxHashMap<u32, PsgEntry>,
}

impl PsgSource for PsgRows<'_> {
    fn entry(&mut self, offset: u32) -> Result<Option<&PsgEntry>> {
        let Some(row) = self.geometry.row(offset) else {
            return Ok(None);
        };
        if !self.rows.contains_key(&offset) {
            let entry = PsgEntry {
                vertex_desc: row.vertex_desc,
                vertex_count: row.vertex_count as usize,
                index_count: row.index_count as usize,
                data: self.geometry.read_with_chunks(row, |chunk| self.models.geometry_chunk(self.owner, &self.geometry, chunk))?,
            };
            self.rows.insert(offset, entry);
        }
        Ok(self.rows.get(&offset))
    }
}

struct NoSharedGeometry;

impl PsgSource for NoSharedGeometry {
    fn entry(&mut self, _: u32) -> Result<Option<&PsgEntry>> {
        Ok(None)
    }
}

enum GroupRead {
    Missing,
    /// A group NIF cannot be read or parsed, whichever CSG it indexes.
    Unreadable(PrevisError),
    /// The groups do not index this CSG (or it cannot be opened).
    Mismatch(PrevisError),
    Streamed { rows: usize, placed: Bounds },
}

fn stream_groups(
    context: &Context,
    dir: &str,
    cell_form_id: u32,
    xcri: &Xcri,
    owner: &Plugin,
    sink: &mut dyn SceneSink,
) -> GroupRead {
    let mut psg: Option<PsgRows<'_>> = None;
    let (mut rows, mut placed) = (0, Bounds::default());
    let path = |mesh_id: &u32| format!("{dir}{:08X}_{mesh_id:08X}_OC.NIF", cell_form_id & 0x00FF_FFFF);
    for mesh_id in &xcri.mesh_ids {
        let relative = path(mesh_id);
        let nif = match context.assets.read(&relative) {
            Ok(Some(bytes)) => match NifFile::from_bytes_raw_arrays(&bytes, None) {
                Ok(nif) => nif,
                Err(e) => return GroupRead::Unreadable(PrevisError::invalid(format!("{relative}: NIF parse failed: {e}"))),
            },
            // Bethesda's own plugins name groups that ship no mesh at all: the game has nothing to draw, or to hide, there.
            Ok(None) if xcri.mesh_ids.iter().all(|id| matches!(context.assets.read(&path(id)), Ok(None))) => {
                return GroupRead::Streamed { rows: 0, placed };
            }
            Ok(None) => return GroupRead::Missing,
            Err(error) => return GroupRead::Unreadable(error),
        };
        let psg: &mut dyn PsgSource = match &mut psg {
            _ if !uses_shared_geometry(&nif) => &mut NoSharedGeometry,
            Some(psg) => psg,
            None => match context.models.shared_geometry(owner) {
                Ok(geometry) => psg.insert(PsgRows { geometry, owner: owner.snapshot_id, models: context.models, rows: FxHashMap::default() }),
                Err(error) => return GroupRead::Mismatch(error),
            },
        };
        let see_through = mesh_id & NON_OCCLUDER_GROUP_BIT != 0;
        let streamed = group_rows(&nif, psg, context.assets, &mut |mut row, world| {
            if see_through {
                row.2 &= !INSTANCE_OCCLUDER;
            }
            placed.extend(world);
            sink.combined(row);
            rows += 1;
        });
        if let Err(error) = streamed {
            return GroupRead::Mismatch(error);
        }
    }
    if rows > 0 && placed.is_empty() {
        return GroupRead::Mismatch(no_combined_geometry());
    }
    GroupRead::Streamed { rows, placed }
}

/// Streams a CELL's group shapes into `sink`, read from group NIFs and the CSG they index, and returns how many
/// there are (none when the groups hold only markers, or not one of them ships its mesh). The shapes stay pending for the caller to commit; on failure none are left.
///
/// Group NIFs are read only where the game loads them (`precombined_dir`): file names carry only the CELL's
/// object ID, which other plugins' CELLs reuse. A CELL override may keep a master's XCRI, so the CSG the groups
/// index is found by trying every plugin, the target first, and validating (`group_rows` checks every PSG
/// offset, descriptor and count).
pub(crate) fn stream_combined(
    context: &Context,
    plugin: &Plugin,
    cell_form_id: u32,
    xcri: &Xcri,
    sink: &mut dyn SceneSink,
    bounds: &mut Bounds,
) -> Result<usize> {
    let owners = std::iter::once(plugin).chain(context.load_order.plugins.iter().rev().filter(|p| !std::ptr::eq(*p, plugin)));
    let dir = format!("{}\\", plugin.precombined_dir(cell_form_id));
    let mut first_error = None;
    for owner in owners {
        match stream_groups(context, &dir, cell_form_id, xcri, owner, sink) {
            GroupRead::Streamed { rows, placed } => {
                bounds.include(&placed);
                return Ok(rows);
            }
            GroupRead::Mismatch(error) => {
                sink.discard_combined();
                first_error.get_or_insert(error);
            }
            GroupRead::Unreadable(error) => {
                sink.discard_combined();
                first_error.get_or_insert(error);
                break;
            }
            GroupRead::Missing => {
                sink.discard_combined();
                break;
            }
        }
    }
    Err(first_error.unwrap_or_else(|| {
        PrevisError::unsupported(format!(
            "precombined asset not found: meshes/precombined/{}/{:08X}_*_OC.NIF",
            plugin.name,
            cell_form_id & 0x00FF_FFFF
        ))
    }))
}

pub(crate) const MERGED_GEOMETRY_UNREADABLE: &str = "merged geometry unreadable; left without previs so that it stays visible";

/// Streams the group shapes of one precombined CELL (pending in `sink`) and
/// returns their count, or `None` after noting why they are unavailable. The
/// caller then plans no previs: with it on, the game draws only listed shapes.
fn combined_or_note(
    context: &Context,
    plugin: &Plugin,
    cell_form_id: u32,
    xcri: &Xcri,
    sink: &mut dyn SceneSink,
    bounds: &mut Bounds,
    notes: &mut NonParity,
) -> Option<usize> {
    match stream_combined(context, plugin, cell_form_id, xcri, sink, bounds) {
        Ok(rows) => {
            if rows == 0 && !xcri.mesh_ids.is_empty() {
                notes.note("merged CELL without a mesh to list", format!("{cell_form_id:08X}"));
            }
            Some(rows)
        }
        Err(error) => {
            notes.note(
                MERGED_GEOMETRY_UNREADABLE,
                format!("{cell_form_id:08X}: {error}"),
            );
            None
        }
    }
}

struct ShellCell {
    form_id: u32,
    editor_id: Option<String>,
    x: i32,
    y: i32,
    cell: records::Cell,
}

fn cluster_shell(plugin: &Plugin, world_form_id: u32, root_x: i32, root_y: i32) -> Result<Vec<ShellCell>> {
    let mut records_in_shell = Vec::with_capacity(9);
    for x in root_x - 1..=root_x + 1 {
        for y in root_y - 1..=root_y + 1 {
            match plugin.cells_at(world_form_id, x, y) {
                [] => {}
                [cell] => records_in_shell.push(plugin.record(*cell).unwrap()),
                _ => return Err(PrevisError::invalid(format!("duplicate exterior CELL coordinates ({x}, {y})"))),
            }
        }
    }
    records_in_shell.sort_by_key(|r| r.offset);
    let mut shell: Vec<ShellCell> = Vec::with_capacity(9);
    for record in records_in_shell {
        let form_id = record.form_id;
        let cell = records::read_cell(plugin, &record)?;
        let (x, y) = cell.grid.unwrap();
        shell.push(ShellCell {
            form_id,
            editor_id: cell.editor_id.clone(),
            x,
            y,
            cell,
        });
    }
    Ok(shell)
}

/// Terrain of one exterior CELL, or `None` (noted) when the CELL has no LAND.
/// An unreadable LAND fails the cluster: with previs on, the engine draws only
/// the targets the tome lists, so a LAND left out of the scene is never drawn.
fn cell_land(
    land_plugin: &Plugin,
    land_rows: &[RecordRef],
    land_cell: &ShellCell,
    no_landscape: bool,
    notes: &mut NonParity,
) -> Result<Option<(LandHeights, u8, u32)>> {
    let land = match land_rows {
        [] if no_landscape => return Ok(None),
        [] => {
            notes.note("CELL without LAND has no terrain surface", format!("{:08X}", land_cell.form_id));
            return Ok(None);
        }
        [land] => land,
        _ => {
            return Err(PrevisError::unsupported(format!(
                "CELL {:08X} has {} LAND records",
                land_cell.form_id,
                land_rows.len()
            )));
        }
    };
    let heights = records::read_land(land_plugin, land)?;
    let hide_flags = match land_cell.cell.verified_land_hide_flags() {
        Ok(flags) => flags,
        Err(error) => {
            notes.note("unverified XCLC land flags ignored beyond the quadrant bits", error.to_string());
            land_cell.cell.land_flags & 0x0F
        }
    };
    Ok(Some((heights, hide_flags, land.form_id)))
}

/// Passes on the targets of a neighbouring CELL that reach the cluster
/// footprint (`[x0, y0, x1, y1]`), as targets only; everything else loses its
/// role. Group-shape rows keep their index, so a listed shape keeps the object
/// ID its own cluster's tome gives it.
struct NeighbourTargets<'a> {
    sink: &'a mut dyn SceneSink,
    footprint: [f32; 4],
}

impl NeighbourTargets<'_> {
    fn role(&self, flags: u32, bounds: Option<Aabb>) -> u32 {
        neighbour_role(&self.footprint, flags, bounds)
    }
}

fn neighbour_role(footprint: &[f32; 4], flags: u32, bounds: Option<Aabb>) -> u32 {
    let reaches = bounds.is_some_and(|b| (0..2).all(|a| b.min[a] <= footprint[a + 2] && footprint[a] <= b.max[a]));
    if reaches { flags & (INSTANCE_TARGET | INSTANCE_UNLISTED) } else { 0 }
}

#[derive(Default)]
struct ShapeRecorder<'a> {
    sink: Option<&'a mut dyn SceneSink>,
    shapes: Vec<ShapeBox>,
}

impl SceneSink for ShapeRecorder<'_> {
    fn lands(&mut self, lands: &[LandSurface]) {
        if let Some(sink) = &mut self.sink {
            sink.lands(lands);
        }
    }

    fn pooled(&mut self, model_key: &str, direct: Scene) {
        if let Some(sink) = &mut self.sink {
            sink.pooled(model_key, direct);
        }
    }

    fn combined(&mut self, row: CombinedRow) {
        self.shapes.push(shape_box(&row));
        if let Some(sink) = &mut self.sink {
            sink.combined(row);
        }
    }

    fn commit_combined(&mut self, occluders_only: bool, object_id: &dyn Fn(usize) -> u32) {
        if let Some(sink) = &mut self.sink {
            sink.commit_combined(occluders_only, object_id);
        }
    }

    fn discard_combined(&mut self) {
        self.shapes.clear();
        if let Some(sink) = &mut self.sink {
            sink.discard_combined();
        }
    }

    fn has_target(&self) -> bool {
        self.sink.as_ref().is_some_and(|sink| sink.has_target())
    }

    fn has_geometry(&self) -> bool {
        self.sink.as_ref().is_some_and(|sink| sink.has_geometry())
    }
}

/// What an occupancy keeps of a CELL's group shapes, or `None` when they cannot be read, as a neighbouring
/// cluster needs them. The first cluster to read a CELL's groups keeps them, within the cache's budget, for the
/// others.
fn neighbour_shapes(context: &Context, plugin: &Plugin, cell: u32, xcri: &Xcri) -> Arc<Option<Vec<ShapeBox>>> {
    if let Some(shapes) = context.models.neighbour_shapes.lock().unwrap().get(&cell) {
        return shapes;
    }
    let mut recorder = ShapeRecorder::default();
    let read = stream_combined(context, plugin, cell, xcri, &mut recorder, &mut Bounds::default()).is_ok();
    keep_neighbour_shapes(context, cell, read.then_some(recorder.shapes))
}

fn keep_neighbour_shapes(context: &Context, cell: u32, mut shapes: Option<Vec<ShapeBox>>) -> Arc<Option<Vec<ShapeBox>>> {
    let rows = shapes.as_mut().map_or(0, |shapes| {
        shapes.shrink_to_fit();
        shapes.len()
    });
    let bytes = std::mem::size_of::<Option<Vec<ShapeBox>>>() + rows * std::mem::size_of::<ShapeBox>();
    let shapes = Arc::new(shapes);
    context.models.neighbour_shapes.lock().unwrap().insert(cell, shapes.clone(), bytes);
    shapes
}

/// [`combined_or_note`] for a CELL of the cluster being planned. When the
/// sink takes shape boxes, the CELL's are kept for the clusters around it
/// (see [`neighbour_shapes`]).
fn own_combined_or_note(
    context: &Context,
    plugin: &Plugin,
    cell_form_id: u32,
    xcri: &Xcri,
    sink: &mut dyn SceneSink,
    bounds: &mut Bounds,
    notes: &mut NonParity,
) -> Option<usize> {
    if sink.shape_boxes().is_none() || context.models.neighbour_shapes.lock().unwrap().contains(&cell_form_id) {
        return combined_or_note(context, plugin, cell_form_id, xcri, sink, bounds, notes);
    }
    let mut recorder = ShapeRecorder { sink: Some(sink), shapes: Vec::new() };
    let rows = combined_or_note(context, plugin, cell_form_id, xcri, &mut recorder, bounds, notes);
    keep_neighbour_shapes(context, cell_form_id, rows.map(|_| recorder.shapes));
    rows
}

impl SceneSink for NeighbourTargets<'_> {
    fn lands(&mut self, _: &[LandSurface]) {}

    fn pooled(&mut self, model_key: &str, mut direct: Scene) {
        for instance in &mut direct.instances {
            instance.flags = match direct.geometries.get(instance.model_index as usize) {
                Some(geometry) => self.role(instance.flags, target_bounds(geometry, &instance.transform)),
                None => 0,
            };
        }
        direct.instances.retain(|instance| instance.flags != 0);
        if !direct.instances.is_empty() {
            self.sink.pooled(model_key, direct);
        }
    }

    fn combined(&mut self, (geometry, transform, flags): CombinedRow) {
        let flags = self.role(flags, target_bounds(&geometry, &transform));
        self.sink.combined((geometry, transform, flags));
    }

    fn commit_combined(&mut self, occluders_only: bool, object_id: &dyn Fn(usize) -> u32) {
        self.sink.commit_combined(occluders_only, object_id);
    }

    fn discard_combined(&mut self) {
        self.sink.discard_combined();
    }

    fn has_target(&self) -> bool {
        self.sink.has_target()
    }

    fn has_geometry(&self) -> bool {
        self.sink.has_geometry()
    }
}

/// Streams the targets of the 16 CELLs around cluster `(root_x, root_y)` that
/// reach it (see [`NEIGHBOUR_REACH`]). Their own clusters note how planning
/// them deviates from CK. False, after noting why, when a CELL's merged
/// geometry cannot be read: from inside this cluster the game would hide it.
fn stream_neighbour_targets(
    context: &Context,
    plugin: &Plugin,
    world_form_id: u32,
    root_x: i32,
    root_y: i32,
    sink: &mut dyn SceneSink,
    cluster_notes: &mut NonParity,
) -> Result<bool> {
    let edge = |root: i32, offset: i32| ((root + offset) * 4096) as f32;
    let footprint = [
        edge(root_x, -1) - NEIGHBOUR_REACH,
        edge(root_y, -1) - NEIGHBOUR_REACH,
        edge(root_x, 2) + NEIGHBOUR_REACH,
        edge(root_y, 2) + NEIGHBOUR_REACH,
    ];
    let mut sink = NeighbourTargets { sink, footprint };
    let mut notes = NonParity::default();
    let mut readable = true;
    for x in root_x - 2..=root_x + 2 {
        for y in root_y - 2..=root_y + 2 {
            if (x - root_x).abs() <= 1 && (y - root_y).abs() <= 1 {
                continue;
            }
            // A duplicated grid fails its own cluster's plan.
            let &[cell] = plugin.cells_at(world_form_id, x, y) else { continue };
            let xcri = context.models.cell_xcri(plugin, cell)?;
            let mut candidates = Vec::new();
            let temporary = plugin.cells.get(&cell).map(|t| t.temporary.as_slice()).unwrap_or(&[]);
            let place = Place::Exterior(world_form_id, x, y);
            for child in temporary.iter().chain(plugin.persistent_standing_in(cell)?) {
                if &child.signature == b"REFR"
                    && !xcri.as_ref().is_some_and(|x| x.references.contains(&child.form_id))
                    && let Some(candidate) = direct_candidate(context, plugin, child.form_id, place, &mut notes)?
                {
                    candidates.push(candidate);
                }
            }
            if let Some(xcri) = &xcri {
                let rows = match sink.sink.shape_boxes() {
                    Some(boxes) => {
                        let shapes = neighbour_shapes(context, plugin, cell, &xcri.table);
                        shapes.as_deref().map(|shapes| {
                            for shape in shapes {
                                boxes.combined_box(shape, neighbour_role(&footprint, shape.flags, shape.bounds));
                            }
                            shapes.len()
                        })
                    }
                    None => combined_or_note(context, plugin, cell, &xcri.table, &mut sink, &mut Bounds::default(), &mut notes),
                };
                match rows {
                    Some(rows) => sink.commit_combined(rows > EXTERIOR_COMBINED_INDEX_LIMIT, &|index| exterior_combined_object_id(x, y, index)),
                    None => {
                        cluster_notes.note(MERGED_GEOMETRY_UNREADABLE, format!("{cell:08X}, a neighbour"));
                        readable = false;
                    }
                }
            }
            stream_directs(context, candidates, &mut sink, &mut Bounds::default(), &mut notes);
        }
    }
    Ok(readable)
}

struct CombinedCell {
    x: i32,
    y: i32,
    form_id: u32,
    xcri: Arc<PreparedXcri>,
}

pub fn plan_exterior_cluster(
    context: &Context,
    world_form_id: u32,
    root_x: i32,
    root_y: i32,
    sink: &mut dyn SceneSink,
) -> Result<ClusterPlan> {
    if root_x.rem_euclid(3) != 0 || root_y.rem_euclid(3) != 0 {
        return Err(PrevisError::invalid("exterior visibility root coordinates must be divisible by three"));
    }
    let plugin = context.load_order.target();
    let world_record = plugin
        .record(world_form_id)
        .filter(|r| &r.signature == b"WRLD")
        .ok_or_else(|| PrevisError::invalid(format!("WRLD {world_form_id:08X} is not in {}", plugin.name)))?;
    let world = records::read_world(plugin, &world_record)?;
    let mut notes = NonParity::default();
    if world.unverified_flags != 0 {
        notes.note("unverified WRLD DATA flags ignored", format!("{} 0x{:02X}", world.editor_id, world.unverified_flags));
    }
    let shell = cluster_shell(plugin, world_form_id, root_x, root_y)?;
    if !shell.iter().any(|c| (c.x, c.y) == (root_x, root_y)) {
        // The UVD and every member's RVIS are named after the root CELL; without one nothing verified can name them.
        // CK creates the missing root instead.
        return Err(PrevisError::unsupported(format!(
            "cluster ({root_x}, {root_y}) of {} has no root CELL ({} of 9 CELLs)",
            plugin.name,
            shell.len()
        )));
    }
    if shell.len() != 9 {
        notes.note("partial cluster planned", format!("{} of 9 CELLs", shell.len()));
    }

    let (land_plugin, land_shell, flat_land_height) = match world.land_parent {
        None => (plugin, None, world.default_land_height),
        Some(parent) => {
            let (parent_plugin, parent_record) = context
                .load_order
                .resolve(plugin, parent)
                .filter(|(_, r)| &r.signature == b"WRLD")
                .ok_or_else(|| PrevisError::invalid(format!("land parent WRLD {parent:08X} is unresolved")))?;
            let parent_shell = cluster_shell(parent_plugin, parent_record.form_id, root_x, root_y)?;
            let parent_world = records::read_world(parent_plugin, &parent_record)?;
            (parent_plugin, Some(parent_shell), parent_world.default_land_height)
        }
    };
    let inherits_land = land_shell.is_some();

    let mut lands = Vec::new();
    let mut missing_land = false;
    let mut minimum_height = f64::INFINITY;
    let mut cells = Vec::with_capacity(9);
    let mut reference_ids_by_cell: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    let mut combined_cells: Vec<CombinedCell> = Vec::new();
    let mut root = None;
    let mut sorted: Vec<&ShellCell> = shell.iter().collect();
    sorted.sort_by_key(|c| (c.x, c.y));
    for cell in sorted {
        let xcri = context.models.cell_xcri(plugin, cell.form_id)?;
        let combined = |id| xcri.as_ref().is_some_and(|x| x.references.contains(&id));
        let mut references = Vec::new();
        for child in plugin.cells.get(&cell.form_id).map(|t| t.temporary.as_slice()).unwrap_or(&[]) {
            match &child.signature {
                b"REFR" if combined(child.form_id) => {}
                b"REFR" => references.push(child.form_id),
                b"LAND" => {}
                other => notes.note(format!("temporary {} child ignored", signature_text(other)), format!("{:08X}", child.form_id)),
            }
        }
        // Where CK's reference list puts them among the temporary ones is unknown.
        let standing = plugin.persistent_standing_in(cell.form_id)?;
        if !standing.is_empty() {
            notes.note("persistent REFRs planned in the CELL they stand in", format!("{:08X}: {}", cell.form_id, standing.len()));
        }
        for child in standing {
            if !combined(child.form_id) {
                references.push(child.form_id);
            }
        }
        if let Some(xcri) = xcri {
            notes.note("precombined CELL planned", format!("{:08X}", cell.form_id));
            combined_cells.push(CombinedCell {
                x: cell.x,
                y: cell.y,
                form_id: cell.form_id,
                xcri,
            });
        }
        let land_cell = match &land_shell {
            Some(parent) => parent.iter().find(|c| (c.x, c.y) == (cell.x, cell.y)),
            None => Some(cell),
        };
        let land = match land_cell {
            Some(land_cell) => {
                let land_rows: Vec<_> = land_plugin
                    .cells
                    .get(&land_cell.form_id)
                    .map(|t| t.temporary.iter().filter(|r| &r.signature == b"LAND").copied().collect())
                    .unwrap_or_default();
                cell_land(land_plugin, &land_rows, land_cell, world.no_landscape, &mut notes)?
            }
            None => {
                notes.note("CELL without a land-parent CELL has no terrain surface", format!("{:08X}", cell.form_id));
                None
            }
        };
        match land {
            Some((heights, hide_flags, land_form_id)) => {
                let heights = match heights {
                    LandHeights::Flat => {
                        minimum_height = minimum_height.min(flat_land_height as f64);
                        flat_heights(flat_land_height)
                    }
                    LandHeights::Vhgt { base, deltas } => {
                        minimum_height = minimum_height.min(vhgt_minimum_height(base, &deltas));
                        vhgt_heights(base, &deltas)
                    }
                };
                lands.push(LandSurface {
                    x: cell.x,
                    y: cell.y,
                    // Inherited LAND keeps the parent geometry but targets the child CELL.
                    target_id: if inherits_land { cell.form_id } else { land_form_id },
                    heights,
                    hide_flags,
                });
            }
            None => missing_land |= !world.no_landscape,
        }
        if (cell.x, cell.y) == (root_x, root_y) {
            root = Some((cell.form_id, cell.editor_id.clone()));
        }
        reference_ids_by_cell.insert(cell.form_id, references);
        cells.push(cell.form_id);
    }
    let (root_cell, root_editor_id) = root.ok_or_else(|| PrevisError::invalid("exterior slice has no root CELL"))?;

    // CK walks CELLs in plugin order with each CELL's references in order;
    // the scene later consumes this list reversed.
    let candidate_ids: Vec<(u32, Place<u32>)> = shell
        .iter()
        .flat_map(|c| reference_ids_by_cell[&c.form_id].iter().map(|&id| (id, Place::Exterior(world_form_id, c.x, c.y))))
        .collect();
    let mut candidates = Vec::new();
    let mut gates = Vec::new();
    for &(form_id, place) in &candidate_ids {
        if let Some(gate) = context.policy.outdoor_gates.then(|| gate_candidate(context, plugin, form_id)).flatten() {
            gates.push(gate);
        } else if let Some(candidate) = direct_candidate(context, plugin, form_id, place, &mut notes)? {
            candidates.push(candidate);
        }
    }

    let mut bounds = Bounds::default();
    let mut combined_loaded = false;
    let mut unreadable = false;
    for cell in &combined_cells {
        match own_combined_or_note(context, plugin, cell.form_id, &cell.xcri.table, sink, &mut bounds, &mut notes) {
            Some(0) => {}
            Some(rows) => {
                // No object ID exists for shapes beyond the range; none may be a target.
                let beyond = rows > EXTERIOR_COMBINED_INDEX_LIMIT;
                if beyond {
                    notes.note("precombined CELL beyond the object ID range occludes only", format!("{:08X}", cell.form_id));
                }
                let (x, y) = (cell.x, cell.y);
                sink.commit_combined(beyond, &|index| exterior_combined_object_id(x, y, index));
                combined_loaded = true;
            }
            None => unreadable = true,
        }
    }

    let has_land = !lands.is_empty();
    let land_surfaces = if world.no_landscape { Vec::new() } else { lands };
    sink.lands(&land_surfaces);
    candidates.reverse();
    let mut directs = stream_directs(context, candidates, sink, &mut bounds, &mut notes);
    directs.reverse();
    stream_gates(context, gates, sink, &mut notes);
    if !unreadable && sink.has_geometry() {
        unreadable = !stream_neighbour_targets(context, plugin, world_form_id, root_x, root_y, sink, &mut notes)?;
    }

    let eligible: FxHashSet<u32> = directs.iter().map(|d| d.form_id).collect();
    let xcri_by_cell: FxHashMap<u32, &Xcri> = combined_cells.iter().map(|c| (c.form_id, &c.xcri.table)).collect();
    let metadata_for = |form_id: u32| CellMetadata {
        previs: !unreadable,
        root_visibility_cell: (!unreadable).then_some(root_cell),
        previs_reference_ids: reference_ids_by_cell[&form_id]
            .iter()
            .copied()
            .filter(|id| !unreadable && eligible.contains(id))
            .collect(),
        // Previs rewrites PCMB/XCRI, so precombined CELLs must restate theirs.
        precombine: xcri_by_cell.contains_key(&form_id),
        xcri: xcri_by_cell.get(&form_id).map(|x| (*x).clone()),
    };
    let scene_name = format!(
        "{}_{}_{:+}_{:+}",
        clean_editor_id(&world.editor_id),
        root_editor_id
            .as_deref()
            .map(clean_editor_id)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Cell{:06X}", root_cell & 0x00FF_FFFF)),
        root_x,
        root_y
    );
    let references = directs.iter().map(planned).collect();

    if !unreadable && directs.is_empty() && !has_land && !combined_loaded && !world.no_landscape {
        return Err(PrevisError::unsupported("cluster has neither LAND nor an eligible direct REFR"));
    }
    if unreadable || (directs.is_empty() && !combined_loaded && world.no_landscape) {
        // No geometry: CK writes no files, but still stamps the cluster when
        // any candidate REFR (for example a marker) was visited.
        let stamped = if !unreadable && candidate_ids.is_empty() {
            Vec::new()
        } else {
            cells.iter().map(|&c| (c, metadata_for(c))).collect()
        };
        return Ok(ClusterPlan {
            root_cell,
            root_grid: Some((root_x, root_y)),
            scene_name,
            volume: None,
            task_bounds: None,
            small_model_cull: context.small_model_cull,
            cells: stamped,
            references,
            non_parity: notes.into_notes(),
        });
    }
    if !sink.has_geometry() {
        return Err(PrevisError::unsupported("exterior scene has no LAND or direct geometry"));
    }

    let mut minimum_z = if world.no_landscape {
        NO_LANDSCAPE_MINIMUM_Z
    } else if minimum_height.is_finite() {
        floor_to_128(minimum_height)
    } else {
        NO_LANDSCAPE_MINIMUM_Z
    };
    if missing_land && !bounds.is_empty() {
        // Without every CELL's terrain the floor must still enclose the geometry.
        minimum_z = minimum_z.min(floor_to_128(bounds.min[2] as f64));
    }
    let volume = exterior_volume(root_x, root_y, minimum_z);
    let mut task_bounds = [0.0f32; 6];
    task_bounds.copy_from_slice(&volume[..6]);
    Ok(ClusterPlan {
        root_cell,
        root_grid: Some((root_x, root_y)),
        scene_name,
        volume: Some(volume),
        task_bounds: Some(task_bounds),
        small_model_cull: context.small_model_cull,
        cells: cells.iter().map(|&c| (c, metadata_for(c))).collect(),
        references,
        non_parity: notes.into_notes(),
    })
}

/// How far the camera gets from an interior's navmesh. FO76 shelters ring a navmesh about 10,000 units across
/// with scenery reaching 300,000 units; voxelizing all of it takes tens of GB for a tome whose far parts the
/// camera never enters.
const CAMERA_REACH: f32 = 2048.0;

const CAMERA_EYE_HEIGHT: f32 = 118.0;

#[derive(Debug, Default)]
pub struct InteriorCamera {
    pub seeds: Vec<Vec3>,
    /// The box occluders are voxelized in: the navmesh vertices' bounds grown by [`CAMERA_REACH`], or `None`
    /// (everything) without a navmesh. Geometry outside stays a target, so it is never wrongly culled; it just
    /// does not occlude.
    pub region: Option<Aabb>,
}

pub fn interior_camera(plugin: &Plugin, cell_form_id: u32) -> Result<InteriorCamera> {
    read_interior_camera(plugin, cell_form_id, true)
}

/// Eye points over the navmesh of a planned exterior cluster. A CELL whose navmesh cannot be read adds none.
pub fn exterior_camera_points(plugin: &Plugin, plan: &ClusterPlan) -> Vec<Vec3> {
    plan.cells.iter().filter_map(|(cell, _)| interior_camera(plugin, *cell).ok()).flat_map(|camera| camera.seeds).collect()
}

pub(crate) fn interior_camera_region(plugin: &Plugin, cell_form_id: u32) -> Result<Option<Aabb>> {
    read_interior_camera(plugin, cell_form_id, false).map(|camera| camera.region)
}

/// The box an interior's solve works in, and the memory to reserve for it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WorkingSet {
    pub region: Aabb,
    pub bytes: u64,
}

/// `None` when nothing can be planned. An interior whose box would need more than `enough` as a solid, or that has no
/// navmesh to bound it, is planned once on a coarse lattice to count the blocks its geometry touches.
pub(crate) fn interior_working_set(context: &Context, cell_form_id: u32, enough: u64) -> Option<WorkingSet> {
    let params = SolveParams::default();
    let camera = interior_camera_region(context.load_order.target(), cell_form_id).ok().flatten();
    if let Some(region) = camera {
        let bytes = estimated_working_bytes(region, &params);
        if bytes <= enough {
            return Some(WorkingSet { region, bytes });
        }
    }
    let mut sink = AdmissionSink { blocks: Occupancy::new(&params.of_blocks(), camera), target: false, pending_target: false, geometry: false };
    let volume = plan_interior_cell(context, cell_form_id, &mut sink).ok()?.volume?;
    let region = camera.unwrap_or(Aabb { min: [volume[0], volume[1], volume[2]], max: [volume[3], volume[4], volume[5]] });
    let bytes = estimated_working_bytes(region, &params).min(occupied_working_bytes(sink.blocks.solid_voxels()));
    Some(WorkingSet { region, bytes })
}

struct AdmissionSink {
    blocks: Occupancy,
    target: bool,
    pending_target: bool,
    geometry: bool,
}

impl AdmissionSink {
    fn count(&mut self, instance: &Instance, geometry: &Geometry) {
        self.blocks.add_instance(&Instance { flags: instance.flags & INSTANCE_OCCLUDER, ..instance.clone() }, geometry);
    }
}

impl SceneSink for AdmissionSink {
    fn lands(&mut self, _: &[LandSurface]) {}
    fn pooled(&mut self, _: &str, direct: Scene) {
        self.target |= direct.instances.iter().any(|instance| instance.flags & INSTANCE_TARGET != 0);
        self.geometry |= !direct.geometries.is_empty();
        for instance in &direct.instances {
            if let Some(geometry) = direct.geometries.get(instance.model_index as usize) {
                self.count(instance, geometry);
            }
        }
    }
    fn combined(&mut self, (geometry, transform, flags): CombinedRow) {
        self.pending_target |= flags & INSTANCE_TARGET != 0;
        self.count(&scene::instance(0, 0, transform, flags, &geometry), &geometry);
    }
    fn commit_combined(&mut self, occluders_only: bool, _: &dyn Fn(usize) -> u32) {
        self.target |= !occluders_only && self.pending_target;
        self.pending_target = false;
        self.geometry = true;
    }
    fn discard_combined(&mut self) { self.pending_target = false; }
    fn has_target(&self) -> bool { self.target }
    fn has_geometry(&self) -> bool { self.geometry }
}

fn read_interior_camera(plugin: &Plugin, cell_form_id: u32, with_seeds: bool) -> Result<InteriorCamera> {
    let mut camera = InteriorCamera::default();
    let Some(topology) = plugin.cells.get(&cell_form_id) else {
        return Ok(camera);
    };
    for navmesh in topology.temporary.iter().chain(&topology.persistent).filter(|r| &r.signature == b"NAVM") {
        let subrecords = plugin.subrecords_at(navmesh)?;
        let Some(nvnm) = subrecords.first(b"NVNM") else { continue };
        let invalid = || PrevisError::invalid(format!("NAVM {:08X} NVNM is truncated", navmesh.form_id));
        // Version, flags, parent world, parent cell, the vertex count and XYZ
        // floats, then the triangle count and 21-byte rows led by three u16
        // vertex indices.
        let count = read_u32(nvnm, 16).unwrap_or(0) as usize;
        let vertices: Vec<Vec3> = nvnm
            .get(20..20 + 12 * count)
            .ok_or_else(invalid)?
            .chunks_exact(12)
            .map(|v| std::array::from_fn(|k| f32::from_le_bytes(v[4 * k..4 * k + 4].try_into().unwrap())))
            .collect();
        let triangles_at = 24 + 12 * count;
        let triangles = read_u32(nvnm, triangles_at - 4).ok_or_else(invalid)? as usize;
        if with_seeds {
            for row in nvnm.get(triangles_at..triangles_at + 21 * triangles).ok_or_else(invalid)?.chunks_exact(21) {
                let corner = |k: usize| vertices.get(u16::from_le_bytes([row[2 * k], row[2 * k + 1]]) as usize).ok_or_else(invalid);
                let (a, b, c) = (corner(0)?, corner(1)?, corner(2)?);
                let mut seed: Vec3 = std::array::from_fn(|k| (a[k] + b[k] + c[k]) / 3.0);
                seed[2] += CAMERA_EYE_HEIGHT;
                camera.seeds.push(seed);
            }
        }
        for point in &vertices {
            let bounds = camera.region.get_or_insert(Aabb { min: *point, max: *point });
            for k in 0..3 {
                bounds.min[k] = bounds.min[k].min(point[k]);
                bounds.max[k] = bounds.max[k].max(point[k]);
            }
        }
    }
    camera.region = camera.region.map(|r| Aabb { min: r.min.map(|v| v - CAMERA_REACH), max: r.max.map(|v| v + CAMERA_REACH) });
    Ok(camera)
}

/// Previs for one interior CELL: its group shapes (if precombined) and its direct references.
///
/// Parity path: exactly one temporary ACTI REFR, or a precombined CELL whose temporary children are all
/// combined or disabled and that has no persistent children. Any other content is planned `non_parity`.
pub fn plan_interior_cell(context: &Context, cell_form_id: u32, sink: &mut dyn SceneSink) -> Result<ClusterPlan> {
    let plugin = context.load_order.target();
    let record = plugin
        .record(cell_form_id)
        .filter(|r| &r.signature == b"CELL")
        .ok_or_else(|| PrevisError::invalid(format!("CELL {cell_form_id:08X} is not in {}", plugin.name)))?;
    let cell = records::read_cell(plugin, &record)?;
    if !cell.interior {
        return Err(PrevisError::invalid("interior planning requires an interior CELL"));
    }
    let editor_id = cell
        .editor_id
        .as_deref()
        .map(clean_editor_id)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Cell{:06X}", cell_form_id & 0x00FF_FFFF));
    let mut notes = NonParity::default();
    let xcri = context.models.cell_xcri(plugin, cell_form_id)?;
    let topology = plugin.cells.get(&cell_form_id).cloned().unwrap_or_default();

    let mut candidate_ids = Vec::new();
    let mut gates = Vec::new();
    for child in &topology.temporary {
        match &child.signature {
            b"REFR" if xcri.as_ref().is_some_and(|x| x.references.contains(&child.form_id)) => {}
            b"REFR" => match gate_candidate(context, plugin, child.form_id) {
                Some(gate) => gates.push(gate),
                None => candidate_ids.push(child.form_id),
            },
            other => notes.note(format!("temporary {} child ignored", signature_text(other)), format!("{:08X}", child.form_id)),
        }
    }
    if !topology.persistent.is_empty() {
        notes.note("persistent children planned", format!("{}", topology.persistent.len()));
        for child in topology.persistent.iter().filter(|c| &c.signature == b"REFR") {
            match gate_candidate(context, plugin, child.form_id) {
                Some(gate) => gates.push(gate),
                None => candidate_ids.push(child.form_id),
            }
        }
    }
    let mut candidates = Vec::new();
    for &form_id in &candidate_ids {
        if let Some(candidate) = direct_candidate(context, plugin, form_id, Place::Interior(cell_form_id), &mut notes)? {
            candidates.push(candidate);
        }
    }
    let direct_count = candidates.len();
    let single_acti = direct_count == 1 && &candidates[0].base_signature == b"ACTI";
    let mut bounds = Bounds::default();
    let directs = stream_directs(context, candidates, sink, &mut bounds, &mut notes);
    stream_gates(context, gates, sink, &mut notes);

    if let Some(xcri) = &xcri {
        if !candidate_ids.iter().all(|id| {
            let flags = plugin.record(*id).map_or(0, |r| r.flags);
            flags & REFERENCE_FLAG_INITIALLY_DISABLED != 0
        }) {
            notes.note("precombined CELL with direct references", "");
        }
        match combined_or_note(context, plugin, cell_form_id, &xcri.table, sink, &mut bounds, &mut notes) {
            Some(0) => {}
            Some(_) => sink.commit_combined(false, &|index| MODEL_ID_BASE + index as u32),
            None => return Err(PrevisError::unsupported(notes.into_notes().into_iter().find(|n| n.starts_with(MERGED_GEOMETRY_UNREADABLE)).unwrap_or_default())),
        }
    } else if !(single_acti && directs.len() == 1 && topology.temporary.len() == 1) {
        notes.note("interior beyond the verified single-ACTI subset", format!("{direct_count} direct references"));
    }

    if bounds.is_empty() {
        return Err(PrevisError::unsupported("interior has no visibility geometry"));
    }
    let volume = snapped_volume(&bounds.corners());
    if (0..3).any(|axis| volume[axis] >= volume[axis + 3]) {
        // Flat geometry on a 128 grid line (a lone rug or mattress): the
        // solver has no view volume to partition, so there is nothing to plan.
        return Err(PrevisError::unsupported("interior geometry spans no view volume"));
    }
    if !sink.has_target() {
        return Err(PrevisError::unsupported("interior has no visibility target"));
    }
    Ok(ClusterPlan {
        root_cell: cell_form_id,
        root_grid: None,
        scene_name: format!("Interior_{editor_id}"),
        volume: Some(volume),
        task_bounds: None,
        small_model_cull: context.small_model_cull && !reaches_past_small_model_cull(&volume),
        cells: vec![(
            cell_form_id,
            CellMetadata {
                previs: true,
                precombine: xcri.is_some(),
                previs_reference_ids: directs.iter().map(|d| d.form_id).collect(),
                xcri: xcri.map(|x| x.table.clone()),
                ..CellMetadata::default()
            },
        )],
        references: directs.iter().map(planned).collect(),
        non_parity: notes.into_notes(),
    })
}

fn reaches_past_small_model_cull(volume: &[f32; 12]) -> bool {
    let diagonal = (0..3).map(|axis| (volume[axis + 3] - volume[axis]).powi(2)).sum::<f32>().sqrt();
    diagonal > SMALL_MODEL_DISTANCE
}

pub(crate) fn cell_xcri(plugin: &Plugin, cell_form_id: u32) -> Result<Option<Xcri>> {
    let Some(record) = plugin.record(cell_form_id) else {
        return Ok(None);
    };
    let subrecords = plugin.subrecords_at(&record)?;
    let Some(data) = subrecords.first(b"XCRI") else {
        return Ok(None);
    };
    decode_xcri(data)
        .map(Some)
        .ok_or_else(|| PrevisError::invalid(format!("CELL {cell_form_id:08X} XCRI is malformed")))
}

pub(crate) fn decode_xcri(data: &[u8]) -> Option<Xcri> {
    let meshes = read_u32(data, 0)? as usize;
    let words = read_u32(data, 4)? as usize;
    if words % 2 != 0 || data.len() != 8 + 4 * (meshes + words) {
        return None;
    }
    let word = |i: usize| read_u32(data, 8 + 4 * i).unwrap();
    Some(Xcri {
        mesh_ids: (0..meshes).map(word).collect(),
        reference_mesh_pairs: (0..words / 2).map(|i| (word(meshes + 2 * i), word(meshes + 2 * i + 1))).collect(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::eligibility::TargetSpace;
    use crate::scene::{Geometry, INSTANCE_TARGET, INSTANCE_TARGET_OCCLUDER, Instance, SceneBuilder};
    use std::path::PathBuf;

    const BOX_MODEL: &str = "Test\\Box.nif";

    fn subrecords(fields: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (signature, data) in fields {
            out.extend_from_slice(*signature);
            out.extend_from_slice(&(data.len() as u16).to_le_bytes());
            out.extend_from_slice(data);
        }
        out
    }

    pub(crate) fn record(signature: &[u8; 4], form_id: u32, flags: u32, fields: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let payload = subrecords(fields);
        let mut out = signature.to_vec();
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&form_id.to_le_bytes());
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&payload);
        out
    }

    pub(crate) fn group(label: u32, kind: i32, children: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = children.concat();
        let mut out = b"GRUP".to_vec();
        out.extend_from_slice(&((24 + body.len()) as u32).to_le_bytes());
        out.extend_from_slice(&label.to_le_bytes());
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&body);
        out
    }

    pub(crate) fn u32s(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    pub(crate) fn zstr(value: &str) -> Vec<u8> {
        let mut out = value.as_bytes().to_vec();
        out.push(0);
        out
    }

    fn base(signature: &[u8; 4], form_id: u32) -> Vec<u8> {
        group(u32::from_le_bytes(*signature), 0, &[record(signature, form_id, 0, &[(b"MODL", zstr(BOX_MODEL))])])
    }

    pub(crate) fn reference(form_id: u32, base: u32, flags: u32, extra: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let placement: Vec<u8> = [0.0f32; 6].iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut fields = vec![(b"NAME", base.to_le_bytes().to_vec()), (b"DATA", placement)];
        fields.extend(extra.iter().map(|(s, d)| (*s, d.clone())));
        record(b"REFR", form_id, flags, &fields)
    }

    pub(crate) fn cell_children(cell: u32, persistent: Vec<Vec<u8>>, temporary: Vec<Vec<u8>>) -> Vec<u8> {
        let mut groups = Vec::new();
        if !persistent.is_empty() {
            groups.push(group(cell, 8, &persistent));
        }
        if !temporary.is_empty() {
            groups.push(group(cell, 9, &temporary));
        }
        group(cell, 6, &groups)
    }

    pub(crate) struct Fixture {
        pub(crate) dir: PathBuf,
        load_order: LoadOrder,
        assets: AssetResolver,
        models: ModelCache,
        eligibility: Eligibility<u32>,
    }

    impl Fixture {
        fn new(name: &str, top_groups: Vec<Vec<u8>>) -> Self {
            let dir = std::env::temp_dir().join(format!("previs_test_{name}_{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let mut bytes = record(b"TES4", 0, 0, &[(b"HEDR", vec![0; 12])]);
            for top in top_groups {
                bytes.extend(top);
            }
            let path = dir.join("Test.esp");
            std::fs::write(&path, bytes).unwrap();
            let load_order = LoadOrder::open(&path, &[]).unwrap();
            let assets = AssetResolver::new(vec![dir.clone()], &[]).unwrap();
            let models = ModelCache::default();
            let corners: Vec<Vec3> = (0..8)
                .map(|i| [(i & 1) as f32 * 512.0, (i >> 1 & 1) as f32 * 512.0, (i >> 2 & 1) as f32 * 512.0])
                .collect();
            let shape = DirectShape {
                positions: corners,
                indices: vec![0, 1, 3, 0, 3, 2, 4, 5, 7, 4, 7, 6, 0, 1, 5, 0, 5, 4],
                transforms: Vec::new(),
                bound_center: [256.0; 3],
                bound_radius: 444.0,
                occludes: true,
                billboard: false,
            };
            let key = mesh_path(BOX_MODEL).unwrap().to_ascii_lowercase();
            models.models.lock().unwrap().insert_shapes(key, Ok(Arc::new(vec![shape])));
            let eligibility = Eligibility::build(&TargetSpace::new(&load_order));
            Fixture { dir, load_order, assets, models, eligibility }
        }

        fn context(&self) -> Context<'_> {
            Context {
                load_order: &self.load_order,
                assets: &self.assets,
                models: &self.models,
                eligibility: &self.eligibility,
                policy: ReferencePolicy::default(),
                small_model_cull: true,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn has_note(plan: &ClusterPlan, kind: &str) -> bool {
        plan.non_parity.iter().any(|n| n.starts_with(kind))
    }

    fn planned_scene(planner: impl FnOnce(&mut dyn SceneSink) -> Result<ClusterPlan>) -> Result<(ClusterPlan, Scene)> {
        let mut builder = SceneBuilder::default();
        let plan = planner(&mut builder)?;
        let scene = builder.finish(plan.volume.unwrap_or_default());
        Ok((plan, scene))
    }

    fn instance_of(scene: &Scene, object_id: u32) -> Option<&Instance> {
        scene.instances.iter().find(|i| i.object_id == object_id)
    }

    const STAT: u32 = 0x0000_0010;
    const ACTI: u32 = 0x0000_0011;
    const CONT: u32 = 0x0000_0012;
    pub(crate) const DOOR: u32 = 0x0000_0013;
    const NON_GATE_DOOR: u32 = 0x0000_0014;
    pub(crate) const CELL: u32 = 0x0000_0100;

    pub(crate) fn interior(name: &str, editor_id: &str, persistent: Vec<Vec<u8>>, temporary: Vec<Vec<u8>>) -> Fixture {
        let cell = record(b"CELL", CELL, 0, &[(b"EDID", zstr(editor_id)), (b"DATA", vec![1, 0])]);
        let block = group(0, 3, &[cell, cell_children(CELL, persistent, temporary)]);
        let cells = group(u32::from_le_bytes(*b"CELL"), 0, &[group(0, 2, &[block])]);
        let doors = group(
            u32::from_le_bytes(*b"DOOR"),
            0,
            &[
                record(b"DOOR", DOOR, 0, &[(b"MODL", zstr(BOX_MODEL))]),
                record(b"DOOR", NON_GATE_DOOR, DOOR_FLAG_NOT_A_GATE, &[(b"MODL", zstr(BOX_MODEL))]),
            ],
        );
        Fixture::new(name, vec![base(b"STAT", STAT), base(b"ACTI", ACTI), base(b"CONT", CONT), doors, cells])
    }

    #[test]
    fn single_acti_interior_stays_on_the_ck_parity_path() {
        let fixture = interior("acti", "ParityCell", Vec::new(), vec![reference(0x0000_0200, ACTI, 0, &[])]);
        let (plan, scene) = planned_scene(|sink| plan_interior_cell(&fixture.context(), CELL, sink)).unwrap();
        assert!(plan.non_parity.is_empty(), "{:?}", plan.non_parity);
        let shapes = fixture.models.shapes(BOX_MODEL, &fixture.assets).unwrap();
        let (expected, _) = scene::direct_scene(&shapes, 0x0000_0200, None, DirectFormFlags::default()).unwrap();
        assert_eq!(scene, expected);
        assert_eq!(plan.cells[0].1.previs_reference_ids, vec![0x0000_0200]);
    }

    #[test]
    fn what_a_workshop_can_scrap_is_neither_target_nor_occluder() {
        const WORKSHOP_KEYWORD: u32 = 0x0000_0020;
        const WORKBENCH: u32 = 0x0000_0021;
        const RECIPE: u32 = 0x0000_0022;
        let cell = record(b"CELL", CELL, 0, &[(b"EDID", zstr("Settlement")), (b"DATA", vec![1, 0])]);
        let top = |signature: &[u8; 4], records: &[Vec<u8>]| group(u32::from_le_bytes(*signature), 0, records);
        let plan = |workbench: bool| {
            let mut placed = vec![reference(0x0000_0200, STAT, 0, &[]), reference(0x0000_0201, ACTI, 0, &[])];
            if workbench {
                placed.push(reference(0x0000_0202, WORKBENCH, 0, &[]));
            }
            let fixture = Fixture::new(if workbench { "settlement" } else { "no_settlement" }, vec![
                top(b"KYWD", &[record(b"KYWD", WORKSHOP_KEYWORD, 0, &[(b"EDID", zstr("WorkshopKeyword"))])]),
                base(b"STAT", STAT),
                base(b"ACTI", ACTI),
                top(b"CONT", &[record(b"CONT", WORKBENCH, 0, &[(b"KWDA", u32s(&[WORKSHOP_KEYWORD]))])]),
                top(b"COBJ", &[record(b"COBJ", RECIPE, 0, &[(b"CNAM", u32s(&[STAT]))])]),
                top(b"CELL", &[group(0, 2, &[group(0, 3, &[cell.clone(), cell_children(CELL, Vec::new(), placed)])])]),
            ]);
            planned_scene(|sink| plan_interior_cell(&fixture.context(), CELL, sink)).unwrap()
        };
        let (settlement, scene) = plan(true);
        assert_eq!(settlement.cells[0].1.previs_reference_ids, vec![0x0000_0201]);
        assert!(instance_of(&scene, 0x0000_0200).is_none());
        assert!(has_note(&settlement, "workshop-owned reference left out of visibility"));
        assert_eq!(plan(false).0.cells[0].1.previs_reference_ids, vec![0x0000_0200, 0x0000_0201], "a recipe alone owns nothing");
    }

    #[test]
    fn scripted_and_destructible_bases_are_left_out_but_terminals_are_not() {
        const TERM: u32 = 0x0000_0020;
        const FLOR: u32 = 0x0000_0021;
        let cell = record(b"CELL", CELL, 0, &[(b"EDID", zstr("Scripts")), (b"DATA", vec![1, 0])]);
        let with = |signature: &[u8; 4], id: u32, field: &[u8; 4]| {
            group(u32::from_le_bytes(*signature), 0, &[record(signature, id, 0, &[(b"MODL", zstr(BOX_MODEL)), (field, vec![0; 8])])])
        };
        let placed = [(0x0000_0200, STAT), (0x0000_0201, CONT), (0x0000_0202, FLOR), (0x0000_0203, TERM)];
        let fixture = Fixture::new("scripted_bases", vec![
            base(b"STAT", STAT),
            with(b"CONT", CONT, b"VMAD"),
            with(b"FLOR", FLOR, b"DEST"),
            with(b"TERM", TERM, b"VMAD"),
            group(u32::from_le_bytes(*b"CELL"), 0, &[group(0, 2, &[group(0, 3, &[
                cell,
                cell_children(CELL, Vec::new(), placed.map(|(id, base)| reference(id, base, 0, &[])).to_vec()),
            ])])]),
        ]);
        let (plan, scene) = planned_scene(|sink| plan_interior_cell(&fixture.context(), CELL, sink)).unwrap();
        assert_eq!(plan.cells[0].1.previs_reference_ids, vec![0x0000_0200, 0x0000_0203]);
        assert!(instance_of(&scene, 0x0000_0201).is_none() && instance_of(&scene, 0x0000_0202).is_none());
        for reason in ["scripted", "destructible"] {
            assert!(has_note(&plan, &format!("reference to a {reason} base left out of visibility")));
        }
    }

    #[test]
    fn a_mostly_empty_interior_is_sized_by_its_geometry() {
        let ends = vec![placed(0x0000_0201, STAT, [0.0; 3]), placed(0x0000_0202, STAT, [20_000.0, 20_000.0, 0.0])];
        let working = interior_working_set(&interior("sparse", "--", Vec::new(), ends).context(), CELL, 0).unwrap();
        assert!(working.region.max[0] > 20_000.0, "{:?}", working.region);
        let box_bytes = estimated_working_bytes(working.region, &SolveParams::default());
        assert!(working.bytes < occupied_working_bytes(1000) && occupied_working_bytes(1000) < box_bytes, "{} of {box_bytes}", working.bytes);
    }

    #[test]
    fn mixed_interior_plans_non_parity_with_conservative_references() {
        let linked_target = 0x0000_0206;
        let temporary = vec![
            reference(0x0000_0201, STAT, 0, &[]),
            reference(0x0000_0202, STAT, 0, &[(b"XMSP", u32s(&[0x0000_0999]))]),
            reference(0x0000_0203, STAT, 0, &[(b"XLIB", u32s(&[0]))]),
            reference(0x0000_0204, NON_GATE_DOOR, 0, &[]),
            reference(0x0000_0205, STAT, 0, &[(b"VMAD", vec![0; 6])]),
            reference(linked_target, STAT, 0, &[]),
            reference(0x0000_0207, STAT, 0, &[(b"XLKR", u32s(&[0, linked_target]))]),
            reference(0x0000_0208, STAT, REFERENCE_FLAG_INITIALLY_DISABLED, &[]),
            reference(0x0000_0209, STAT, records::RECORD_FLAG_DELETED, &[]),
            reference(0x0000_020A, STAT, 0, &[(b"XBSD", vec![0; 4])]),
            record(b"REFR", 0x0000_020B, 0, &[(b"DATA", vec![0; 24])]),
        ];
        let persistent = vec![reference(0x0000_0300, CONT, 0, &[])];
        let fixture = interior("mixed", "--", persistent, temporary);
        let (plan, scene) = planned_scene(|sink| plan_interior_cell(&fixture.context(), CELL, sink)).unwrap();
        assert!(interior_camera_region(fixture.context().load_order.target(), CELL).unwrap().is_none());
        let working = interior_working_set(&fixture.context(), CELL, 0).unwrap();
        assert_eq!(working.region, Aabb { min: [0.0; 3], max: [512.0; 3] });
        assert_eq!(working.bytes, estimated_working_bytes(working.region, &SolveParams::default()), "a full room reserves no more than its box");
        assert_eq!(plan.scene_name, "Interior_Cell000100");
        let scene = &scene;

        assert_eq!(instance_of(scene, 0x0000_0201).unwrap().flags, INSTANCE_TARGET_OCCLUDER);
        assert_eq!(instance_of(scene, 0x0000_0202).unwrap().flags, INSTANCE_TARGET, "a material swap never occludes");
        assert_eq!(instance_of(scene, 0x0000_0203).unwrap().flags, INSTANCE_TARGET_OCCLUDER);
        assert_eq!(instance_of(scene, 0x0000_0300).unwrap().flags, INSTANCE_TARGET_OCCLUDER);
        for excluded in [0x0000_0204, 0x0000_0205, linked_target, 0x0000_0207, 0x0000_0208, 0x0000_0209, 0x0000_020A] {
            assert!(instance_of(scene, excluded).is_none(), "{excluded:08X} must be left out");
        }
        let mut ids = plan.cells[0].1.previs_reference_ids.clone();
        ids.sort();
        assert_eq!(ids, vec![0x0000_0201, 0x0000_0202, 0x0000_0203, 0x0000_0300]);
        assert_eq!(scene.volumes, vec![snapped_volume(&[[0.0; 3], [512.0; 3]])]);

        for kind in [
            "persistent children planned",
            "interior beyond the verified single-ACTI subset",
            "material-swapped reference never occludes",
            "REFR field XLIB ignored",
            "DOOR base left out of visibility",
            "CONT base included",
            "scripted reference left out of visibility",
            "linked reference left out of visibility",
            "linked-to reference left out of visibility",
            "deleted reference left out of visibility",
            "spline-shaped reference left out of visibility",
            "unreadable reference dropped",
        ] {
            assert!(has_note(&plan, kind), "missing note {kind}: {:?}", plan.non_parity);
        }
        assert!(!plan.non_parity.iter().any(|n| n.contains("disabled")), "disabled refs are CK behaviour");
    }

    #[test]
    fn doors_become_gates_unless_their_base_or_record_rules_them_out() {
        let temporary = vec![
            reference(0x0000_0201, STAT, 0, &[]),
            reference(0x0000_0202, DOOR, 0, &[]),
            reference(0x0000_0203, NON_GATE_DOOR, 0, &[]),
            reference(0x0000_0204, DOOR, 0, &[(b"VMAD", vec![0; 6])]),
            reference(0x0000_0205, DOOR, 0, &[(b"XRFG", vec![0; 4])]),
        ];
        let persistent = vec![
            reference(0x0000_0300, DOOR, REFERENCE_FLAG_PERSISTENT, &[]),
            reference(0x0000_0301, DOOR, REFERENCE_FLAG_PERSISTENT, &[(b"XTEL", vec![0; 32])]),
            reference(0x0000_0302, DOOR, REFERENCE_FLAG_PERSISTENT, &[(b"XRFG", vec![0; 4])]),
        ];
        let fixture = interior("gates", "Gates", persistent, temporary);
        let (plan, scene) = planned_scene(|sink| plan_interior_cell(&fixture.context(), CELL, sink)).unwrap();
        let gates: Vec<u32> = scene.instances.iter().filter(|i| i.flags == INSTANCE_GATE).map(|i| i.object_id).collect();
        assert_eq!(gates, vec![0xFE00_0202, 0xFE00_0205, 0xFE00_0300]);
        assert_eq!(scene.instances.len(), 4, "the STAT and the gates");
        assert_eq!(plan.cells[0].1.previs_reference_ids, vec![0x0000_0201]);
    }

    #[test]
    fn interior_camera_seeds_triangle_centroids_and_grows_the_navmesh_box() {
        let mut nvnm = u32s(&[15, 0, 0, CELL, 3]);
        nvnm.extend([0.0f32, 10.0, -6.0, 90.0, 20.0, 48.0, 30.0, 0.0, 0.0].iter().flat_map(|v| v.to_le_bytes()));
        nvnm.extend(1u32.to_le_bytes());
        nvnm.extend([0u16, 1, 2].iter().flat_map(|v| v.to_le_bytes()));
        nvnm.extend([0u8; 15]);
        let navmesh = record(b"NAVM", 0x0000_0900, 0, &[(b"NVNM", nvnm)]);
        let fixture = interior("region", "Region", Vec::new(), vec![reference(0x0000_0201, STAT, 0, &[]), navmesh]);
        let camera = interior_camera(fixture.context().load_order.target(), CELL).unwrap();
        assert_eq!(camera.seeds, vec![[40.0, 10.0, 14.0 + CAMERA_EYE_HEIGHT]]);
        assert_eq!(interior_camera_region(fixture.context().load_order.target(), CELL).unwrap(), camera.region);
        let (region, reach) = (camera.region.unwrap(), CAMERA_REACH);
        assert_eq!(region.min, [-reach, -reach, -6.0 - reach]);
        assert_eq!(region.max, [90.0 + reach, 20.0 + reach, 48.0 + reach]);

        let bare = interior("bare", "Bare", Vec::new(), vec![reference(0x0000_0201, STAT, 0, &[])]);
        let camera = interior_camera(bare.context().load_order.target(), CELL).unwrap();
        assert!(camera.seeds.is_empty() && camera.region.is_none());
    }

    const WORLD: u32 = 0x0000_0500;

    fn exterior_cell(form_id: u32, x: i32, y: i32, extra: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut xclc = x.to_le_bytes().to_vec();
        xclc.extend_from_slice(&y.to_le_bytes());
        xclc.extend_from_slice(&[0; 4]);
        let mut fields = vec![(b"DATA", vec![0, 0]), (b"XCLC", xclc)];
        fields.extend(extra.iter().map(|(s, d)| (*s, d.clone())));
        record(b"CELL", form_id, 0, &fields)
    }

    fn compressed_cell(mut record: Vec<u8>) -> Vec<u8> {
        use std::io::Write;

        let data = record.split_off(crate::plugin::HEADER_SIZE);
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zlib.write_all(&data).unwrap();
        let compressed = zlib.finish().unwrap();
        record[4..8].copy_from_slice(&((compressed.len() + 4) as u32).to_le_bytes());
        record[8..12].copy_from_slice(&crate::plugin::COMPRESSED_FLAG.to_le_bytes());
        record.extend((data.len() as u32).to_le_bytes());
        record.extend(compressed);
        record
    }

    fn land(form_id: u32) -> Vec<u8> {
        record(b"LAND", form_id, 0, &[])
    }

    fn world(name: &str, flags: u8, cells: Vec<Vec<u8>>) -> Fixture {
        world_with(name, flags, cells, Vec::new())
    }

    fn world_with(name: &str, flags: u8, cells: Vec<Vec<u8>>, bases: Vec<Vec<u8>>) -> Fixture {
        world_fields(name, vec![(b"DATA", vec![flags])], cells, bases)
    }

    fn world_fields(name: &str, extra: Vec<(&[u8; 4], Vec<u8>)>, cells: Vec<Vec<u8>>, bases: Vec<Vec<u8>>) -> Fixture {
        let mut fields = vec![(b"EDID", zstr("TestWorld"))];
        fields.extend(extra);
        fields.extend([(b"NAM0", vec![0; 8]), (b"NAM9", vec![0; 8])]);
        let wrld = record(b"WRLD", WORLD, 0, &fields);
        let children = group(WORLD, 1, &[group(0, 4, &[group(0, 5, &cells)])]);
        let worlds = group(u32::from_le_bytes(*b"WRLD"), 0, &[wrld, children]);
        let mut groups = vec![base(b"STAT", STAT)];
        groups.extend(bases);
        groups.push(worlds);
        Fixture::new(name, groups)
    }

    #[test]
    fn cell_summary_reuse_preserves_exterior_and_interior_scene_bytes() {
        use std::borrow::Cow;

        let root = 0x600;
        let neighbor = 0x601;
        let missing = 0x602;
        let interior = record(b"CELL", CELL, 0, &[(b"EDID", zstr("Interior")), (b"DATA", vec![1])]);
        let exterior = exterior_cell(root, 0, 0, &[(b"EDID", zstr("Root"))]);
        let neighbor_cell = exterior_cell(neighbor, 1, -1, &[]);
        let missing_cell = record(b"CELL", missing, 0, &[(b"XCLC", vec![0; 3]), (b"XCLC", vec![0; 12])]);
        let run = |name: &str, encode: fn(Vec<u8>) -> Vec<u8>, discover: bool| {
            let interiors = group(u32::from_le_bytes(*b"CELL"), 0, &[
                cell_children(CELL, Vec::new(), vec![reference(0x701, STAT, 0, &[])]),
            ]);
            let fixture = world_with(name, 0, vec![
                encode(neighbor_cell.clone()),
                cell_children(neighbor, Vec::new(), vec![land(0x801)]),
                encode(exterior.clone()),
                cell_children(root, Vec::new(), vec![land(0x800)]),
                encode(missing_cell.clone()),
            ], vec![encode(interior.clone()), interiors]);
            let plugin = fixture.load_order.target();
            let root_record = plugin.record(root).unwrap();
            let neighbor_record = plugin.record(neighbor).unwrap();
            let interior_record = plugin.record(CELL).unwrap();
            let found = discover.then(|| {
                assert!(records::cell_details(plugin, &interior_record).unwrap().interior);
                assert_eq!(records::cell_details(plugin, &neighbor_record).unwrap().grid, Some((1, -1)));
                records::cell_details(plugin, &root_record).unwrap()
            });
            assert_eq!(plugin.cells_at(WORLD, 0, 0), &[root]);
            assert_eq!(plugin.cells_at(WORLD, 1, -1), &[neighbor]);
            if root_record.flags & crate::plugin::COMPRESSED_FLAG != 0 {
                if let Some(Cow::Borrowed(warm)) = found {
                    let ready = plugin.cell_summary_slot(&root_record).unwrap().get().unwrap();
                    assert!(std::ptr::eq(warm, ready));
                    assert!(plugin.cell_summary_slot(&neighbor_record).unwrap().get().is_some());
                    assert!(plugin.cell_summary_slot(&interior_record).unwrap().get().is_some());
                } else {
                    assert!(!discover);
                    assert!(plugin.cell_summary_slot(&root_record).unwrap().get().is_none());
                }
            }
            assert!(records::cell_details(plugin, &plugin.record(missing).unwrap()).unwrap().grid.is_none());
            let (exterior_plan, exterior_scene) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
            let (interior_plan, interior_scene) = planned_scene(|sink| plan_interior_cell(&fixture.context(), CELL, sink)).unwrap();
            let stamp = |plan: ClusterPlan| plan.cells.into_iter().map(|(id, metadata)| {
                let input = record(b"CELL", id, 0, &[]);
                crate::metadata::patch_cell_record(&input, &[], &metadata, 0).unwrap()
            }).collect::<Vec<_>>();
            (exterior_scene.encode(), interior_scene.encode(), stamp(exterior_plan), stamp(interior_plan))
        };
        let baseline = run("plain-cell-summary", |record| record, true);
        assert_eq!(baseline, run("discovered-cell-summary", compressed_cell, true));
        assert_eq!(baseline, run("grid-first-cell-summary", compressed_cell, false));
    }

    #[test]
    fn cell_summary_reuse_preserves_winning_records_and_lazy_failures() {
        let (overridden, corrupt, partial) = (0x600, 0x601, 0x602);
        let corrupt_cell = record(b"CELL", corrupt, crate::plugin::COMPRESSED_FLAG, &[]);
        let mut partial_cell = exterior_cell(partial, 1, 0, &[]);
        partial_cell.extend(b"XXXX\x04\x00");
        let size = (partial_cell.len() - crate::plugin::HEADER_SIZE) as u32;
        partial_cell[4..8].copy_from_slice(&size.to_le_bytes());

        let outside = group(u32::from_le_bytes(*b"CELL"), 0, &[compressed_cell(exterior_cell(overridden, 0, 0, &[]))]);
        let fixture = world_with("cell-summary-failures", 0, vec![
            compressed_cell(exterior_cell(overridden, 1, 0, &[(b"EDID", zstr("Winner"))])),
            corrupt_cell,
            compressed_cell(partial_cell),
        ], vec![outside]);
        let plugin = fixture.load_order.target();
        assert!(plugin.cells_at(WORLD, 0, 0).is_empty());
        assert_eq!(plugin.cells_at(WORLD, 1, 0), &[overridden, partial]);
        assert_eq!(records::read_cell(plugin, &plugin.record(overridden).unwrap()).unwrap().editor_id.as_deref(), Some("Winner"));
        assert_eq!(
            records::read_cell(plugin, &plugin.record(corrupt).unwrap()).err().unwrap().to_string(),
            "invalid: compressed record 00000601 is truncated",
        );
        assert!(std::panic::catch_unwind(|| records::read_cell(plugin, &plugin.record(partial).unwrap())).is_err());
        assert_eq!(cluster_shell(plugin, WORLD, 0, 0).err().unwrap().to_string(), "invalid: duplicate exterior CELL coordinates (1, 0)");
    }

    #[test]
    fn saved_runtime_land_bit_keeps_the_terrain_target_and_unreadable_land_fails_the_cluster() {
        let root = 0x0000_0600;
        let land_with = |flags: u32| {
            let vhgt = [&10.0f32.to_le_bytes()[..], &[0; 33 * 33 + 3]].concat();
            record(b"LAND", 0x0000_0800, 0, &[(b"DATA", flags.to_le_bytes().to_vec()), (b"VHGT", vhgt)])
        };
        let cluster = |name: &str, flags: u32| {
            world(
                name,
                0,
                vec![exterior_cell(root, 0, 0, &[]), cell_children(root, Vec::new(), vec![land_with(flags)])],
            )
        };

        let fixture = cluster("land-runtime-bit", 0x41F);
        let (_, scene) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
        assert_eq!(instance_of(&scene, 0x0000_0800).unwrap().flags, INSTANCE_TARGET_OCCLUDER);

        let fixture = cluster("land-no-heights", 0x1A);
        let planned = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink));
        assert!(
            matches!(planned, Err(PrevisError::Unsupported(_))),
            "a stamped tome without the LAND target culls that terrain in game"
        );
    }

    #[test]
    fn a_child_world_without_pnam_shows_its_parents_land_under_its_own_cell() {
        const PARENT: u32 = 0x0000_0900;
        let (root, own_land) = (0x0000_0600, 0x0000_0800);
        let land_at = |form_id: u32, height: f32| {
            let vhgt = [&height.to_le_bytes()[..], &[0; 33 * 33 + 3]].concat();
            record(b"LAND", form_id, 0, &[(b"DATA", 0x1Fu32.to_le_bytes().to_vec()), (b"VHGT", vhgt)])
        };
        let cluster = |name: &str, use_flags: Option<u16>| {
            let parent_fields = [(b"EDID", zstr("Parent")), (b"DATA", vec![0]), (b"NAM0", vec![0; 8]), (b"NAM9", vec![0; 8])];
            let parent_cells = [exterior_cell(0x0000_0901, 0, 0, &[]), cell_children(0x0000_0901, Vec::new(), vec![land_at(0x0000_0902, 100.0)])];
            let parent = group(u32::from_le_bytes(*b"WRLD"), 0, &[
                record(b"WRLD", PARENT, 0, &parent_fields),
                group(PARENT, 1, &[group(0, 4, &[group(0, 5, &parent_cells)])]),
            ]);
            let mut fields = vec![(b"DATA", vec![0]), (b"WNAM", u32s(&[PARENT]))];
            fields.extend(use_flags.map(|flags| (b"PNAM", flags.to_le_bytes().to_vec())));
            let cells = vec![exterior_cell(root, 0, 0, &[]), cell_children(root, Vec::new(), vec![land_at(own_land, 10.0)])];
            world_fields(name, fields, cells, vec![parent])
        };
        let ground = |fixture: &Fixture, target: u32| {
            let (_, scene) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
            instance_of(&scene, target).map(|land| scene.geometries[land.model_index as usize].vertices[0][2])
        };

        let borrowed = cluster("land-parent-no-pnam", None);
        assert_eq!((ground(&borrowed, root), ground(&borrowed, own_land)), (Some(800.0), None));
        let not_borrowed = cluster("land-parent-lod-only", Some(0x0002));
        assert_eq!((ground(&not_borrowed, root), ground(&not_borrowed, own_land)), (None, Some(80.0)));
    }

    #[test]
    fn fnv_land_without_heights_is_flat_at_the_world_default_and_vnml_heights_are_read() {
        let root = 0x0000_0600;
        let dnam = [1000.0f32.to_le_bytes(), 0.0f32.to_le_bytes()].concat();
        let cluster = |name: &str, land: Vec<u8>| {
            world_fields(
                name,
                vec![(b"DATA", vec![0]), (b"DNAM", dnam.clone())],
                vec![exterior_cell(root, 0, 0, &[]), cell_children(root, Vec::new(), vec![land])],
                Vec::new(),
            )
        };

        // FNV Freeside North: layers only, no VHGT. CK's 0012DA44.uvd lists it flat at DNAM's 1000.
        let painted = record(b"LAND", 0x0000_0800, 0, &[(b"DATA", 0x1Cu32.to_le_bytes().to_vec())]);
        let fixture = cluster("land-painted-only", painted);
        let (_, scene) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
        let land = instance_of(&scene, 0x0000_0800).unwrap();
        assert_eq!(land.flags, INSTANCE_TARGET_OCCLUDER);
        let geometry = &scene.geometries[land.model_index as usize];
        assert!(geometry.vertices.iter().all(|v| v[2] == 1000.0));

        let vhgt = [&10.0f32.to_le_bytes()[..], &[0; 33 * 33 + 3]].concat();
        let with_normals = record(b"LAND", 0x0000_0800, 0, &[(b"DATA", 0x9u32.to_le_bytes().to_vec()), (b"VHGT", vhgt)]);
        let fixture = cluster("land-vnml", with_normals);
        let (_, scene) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
        assert_eq!(instance_of(&scene, 0x0000_0800).unwrap().flags, INSTANCE_TARGET_OCCLUDER);

        // All of vanilla Diamond City: flag 0x20 and an MPCD field.
        let vhgt = [&10.0f32.to_le_bytes()[..], &[0; 33 * 33 + 3]].concat();
        let fields = [(b"DATA", 0x3Du32.to_le_bytes().to_vec()), (b"VHGT", vhgt), (b"MPCD", vec![0; 8])];
        let fixture = cluster("land-mpcd", record(b"LAND", 0x0000_0800, 0, &fields));
        let (_, scene) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
        assert_eq!(instance_of(&scene, 0x0000_0800).unwrap().flags, INSTANCE_TARGET_OCCLUDER);
    }

    #[test]
    fn xcri_cache_shares_concurrent_reads_and_distinguishes_plugin_snapshots() {
        let id = 0x600;
        let a = world("xcri-snapshot-a", 0x88, vec![
            exterior_cell(id, 0, 0, &[(b"XCRI", u32s(&[1, 4, 5, 9, 8, 7, 5]))]),
            exterior_cell(id + 1, 1, 0, &[]),
            exterior_cell(id + 2, 2, 0, &[(b"XCRI", u32s(&[0, 0]))]),
            exterior_cell(id + 3, 3, 0, &[(b"XCRI", vec![0])]),
        ]);
        let b = world("xcri-snapshot-b", 0x88, vec![exterior_cell(id, 0, 0, &[(b"XCRI", u32s(&[1, 2, 6, 3, 6]))])]);
        let old = a.load_order.target();
        let updated = Plugin::open_at(&old.path, &b.load_order.target().path).unwrap();
        let cache = &a.models;
        let tables = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8).map(|_| scope.spawn(|| cache.cell_xcri(old, id).unwrap().unwrap())).collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect::<Vec<_>>()
        });
        assert!(tables.iter().all(|table| Arc::ptr_eq(table, &tables[0])));
        let stats = cache.xcri_stats();
        assert_eq!((stats.hits, stats.misses), (7, 1));
        assert_eq!(tables[0].table.reference_mesh_pairs, [(9, 8), (7, 5)]);
        assert!(tables[0].references.contains(&9));
        let next = cache.cell_xcri(&updated, id).unwrap().unwrap();
        assert_eq!(next.table.reference_mesh_pairs, [(3, 6)]);
        assert!(!next.references.contains(&9));
        let one_entry = ModelCache::with_budget(16 * stats.retained_bytes);
        let held = one_entry.cell_xcri(old, id).unwrap().unwrap();
        one_entry.cell_xcri(&updated, id).unwrap();
        assert_eq!(one_entry.xcri_stats().evictions, 1);
        assert_eq!(held.table, tables[0].table);
        assert!(one_entry.xcri_stats().peak_retained_bytes <= one_entry.xcri_stats().limit_bytes);
        assert!(cache.cell_xcri(old, id + 1).unwrap().is_none());
        assert!(cache.cell_xcri(old, id + 2).unwrap().unwrap().table.mesh_ids.is_empty());
        for _ in 0..2 {
            let error = cache.cell_xcri(old, id + 3).err().expect("malformed XCRI must fail");
            assert!(error.to_string().contains("CELL 00000603 XCRI is malformed"));
        }
        let small = ModelCache::with_budget(0);
        let uncached = small.cell_xcri(old, id).unwrap().unwrap();
        assert_eq!(uncached.table, tables[0].table);
        assert_eq!((small.xcri_stats().oversized, small.xcri_stats().retained_bytes), (1, 0));
    }

    #[test]
    fn partial_exterior_plans_around_missing_cells_and_markers() {
        let root = 0x0000_0600;
        let direct = 0x0000_0701;
        let cells = vec![
            exterior_cell(root, 0, 0, &[]),
            cell_children(root, Vec::new(), vec![land(0x0000_0800), reference(direct, STAT, 0, &[]), record(b"NAVM", 0x0000_0900, 0, &[])]),
            exterior_cell(0x0000_0601, 1, 0, &[]),
            cell_children(0x0000_0601, Vec::new(), vec![land(0x0000_0801)]),
            exterior_cell(0x0000_0602, 0, 1, &[]),
        ];
        let fixture = world("exterior", 0x88, cells);
        let (plan, scene) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
        for kind in ["partial cluster planned", "CELL without LAND has no terrain surface", "temporary NAVM child ignored", "unverified WRLD DATA flags ignored"] {
            assert!(has_note(&plan, kind), "missing note {kind}: {:?}", plan.non_parity);
        }
        let land_targets: Vec<u32> = scene.instances.iter().take(2).map(|i| i.object_id).collect();
        assert_eq!(land_targets, vec![0x0000_0800, 0x0000_0801]);
        assert_eq!(instance_of(&scene, direct).unwrap().flags, INSTANCE_TARGET_OCCLUDER);
        let (_, root_metadata) = plan.cells.iter().find(|(c, _)| *c == root).unwrap();
        assert_eq!((root_metadata.previs_reference_ids.clone(), root_metadata.root_visibility_cell), (vec![direct], Some(root)));
    }

    #[test]
    fn outdoor_doors_become_gates_only_on_request() {
        let root = 0x0000_0600;
        let cells = vec![
            exterior_cell(root, 0, 0, &[]),
            cell_children(root, Vec::new(), vec![land(0x0000_0800), reference(0x0000_0701, STAT, 0, &[]), reference(0x0000_0702, DOOR, 0, &[]), reference(0x0000_0703, DOOR, 0, &[(b"XTEL", vec![0; 32])])]),
        ];
        let doors = group(u32::from_le_bytes(*b"DOOR"), 0, &[record(b"DOOR", DOOR, 0, &[(b"MODL", zstr(BOX_MODEL))])]);
        let fixture = world_with("outdoor-gates", 0x88, cells, vec![doors]);
        let gates = |outdoor_gates: bool| -> Vec<u32> {
            let mut context = fixture.context();
            context.policy.outdoor_gates = outdoor_gates;
            let (_, scene) = planned_scene(|sink| plan_exterior_cluster(&context, WORLD, 0, 0, sink)).unwrap();
            scene.instances.iter().filter(|i| i.flags == INSTANCE_GATE).map(|i| i.object_id).collect()
        };
        assert_eq!(gates(true), [0xFE00_0702]);
        assert!(gates(false).is_empty());
    }

    const GROUP: u32 = 0x1234_5678;

    /// A cluster whose root merges `source` into one group; `group_nif` is that group's mesh, when it ships one.
    fn merged_cluster(name: &str, group_nif: Option<Vec<u8>>) -> Fixture {
        let (root, neighbour) = (0x0000_0600, 0x0000_0601);
        let mut fixture = world(name, 0x88, vec![
            exterior_cell(root, 0, 0, &[(b"XCRI", u32s(&[1, 2, GROUP, 0x0000_0700, GROUP]))]),
            cell_children(root, Vec::new(), vec![land(0x0000_0800), reference(0x0000_0700, STAT, 0, &[]), reference(0x0000_0701, STAT, 0, &[])]),
            exterior_cell(neighbour, 1, 0, &[(b"XCRI", u32s(&[0, 0]))]),
            cell_children(neighbour, Vec::new(), vec![land(0x0000_0801)]),
        ]);
        if let Some(bytes) = group_nif {
            ship_group(&mut fixture, root, &bytes);
        }
        fixture
    }

    fn ship_group(fixture: &mut Fixture, cell: u32, bytes: &[u8]) {
        let target = fixture.load_order.target();
        let folder = target.path.with_extension("data");
        let relative = format!("{}\\{cell:08X}_{GROUP:08X}_OC.NIF", target.precombined_dir(cell)).replace('\\', "/");
        let path = folder.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
        fixture.assets = AssetResolver::new(vec![folder], &[]).unwrap();
    }

    #[test]
    fn a_merged_cell_that_ships_no_mesh_keeps_the_clusters_previs() {
        let fixture = merged_cluster("merged-missing", None);
        let (plan, scene) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
        assert!(!has_note(&plan, MERGED_GEOMETRY_UNREADABLE) && has_note(&plan, "merged CELL without a mesh to list"), "{:?}", plan.non_parity);
        assert!(plan.volume.is_some() && plan.cells.iter().all(|(_, metadata)| metadata.previs));
        assert!(instance_of(&scene, 0x0000_0700).is_none(), "what the game does not draw hides nothing");
    }

    #[test]
    fn a_cluster_with_unreadable_merged_geometry_gets_no_previs_so_nothing_vanishes() {
        let fixture = merged_cluster("merged-unreadable", Some(b"no NIF".to_vec()));
        let (plan, _) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
        assert!(plan.volume.is_none() && has_note(&plan, MERGED_GEOMETRY_UNREADABLE), "{:?}", plan.non_parity);
        assert_eq!(plan.cells.len(), 2, "the whole cluster loses its previs, not only the merged CELL");
        for (_, metadata) in &plan.cells {
            assert!(!metadata.previs && metadata.root_visibility_cell.is_none() && metadata.previs_reference_ids.is_empty());
        }
        let root = &plan.cells.iter().find(|(id, _)| *id == 0x0000_0600).unwrap().1;
        assert_eq!(root.xcri.as_ref().unwrap().mesh_ids, [GROUP], "the merged meshes themselves stay");
    }

    #[test]
    fn a_cluster_beside_unreadable_merged_geometry_gets_no_previs_either() {
        let (root, beside) = (0x0000_0600, 0x0000_0601);
        let fixture = |name: &str, x: i32| {
            let mut fixture = world(name, 0x88, vec![
                exterior_cell(root, 0, 0, &[]),
                cell_children(root, Vec::new(), vec![land(0x0000_0800), reference(0x0000_0701, STAT, 0, &[])]),
                exterior_cell(beside, x, 0, &[(b"XCRI", u32s(&[1, 2, GROUP, 0x0000_0700, GROUP]))]),
                cell_children(beside, Vec::new(), vec![reference(0x0000_0700, STAT, 0, &[])]),
            ]);
            ship_group(&mut fixture, beside, b"no NIF");
            fixture
        };
        let plan = |fixture: Fixture| planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap().0;
        let near = plan(fixture("merged-unreadable-beside", 2));
        assert!(near.volume.is_none() && has_note(&near, MERGED_GEOMETRY_UNREADABLE), "{:?}", near.non_parity);
        assert!(near.cells.iter().all(|(_, metadata)| !metadata.previs && metadata.previs_reference_ids.is_empty()));
        assert!(plan(fixture("merged-unreadable-far", 3)).volume.is_some());
    }

    #[test]
    fn a_group_that_carries_its_own_geometry_is_listed_and_occludes() {
        let fixture = merged_cluster("merged-own-geometry", Some(crate::combined::tests::own_geometry_nif()));
        let (plan, scene) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
        assert!(!has_note(&plan, MERGED_GEOMETRY_UNREADABLE), "{:?}", plan.non_parity);
        assert_eq!(instance_of(&scene, exterior_combined_object_id(0, 0, 0)).unwrap().flags, INSTANCE_TARGET_OCCLUDER);
        assert!(plan.cells.iter().all(|(_, metadata)| metadata.previs && metadata.precombine));
    }

    fn placed(form_id: u32, base: u32, position: Vec3) -> Vec<u8> {
        let placement: Vec<u8> = position.iter().chain(&[0.0; 3]).flat_map(|v| v.to_le_bytes()).collect();
        record(b"REFR", form_id, 0, &[(b"NAME", base.to_le_bytes().to_vec()), (b"DATA", placement)])
    }

    #[test]
    fn neighbouring_targets_that_reach_the_cluster_are_listed_but_never_occlude() {
        let (root, neighbour) = (0x0000_0600, 0x0000_0610);
        let (reaching, distant) = (0x0000_0710, 0x0000_0711);
        let cells = vec![
            exterior_cell(root, 0, 0, &[]),
            cell_children(root, Vec::new(), vec![land(0x0000_0800)]),
            exterior_cell(neighbour, 2, 0, &[]),
            cell_children(neighbour, Vec::new(), vec![placed(reaching, STAT, [8000.0, 0.0, 0.0]), placed(distant, STAT, [8300.0, 0.0, 0.0])]),
        ];
        let fixture = world("neighbours", 0, cells);
        let (plan, scene) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
        assert_eq!(instance_of(&scene, reaching).unwrap().flags, INSTANCE_TARGET);
        assert!(instance_of(&scene, distant).is_none());
        assert!(plan.references.iter().all(|r| r.form_id != reaching), "a neighbour's reference belongs to its own cluster");
        assert!(plan.cells.iter().all(|(cell, _)| *cell != neighbour));
    }

    #[test]
    fn a_base_flagged_non_occluder_is_a_target_that_never_occludes() {
        const SEE_THROUGH: u32 = 0x0000_0016;
        let (root, solid, see_through) = (0x0000_0600, 0x0000_0700, 0x0000_0701);
        let cells = vec![
            exterior_cell(root, 0, 0, &[]),
            cell_children(root, Vec::new(), vec![reference(solid, STAT, 0, &[]), reference(see_through, SEE_THROUGH, 0, &[])]),
        ];
        let base = record(b"MSTT", SEE_THROUGH, BASE_FLAG_NON_OCCLUDER, &[(b"MODL", zstr(BOX_MODEL))]);
        let fixture = world_with("non-occluder-base", 0, cells, vec![group(u32::from_le_bytes(*b"MSTT"), 0, &[base])]);
        let (_, scene) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
        assert_eq!(instance_of(&scene, solid).unwrap().flags, INSTANCE_TARGET_OCCLUDER);
        assert_eq!(instance_of(&scene, see_through).unwrap().flags, INSTANCE_TARGET);
    }

    #[test]
    fn persistent_references_are_planned_in_the_cell_they_stand_in() {
        let (root, holder) = (0x0000_0600, 0x0000_06FF);
        let (standing, full_lod) = (0x0000_0720, 0x0000_0721);
        let placed_with = |form_id: u32, flags: u32, x: f32| {
            let placement: Vec<u8> = [x, 100.0, 0.0, 0.0, 0.0, 0.0].iter().flat_map(|v| v.to_le_bytes()).collect();
            record(b"REFR", form_id, flags, &[(b"NAME", STAT.to_le_bytes().to_vec()), (b"DATA", placement)])
        };
        let wrld = record(b"WRLD", WORLD, 0, &[(b"EDID", zstr("TestWorld")), (b"DATA", vec![0]), (b"NAM0", vec![0; 8]), (b"NAM9", vec![0; 8])]);
        let persistent_cell = record(b"CELL", holder, 0x400, &[(b"DATA", vec![2, 0])]);
        let children = group(WORLD, 1, &[
            persistent_cell,
            cell_children(holder, vec![placed_with(standing, 0x400, 100.0), placed_with(full_lod, 0x400 | records::REFERENCE_FLAG_FULL_LOD, 1000.0)], Vec::new()),
            group(0, 4, &[group(0, 5, &[exterior_cell(root, 0, 0, &[]), cell_children(root, Vec::new(), vec![land(0x0000_0800)])])]),
        ]);
        let fixture = Fixture::new("persistent", vec![base(b"STAT", STAT), group(u32::from_le_bytes(*b"WRLD"), 0, &[wrld, children])]);
        let (plan, scene) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
        assert!(has_note(&plan, "persistent REFRs planned in the CELL they stand in"), "{:?}", plan.non_parity);
        assert_eq!(instance_of(&scene, standing).unwrap().flags, INSTANCE_TARGET_OCCLUDER);
        assert!(instance_of(&scene, full_lod).is_none(), "Full-LOD references stay with the world");
        let (_, metadata) = plan.cells.iter().find(|(c, _)| *c == root).unwrap();
        assert_eq!(metadata.previs_reference_ids, vec![standing]);
        assert!(plan.cells.iter().all(|(cell, _)| *cell != holder), "the world's persistent CELL is never stamped");
    }

    #[test]
    fn references_physics_moves_are_left_out_of_visibility() {
        const MOVING_MODEL: &str = "Test\\Moving.nif";
        let (still_base, moving_base) = (0x0000_0020, 0x0000_0021);
        let (root, still, moving) = (0x0000_0600, 0x0000_0720, 0x0000_0721);
        let movables = group(
            u32::from_le_bytes(*b"MSTT"),
            0,
            &[
                record(b"MSTT", still_base, 0, &[(b"MODL", zstr(BOX_MODEL))]),
                record(b"MSTT", moving_base, 0, &[(b"MODL", zstr(MOVING_MODEL))]),
            ],
        );
        let cells = vec![
            exterior_cell(root, 0, 0, &[]),
            cell_children(root, Vec::new(), vec![land(0x0000_0800), placed(still, still_base, [0.0; 3]), placed(moving, moving_base, [600.0, 0.0, 0.0])]),
        ];
        let fixture = world_with("moving", 0, cells, vec![movables]);
        let mut nif = NifFile::new("fo4");
        let flags = nif.add_block("BSXFlags", None);
        nif.blocks[flags].set_field("Integer Data", nif_core_native::model::NifValue::UInt(0x2D3));
        let path = fixture.dir.join(mesh_path(MOVING_MODEL).unwrap().replace('\\', "/"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, nif.to_bytes().unwrap()).unwrap();
        let mut models = fixture.models.models.lock().unwrap();
        let shapes = models.get(&mesh_path(BOX_MODEL).unwrap().to_ascii_lowercase()).unwrap();
        models.insert_shapes(mesh_path(MOVING_MODEL).unwrap().to_ascii_lowercase(), shapes);
        drop(models);

        let (plan, scene) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
        assert!(instance_of(&scene, still).is_some());
        assert!(instance_of(&scene, moving).is_none(), "a reference physics moves is never culled or occluding");
        assert!(has_note(&plan, "physics-driven MSTT reference left out of visibility"), "{:?}", plan.non_parity);
        let (_, metadata) = plan.cells.iter().find(|(c, _)| *c == root).unwrap();
        assert_eq!(metadata.previs_reference_ids, vec![still]);
    }

    #[test]
    fn animated_references_are_targets_that_never_occlude() {
        const ANIMATED_MODEL: &str = "Test\\Animated.nif";
        let (still_base, animated_base) = (0x0000_0020, 0x0000_0021);
        let (root, still, animated) = (0x0000_0600, 0x0000_0720, 0x0000_0721);
        let statics = group(
            u32::from_le_bytes(*b"STAT"),
            0,
            &[
                record(b"STAT", still_base, 0, &[(b"MODL", zstr(BOX_MODEL))]),
                record(b"STAT", animated_base, 0, &[(b"MODL", zstr(ANIMATED_MODEL))]),
            ],
        );
        let cells = vec![
            exterior_cell(root, 0, 0, &[]),
            cell_children(root, Vec::new(), vec![land(0x0000_0800), placed(still, still_base, [0.0; 3]), placed(animated, animated_base, [600.0, 0.0, 0.0])]),
        ];
        let fixture = world_with("animated", 0, cells, vec![statics]);
        let mut nif = NifFile::new("fo4");
        nif.add_block("NiNode", None);
        nif.add_block("NiControllerManager", None);
        let path = fixture.dir.join(mesh_path(ANIMATED_MODEL).unwrap().replace('\\', "/"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, nif.to_bytes().unwrap()).unwrap();
        let mut models = fixture.models.models.lock().unwrap();
        let shapes = models.get(&mesh_path(BOX_MODEL).unwrap().to_ascii_lowercase()).unwrap();
        models.insert_shapes(mesh_path(ANIMATED_MODEL).unwrap().to_ascii_lowercase(), shapes);
        drop(models);

        let (plan, scene) = planned_scene(|sink| plan_exterior_cluster(&fixture.context(), WORLD, 0, 0, sink)).unwrap();
        assert_eq!(instance_of(&scene, still).unwrap().flags, INSTANCE_TARGET_OCCLUDER);
        assert_eq!(instance_of(&scene, animated).unwrap().flags, INSTANCE_TARGET, "an animated model never occludes");
        assert!(has_note(&plan, "animated reference never occludes"), "{:?}", plan.non_parity);
    }

    #[test]
    fn neighbouring_group_shapes_as_boxes_leave_an_occupancy_the_same_targets() {
        use crate::umbra_solve::{OccupancySink, SolveParams};
        let identity = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let shape = |x: f32, size: f32| Geometry { vertices: vec![[x, 0.0, 0.0], [x + size, size, size]], triangles: vec![[0, 1, 0]] };
        let rows = vec![
            (shape(50.0, 10.0), identity, INSTANCE_TARGET_OCCLUDER),
            (shape(500.0, 10.0), identity, INSTANCE_TARGET),
            (shape(-200.0, 300.0), identity, INSTANCE_TARGET),
            (shape(20.0, 10.0), identity, INSTANCE_OCCLUDER),
            (Geometry::default(), identity, INSTANCE_TARGET),
        ];
        let footprint = [0.0, 0.0, 100.0, 100.0];
        let object_id = |index: usize| MODEL_ID_BASE + index as u32;
        let params = SolveParams::default();
        let mut shapes = OccupancySink::new(&params, None);
        let mut sink = NeighbourTargets { sink: &mut shapes, footprint };
        for row in rows.clone() {
            sink.combined(row);
        }
        sink.commit_combined(false, &object_id);
        let mut boxes = OccupancySink::new(&params, None);
        let sink = boxes.shape_boxes().unwrap();
        for row in &rows {
            let shape = shape_box(row);
            sink.combined_box(&shape, neighbour_role(&footprint, shape.flags, shape.bounds));
        }
        boxes.commit_combined(false, &object_id);
        let (from_shapes, from_boxes) = (shapes.timing(), boxes.timing());
        assert_eq!((from_boxes.instances, from_boxes.triangles_submitted), (from_shapes.instances, from_shapes.triangles_submitted));
        let (from_shapes, from_boxes) = (shapes.finish().objects, boxes.finish().objects);
        assert_eq!(from_boxes, from_shapes);
        let kept: Vec<(u32, f32)> = from_boxes.iter().map(|o| (o.user_id, o.max_distance)).collect();
        assert_eq!(kept, vec![(object_id(0), SMALL_MODEL_DISTANCE), (object_id(2), f32::MAX)]);
    }

    #[test]
    fn exterior_combined_object_ids_match_retail_tomes() {
        assert_eq!(exterior_combined_object_id(1, 0, 2), 0xFD08_0002);
        assert_eq!(exterior_combined_object_id(3, -1, 3), 0xFD1F_C003);
        assert_eq!(exterior_combined_object_id(-1, -1, 0x128), 0xFDFF_C128);
        assert_eq!(exterior_combined_object_id(0, 0, 7), MODEL_ID_BASE + 7);
    }
}
