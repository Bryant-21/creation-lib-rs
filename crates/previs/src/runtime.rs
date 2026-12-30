//! In-game previs bakes: one interior CELL or exterior 3x3 cluster solved from a snapshot of the references the
//! game has loaded, for F4FS realtime previs.
//!
//! The game decides the target set: every object it registers as static (`ExtraPreVisRefs` references,
//! precombined nodes, LAND) must be a tome target or it is never drawn, and nothing else may be one, because
//! objects it registers as dynamic are culled against the occlusion buffer instead. Occluders come from the
//! placed references' own models. The references merged into a CELL's precombined meshes are not loaded: those
//! meshes are read back from the CELL's group NIFs and CSG, as the offline planner does, and occlude as well as
//! being the targets the game registered.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::assets::{AssetResolver, file_stamp, mesh_path};
use crate::eligibility::Eligibility;
use crate::error::{PrevisError, Result};
use crate::f32ops::{Transform, Vec3, euler_rotation};
use crate::plugin::LoadOrder;
use crate::previs::{
    Bounds, Context, DIRECT_BASE_SIGNATURES, EXTERIOR_COMBINED_INDEX_LIMIT, InteriorCamera, ModelCache, NO_LANDSCAPE_MINIMUM_Z,
    RELAXED_BASE_SIGNATURES, cell_xcri, exterior_combined_object_id, gate_candidate, interior_camera, occluder_only, stream_combined,
};
use crate::records::ReferencePolicy;
use crate::scene::{
    DirectFormFlags, Geometry, INSTANCE_GATE, INSTANCE_TARGET, LandSurface, MODEL_ID_BASE, SMALL_MODEL_DISTANCE, Scene, SceneSink, direct_scene,
    exterior_volume, instance, snapped_volume,
};
use crate::umbra_solve::{Aabb, OccupancySink, Reach, SolveParams, Solved, scene_volume, solve_occupancy};

const MAGIC: u32 = u32::from_le_bytes(*b"PRT1");

pub const REF_TARGET: u32 = 1;
pub const REF_MARKER: u32 = 2;
pub const REF_WATER: u32 = 4;
/// Another reference links to it (scripted): left out, as CK does.
pub const REF_LINKED: u32 = 8;
pub const REF_NON_OCCLUDER: u32 = 0x10;
/// `bound` holds the loaded 3D's world box, used when the model is unreadable.
pub const REF_HAS_BOUND: u32 = 0x20;
pub const REF_GATE: u32 = 0x40;
/// `bound` holds the base's OBND in its own space. CK's tome box for a placed target is that box scaled,
/// rotated and moved by the reference, not the box of its model, which is larger for a billboard or a particle
/// effect.
pub const REF_OBJECT_BOUNDS: u32 = 0x80;
/// Gate IDs are the door's FormID under `0xFE`, the key the game opens and closes them by.
const GATE_ID_BASE: u32 = 0xFE00_0000;

const IDENTITY_MATRIX: [f32; 12] = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0];

#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotRef {
    pub form_id: u32,
    pub flags: u32,
    pub signature: [u8; 4],
    pub position: Vec3,
    pub rotation: Vec3,
    pub scale: f32,
    pub bound: Aabb,
    pub model: String,
}

/// A target given only by its world box: precombined nodes, and targets of
/// neighbouring CELLs whose boxes reach into an exterior cluster.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotTarget {
    pub id: u32,
    pub bound: Aabb,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotCell {
    pub x: i32,
    pub y: i32,
    pub object_id: u32,
    /// Precombined meshes the game registered for it, `0xFD` targets in order.
    pub registered: u32,
    /// The plugin that defines the CELL, and the one whose record the game uses.
    pub owner: String,
    pub winner: String,
    /// Inside: every plugin with the CELL's record. Any of them can add a navmesh, not only `winner` and its masters.
    pub files: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// Cluster root grid for an exterior; `None` for an interior CELL.
    pub exterior: Option<(i32, i32)>,
    pub refs: Vec<SnapshotRef>,
    pub targets: Vec<SnapshotTarget>,
    pub lands: Vec<LandSurface>,
    pub seeds: Vec<Vec3>,
    pub cells: Vec<SnapshotCell>,
    pub doors: Vec<SnapshotDoor>,
}

/// Where the record of a `REF_GATE` reference lives, so the bake applies CK's gate rule to it.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotDoor {
    pub form_id: u32,
    pub object_id: u32,
    pub owner: String,
    pub winner: String,
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let end = self.at.checked_add(N).filter(|&end| end <= self.bytes.len()).ok_or_else(|| PrevisError::invalid("snapshot truncated"))?;
        let out = self.bytes[self.at..end].try_into().unwrap();
        self.at = end;
        Ok(out)
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take()?))
    }
    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.take()?))
    }
    fn f32(&mut self) -> Result<f32> {
        Ok(f32::from_le_bytes(self.take()?))
    }
    fn vec3(&mut self) -> Result<Vec3> {
        Ok([self.f32()?, self.f32()?, self.f32()?])
    }
    fn aabb(&mut self) -> Result<Aabb> {
        Ok(Aabb { min: self.vec3()?, max: self.vec3()? })
    }
    fn string(&mut self) -> Result<String> {
        let length = u16::from_le_bytes(self.take()?) as usize;
        let end = self.at.checked_add(length).filter(|&end| end <= self.bytes.len()).ok_or_else(|| PrevisError::invalid("snapshot truncated"))?;
        let text = String::from_utf8_lossy(&self.bytes[self.at..end]).into_owned();
        self.at = end;
        Ok(text)
    }
    fn count(&mut self, item_bytes: usize) -> Result<usize> {
        let count = self.u32()? as usize;
        if count.saturating_mul(item_bytes) > self.bytes.len() - self.at {
            return Err(PrevisError::invalid("snapshot count exceeds its data"));
        }
        Ok(count)
    }
}

impl Snapshot {
    /// The little-endian blob F4FS writes (`src/RealtimePrevis/RealtimePrevis.cpp`, `Encode`).
    pub fn decode(bytes: &[u8]) -> Result<Snapshot> {
        let mut r = Reader { bytes, at: 0 };
        if r.u32()? != MAGIC {
            return Err(PrevisError::invalid("not a PRT1 snapshot"));
        }
        let interior = r.u32()? != 0;
        let (x, y) = (r.i32()?, r.i32()?);
        let mut snapshot = Snapshot { exterior: (!interior).then_some((x, y)), ..Snapshot::default() };
        for _ in 0..r.count(66)? {
            let form_id = r.u32()?;
            let flags = r.u32()?;
            let signature = r.take::<4>()?;
            let position = r.vec3()?;
            let rotation = r.vec3()?;
            let scale = r.f32()?;
            let bound = r.aabb()?;
            let model = r.string()?;
            snapshot.refs.push(SnapshotRef { form_id, flags, signature, position, rotation, scale, bound, model });
        }
        for _ in 0..r.count(28)? {
            snapshot.targets.push(SnapshotTarget { id: r.u32()?, bound: r.aabb()? });
        }
        for _ in 0..r.count(16 + 33 * 33 * 4)? {
            let (x, y, target_id, hide_flags) = (r.i32()?, r.i32()?, r.u32()?, r.u32()?);
            let mut heights = [[0.0f32; 33]; 33];
            for row in &mut heights {
                for value in row.iter_mut() {
                    *value = r.f32()?;
                }
            }
            snapshot.lands.push(LandSurface { x, y, target_id, heights, hide_flags: hide_flags as u8 });
        }
        for _ in 0..r.count(12)? {
            snapshot.seeds.push(r.vec3()?);
        }
        for _ in 0..r.count(24)? {
            let (x, y, object_id, registered) = (r.i32()?, r.i32()?, r.u32()?, r.u32()?);
            let (owner, winner) = (r.string()?, r.string()?);
            let files = (0..r.count(2)?).map(|_| r.string()).collect::<Result<_>>()?;
            snapshot.cells.push(SnapshotCell { x, y, object_id, registered, owner, winner, files });
        }
        for _ in 0..r.count(12)? {
            let (form_id, object_id) = (r.u32()?, r.u32()?);
            snapshot.doors.push(SnapshotDoor { form_id, object_id, owner: r.string()?, winner: r.string()? });
        }
        if r.at != bytes.len() {
            return Err(PrevisError::invalid("snapshot has trailing bytes"));
        }
        Ok(snapshot)
    }
}

#[derive(Clone, Debug, Default)]
pub struct BakeStats {
    pub occluder_refs: u32,
    pub target_refs: u32,
    pub box_targets: u32,
    pub unreadable_models: u32,
    pub first_unreadable: Option<String>,
    /// Precombined meshes read back, and CELLs whose meshes stayed boxes.
    pub combined_shapes: u32,
    pub combined_fallbacks: u32,
    /// Why the first of those CELLs did, or why an interior's navmesh was not read.
    pub first_fallback: Option<String>,
    pub camera_seeds: u32,
    pub gates: u32,
}

pub struct Runtime {
    assets: AssetResolver,
    models: ModelCache,
    data_dir: Option<PathBuf>,
    /// By the plugin whose CELL records the game uses; a failed open is kept too.
    load_orders: Mutex<FxHashMap<String, std::result::Result<Arc<LoadOrder>, String>>>,
    /// Plugins with an interior CELL's record that are neither its winner nor one of the winner's masters.
    plugins: Mutex<FxHashMap<String, std::result::Result<Arc<crate::plugin::Plugin>, String>>>,
}

impl Runtime {
    pub fn new(assets: AssetResolver, data_dir: Option<PathBuf>, model_budget_bytes: usize) -> Self {
        Runtime { assets, models: ModelCache::with_budget(model_budget_bytes), data_dir, load_orders: Mutex::default(), plugins: Mutex::default() }
    }

    fn plugin(&self, name: &str) -> Result<Arc<crate::plugin::Plugin>> {
        let mut plugins = self.plugins.lock().unwrap();
        let opened = plugins.entry(name.to_ascii_lowercase()).or_insert_with(|| {
            let data = self.data_dir.as_ref().ok_or("no game data folder")?;
            crate::plugin::Plugin::open(&data.join(name)).map(Arc::new).map_err(|e| e.to_string())
        });
        opened.clone().map_err(PrevisError::unsupported)
    }

    fn extra_plugins(&self, cell: &SnapshotCell, order: &LoadOrder) -> Result<Vec<Arc<crate::plugin::Plugin>>> {
        cell.files
            .iter()
            .filter(|name| !order.plugins.iter().any(|plugin| plugin.name.eq_ignore_ascii_case(name)))
            .map(|name| self.plugin(name))
            .collect()
    }

    fn load_order(&self, winner: &str) -> Result<Arc<LoadOrder>> {
        let mut orders = self.load_orders.lock().unwrap();
        let opened = orders.entry(winner.to_ascii_lowercase()).or_insert_with(|| {
            let data = self.data_dir.as_ref().ok_or("no game data folder")?;
            let plugin = crate::plugin::Plugin::open(&data.join(winner)).map_err(|e| e.to_string())?;
            LoadOrder::with_target(plugin, std::slice::from_ref(data)).map(Arc::new).map_err(|e| e.to_string())
        });
        opened.clone().map_err(PrevisError::unsupported)
    }

    fn stream_cell(&self, cell: &SnapshotCell, sink: &mut dyn SceneSink, bounds: &mut Bounds) -> Result<usize> {
        let order = self.load_order(&cell.winner)?;
        let plugin = order.target();
        let form_id = plugin
            .raw_for(&cell.owner, cell.object_id)
            .ok_or_else(|| PrevisError::unsupported(format!("{} does not list {}", plugin.name, cell.owner)))?;
        let Some(xcri) = cell_xcri(plugin, form_id)? else {
            return Err(PrevisError::unsupported(format!("CELL {form_id:08X} of {} has no XCRI", plugin.name)));
        };
        let context = Context { load_order: &order, assets: &self.assets, models: &self.models, eligibility: &Eligibility::default(), policy: ReferencePolicy::default(), small_model_cull: true };
        match stream_combined(&context, plugin, form_id, &xcri, sink, bounds)? {
            0 => Err(crate::combined::no_combined_geometry()),
            rows => Ok(rows),
        }
    }

    /// CK's camera for an interior CELL: its navmeshes' seeds and region. Every plugin's navmeshes count, since the
    /// game loads them all; an overridden one only adds seeds, which keeps more visible, never less.
    fn interior_camera(&self, cell: &SnapshotCell) -> Result<InteriorCamera> {
        let order = self.load_order(&cell.winner)?;
        let extra = self.extra_plugins(cell, &order)?;
        let mut merged = InteriorCamera::default();
        for plugin in order.plugins.iter().chain(extra.iter().map(|plugin| &**plugin)) {
            let Some(form_id) = plugin.raw_for(&cell.owner, cell.object_id) else { continue };
            let camera = interior_camera(plugin, form_id)?;
            merged.seeds.extend(camera.seeds);
            merged.region = match (merged.region, camera.region) {
                (Some(a), Some(b)) => Some(Aabb { min: std::array::from_fn(|k| a.min[k].min(b.min[k])), max: std::array::from_fn(|k| a.max[k].max(b.max[k])) }),
                (a, b) => a.or(b),
            };
        }
        Ok(merged)
    }

    fn gate_door(&self, door: &SnapshotDoor) -> bool {
        let Ok(order) = self.load_order(&door.winner) else { return false };
        let plugin = order.target();
        let Some(form_id) = plugin.raw_for(&door.owner, door.object_id) else { return false };
        let context = Context { load_order: &order, assets: &self.assets, models: &self.models, eligibility: &Eligibility::default(), policy: ReferencePolicy::default(), small_model_cull: true };
        gate_candidate(&context, plugin, form_id).is_some()
    }

    fn occludes(&self, reference: &SnapshotRef) -> bool {
        let motion = self.models.motion(&reference.model, &self.assets);
        reference.flags & (REF_MARKER | REF_LINKED | REF_NON_OCCLUDER) == 0
            && (DIRECT_BASE_SIGNATURES.contains(&&reference.signature) || RELAXED_BASE_SIGNATURES.contains(&&reference.signature))
            && !(motion.physics && !matches!(&reference.signature, b"STAT" | b"SCOL"))
            && !motion.animation
    }

    /// The disk cache key: FNV-1a 64 over what a bake of `snapshot` reads. A reference the bake leaves out, such as a
    /// physics prop that settles a little differently on every load, does not change it. The files it reads count by
    /// size and modification time, so a mod update that replaces one bakes again.
    pub fn cache_key(&self, snapshot: &Snapshot) -> u64 {
        let models: FxHashSet<&str> = snapshot.refs.iter().filter(|r| wanted(r)).map(|r| r.model.as_str()).collect();
        let loose: FxHashMap<&str, u64> = models
            .into_iter()
            .collect::<Vec<_>>()
            .par_iter()
            .map(|model| {
                let _ = self.models.motion(model, &self.assets);
                (*model, mesh_path(model).map_or(0, |relative| self.assets.loose_stamp(&relative)))
            })
            .collect();
        // shortcut: precombined group NIFs and the CSG count through their plugin (and the archives), as they are
        // regenerated with it; a loose one replaced on its own keeps the old tome until the plugin changes.
        let mut plugins = std::collections::BTreeMap::new();
        for winner in snapshot.cells.iter().map(|cell| &cell.winner).chain(snapshot.doors.iter().map(|door| &door.winner)) {
            if let Ok(order) = self.load_order(winner) {
                for plugin in &order.plugins {
                    plugins.entry(plugin.path.clone()).or_insert_with(|| file_stamp(&plugin.path));
                }
            }
        }
        for cell in &snapshot.cells {
            for name in &cell.files {
                if let Ok(plugin) = self.plugin(name) {
                    plugins.entry(plugin.path.clone()).or_insert_with(|| file_stamp(&plugin.path));
                }
            }
        }
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let mut put = |bytes: &[u8]| {
            for byte in bytes {
                hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
            }
        };
        let floats = |values: &[f32]| values.iter().flat_map(|v| v.to_bits().to_le_bytes()).collect::<Vec<u8>>();
        match snapshot.exterior {
            Some((x, y)) => {
                put(b"X");
                put(&x.to_le_bytes());
                put(&y.to_le_bytes());
            }
            None => put(b"I"),
        }
        for reference in snapshot.refs.iter().filter(|r| wanted(r)) {
            let target = reference.flags & REF_TARGET != 0;
            if !target && reference.flags & REF_GATE == 0 && !self.occludes(reference) {
                continue;
            }
            put(&reference.form_id.to_le_bytes());
            put(&reference.flags.to_le_bytes());
            put(&reference.signature);
            put(&floats(&reference.position));
            put(&floats(&reference.rotation));
            put(&reference.scale.to_bits().to_le_bytes());
            if target {
                put(&floats(&reference.bound.min));
                put(&floats(&reference.bound.max));
            }
            put(reference.model.as_bytes());
            put(&[0]);
            put(&loose.get(reference.model.as_str()).copied().unwrap_or_default().to_le_bytes());
        }
        put(b"A");
        put(&self.assets.archives_stamp().to_le_bytes());
        put(b"P");
        for (path, stamp) in &plugins {
            put(path.to_string_lossy().as_bytes());
            put(&[0]);
            put(&stamp.to_le_bytes());
        }
        put(b"T");
        for target in &snapshot.targets {
            put(&target.id.to_le_bytes());
            put(&floats(&target.bound.min));
            put(&floats(&target.bound.max));
        }
        put(b"L");
        for land in &snapshot.lands {
            put(&land.x.to_le_bytes());
            put(&land.y.to_le_bytes());
            put(&land.target_id.to_le_bytes());
            put(&[land.hide_flags]);
            for row in &land.heights {
                put(&floats(row));
            }
        }
        put(b"S");
        for seed in &snapshot.seeds {
            put(&floats(seed));
        }
        put(b"C");
        for cell in &snapshot.cells {
            put(&cell.x.to_le_bytes());
            put(&cell.y.to_le_bytes());
            put(&cell.object_id.to_le_bytes());
            put(&cell.registered.to_le_bytes());
            put(cell.owner.as_bytes());
            put(&[0]);
            put(cell.winner.as_bytes());
            put(&[0]);
            for file in &cell.files {
                put(file.as_bytes());
                put(&[0]);
            }
            put(&[1]);
        }
        put(b"D");
        for door in &snapshot.doors {
            put(&door.form_id.to_le_bytes());
            put(&door.object_id.to_le_bytes());
            put(door.owner.as_bytes());
            put(&[0]);
            put(door.winner.as_bytes());
            put(&[0]);
        }
        hash
    }

    pub fn bake(&self, snapshot: &Snapshot) -> Result<(Option<Vec<u8>>, BakeStats)> {
        let params = SolveParams::default();
        let mut stats = BakeStats::default();
        // Without a navmesh the camera may be anywhere: every cell is reachable and everything occludes.
        let camera = match (snapshot.exterior, snapshot.cells.first()) {
            (None, Some(cell)) => match self.interior_camera(cell) {
                Ok(camera) if !camera.seeds.is_empty() => Some(camera),
                Ok(_) => None,
                Err(error) => {
                    stats.first_fallback = Some(format!("navmesh of CELL {:06X} of {}: {error}", cell.object_id, cell.owner));
                    None
                }
            },
            _ => None,
        };
        stats.camera_seeds = camera.as_ref().map_or(0, |camera| camera.seeds.len() as u32);
        let footprint = match snapshot.exterior {
            Some((x, y)) => {
                let volume = exterior_volume(x, y, 0.0);
                Some(Aabb { min: [volume[0], volume[1], f32::NEG_INFINITY], max: [volume[3], volume[4], f32::INFINITY] })
            }
            None => camera.as_ref().and_then(|camera| camera.region),
        };
        let mut sink = OccupancySink::new(&params, footprint);
        let mut minimum = [f32::INFINITY; 3];
        let mut maximum = [f32::NEG_INFINITY; 3];
        let mut extend = |points: &[Vec3]| {
            for point in points {
                for axis in 0..3 {
                    minimum[axis] = minimum[axis].min(point[axis]);
                    maximum[axis] = maximum[axis].max(point[axis]);
                }
            }
        };

        let lands: Vec<LandSurface> = snapshot.lands.clone();
        sink.lands(&lands);

        // Read back only when the records give exactly the meshes the game registered, so the ids line up.
        let mut combined_grids: Vec<(u32, u32)> = Vec::new();
        for cell in snapshot.cells.iter().filter(|cell| cell.registered > 0) {
            let mut bounds = Bounds::default();
            let streamed = self.stream_cell(cell, &mut sink, &mut bounds).and_then(|rows| {
                if rows == cell.registered as usize {
                    Ok(rows)
                } else {
                    sink.discard_combined();
                    Err(PrevisError::unsupported(format!("{rows} meshes in the records, {} loaded", cell.registered)))
                }
            });
            match streamed {
                Ok(rows) => {
                    sink.commit_combined(rows > EXTERIOR_COMBINED_INDEX_LIMIT, &|index| exterior_combined_object_id(cell.x, cell.y, index));
                    if !bounds.is_empty() {
                        extend(&bounds.corners());
                    }
                    combined_grids.push(((cell.x & 0x1F) as u32, (cell.y & 0x1F) as u32));
                    stats.combined_shapes += rows as u32;
                }
                Err(error) => {
                    stats.combined_fallbacks += 1;
                    if stats.first_fallback.is_none() {
                        stats.first_fallback = Some(format!("CELL {:06X} of {}: {error}", cell.object_id, cell.owner));
                    }
                }
            }
        }
        let mut land_minimum = f32::INFINITY;
        for land in lands.iter().filter(|l| l.hide_flags & 0x0F != 0x0F) {
            for value in land.heights.iter().flatten() {
                land_minimum = land_minimum.min(*value);
            }
        }

        // Decode every model once, in parallel; placing stays in snapshot order.
        let models: FxHashSet<&str> = snapshot.refs.iter().filter(|r| wanted(r)).map(|r| r.model.as_str()).collect();
        let models: Vec<&str> = models.into_iter().collect();
        models.par_iter().for_each(|model| {
            let _ = self.models.shapes(model, &self.assets);
            let _ = self.models.motion(model, &self.assets);
        });

        let mut tome_boxes: FxHashMap<u32, Aabb> = FxHashMap::default();
        for reference in snapshot.refs.iter().filter(|r| wanted(r)) {
            let target = reference.flags & REF_TARGET != 0;
            let occludes = self.occludes(reference);
            if !target && !occludes {
                continue;
            }
            let object_box = (target && reference.flags & REF_OBJECT_BOUNDS != 0).then(|| placed_box(&reference.bound, &placement(reference)));
            if let Some(object_box) = object_box {
                tome_boxes.insert(reference.form_id, object_box);
            }
            let placed = self.models.shapes(&reference.model, &self.assets).and_then(|shapes| {
                let transform = placement(reference);
                let form = DirectFormFlags { non_occluder: !occludes, is_water: reference.flags & REF_WATER != 0 };
                direct_scene(&shapes, reference.form_id, (!transform.is_identity()).then_some(&transform), form)
            });
            match placed {
                Ok((scene, world)) => {
                    let scene = if target { scene } else { occluder_only(scene) };
                    if scene.instances.is_empty() {
                        continue;
                    }
                    extend(&world);
                    if target {
                        stats.target_refs += 1;
                    } else {
                        stats.occluder_refs += 1;
                    }
                    sink.pooled(&reference.model.to_ascii_lowercase(), scene);
                }
                Err(error) => {
                    stats.unreadable_models += 1;
                    if stats.first_unreadable.is_none() {
                        stats.first_unreadable = Some(format!("{}: {error}", reference.model));
                    }
                    // The game still draws it; its object box, or its loaded 3D's, keeps it visible.
                    if let Some(bound) = object_box.or((target && reference.flags & REF_HAS_BOUND != 0).then_some(reference.bound)) {
                        push_box(&mut sink, reference.form_id, &bound);
                        extend(&[bound.min, bound.max]);
                        stats.box_targets += 1;
                    }
                }
            }
        }
        // CK's gate rule reads the door's record; as offline, a gate is the door's whole model in its closed pose and
        // never extends the volume. A door whose record or model cannot be read gets no gate: its doorway stays open.
        let doors: FxHashSet<u32> = snapshot.doors.iter().filter(|door| self.gate_door(door)).map(|door| door.form_id).collect();
        for reference in snapshot.refs.iter().filter(|r| r.flags & REF_GATE != 0 && !r.model.is_empty() && doors.contains(&r.form_id)) {
            let placed = self.models.shapes(&reference.model, &self.assets).and_then(|shapes| {
                let transform = placement(reference);
                let form = DirectFormFlags { non_occluder: true, is_water: false };
                direct_scene(&shapes, reference.form_id, (!transform.is_identity()).then_some(&transform), form)
            });
            match placed {
                Ok((mut scene, _)) if !scene.instances.is_empty() => {
                    scene.instances[0].flags = INSTANCE_GATE;
                    scene.instances[0].object_id = GATE_ID_BASE | (reference.form_id & 0x00FF_FFFF);
                    sink.pooled(&reference.model.to_ascii_lowercase(), scene);
                    stats.gates += 1;
                }
                Ok(_) => {}
                Err(error) => {
                    stats.unreadable_models += 1;
                    if stats.first_unreadable.is_none() {
                        stats.first_unreadable = Some(format!("{}: {error}", reference.model));
                    }
                }
            }
        }
        for target in &snapshot.targets {
            let grid = ((target.id >> 19) & 0x1F, (target.id >> 14) & 0x1F);
            if target.id & 0xFF00_0000 == MODEL_ID_BASE && combined_grids.contains(&grid) {
                continue;
            }
            push_box(&mut sink, target.id, &target.bound);
            if snapshot.exterior.is_none() {
                extend(&[target.bound.min, target.bound.max]);
            }
            stats.box_targets += 1;
        }
        if !sink.has_target() {
            return Ok((None, stats));
        }

        let (volume, reach, small_model_cull) = match snapshot.exterior {
            Some((x, y)) => {
                let floor = |v: f32| ((v as f64 / 128.0).floor() * 128.0) as f32;
                let mut minimum_z = if land_minimum.is_finite() { floor(land_minimum) } else { NO_LANDSCAPE_MINIMUM_Z };
                if minimum[2].is_finite() {
                    minimum_z = minimum_z.min(floor(minimum[2]));
                }
                (exterior_volume(x, y, minimum_z), Reach { sky: true, points: Vec::new() }, true)
            }
            None => {
                if minimum[0] > maximum[0] {
                    return Ok((None, stats));
                }
                let volume = snapped_volume(&[minimum, maximum]);
                if (0..3).any(|axis| volume[axis] >= volume[axis + 3]) {
                    return Ok((None, stats));
                }
                let diagonal = (0..3).map(|axis| (volume[axis + 3] - volume[axis]).powi(2)).sum::<f32>().sqrt();
                let mut points = snapshot.seeds.clone();
                points.extend(camera.map(|camera| camera.seeds).unwrap_or_default());
                (volume, Reach { sky: false, points }, diagonal <= SMALL_MODEL_DISTANCE)
            }
        };
        let mut occupancy = sink.finish();
        // Listed beside its model's surface, tested by CK's box.
        for object in &mut occupancy.objects {
            object.tome_box = tome_boxes.get(&object.user_id).copied();
        }
        if !small_model_cull {
            occupancy.drop_small_model_cull();
        }
        let Some(view) = scene_volume(std::slice::from_ref(&volume)) else { return Ok((None, stats)) };
        let model = match solve_occupancy(occupancy, view, &params, &reach) {
            Solved::Model(model) => model,
            Solved::NoViewVolume => return Ok((None, stats)),
        };
        let tome = crate::umbra_build::build_from_model(&model)?;
        drop(model);
        crate::umbra_validate::validate(&tome)?;
        Ok((Some(crate::umbra_tome::write(&tome)), stats))
    }
}

fn wanted(reference: &SnapshotRef) -> bool {
    !reference.model.is_empty()
        && (reference.flags & (REF_TARGET | REF_GATE) != 0
            || (reference.flags & (REF_MARKER | REF_LINKED | REF_NON_OCCLUDER) == 0
                && (DIRECT_BASE_SIGNATURES.contains(&&reference.signature) || RELAXED_BASE_SIGNATURES.contains(&&reference.signature))))
}

fn placement(reference: &SnapshotRef) -> Transform {
    Transform {
        rotation: if reference.rotation.iter().all(|&v| v == 0.0) { Transform::IDENTITY.rotation } else { euler_rotation(reference.rotation) },
        translation: reference.position,
        scale: reference.scale,
    }
}

fn placed_box(local: &Aabb, transform: &Transform) -> Aabb {
    let corners = (0..8).map(|mask: usize| {
        transform.apply(&std::array::from_fn(|a| if mask >> a & 1 != 0 { local.max[a] } else { local.min[a] }))
    });
    corners.fold(Aabb { min: [f32::INFINITY; 3], max: [f32::NEG_INFINITY; 3] }, |b, c| Aabb {
        min: std::array::from_fn(|a| b.min[a].min(c[a])),
        max: std::array::from_fn(|a| b.max[a].max(c[a])),
    })
}

fn push_box(sink: &mut dyn SceneSink, id: u32, bound: &Aabb) {
    let (a, b) = (bound.min, bound.max);
    let vertices: Vec<Vec3> = (0..8)
        .map(|mask| [if mask & 1 != 0 { b[0] } else { a[0] }, if mask & 2 != 0 { b[1] } else { a[1] }, if mask & 4 != 0 { b[2] } else { a[2] }])
        .collect();
    const FACES: [[u32; 3]; 12] =
        [[0, 2, 1], [1, 2, 3], [4, 5, 6], [5, 7, 6], [0, 1, 4], [1, 5, 4], [2, 6, 3], [3, 6, 7], [0, 4, 2], [2, 4, 6], [1, 3, 5], [3, 7, 5]];
    let geometry = Geometry { vertices, triangles: FACES.to_vec() };
    let mut scene = Scene::default();
    scene.instances.push(instance(id, 0, IDENTITY_MATRIX, INSTANCE_TARGET, &geometry));
    scene.volumes.push(snapped_volume(&geometry.vertices));
    scene.geometries.push(geometry);
    sink.pooled(&format!("#box{id:08X}"), scene);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::DirectShape;

    fn encode(snapshot: &Snapshot) -> Vec<u8> {
        let mut out = Vec::new();
        let mut put = |bytes: &[u8]| out.extend_from_slice(bytes);
        put(&MAGIC.to_le_bytes());
        let (interior, (x, y)) = match snapshot.exterior {
            Some(grid) => (0u32, grid),
            None => (1, (0, 0)),
        };
        put(&interior.to_le_bytes());
        put(&x.to_le_bytes());
        put(&y.to_le_bytes());
        let floats = |values: &[f32]| values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
        put(&(snapshot.refs.len() as u32).to_le_bytes());
        for r in &snapshot.refs {
            put(&r.form_id.to_le_bytes());
            put(&r.flags.to_le_bytes());
            put(&r.signature);
            put(&floats(&r.position));
            put(&floats(&r.rotation));
            put(&r.scale.to_le_bytes());
            put(&floats(&r.bound.min));
            put(&floats(&r.bound.max));
            put(&(r.model.len() as u16).to_le_bytes());
            put(r.model.as_bytes());
        }
        put(&(snapshot.targets.len() as u32).to_le_bytes());
        for t in &snapshot.targets {
            put(&t.id.to_le_bytes());
            put(&floats(&t.bound.min));
            put(&floats(&t.bound.max));
        }
        put(&(snapshot.lands.len() as u32).to_le_bytes());
        for l in &snapshot.lands {
            put(&l.x.to_le_bytes());
            put(&l.y.to_le_bytes());
            put(&l.target_id.to_le_bytes());
            put(&(l.hide_flags as u32).to_le_bytes());
            for row in &l.heights {
                put(&floats(row));
            }
        }
        put(&(snapshot.seeds.len() as u32).to_le_bytes());
        for s in &snapshot.seeds {
            put(&floats(s));
        }
        put(&(snapshot.cells.len() as u32).to_le_bytes());
        for c in &snapshot.cells {
            put(&c.x.to_le_bytes());
            put(&c.y.to_le_bytes());
            put(&c.object_id.to_le_bytes());
            put(&c.registered.to_le_bytes());
            for text in [&c.owner, &c.winner] {
                put(&(text.len() as u16).to_le_bytes());
                put(text.as_bytes());
            }
            put(&(c.files.len() as u32).to_le_bytes());
            for text in &c.files {
                put(&(text.len() as u16).to_le_bytes());
                put(text.as_bytes());
            }
        }
        put(&(snapshot.doors.len() as u32).to_le_bytes());
        for d in &snapshot.doors {
            put(&d.form_id.to_le_bytes());
            put(&d.object_id.to_le_bytes());
            for text in [&d.owner, &d.winner] {
                put(&(text.len() as u16).to_le_bytes());
                put(text.as_bytes());
            }
        }
        out
    }

    fn runtime() -> Runtime {
        Runtime::new(AssetResolver::new(Vec::new(), &[]).unwrap(), None, 1 << 20)
    }

    fn precombined_cell() -> SnapshotCell {
        SnapshotCell { x: 0, y: 0, object_id: 0x16D8, registered: 1, owner: "Fallout4.esm".into(), winner: "Fallout4.esm".into(), files: Vec::new() }
    }

    fn walled_interior() -> Snapshot {
        // Two box targets either side of a wall box target: the solver needs only geometry.
        let wall = |id, min: Vec3, max: Vec3| SnapshotTarget { id, bound: Aabb { min, max } };
        Snapshot {
            exterior: None,
            targets: vec![
                wall(0x0001_0001, [0.0, 0.0, 0.0], [2048.0, 2048.0, 512.0]),
                wall(0xFD00_0000, [900.0, 0.0, 0.0], [1100.0, 2048.0, 512.0]),
            ],
            ..Snapshot::default()
        }
    }

    #[test]
    fn snapshot_round_trips_through_the_blob() {
        let mut snapshot = walled_interior();
        snapshot.refs.push(SnapshotRef {
            form_id: 0x0002_0002,
            flags: REF_TARGET | REF_HAS_BOUND,
            signature: *b"STAT",
            position: [1.0, 2.0, 3.0],
            rotation: [0.0, 0.0, 1.5],
            scale: 1.25,
            bound: Aabb { min: [0.0; 3], max: [10.0; 3] },
            model: "Architecture\\Wall01.nif".into(),
        });
        snapshot.seeds.push([5.0, 6.0, 7.0]);
        snapshot.cells.push(SnapshotCell { files: vec!["Fallout4.esm".into(), "Mod.esp".into()], ..precombined_cell() });
        snapshot.doors.push(SnapshotDoor { form_id: 0x0A00_0202, object_id: 0x202, owner: "Fallout4.esm".into(), winner: "Mod.esp".into() });
        let decoded = Snapshot::decode(&encode(&snapshot)).unwrap();
        assert_eq!(decoded.refs, snapshot.refs);
        assert_eq!(decoded.targets, snapshot.targets);
        assert_eq!(decoded.seeds, snapshot.seeds);
        assert_eq!(decoded.cells, snapshot.cells);
        assert_eq!(decoded.doors, snapshot.doors);
        assert!(Snapshot::decode(&encode(&snapshot)[..40]).is_err());
    }

    #[test]
    fn interior_of_box_targets_bakes_a_valid_tome() {
        let (tome, stats) = runtime().bake(&walled_interior()).unwrap();
        let tome = tome.expect("a tome");
        crate::umbra_validate::validate(&crate::umbra_tome::parse(&tome).unwrap()).unwrap();
        assert_eq!(stats.box_targets, 2);
        assert_eq!(runtime().bake(&walled_interior()).unwrap().0.unwrap(), tome);
    }

    #[test]
    fn unreadable_target_model_falls_back_to_its_loaded_box() {
        let mut snapshot = walled_interior();
        snapshot.refs.push(SnapshotRef {
            form_id: 0x0002_0002,
            flags: REF_TARGET | REF_HAS_BOUND,
            signature: *b"STAT",
            position: [500.0, 500.0, 0.0],
            rotation: [0.0; 3],
            scale: 1.0,
            bound: Aabb { min: [400.0, 400.0, 0.0], max: [600.0, 600.0, 200.0] },
            model: "missing.nif".into(),
        });
        let (tome, stats) = runtime().bake(&snapshot).unwrap();
        assert!(tome.is_some());
        assert_eq!((stats.unreadable_models, stats.box_targets), (1, 3));
    }

    #[test]
    fn a_target_with_object_bounds_gives_the_tome_its_placed_obnd_not_its_models_box() {
        // A card 400 wide whose base's OBND is 30 x 10 x 4, as an effect's often is.
        let dir = std::env::temp_dir().join(format!("previs_runtime_obnd_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("meshes").join("test")).unwrap();
        let card = crate::group::one_triangle_nif([[-200.0, -200.0, 0.0], [200.0, -200.0, 0.0], [0.0, 200.0, 0.0]]);
        std::fs::write(dir.join("meshes").join("test").join("card.nif"), card).unwrap();
        let runtime = Runtime::new(AssetResolver::new(vec![dir.clone()], &[]).unwrap(), None, 1 << 20);
        let mut snapshot = walled_interior();
        snapshot.refs.push(SnapshotRef {
            form_id: 0x0002_0002,
            flags: REF_TARGET | REF_OBJECT_BOUNDS,
            signature: *b"MSTT",
            position: [500.0, 500.0, 100.0],
            rotation: [0.0, 0.0, std::f32::consts::FRAC_PI_2],
            scale: 2.0,
            bound: Aabb { min: [0.0, -5.0, 0.0], max: [30.0, 5.0, 4.0] },
            model: "Test\\Card.nif".into(),
        });
        let (tome, stats) = runtime.bake(&snapshot).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!((stats.target_refs, stats.unreadable_models), (1, 0));
        let tome = crate::umbra_tome::parse(&tome.unwrap()).unwrap();
        let index = tome.user_ids.as_ref().unwrap().iter().position(|&id| id == 0x0002_0002).expect("the card is a target");
        let stored = tome.object_bounds.as_ref().unwrap()[index];
        // DATA's angles as CK composes them: +90 degrees about z takes the OBND's +x to -y.
        let expected = [490.0, 440.0, 100.0, 510.0, 500.0, 108.0];
        assert!(stored.iter().zip(expected).all(|(a, e)| (a - e).abs() < 0.01), "{stored:?}");
    }

    #[test]
    fn navmesh_from_a_plugin_outside_the_winners_masters_seeds_the_camera() {
        use crate::previs::tests::{CELL, cell_children, group, record, u32s, zstr};
        let fixture = crate::previs::tests::interior("runtime_extra_navmesh", "Extra", Vec::new(), Vec::new());
        // Extra.esp overrides Test.esp's CELL to add a one-triangle navmesh; the winner, Test.esp, does not list it.
        let mut nvnm = u32s(&[15, 0, 0, CELL, 3]);
        nvnm.extend([0.0f32, 10.0, -6.0, 90.0, 20.0, 48.0, 30.0, 0.0, 0.0].iter().flat_map(|v| v.to_le_bytes()));
        nvnm.extend(1u32.to_le_bytes());
        nvnm.extend([0u16, 1, 2].iter().flat_map(|v| v.to_le_bytes()));
        nvnm.extend([0u8; 15]);
        let navmesh = record(b"NAVM", 0x0100_0900, 0, &[(b"NVNM", nvnm)]);
        let cell = record(b"CELL", CELL, 0, &[(b"DATA", vec![1, 0])]);
        let block = group(0, 3, &[cell, cell_children(CELL, Vec::new(), vec![navmesh])]);
        let mut bytes = record(b"TES4", 0, 0, &[(b"HEDR", vec![0; 12]), (b"MAST", zstr("Test.esp")), (b"DATA", vec![0; 8])]);
        bytes.extend(group(u32::from_le_bytes(*b"CELL"), 0, &[group(0, 2, &[block])]));
        std::fs::write(fixture.dir.join("Extra.esp"), bytes).unwrap();

        let runtime = Runtime::new(AssetResolver::new(Vec::new(), &[]).unwrap(), Some(fixture.dir.clone()), 1 << 20);
        let mut cell = SnapshotCell { files: Vec::new(), ..precombined_cell() };
        (cell.object_id, cell.registered, cell.owner, cell.winner) = (CELL, 0, "Test.esp".into(), "Test.esp".into());
        assert!(runtime.interior_camera(&cell).unwrap().seeds.is_empty());
        cell.files = vec!["Test.esp".into(), "Extra.esp".into()];
        assert_eq!(runtime.interior_camera(&cell).unwrap().seeds.len(), 1);
    }

    #[test]
    fn cache_key_changes_when_a_file_the_bake_reads_is_replaced() {
        let fixture = crate::previs::tests::interior("runtime_key_files", "KeyFiles", Vec::new(), Vec::new());
        let model = fixture.dir.join("meshes").join("Test").join("Wall.nif");
        std::fs::create_dir_all(model.parent().unwrap()).unwrap();
        std::fs::write(&model, [0u8; 16]).unwrap();
        let runtime = Runtime::new(AssetResolver::new(vec![fixture.dir.clone()], &[]).unwrap(), Some(fixture.dir.clone()), 1 << 20);
        let mut snapshot = walled_interior();
        snapshot.refs.push(SnapshotRef {
            form_id: 0x0001_0010,
            flags: 0,
            signature: *b"STAT",
            position: [0.0; 3],
            rotation: [0.0; 3],
            scale: 1.0,
            bound: Aabb { min: [0.0; 3], max: [0.0; 3] },
            model: "Test\\Wall.nif".into(),
        });
        snapshot.cells = vec![SnapshotCell { owner: "Test.esp".into(), winner: "Test.esp".into(), ..precombined_cell() }];
        let before = runtime.cache_key(&snapshot);
        assert_eq!(runtime.cache_key(&snapshot), before);

        std::fs::write(&model, [0u8; 32]).unwrap();
        let replaced_model = runtime.cache_key(&snapshot);
        assert_ne!(replaced_model, before, "a replaced loose model");

        let plugin = std::fs::File::options().write(true).open(fixture.dir.join("Test.esp")).unwrap();
        plugin.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000)).unwrap();
        assert_ne!(runtime.cache_key(&snapshot), replaced_model, "an updated plugin");
    }

    #[test]
    fn cache_key_ignores_references_the_bake_leaves_out() {
        let runtime = runtime();
        let mut snapshot = walled_interior();
        let marker = SnapshotRef {
            form_id: 0x0003_0003,
            flags: REF_MARKER,
            signature: *b"STAT",
            position: [1.0, 2.0, 3.0],
            rotation: [0.0; 3],
            scale: 1.0,
            bound: Aabb { min: [0.0; 3], max: [0.0; 3] },
            model: "Markers\\XMarker.nif".into(),
        };
        snapshot.refs.push(marker.clone());
        let key = runtime.cache_key(&snapshot);
        snapshot.refs[0].position = [9.0, 9.0, 9.0];
        assert_eq!(runtime.cache_key(&snapshot), key, "a marker never occludes");
        snapshot.refs[0] = SnapshotRef { flags: 0, ..marker };
        assert_ne!(runtime.cache_key(&snapshot), key, "a possible occluder counts");
        snapshot.targets[0].bound.max[2] = 600.0;
        assert_ne!(runtime.cache_key(&walled_interior()), runtime.cache_key(&snapshot));
    }

    #[test]
    fn door_in_a_doorway_bakes_a_gate_under_the_games_id() {
        let solid = |min: Vec3, max: Vec3| {
            let positions: Vec<Vec3> =
                (0..8).map(|i| [if i & 1 != 0 { max[0] } else { min[0] }, if i & 2 != 0 { max[1] } else { min[1] }, if i & 4 != 0 { max[2] } else { min[2] }]).collect();
            let center = [(min[0] + max[0]) / 2.0, (min[1] + max[1]) / 2.0, (min[2] + max[2]) / 2.0];
            let radius = (0..3).map(|a| (max[a] - min[a]).powi(2)).sum::<f32>().sqrt() / 2.0;
            let indices = vec![0, 2, 1, 1, 2, 3, 4, 5, 6, 5, 7, 6, 0, 1, 4, 1, 5, 4, 2, 6, 3, 3, 6, 7, 0, 4, 2, 2, 4, 6, 1, 3, 5, 3, 7, 5];
            vec![DirectShape { positions, indices, transforms: Vec::new(), bound_center: center, bound_radius: radius, occludes: true, billboard: false }]
        };
        // The doors' records: 0x202 a plain door, 0x204 a scripted one CK makes no gate of.
        let fixture = crate::previs::tests::interior(
            "runtime_gates",
            "Gates",
            Vec::new(),
            vec![
                crate::previs::tests::reference(0x0000_0202, crate::previs::tests::DOOR, 0, &[]),
                crate::previs::tests::reference(0x0000_0204, crate::previs::tests::DOOR, 0, &[(b"VMAD", vec![0; 6])]),
            ],
        );
        let runtime = Runtime::new(AssetResolver::new(Vec::new(), &[]).unwrap(), Some(fixture.dir.clone()), 1 << 20);
        runtime.models.insert_shapes_for_test("Test\\WallA.nif", solid([1000.0, 0.0, 0.0], [1032.0, 896.0, 512.0]));
        runtime.models.insert_shapes_for_test("Test\\WallB.nif", solid([1000.0, 1152.0, 0.0], [1032.0, 2048.0, 512.0]));
        runtime.models.insert_shapes_for_test("Test\\Door.nif", solid([1008.0, 896.0, 0.0], [1024.0, 1152.0, 512.0]));
        let door = |form_id: u32| SnapshotDoor { form_id, object_id: form_id & 0x00FF_FFFF, owner: "Test.esp".into(), winner: "Test.esp".into() };
        let placed = |form_id, flags, signature: &[u8; 4], model: &str| SnapshotRef {
            form_id,
            flags,
            signature: *signature,
            position: [0.0; 3],
            rotation: [0.0; 3],
            scale: 1.0,
            bound: Aabb { min: [0.0; 3], max: [0.0; 3] },
            model: model.into(),
        };
        let mut snapshot = walled_interior();
        snapshot.refs.push(placed(0x0001_0010, 0, b"STAT", "Test\\WallA.nif"));
        snapshot.refs.push(placed(0x0001_0011, 0, b"STAT", "Test\\WallB.nif"));
        snapshot.refs.push(placed(0x0A00_0202, REF_GATE, b"DOOR", "Test\\Door.nif"));
        snapshot.refs.push(placed(0x0A00_0204, REF_GATE, b"DOOR", "Test\\Door.nif"));
        snapshot.doors = vec![door(0x0A00_0202), door(0x0A00_0204)];
        let without = runtime.cache_key(&snapshot);
        let (tome, stats) = runtime.bake(&snapshot).unwrap();
        let tome = crate::umbra_tome::parse(&tome.expect("a tome")).unwrap();
        assert_eq!(stats.gates, 1, "the scripted door is no gate");
        assert_eq!(tome.gate_ids.unwrap_or_default(), vec![0xFE00_0202], "the load index drops out, as the game keys doors");
        assert!(!tome.user_ids.unwrap_or_default().contains(&0xFE00_0202), "a gate is not a target");
        snapshot.refs[2].position[2] = 8.0;
        assert_ne!(runtime.cache_key(&snapshot), without, "a gate counts");
        snapshot.doors[0].object_id = 0x0000_0203;
        let (_, stats) = runtime.bake(&snapshot).unwrap();
        assert_eq!(stats.gates, 0, "a door without its record gets no gate");
    }
}
