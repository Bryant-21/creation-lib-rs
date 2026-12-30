//! A drivable vehicle model from a static one: the Rust port of B21_Vehicles' `tools/make_model.py` (`build()`).
//!
//! The nose turns to +Y with the turn baked into the vertices, a convex chassis body (ANIMSTATIC) is fitted to the
//! `hull` shapes, and each moving part is cut out of the fused shapes into a shape of its own under a node at the
//! part's centre. The numbers are the Python's (weld at 2 decimals, +3 margins). `body` is not ported.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::json;

use crate::convert_file::detach_extra_data_refs;
use crate::model::{NifBlock, NifFile, NifValue, value_f64};
use crate::operations::collision::{CollisionParams, ShapeType, generate_collision};
use crate::operations::copy::copy_blocks;
use crate::schema::SCHEMA;

mod assembly;
pub use assembly::{Assembly, thin};
mod surfaces;
pub use surfaces::{Cover, Surface, Surfaces, add_surfaces};
mod wreck;
pub use wreck::{WRECK_TURN, wreck};

/// The part the headlamps' glass is cut into (the plugin lights it).
pub const LENS: &str = "B21Veh_Lens";
/// The part the tail lamps' red glass is cut into (lit red while the handbrake is held).
pub const BRAKE_LENS: &str = "B21Veh_BrakeLens";
/// How squarely rearward a triangle must face (the normals' Y at most minus this) to be tail-lamp glass.
const BRAKE_FACING: f64 = 0.3;
/// BSX: Havok | Dynamic | Articulated | ExternalEmit (the vanilla static's 642 plus Dynamic).
const BSX_FLAGS: u64 = 706;
/// The generator's hulls keep 0.05 m outside their vertices, in game units.
const CONVEX_RADIUS: f64 = 3.5;
/// The game's vehicle materials the cuts are drawn with. B21_Vehicles ships a copy of each under [`OWN`], so a mod
/// that blanks the game's does not hide the drivable vehicles.
const GAME_MATERIALS: [&str; 13] = [
    "vehicles\\automotive\\car00chrome.bgsm",
    "vehicles\\automotive\\pickuptruck01d.bgsm",
    "vehicles\\automotive\\pickuptruck01d_postwar.bgsm",
    "vehicles\\automotive\\stationwagon01b_postwar.bgsm",
    "vehicles\\automotive\\stationwagon01b_rust.bgsm",
    "vehicles\\automotive\\trailer05a.bgsm",
    "vehicles\\automotive\\trailer05b.bgsm",
    "vehicles\\automotive\\trailer05c.bgsm",
    "vehicles\\automotive\\truck01b.bgsm",
    "vehicles\\automotive\\truck01c.bgsm",
    "vehicles\\automotive\\truck04a.bgsm",
    "vehicles\\motorcycle\\motorcycle_dirty.bgsm",
    "vehicles\\vertibird\\vertibird02.bgsm",
];
const OWN: &str = "Materials\\B21_Vehicles\\FO4\\";
const GEOMETRY: [&str; 5] = ["Vertex Data", "Triangles", "Num Vertices", "Num Triangles", "Data Size"];

/// make_model.py's spec (its comment block documents each key), plus the keys documented below.
/// `material_copies` is not read by the cut.
#[derive(Debug, Deserialize)]
pub struct Spec {
    pub source: String,
    pub output: String,
    #[serde(default)]
    pub extra: Vec<Extra>,
    /// Degrees right-handed about the nose (the +Y `yaw` turns it to) that level a source that leans
    /// over; applied before the extras join, so they stay level.
    #[serde(default)]
    pub roll: f64,
    pub yaw: f64,
    #[serde(default)]
    pub raise: f64,
    /// Moves the model along X and Y after the turn, as `raise` does along Z.
    #[serde(default)]
    pub shift: [f64; 2],
    #[serde(default)]
    pub scale: Option<f64>,
    #[serde(default)]
    pub remove: Vec<String>,
    pub hull: Vec<String>,
    #[serde(default)]
    pub hull_floor: Option<f64>,
    #[serde(default)]
    pub hull_ceiling: Option<f64>,
    #[serde(default)]
    pub hull_back: Option<f64>,
    #[serde(default)]
    pub hull_after_cut: bool,
    #[serde(default)]
    pub wheels: IndexMap<String, [f64; 3]>,
    #[serde(default)]
    pub wheel_radius: Option<f64>,
    #[serde(default)]
    pub wheel_width: Option<f64>,
    #[serde(default)]
    pub wheel_sizes: HashMap<String, [f64; 2]>,
    #[serde(default)]
    pub balls: IndexMap<String, Ball>,
    #[serde(default)]
    pub boxes: IndexMap<String, Boxes>,
    /// Parts taken by triangle where a plane slices them ([`Half`]); they claim triangles before the parts above.
    #[serde(default)]
    pub halves: IndexMap<String, Half>,
    /// Parts painted by triangle ([`Picks`]); they claim triangles before everything else.
    #[serde(default)]
    pub picks: IndexMap<String, Picks>,
    #[serde(default)]
    pub parents: HashMap<String, String>,
    #[serde(default)]
    pub nodes: IndexMap<String, EmptyNode>,
    #[serde(default)]
    pub lean: Option<String>,
    #[serde(default)]
    pub split: Vec<String>,
    /// Wheels fused to the body: every shape is cut along a prism round the tyre, and the wheel takes what lies
    /// inside it by triangle ([`tyre`]).
    #[serde(default)]
    pub sliced: Vec<String>,
    #[serde(default)]
    pub tilt: HashMap<String, f64>,
    #[serde(default)]
    pub drop: Vec<[f64; 6]>,
    /// Boxes as `drop`'s, whose pieces go even from a part that holds them (`drop` only takes them off the body).
    #[serde(default)]
    pub drop_held: Vec<[f64; 6]>,
    /// Shape -> boxes as `drop`'s for that shape alone, whose pieces go before the repairs (a loose hose that hangs
    /// across parts of other shapes).
    #[serde(default)]
    pub drop_shapes: HashMap<String, Vec<[f64; 6]>>,
    #[serde(default)]
    pub wheel_copies: HashMap<String, String>,
    #[serde(default)]
    pub lenses: Option<Lenses>,
    #[serde(default)]
    pub brake_lenses: Vec<BrakeLens>,
    #[serde(default)]
    pub mirror: Option<Mirror>,
    #[serde(default)]
    pub round: Vec<Round>,
    #[serde(default)]
    pub turns: HashMap<String, Turn>,
    /// Slides back a part modelled slid away: its node sits this far off the part's centre, and its mesh
    /// with it.
    #[serde(default)]
    pub slides: HashMap<String, [f64; 3]>,
    #[serde(default)]
    pub chains: IndexMap<String, Chain>,
    /// Part -> boxes (as `boxes`, where the finished part is at rest): a keyframed body of its own on the part's node,
    /// one convex piece a box, so a moving part pushes and carries what it meets.
    #[serde(default)]
    pub solids: IndexMap<String, Vec<[f64; 6]>>,
    /// Copy path -> the material's source-game path, both data-relative. The regen's materials stage writes the
    /// converted material to the copy path too, because a turret vehicle's paint swaps to copies of its materials and
    /// an FO76 material only reaches the user's install through the regen.
    #[serde(default)]
    pub material_copies: IndexMap<String, String>,
    /// Flaps and rudders, cut once everything else is ([`Surface`]).
    #[serde(default)]
    pub surfaces: IndexMap<String, Surface>,
    /// The wheel wells' doors, closed ([`Cover`]).
    #[serde(default)]
    pub covers: IndexMap<String, Cover>,
    /// The source and the extras are a ship's modules ([`Assembly`]).
    #[serde(default)]
    pub assembly: Option<Assembly>,
    #[serde(default)]
    pub wreck: Option<Wreck>,
    #[serde(flatten)]
    rest: IndexMap<String, serde::de::IgnoredAny>,
}

/// The model a destroyed vehicle turns into (the catalog's `wreck`), written to `output`. With `source`, the game's
/// own destroyed model hangs under the drivable model's turn (`yaw` and `shift`, the spec's unless given), raised
/// by `raise` (default: its lowest point onto the drivable model's), less what `remove` names. Without `source`, it
/// is made from the drivable model ([`wreck()`]); a made wreck without wheels lists as a sinking boat unless
/// `on_land` is set.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wreck {
    pub output: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub yaw: Option<f64>,
    #[serde(default)]
    pub shift: Option<[f64; 2]>,
    #[serde(default)]
    pub raise: Option<f64>,
    #[serde(default)]
    pub remove: Vec<String>,
    #[serde(default)]
    pub on_land: bool,
}

/// A track's tread: the link inside `link`, lying on the ground run, copied `count` times, each on a node of its
/// own (the chain's name + two digits) where the plugin's OnLoop puts it at rest round the belt about the
/// `pulleys`. `belt`: a box round one plate of a solid belt on its ground run, pin to pin; its triangles join the
/// link, centred on it, and the belt goes. `hinged`: the links lie straight between their pins. Unlike
/// make_model.py, the link is every mesh piece wholly in its box, and `x` puts the links on that centre line.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chain {
    pub link: [f64; 6],
    #[serde(default)]
    pub belt: Option<[f64; 6]>,
    pub pulleys: Vec<Pulley>,
    pub count: usize,
    #[serde(default)]
    pub hinged: bool,
    #[serde(default)]
    pub x: Option<f64>,
}

/// A pulley the belt runs round: its axle's y and z, how far out the links' middles go round it, and for one on a
/// road wheel the physics wheel that lifts it.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Pulley {
    Fixed([f64; 3]),
    Lifted(f64, f64, f64, String),
}

impl Pulley {
    fn yzr(&self) -> [f64; 3] {
        match *self {
            Pulley::Fixed(p) => p,
            Pulley::Lifted(y, z, r, _) => [y, z, r],
        }
    }
}

/// A part modelled turned (a parked-steered front end) turned back under its node: `deg` degrees right-handed
/// about `axis` through the node. Lamp glass on it is found turned back too, so `lenses.at` and `brake_lenses`
/// boxes are where it ends up.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Turn {
    pub axis: [f64; 3],
    pub deg: f64,
}

/// Rebuilds a wrecked side from the intact one, across a plane through the model's middle: `plane` is its x at
/// height z and its roll (degrees its top leans to +X). A welded piece on the +X side wholly inside `boxes` goes;
/// one on the -X side whose reflection is wholly inside them is copied across; one across the plane inside them or
/// their reflection keeps its -X half and gets that half's reflection.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mirror {
    pub plane: [f64; 3],
    pub boxes: Vec<[f64; 6]>,
    /// Shapes that take these boxes instead (a decal sheet whose fuselage marks must stay).
    #[serde(default)]
    pub shape_boxes: HashMap<String, Vec<[f64; 6]>>,
}

/// A flat tyre made round: a welded piece wholly inside the cylinder of `radius` and `width` about the axle (`axis`,
/// default +X) through the hub `at` that reaches less far on one side of the axle than the other loses that half
/// to the other half turned half a turn about the axle. A rim, as deep as it is high, stays as it is.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Round {
    pub at: [f64; 3],
    #[serde(default)]
    pub axis: Option<[f64; 3]>,
    pub radius: f64,
    pub width: f64,
}

/// An `extra` model: its data-relative path, or that and the offset its shapes go in at (the
/// source's frame, before `yaw`), as a SCOL places a part.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Extra {
    Path(String),
    Placed(PlacedExtra),
}

/// A placed `extra` can also lend one part of another model: only its triangles wholly inside `take` (boxes in its
/// own frame) come, turned `roll` about +X then `yaw` about +Z (degrees), scaled by `scale` about its origin, then
/// moved by `at`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacedExtra {
    pub source: String,
    #[serde(default)]
    pub at: Option<[f64; 3]>,
    #[serde(default)]
    pub take: Vec<[f64; 6]>,
    #[serde(default)]
    pub roll: f64,
    #[serde(default)]
    pub yaw: f64,
    /// A placed reference's own rotation (its DATA, in degrees), in place of `roll` and `yaw`.
    #[serde(default)]
    pub angle: Option<[f64; 3]>,
    #[serde(default)]
    pub scale: Option<f64>,
    /// With the spec's `assembly`: part -> words; a shape whose name or material has one goes to that part, the rest to the body.
    #[serde(default)]
    pub parts: IndexMap<String, Vec<String>>,
}

impl PlacedExtra {
    fn lends(&self) -> bool {
        !self.take.is_empty() || self.roll != 0.0 || self.yaw != 0.0 || self.angle.is_some() || self.scale.is_some()
    }

    /// The turn about +Z after the one about +X, applied as `rotation * p`.
    fn rotation(&self) -> [[f64; 3]; 3] {
        if let Some([x, y, z]) = self.angle {
            // The game turns a reference clockwise, about Z first and X last.
            let ([sx, cx], [sy, cy], [sz, cz]) = ([x, y, z]).map(|a| [(-a).to_radians().sin(), (-a).to_radians().cos()]).into();
            return [
                [cy * cz, -cy * sz, sy],
                [cx * sz + sx * sy * cz, cx * cz - sx * sy * sz, -sx * cy],
                [sx * sz - cx * sy * cz, sx * cz + cx * sy * sz, cx * cy],
            ];
        }
        let (sin, cos) = self.yaw.to_radians().sin_cos();
        let (sr, cr) = self.roll.to_radians().sin_cos();
        [[cos, -sin * cr, sin * sr], [sin, cos * cr, -cos * sr], [0.0, sr, cr]]
    }
}

impl Extra {
    pub fn source(&self) -> &str {
        match self {
            Extra::Path(path) => path,
            Extra::Placed(placed) => &placed.source,
        }
    }

    fn placed(&self) -> Option<&PlacedExtra> {
        match self {
            Extra::Path(_) => None,
            Extra::Placed(placed) => Some(placed),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ball {
    pub centre: [f64; 3],
    pub radius: f64,
    #[serde(default)]
    pub pivot: Option<[f64; 3]>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Boxes {
    pub centre: [f64; 3],
    pub boxes: Vec<[f64; 6]>,
    #[serde(default)]
    pub shape: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyNode {
    pub at: [f64; 3],
    #[serde(default)]
    pub under: Option<String>,
}

/// A part sliced out of whatever it is fused to: every triangle on the inner side of all `planes` (`[nx, ny, nz,
/// d]`, inside where `n . p <= d`) and wholly inside `within` (boxes; absent = anywhere). The model is first split
/// along each plane where a triangle crosses it inside `within`, so the part's edge runs along the plane.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Half {
    pub centre: [f64; 3],
    pub planes: Vec<[f64; 4]>,
    #[serde(default)]
    pub within: Vec<[f64; 6]>,
    #[serde(default)]
    pub shape: Option<String>,
}

/// A part painted by triangle: every triangle whose middle is one of `points`, to a hundredth, in the
/// model as it stands after the turn, the repairs and the [`Half`] splits.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Picks {
    pub centre: [f64; 3],
    pub points: Vec<[f64; 3]>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lenses {
    pub radius: f64,
    pub at: Vec<[f64; 3]>,
    #[serde(default)]
    pub depth: Option<f64>,
    #[serde(default)]
    pub facing: Option<f64>,
}

/// One tail lamp's red glass: every rear-facing triangle of a lit shape wholly inside `box`
/// (`[x0, x1, y0, y1, z0, z1]`, after the turn and raise, as `lenses.at` is) whose UV middle is
/// inside `uv` (`[u0, u1, v0, v1]`, the red texels) goes to the part [`BRAKE_LENS`].
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrakeLens {
    #[serde(rename = "box")]
    pub region: [f64; 6],
    pub uv: [f64; 4],
}

impl Spec {
    pub fn parse(text: &str) -> Result<Self, String> {
        let spec: Spec = serde_json::from_str(text).map_err(|error| error.to_string())?;
        spec.check()?;
        Ok(spec)
    }

    /// Keys starting with `_` are comments; any other key the struct does not name is refused.
    pub fn check(&self) -> Result<(), String> {
        match self.rest.keys().find(|key| !key.starts_with('_')) {
            Some(key) if key == "body" => Err(format!("`{key}` is not supported (make_model.py only)")),
            Some(key) => Err(format!("unknown spec key `{key}`")),
            None => Ok(()),
        }
    }

    /// Every node the cut adds: the lean node, the parts' and the empty ones.
    pub fn node_names(&self) -> Vec<&str> {
        let parts = self.wheels.keys().chain(self.balls.keys()).chain(self.boxes.keys()).chain(self.halves.keys()).chain(self.picks.keys());
        let parts = parts.chain(self.nodes.keys());
        let brake = (!self.brake_lenses.is_empty()).then_some(BRAKE_LENS);
        let parts = parts.chain(self.surfaces.keys()).chain(self.covers.keys());
        self.lean.iter().chain(parts).map(String::as_str).chain(self.lenses.as_ref().map(|_| LENS)).chain(brake).collect()
    }
}

pub fn parse_specs(text: &str) -> Result<IndexMap<String, Spec>, String> {
    let specs: IndexMap<String, Spec> = serde_json::from_str(text).map_err(|error| error.to_string())?;
    for (name, spec) in &specs {
        spec.check().map_err(|error| format!("{name}: {error}"))?;
    }
    Ok(specs)
}

/// One shape of the model as the parts are cut from it, and where each triangle goes: the index of its
/// part in [`Preview::parts`], or none to stay on the body.
pub struct PreviewShape {
    pub name: String,
    pub positions: Vec<[f64; 3]>,
    pub triangles: Vec<[usize; 3]>,
    pub part: Vec<Option<usize>>,
    pub dropped: Vec<bool>,
}

pub struct Preview {
    pub parts: Vec<String>,
    pub shapes: Vec<PreviewShape>,
    pub nif: NifFile,
}

/// What [`cut`] would take from each shape, without cutting it: the same model, parts and choices.
pub fn preview(source: &[u8], extras: &[Vec<u8>], spec: &Spec) -> Result<Preview, String> {
    let nif = prepare(source, extras, spec)?;
    let parts = parts_of(spec)?;
    let only = shape_limits(spec);
    let drop = Part { centre: [0.0; 3], region: Region::Boxes(spec.drop.clone()), reach: 0.0 };
    let listed = tree(&nif);
    let mut shapes = Vec::new();
    for &id in listed.order.iter().filter(|&&id| nif.blocks[id].type_name.ends_with("TriShape")) {
        let block = &nif.blocks[id];
        let lit = listed.children[id].iter().any(|&c| nif.blocks[c].type_name == "BSLightingShaderProperty");
        let shape_name = name(block).to_string();
        let vertex_data = block.vertex_data().into_owned();
        let triangles = triangles(block);
        let positions = positions(&vertex_data, &shape_name)?;
        let taken = take(spec, &parts, &only, &drop, &shape_name, lit, &vertex_data, &positions, &triangles)?;
        let mut part = vec![None; triangles.len()];
        for (name, groups) in &taken.wheels {
            let index = parts.get_index_of(name);
            groups.iter().flatten().for_each(|&t| part[t] = index);
        }
        let mut dropped = vec![false; triangles.len()];
        taken.dropped.iter().flatten().for_each(|&t| dropped[t] = true);
        shapes.push(PreviewShape { name: shape_name, positions, triangles, part, dropped });
    }
    Ok(Preview { parts: parts.keys().cloned().collect(), shapes, nif })
}

pub struct Cut {
    pub bytes: Vec<u8>,
    pub parts: Vec<(String, usize)>,
}

/// The model as the parts are cut from it: the source NIF's bytes and its `extra` models' bytes (in
/// `spec.extra` order) joined, turned, baked, repaired and split along the halves' planes.
fn prepare(source: &[u8], extras: &[Vec<u8>], spec: &Spec) -> Result<NifFile, String> {
    if extras.len() != spec.extra.len() {
        return Err(format!("{} extra model(s) for {} `extra` entries", extras.len(), spec.extra.len()));
    }
    let mut nif = load(source)?;
    if spec.roll != 0.0 {
        // A controller manager keeps the level's bake off every node, so what goes is gone before it.
        remove_named(&mut nif, spec);
        level(&mut nif, spec)?;
    }
    for (bytes, entry) in extras.iter().zip(&spec.extra) {
        let mut extra = load(bytes)?;
        let lent = entry.placed().filter(|placed| placed.lends());
        // shortcut: a plain extra's shape keeps its own transform (plus `at`), so one under a moved node
        // of the extra model lands off; bake it as a lent one's is if an extra ever has one.
        if lent.is_some() {
            bake(&mut extra);
        }
        let shapes: Vec<usize> = tree(&extra).order.into_iter().filter(|&id| extra.blocks[id].type_name.ends_with("TriShape")).collect();
        for id in shapes {
            if let Some(lent) = lent.filter(|lent| !lent.take.is_empty()) {
                let block = &mut extra.blocks[id];
                let t = vec3(block.get_field("Translation")).unwrap_or_default();
                let points = positions(&block.vertex_data(), name(block))?;
                submesh(block, |_, face| face.iter().all(|&i| in_boxes(&lent.take, [0, 1, 2].map(|k| points[i][k] + t[k]))));
                if triangles(block).is_empty() {
                    continue;
                }
            }
            let copied = copy_blocks(&extra, &[id], &mut nif, Some(0))[&id];
            let block = &mut nif.blocks[copied];
            if let Some(lent) = lent {
                let t = vec3(block.get_field("Translation")).ok_or_else(|| format!("{}: no translation", name(block)))?;
                let rotation = lent.rotation();
                let (scale, at) = (lent.scale.unwrap_or(1.0), lent.at.unwrap_or_default());
                let turned = rotation.map(|row| row[0] * t[0] + row[1] * t[1] + row[2] * t[2]);
                block.set_field("Translation", xyz([0, 1, 2].map(|k| scale * turned[k] + at[k])));
                block.set_field("Rotation", NifValue::Matrix33(rotation.map(|row| row.map(|v| v as f32))));
                block.set_field("Scale", NifValue::Float(scale));
            } else if let Some(at) = entry.placed().and_then(|placed| placed.at) {
                let t = vec3(block.get_field("Translation")).ok_or_else(|| format!("{}: no translation", name(block)))?;
                // A float, as the turn reads it back from the merged model's file.
                block.set_field("Translation", xyz([0, 1, 2].map(|k| f64::from((t[k] + at[k]) as f32))));
            }
        }
    }

    remove_named(&mut nif, spec);
    unskin(&mut nif)?;
    bake(&mut nif);
    turn(&mut nif, spec)?;
    crate::processors::apply_transforms(&mut nif, &json!({}));
    // LOD shapes keep their triangles in per-level runs; a plain shape can lose the wheels' ones.
    crate::processors::convert_block_types(&mut nif, &json!({"from": "BSMeshLODTriShape", "to": "BSTriShape"}))?;
    // The Python reads the baked model back from its file (half-float vertices), as does this.
    let mut nif = load(&to_bytes(&mut nif)?)?;
    named(&nif)?;
    repair(&mut nif, spec);
    split(&mut nif, spec);
    Ok(nif)
}

pub fn cut(source: &[u8], extras: &[Vec<u8>], spec: &Spec) -> Result<Cut, String> {
    if let Some(plan) = &spec.assembly {
        return assembly::join(source, extras, spec, plan);
    }
    let mut nif = prepare(source, extras, spec)?;
    let baked = nif.clone();

    if !spec.hull_after_cut {
        collide(&mut nif, spec)?;
    }
    let parts = parts_of(spec)?;
    let origin = [0.0; 3];
    let top = match &spec.lean {
        Some(lean) => add_node(&mut nif, lean, origin, (0, origin)),
        None => (0, origin),
    };
    let mut nodes: HashMap<String, (usize, [f64; 3])> = HashMap::new();
    // Parents first: a part hangs under the lean node or the root unless the spec names another part.
    let depth = |name: &str| std::iter::successors(spec.parents.get(name), |parent| spec.parents.get(*parent)).take(spec.parents.len()).count();
    let mut order: Vec<&String> = parts.keys().collect();
    order.sort_by_key(|name| depth(name));
    for name in order {
        let under = match spec.parents.get(name) {
            Some(parent) => *nodes.get(parent).ok_or_else(|| format!("{name}: parent `{parent}` is not a part, or the parents loop"))?,
            None => top,
        };
        let slide = spec.slides.get(name).copied().unwrap_or_default();
        let node = add_node(&mut nif, name, [0, 1, 2].map(|k| parts[name].centre[k] + slide[k]), under);
        nodes.insert(name.clone(), node);
    }
    for (name, node) in &spec.nodes {
        let under = match &node.under {
            Some(part) => *nodes.get(part).ok_or_else(|| format!("{name}: `under` {part} is not a part"))?,
            None => top,
        };
        add_node(&mut nif, name, node.at, under);
    }
    let bsx = *name_ids(&nif).get("BSX").ok_or("no BSX block")?;
    nif.blocks[bsx].set_field("Integer Data", NifValue::UInt(BSX_FLAGS));
    let mut report = cut_parts(&mut nif, &baked, spec, &parts, &nodes, top)?;
    if spec.hull_after_cut {
        collide(&mut nif, spec)?;
    }
    for (part, boxes) in &spec.solids {
        let (_, at) = nodes.get(part).ok_or_else(|| format!("solids: {part} is not a part"))?;
        solidify(&mut nif, part, *at, boxes)?;
    }
    if let Some(lean) = &spec.lean {
        // What is left of the body hangs under the lean node too, taken from whichever node held it.
        let ids = name_ids(&nif);
        let hull = hull_ids(&ids, spec)?.into_iter().map(|id| id as i32).collect::<Vec<_>>();
        let lean = ids[lean.as_str()];
        for block in &mut nif.blocks {
            let held = children(block);
            if held.iter().any(|child| hull.contains(child)) {
                set_children(block, held.into_iter().filter(|child| !hull.contains(child)).collect());
            }
        }
        let under: Vec<i32> = children(&nif.blocks[lean]).into_iter().chain(hull).collect();
        set_children(&mut nif.blocks[lean], under);
    }
    report.extend(surfaces::apply(&mut nif, &spec.surfaces, &spec.covers)?);
    Ok(Cut { bytes: to_bytes(&mut nif)?, parts: report })
}

enum Region {
    Wheel { radius: f64, half: f64 },
    Ball { centre: [f64; 3], radius: f64 },
    Boxes(Vec<[f64; 6]>),
    Half { planes: Vec<[f64; 4]>, within: Vec<[f64; 6]> },
    Points(HashSet<[i64; 3]>),
    /// The lenses are taken by triangle ([`lens_triangles`], [`brake_lens_triangles`]), never as a whole piece.
    Never,
}

struct Part {
    centre: [f64; 3],
    region: Region,
    reach: f64,
}

impl Part {
    fn inside(&self, p: [f64; 3]) -> bool {
        let c = self.centre;
        match &self.region {
            Region::Wheel { radius, half } => (p[0] - c[0]).abs() <= *half && sq(p[1] - c[1]) + sq(p[2] - c[2]) <= sq(*radius),
            Region::Ball { centre, radius } => sq(p[0] - centre[0]) + sq(p[1] - centre[1]) + sq(p[2] - centre[2]) <= radius * radius,
            Region::Boxes(boxes) => in_boxes(boxes, p),
            Region::Half { planes, within } => {
                planes.iter().all(|n| n[0] * p[0] + n[1] * p[1] + n[2] * p[2] <= n[3] + SLICE_EPS) && (within.is_empty() || in_boxes(within, p))
            }
            Region::Points(_) | Region::Never => false,
        }
    }

    fn by_triangle(&self) -> bool {
        matches!(self.region, Region::Half { .. } | Region::Points(_))
    }

    fn holds(&self, corners: [[f64; 3]; 3], text: &mut String) -> bool {
        match &self.region {
            Region::Points(points) => points.contains(&middle_key(corners, text)),
            _ => corners.iter().all(|&p| self.inside(p)),
        }
    }
}

const SLICE_EPS: f64 = 1e-3;

/// The sides of a sliced wheel's prism: within 0.9% of round, and plane cuts are exact where a curved one would
/// miss a long triangle.
const TYRE_SIDES: usize = 24;
/// How far past a sliced wheel's tyre its prism reaches, so the tread stays with the wheel.
const TYRE_MARGIN: f64 = 0.5;

/// A sliced wheel's prism as [`Half`] planes (its sides touching a circle round the tyre) and the box it fills.
fn tyre(centre: [f64; 3], radius: f64, width: f64) -> (Vec<[f64; 4]>, [f64; 6]) {
    let (half, r) = (width / 2.0 + TYRE_MARGIN, radius + TYRE_MARGIN);
    let [x, y, z] = centre;
    let mut planes = vec![[1.0, 0.0, 0.0, x + half], [-1.0, 0.0, 0.0, half - x]];
    planes.extend((0..TYRE_SIDES).map(|k| {
        let (s, c) = (k as f64 * std::f64::consts::TAU / TYRE_SIDES as f64).sin_cos();
        [0.0, c, s, c * y + s * z + r]
    }));
    let corner = r / (std::f64::consts::PI / TYRE_SIDES as f64).cos();
    (planes, [x - half, x + half, y - corner, y + corner, z - corner, z + corner])
}

fn wheel_size(spec: &Spec, name: &str) -> Result<[f64; 2], String> {
    match spec.wheel_sizes.get(name) {
        Some(&sized) => Ok(sized),
        None => Ok([spec.wheel_radius.ok_or("wheels need `wheel_radius`")?, spec.wheel_width.ok_or("wheels need `wheel_width`")?]),
    }
}

fn middle_key(corners: [[f64; 3]; 3], text: &mut String) -> [i64; 3] {
    [0, 1, 2].map(|k| hundredths((corners[0][k] + corners[1][k] + corners[2][k]) / 3.0, text))
}

fn shape_limits(spec: &Spec) -> HashMap<&str, &str> {
    let boxes = spec.boxes.iter().filter_map(|(name, b)| Some((name.as_str(), b.shape.as_deref()?)));
    boxes.chain(spec.halves.iter().filter_map(|(name, h)| Some((name.as_str(), h.shape.as_deref()?)))).collect()
}

fn sq(v: f64) -> f64 {
    v * v
}

fn dist(a: [f64; 3], b: [f64; 3]) -> f64 {
    (sq(a[0] - b[0]) + sq(a[1] - b[1]) + sq(a[2] - b[2])).sqrt()
}

fn in_boxes(boxes: &[[f64; 6]], [x, y, z]: [f64; 3]) -> bool {
    boxes.iter().any(|b| b[0] <= x && x <= b[1] && b[2] <= y && y <= b[3] && b[4] <= z && z <= b[5])
}

fn parts_of(spec: &Spec) -> Result<IndexMap<String, Part>, String> {
    let mut parts = IndexMap::new();
    if let Some(name) = spec.sliced.iter().find(|name| !spec.wheels.contains_key(*name)) {
        return Err(format!("sliced `{name}` is not a wheel"));
    }
    for (name, &centre) in &spec.wheels {
        let [size, width] = wheel_size(spec, name)?;
        let region = if spec.sliced.contains(name) {
            let (planes, within) = tyre(centre, size, width);
            Region::Half { planes, within: vec![within] }
        } else {
            Region::Wheel { radius: size + 3.0, half: width / 2.0 + 3.0 }
        };
        parts.insert(name.clone(), Part { centre, region, reach: size + width / 2.0 });
    }
    for (name, ball) in &spec.balls {
        let centre = ball.pivot.unwrap_or(ball.centre);
        let region = Region::Ball { centre: ball.centre, radius: ball.radius };
        parts.insert(name.clone(), Part { centre, region, reach: ball.radius + dist(centre, ball.centre) });
    }
    for (name, region) in &spec.boxes {
        let corners = region.boxes.iter().flat_map(|b| (0..8).map(move |k| [b[k >> 2 & 1], b[2 + (k >> 1 & 1)], b[4 + (k & 1)]]));
        let reach = corners.map(|corner| dist(region.centre, corner)).reduce(f64::max).ok_or_else(|| format!("{name}: no boxes"))?;
        parts.insert(name.clone(), Part { centre: region.centre, region: Region::Boxes(region.boxes.clone()), reach });
    }
    for (name, half) in &spec.halves {
        if half.planes.is_empty() {
            return Err(format!("{name}: a half needs a plane"));
        }
        let corners: Vec<[f64; 3]> = half.within.iter().flat_map(|b| (0..8).map(move |k| [b[k >> 2 & 1], b[2 + (k >> 1 & 1)], b[4 + (k & 1)]])).collect();
        let reach = corners.iter().map(|&c| dist(half.centre, c)).fold(0.0, f64::max);
        let region = Region::Half { planes: half.planes.clone(), within: half.within.clone() };
        // shortcut: an unbounded half's reach is unknown, so its bounding sphere is a guess; give it `within` for a tight one.
        parts.insert(name.clone(), Part { centre: half.centre, region, reach: if corners.is_empty() { 1000.0 } else { reach } });
    }
    let mut text = String::new();
    for (name, picks) in &spec.picks {
        let keys = picks.points.iter().map(|p| p.map(|c| hundredths(c, &mut text))).collect();
        let reach = picks.points.iter().map(|&p| dist(picks.centre, p)).fold(0.0, f64::max);
        parts.insert(name.clone(), Part { centre: picks.centre, region: Region::Points(keys), reach });
    }
    if let Some(lenses) = &spec.lenses {
        let count = lenses.at.len() as f64;
        let centre = [0, 1, 2].map(|k| lenses.at.iter().map(|p| p[k]).sum::<f64>() / count);
        let far = lenses.at.iter().map(|&p| dist(centre, p)).reduce(f64::max).ok_or("lenses need `at`")?;
        let reach = far + 1.2 * lenses.radius + lenses.depth.unwrap_or(lenses.radius);
        parts.insert(LENS.to_string(), Part { centre, region: Region::Never, reach });
    }
    if !spec.brake_lenses.is_empty() {
        let corners: Vec<[f64; 3]> = spec
            .brake_lenses
            .iter()
            .flat_map(|lamp| (0..8).map(move |k| [lamp.region[k >> 2 & 1], lamp.region[2 + (k >> 1 & 1)], lamp.region[4 + (k & 1)]]))
            .collect();
        let centre = [0, 1, 2].map(|k| corners.iter().map(|c| c[k]).sum::<f64>() / corners.len() as f64);
        let reach = corners.iter().map(|&c| dist(centre, c)).fold(0.0, f64::max);
        parts.insert(BRAKE_LENS.to_string(), Part { centre, region: Region::Never, reach });
    }
    Ok(parts)
}

/// `round(v, 2)` as Python spells it (exact decimal, ties to even), in hundredths.
fn hundredths(value: f64, text: &mut String) -> i64 {
    text.clear();
    let _ = write!(text, "{value:.2}");
    text.retain(|c| c != '.');
    text.parse().unwrap_or(0)
}

/// The mesh's connected pieces (their triangles), with the vertices welded at 2 decimals.
fn pieces(vertices: &[[f64; 3]], triangles: &[[usize; 3]]) -> Vec<Vec<usize>> {
    let mut weld: HashMap<[i64; 3], usize> = HashMap::new();
    let mut text = String::new();
    let canon: Vec<usize> = vertices
        .iter()
        .map(|v| {
            let key = v.map(|c| hundredths(c, &mut text));
            let next = weld.len();
            *weld.entry(key).or_insert(next)
        })
        .collect();
    let mut parent: Vec<usize> = (0..weld.len()).collect();
    fn find(parent: &mut [usize], mut a: usize) -> usize {
        while parent[a] != a {
            parent[a] = parent[parent[a]];
            a = parent[a];
        }
        a
    }
    for t in triangles {
        let root = find(&mut parent, canon[t[0]]);
        for &other in &t[1..] {
            let other = find(&mut parent, canon[other]);
            parent[other] = find(&mut parent, root);
        }
    }
    let mut pieces: IndexMap<usize, Vec<usize>> = IndexMap::new();
    for (index, t) in triangles.iter().enumerate() {
        pieces.entry(find(&mut parent, canon[t[0]])).or_default().push(index);
    }
    pieces.into_values().collect()
}

/// Part name -> triangle groups: the connected pieces of the mesh that lie wholly inside the first
/// part that holds them, and for a part in `split` also each other triangle wholly inside it.
fn part_triangles(vertices: &[[f64; 3]], triangles: &[[usize; 3]], parts: &[(&str, &Part)], split: &[String]) -> IndexMap<String, Vec<Vec<usize>>> {
    let split: Vec<(&str, &Part)> = split.iter().filter_map(|name| parts.iter().find(|(n, _)| n == name).copied()).collect();
    let mut found: IndexMap<String, Vec<Vec<usize>>> = IndexMap::new();
    // Painted parts, then sliced ones, take their triangles one by one; the pieces are what is left.
    let mut claimed = vec![false; triangles.len()];
    let mut text = String::new();
    for painted in [true, false] {
        for (name, part) in parts.iter().filter(|(_, part)| part.by_triangle() && matches!(part.region, Region::Points(_)) == painted) {
            let taken: Vec<usize> =
                (0..triangles.len()).filter(|&t| !claimed[t] && part.holds(triangles[t].map(|i| vertices[i]), &mut text)).collect();
            if !taken.is_empty() {
                taken.iter().for_each(|&t| claimed[t] = true);
                found.entry((*name).to_string()).or_default().push(taken);
            }
        }
    }
    let free: Vec<usize> = (0..triangles.len()).filter(|&t| !claimed[t]).collect();
    let rest: Vec<[usize; 3]> = free.iter().map(|&t| triangles[t]).collect();
    let parts: Vec<(&str, &Part)> = parts.iter().filter(|(_, part)| !part.by_triangle()).copied().collect();
    for piece in pieces(vertices, &rest) {
        let piece: Vec<usize> = piece.into_iter().map(|t| free[t]).collect();
        let holder = parts.iter().find(|(_, part)| piece.iter().all(|&t| triangles[t].iter().all(|&i| part.inside(vertices[i]))));
        if let Some((name, _)) = holder {
            found.entry((*name).to_string()).or_default().push(piece);
            continue;
        }
        let hits: Vec<(usize, Vec<&(&str, &Part)>)> = piece
            .iter()
            .map(|&t| (t, split.iter().filter(|(_, part)| triangles[t].iter().all(|&i| part.inside(vertices[i]))).collect()))
            .collect();
        // Only a piece that is mostly split parts (wheels fused to each other or to a plate) is split, so a
        // neighbour's stray triangle inside a part's margin stays put; where margins overlap the nearer centre wins.
        if 2 * hits.iter().filter(|(_, names)| !names.is_empty()).count() > piece.len() {
            for (t, names) in hits {
                let middle = [0, 1, 2].map(|k| (vertices[triangles[t][0]][k] + vertices[triangles[t][1]][k] + vertices[triangles[t][2]][k]) / 3.0);
                let nearest = names.into_iter().min_by(|a, b| dist(middle, a.1.centre).total_cmp(&dist(middle, b.1.centre)));
                if let Some((name, _)) = nearest {
                    found.entry((*name).to_string()).or_default().push(vec![t]);
                }
            }
        }
    }
    found
}

/// The triangles that are one of the lenses: facing forward (the normals' Y at least `facing`,
/// default 0.5), the middle within `radius` of a lamp's axis and every corner within 1.2 x that,
/// the middle no further than `depth` (default `radius`) behind the lens' face.
fn lens_triangles(vertices: &[[f64; 3]], normals: &[f64], triangles: &[[usize; 3]], lenses: &Lenses) -> Vec<usize> {
    let r = lenses.radius;
    let depth = lenses.depth.unwrap_or(r);
    let facing_min = lenses.facing.unwrap_or(0.5);
    let mut picked = Vec::new();
    for (index, t) in triangles.iter().enumerate() {
        let centre = [0, 1, 2].map(|k| (vertices[t[0]][k] + vertices[t[1]][k] + vertices[t[2]][k]) / 3.0);
        let facing = (normals[t[0]] + normals[t[1]] + normals[t[2]]) / 3.0;
        let hit = lenses.at.iter().any(|at| {
            let radial = |p: [f64; 3]| (p[0] - at[0]).hypot(p[2] - at[2]);
            facing >= facing_min
                && radial(centre) <= r
                && t.iter().all(|&i| radial(vertices[i]) <= 1.2 * r)
                && at[1] - depth <= centre[1]
                && centre[1] <= at[1] + r
        });
        if hit {
            picked.push(index);
        }
    }
    picked
}

/// The triangles that are a tail lamp's glass: facing back (the normals' Y at most `-BRAKE_FACING`),
/// wholly inside one lamp's box, the UV middle inside that lamp's rectangle.
fn brake_lens_triangles(vertices: &[[f64; 3]], normals: &[f64], uvs: &[[f64; 2]], triangles: &[[usize; 3]], lamps: &[BrakeLens]) -> Vec<usize> {
    let mut picked = Vec::new();
    for (index, t) in triangles.iter().enumerate() {
        if (normals[t[0]] + normals[t[1]] + normals[t[2]]) / 3.0 > -BRAKE_FACING {
            continue;
        }
        let [u, v] = [0, 1].map(|k| (uvs[t[0]][k] + uvs[t[1]][k] + uvs[t[2]][k]) / 3.0);
        let hit = lamps.iter().any(|lamp| {
            let [u0, u1, v0, v1] = lamp.uv;
            t.iter().all(|&i| in_boxes(&[lamp.region], vertices[i])) && u0 <= u && u <= u1 && v0 <= v && v <= v1
        });
        if hit {
            picked.push(index);
        }
    }
    picked
}

/// The spec's `mirror` and `round` on every shape of the baked model. A shape they change keeps
/// only the vertices its triangles use, as the chassis body is fitted to all of them.
fn repair(nif: &mut NifFile, spec: &Spec) {
    if spec.mirror.is_none() && spec.round.is_empty() && spec.drop_shapes.is_empty() {
        return;
    }
    let shapes: Vec<usize> = tree(nif).order.into_iter().filter(|&id| nif.blocks[id].type_name.ends_with("TriShape")).collect();
    for id in shapes {
        let block = &mut nif.blocks[id];
        let mut vertices = block.vertex_data().into_owned();
        let mut faces = triangles(block);
        let size = vertex_bytes(block, vertices.len(), faces.len());
        let before = faces.clone();
        if let Some(boxes) = spec.drop_shapes.get(name(block)) {
            let at: Vec<[f64; 3]> = vertices.iter().map(|vertex| position(vertex).unwrap_or_default()).collect();
            let kept = pieces(&at, &faces).into_iter().filter(|piece| !piece.iter().all(|&t| faces[t].iter().all(|&i| in_boxes(boxes, at[i]))));
            faces = kept.flatten().map(|t| faces[t]).collect();
        }
        if let Some(mirror) = &spec.mirror {
            let boxes = mirror.shape_boxes.get(name(block)).unwrap_or(&mirror.boxes);
            faces = mirrored(&mut vertices, &faces, mirror.plane, boxes);
        }
        for round in &spec.round {
            faces = rounded(&mut vertices, &faces, round);
        }
        if faces != before {
            let (used, faces) = compact(&faces);
            set_geometry(block, used.iter().map(|&i| vertices[i].clone()).collect(), &faces, size);
        }
    }
}

/// Every shape (or the half's own) cut along each half's planes where a triangle crosses one inside its
/// `within`; both sides stay, so the half takes its side by triangle.
fn split(nif: &mut NifFile, spec: &Spec) {
    let tyres: Vec<(Vec<[f64; 4]>, Vec<[f64; 6]>)> = spec
        .sliced
        .iter()
        .filter_map(|name| {
            let [size, width] = wheel_size(spec, name).ok()?;
            let (planes, within) = tyre(*spec.wheels.get(name)?, size, width);
            Some((planes, vec![within]))
        })
        .collect();
    let cuts: Vec<(Option<&String>, &Vec<[f64; 4]>, &Vec<[f64; 6]>)> =
        spec.halves.values().map(|half| (half.shape.as_ref(), &half.planes, &half.within)).chain(tyres.iter().map(|(planes, within)| (None, planes, within))).collect();
    if cuts.is_empty() {
        return;
    }
    let shapes: Vec<usize> = tree(nif).order.into_iter().filter(|&id| nif.blocks[id].type_name.ends_with("TriShape")).collect();
    for id in shapes {
        let block = &mut nif.blocks[id];
        let shape_name = name(block).to_string();
        let mut vertices = block.vertex_data().into_owned();
        let mut faces = triangles(block);
        let size = vertex_bytes(block, vertices.len(), faces.len());
        let mut changed = false;
        for &(_, planes, within) in cuts.iter().filter(|(shape, ..)| shape.is_none_or(|shape| *shape == shape_name)) {
            for &[nx, ny, nz, d] in planes {
                let side = move |p: [f64; 3]| nx * p[0] + ny * p[1] + nz * p[2] - d;
                let (crossing, mut kept): (Vec<[usize; 3]>, Vec<[usize; 3]>) = faces.iter().partition(|face| {
                    let at = face.map(|i| position(&vertices[i]).unwrap_or_default());
                    let s = at.map(side);
                    s.iter().any(|&v| v < -SLICE_EPS) && s.iter().any(|&v| v > SLICE_EPS) && touches(within, at)
                });
                if crossing.is_empty() {
                    continue;
                }
                kept.extend(clip(&mut vertices, &crossing, side));
                kept.extend(clip(&mut vertices, &crossing, |p| -side(p)));
                faces = kept;
                changed = true;
            }
        }
        if changed {
            let (used, faces) = compact(&faces);
            set_geometry(block, used.iter().map(|&i| vertices[i].clone()).collect(), &faces, size);
        }
    }
}

/// Whether a triangle's bounds meet one of `boxes` (none: anywhere).
fn touches(boxes: &[[f64; 6]], at: [[f64; 3]; 3]) -> bool {
    boxes.is_empty()
        || boxes.iter().any(|b| {
            (0..3).all(|k| {
                let (lo, hi) = (at.iter().map(|p| p[k]).fold(f64::INFINITY, f64::min), at.iter().map(|p| p[k]).fold(f64::NEG_INFINITY, f64::max));
                lo <= b[2 * k + 1] && hi >= b[2 * k]
            })
        })
}

fn mirrored(vertices: &mut Vec<NifValue>, faces: &[[usize; 3]], [x, z, roll]: [f64; 3], boxes: &[[f64; 6]]) -> Vec<[usize; 3]> {
    let (sin, cos) = roll.to_radians().sin_cos();
    let normal = [cos, 0.0, -sin];
    let side = move |p: [f64; 3]| (p[0] - x) * cos - (p[2] - z) * sin;
    let reflect = |p: [f64; 3]| [0, 1, 2].map(|k| p[k] - 2.0 * side(p) * normal[k]);
    let reflection = [0, 1, 2].map(|r| [0, 1, 2].map(|c| f64::from(u8::from(r == c)) - 2.0 * normal[r] * normal[c]));
    let points: Vec<[f64; 3]> = vertices.iter().map(|v| position(v).unwrap_or_default()).collect();
    let (mut kept, mut copied) = (Vec::new(), Vec::new());
    for piece in pieces(&points, faces) {
        let corners: Vec<usize> = piece.iter().flat_map(|&t| faces[t]).collect();
        let sides: Vec<f64> = corners.iter().map(|&i| side(points[i])).collect();
        let wrecked = |i: usize| in_boxes(boxes, points[i]);
        let intact = |i: usize| in_boxes(boxes, reflect(points[i]));
        let own: Vec<[usize; 3]> = piece.iter().map(|&t| faces[t]).collect();
        if sides.iter().all(|&s| s >= 0.0) && corners.iter().all(|&i| wrecked(i)) {
            continue;
        }
        if sides.iter().all(|&s| s <= 0.0) && corners.iter().all(|&i| intact(i)) {
            copied.extend_from_slice(&own);
            kept.extend(own);
        } else if sides.iter().any(|&s| s < 0.0) && sides.iter().any(|&s| s > 0.0) && corners.iter().all(|&i| wrecked(i) || intact(i)) {
            let half = clip(vertices, &own, side);
            copied.extend_from_slice(&half);
            kept.extend(half);
        } else {
            kept.extend(own);
        }
    }
    // A reflection turns the faces inside out: their winding is swapped back.
    kept.extend(transformed(vertices, &copied, reflection, [x, 0.0, z]).into_iter().map(|[a, b, c]| [a, c, b]));
    kept
}

fn rounded(vertices: &mut Vec<NifValue>, faces: &[[usize; 3]], round: &Round) -> Vec<[usize; 3]> {
    let unit = |v: [f64; 3]| {
        let length = v.iter().map(|c| c * c).sum::<f64>().sqrt();
        v.map(|c| c / length)
    };
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let axis = unit(round.axis.unwrap_or([1.0, 0.0, 0.0]));
    let up = unit([0, 1, 2].map(|k| f64::from(u8::from(k == 2)) - axis[2] * axis[k]));
    let hub = round.at;
    let from_hub = move |p: [f64; 3]| [0, 1, 2].map(|k| p[k] - hub[k]);
    let height = move |p: [f64; 3]| dot(from_hub(p), up);
    let inside = |p: [f64; 3]| {
        let q = from_hub(p);
        let along = dot(q, axis);
        along.abs() <= round.width / 2.0 && (dot(q, q) - along * along).max(0.0).sqrt() <= round.radius
    };
    // Half a turn about the axle: 2 a a^T - I.
    let turn = [0, 1, 2].map(|r| [0, 1, 2].map(|c| 2.0 * axis[r] * axis[c] - f64::from(u8::from(r == c))));
    let points: Vec<[f64; 3]> = vertices.iter().map(|v| position(v).unwrap_or_default()).collect();
    let (mut kept, mut halves) = (Vec::new(), Vec::new());
    for piece in pieces(&points, faces) {
        let own: Vec<[usize; 3]> = piece.iter().map(|&t| faces[t]).collect();
        let reach = |sign: f64| own.iter().flatten().map(|&i| sign * height(points[i])).fold(f64::NEG_INFINITY, f64::max);
        let (below, above) = (reach(-1.0), reach(1.0));
        if !own.iter().flatten().all(|&i| inside(points[i])) || (below - above).abs() <= 0.5 {
            kept.extend(own);
        } else if below < above {
            let half = clip(vertices, &own, move |p| -height(p));
            halves.extend(completed(vertices, half, axis, up, hub, round.radius));
        } else {
            let half = clip(vertices, &own, height);
            halves.extend(completed(vertices, half, axis, up.map(|c| -c), hub, round.radius));
        }
    }
    let turned = transformed(vertices, &halves, turn, hub);
    kept.extend(halves);
    kept.extend(turned);
    kept
}

/// A tyre's half (about `axis` through `hub`, its middle `toward` from it) carried on to the axle's
/// plane where it stops short: its last stretch, as wide as the gap, turned on by it. Without this, a
/// tyre that ends a band under its fender leaves a band open at each side once its half is turned.
fn completed(vertices: &mut Vec<NifValue>, half: Vec<[usize; 3]>, axis: [f64; 3], toward: [f64; 3], hub: [f64; 3], radius: f64) -> Vec<[usize; 3]> {
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let side = [axis[1] * toward[2] - axis[2] * toward[1], axis[2] * toward[0] - axis[0] * toward[2], axis[0] * toward[1] - axis[1] * toward[0]];
    let local = move |p: [f64; 3]| {
        let q = [0, 1, 2].map(|k| p[k] - hub[k]);
        (dot(q, toward), dot(q, side))
    };
    // The angle from `toward`, of the tread and sidewalls only (the hub's own points say nothing of its ends).
    let angles: Vec<f64> = half
        .iter()
        .flatten()
        .filter_map(|&i| position(&vertices[i]))
        .map(local)
        .filter(|(u, v)| u.hypot(*v) > radius / 2.0)
        .map(|(u, v)| v.atan2(u).to_degrees())
        .collect();
    let mut out = half.clone();
    for sign in [1.0, -1.0] {
        let gap = 90.0 - angles.iter().map(|a| sign * a).fold(f64::NEG_INFINITY, f64::max);
        if !(1.0..90.0).contains(&gap) {
            continue;
        }
        let (s, c) = (90.0 - 2.0 * gap).to_radians().sin_cos();
        let stretch = clip(vertices, &half, move |p| {
            let (u, v) = local(p);
            u * s - sign * v * c
        });
        out.extend(transformed(vertices, &stretch, rotation(axis, sign * gap), hub));
    }
    out
}

/// The part of each face where `side` is at most 0, in its winding; where an edge crosses, a vertex
/// is added (once per edge, so neighbours share it) with its attributes interpolated. A vertex within
/// a millionth of the plane counts as on it, so no sliver is cut off beside it.
fn clip(vertices: &mut Vec<NifValue>, faces: &[[usize; 3]], side: impl Fn([f64; 3]) -> f64) -> Vec<[usize; 3]> {
    let mut crossings: HashMap<(usize, usize), usize> = HashMap::new();
    let mut out = Vec::new();
    for face in faces {
        let s = face.map(|i| side(position(&vertices[i]).unwrap_or_default())).map(|s| if s.abs() < 1e-6 { 0.0 } else { s });
        let mut polygon = Vec::with_capacity(4);
        for k in 0..3 {
            let (a, b, sa, sb) = (face[k], face[(k + 1) % 3], s[k], s[(k + 1) % 3]);
            if sa <= 0.0 {
                polygon.push(a);
            }
            if (sa < 0.0 && sb > 0.0) || (sa > 0.0 && sb < 0.0) {
                let at = *crossings.entry((a.min(b), a.max(b))).or_insert_with(|| {
                    vertices.push(unit_frame(lerp(&vertices[a], &vertices[b], sa / (sa - sb))));
                    vertices.len() - 1
                });
                polygon.push(at);
            }
        }
        out.extend((2..polygon.len()).map(|k| [polygon[0], polygon[k - 1], polygon[k]]));
    }
    out
}

/// Copies of the vertices `faces` use, moved by `m` about `origin` (positions, normals, tangents and
/// bitangents alike), and the faces renumbered onto them.
fn transformed(vertices: &mut Vec<NifValue>, faces: &[[usize; 3]], m: [[f64; 3]; 3], origin: [f64; 3]) -> Vec<[usize; 3]> {
    let mut copies: HashMap<usize, usize> = HashMap::new();
    let mut out = Vec::with_capacity(faces.len());
    for face in faces {
        out.push(face.map(|i| {
            *copies.entry(i).or_insert_with(|| {
                vertices.push(rotated(&vertices[i], m, origin));
                vertices.len() - 1
            })
        }));
    }
    out
}

fn rotated(vertex: &NifValue, m: [[f64; 3]; 3], origin: [f64; 3]) -> NifValue {
    let apply = |v: [f64; 3]| m.map(|row| row[0] * v[0] + row[1] * v[1] + row[2] * v[2]);
    let mut copy = vertex.clone();
    if let NifValue::Struct(fields) = &mut copy {
        if let Some(p) = vec3(fields.get("Vertex")) {
            let moved = apply([0, 1, 2].map(|k| p[k] - origin[k]));
            fields.insert("Vertex".to_string(), xyz([0, 1, 2].map(|k| moved[k] + origin[k])));
        }
        for key in ["Normal", "Tangent"] {
            if let Some(v) = vec3(fields.get(key)) {
                fields.insert(key.to_string(), xyz(apply(v)));
            }
        }
        if let Some(b) = bitangent(fields) {
            for (key, value) in BITANGENT.iter().zip(apply(b)) {
                fields.insert(key.to_string(), NifValue::Float(value));
            }
        }
    }
    copy
}

fn rotation(axis: [f64; 3], degrees: f64) -> [[f64; 3]; 3] {
    let length = axis.iter().map(|c| c * c).sum::<f64>().sqrt();
    let [x, y, z] = axis.map(|c| c / length);
    let (s, c) = degrees.to_radians().sin_cos();
    let t = 1.0 - c;
    [[c + t * x * x, t * x * y - s * z, t * x * z + s * y], [t * x * y + s * z, c + t * y * y, t * y * z - s * x], [t * x * z - s * y, t * y * z + s * x, c + t * z * z]]
}

const BITANGENT: [&str; 3] = ["Bitangent X", "Bitangent Y", "Bitangent Z"];

fn bitangent(fields: &IndexMap<String, NifValue>) -> Option<[f64; 3]> {
    let [x, y, z] = BITANGENT.map(|key| value_f64(fields.get(key)));
    Some([x?, y?, z?])
}

/// `a` to `b` by `t`, field by field; what cannot be blended (bytes, flags) is the nearer end's.
fn lerp(a: &NifValue, b: &NifValue, t: f64) -> NifValue {
    match (a, b) {
        (NifValue::Float(x), NifValue::Float(y)) => NifValue::Float(x + (y - x) * t),
        (NifValue::Vec3(x), NifValue::Vec3(y)) => NifValue::Vec3([0, 1, 2].map(|k| x[k] + (y[k] - x[k]) * t as f32)),
        (NifValue::Struct(x), NifValue::Struct(y)) => {
            NifValue::Struct(x.iter().map(|(key, v)| (key.clone(), y.get(key).map_or_else(|| v.clone(), |w| lerp(v, w, t)))).collect())
        }
        _ if t < 0.5 => a.clone(),
        _ => b.clone(),
    }
}

fn unit_frame(mut vertex: NifValue) -> NifValue {
    let unit = |v: [f64; 3]| {
        let length = v.iter().map(|c| c * c).sum::<f64>().sqrt();
        if length > 1e-9 { v.map(|c| c / length) } else { v }
    };
    if let NifValue::Struct(fields) = &mut vertex {
        for key in ["Normal", "Tangent"] {
            if let Some(v) = vec3(fields.get(key)) {
                fields.insert(key.to_string(), xyz(unit(v)));
            }
        }
        if let Some(b) = bitangent(fields) {
            for (key, value) in BITANGENT.iter().zip(unit(b)) {
                fields.insert(key.to_string(), NifValue::Float(value));
            }
        }
    }
    vertex
}

struct Link {
    shape: String,
    centre: [f64; 3],
    data: Vec<NifValue>,
    faces: Vec<[usize; 3]>,
    vertex_bytes: usize,
    reach: f64,
}

/// Moves each part's triangles out of the fused shapes into a shape of its own under the part's node, deletes the
/// dropped pieces and lays each chain's link round its loop. A shape the cut empties goes.
fn cut_parts(
    nif: &mut NifFile,
    baked: &NifFile,
    spec: &Spec,
    parts: &IndexMap<String, Part>,
    nodes: &HashMap<String, (usize, [f64; 3])>,
    top: (usize, [f64; 3]),
) -> Result<Vec<(String, usize)>, String> {
    let baked_ids = name_ids(baked);
    let only = shape_limits(spec);
    let drop = Part { centre: [0.0; 3], region: Region::Boxes(spec.drop.clone()), reach: 0.0 };
    let listed = tree(nif);
    // Only lit shapes: glass over a lamp (an effect shader) has no emit.
    let fused: Vec<(usize, bool)> = listed
        .order
        .iter()
        .filter(|&&id| nif.blocks[id].type_name.ends_with("TriShape"))
        .map(|&id| (id, listed.children[id].iter().any(|&c| nif.blocks[c].type_name == "BSLightingShaderProperty")))
        .collect();
    let (mut commands, mut cut, mut emptied, mut report) = (0usize, HashSet::new(), HashSet::new(), Vec::new());
    let mut links: IndexMap<&str, Link> = IndexMap::new();
    for (shape, lit) in fused {
        let shape_name = name(&nif.blocks[shape]).to_string();
        let vertex_data = nif.blocks[shape].vertex_data().into_owned();
        let triangles = triangles(&nif.blocks[shape]);
        let vertex_bytes = vertex_bytes(&nif.blocks[shape], vertex_data.len(), triangles.len());
        let vertices = positions(&vertex_data, &shape_name)?;
        let Taken { wheels, mut dropped, glass_data, glass_at } =
            take(spec, parts, &only, &drop, &shape_name, lit, &vertex_data, &vertices, &triangles)?;
        for (name, chain) in &spec.chains {
            let held = Part { centre: [0.0; 3], region: Region::Boxes(vec![chain.link]), reach: 0.0 };
            let mut piece: Vec<usize> =
                part_triangles(&vertices, &triangles, &[(name, &held)], &[]).swap_remove(name.as_str()).unwrap_or_default().into_iter().flatten().collect();
            if piece.is_empty() {
                continue;
            }
            if links.contains_key(name.as_str()) {
                return Err(format!("{name}: links in more than one shape"));
            }
            // A solid belt's plate joins the link, which is centred on the plate (pin to pin on its loop); the belt it is
            // cut from goes.
            let mut plate = Vec::new();
            if let Some(belt) = chain.belt {
                let gone: HashSet<usize> = dropped.iter().flatten().copied().collect();
                plate = (0..triangles.len())
                    .filter(|t| !gone.contains(t) && triangles[*t].iter().all(|&i| in_boxes(&[belt], vertices[i])))
                    .collect();
                if plate.is_empty() {
                    return Err(format!("{name}: no belt in its box"));
                }
                let on_plate: HashSet<usize> = plate.iter().copied().collect();
                dropped.extend(pieces(&vertices, &triangles).into_iter().filter(|group| group.iter().any(|t| on_plate.contains(t))));
                piece.extend(&plate);
            }
            let kept: Vec<[usize; 3]> = piece.iter().map(|&t| triangles[t]).collect();
            let (used, faces) = compact(&kept);
            let middle: BTreeSet<usize> = (if plate.is_empty() { &piece } else { &plate }).iter().flat_map(|&t| triangles[t]).collect();
            let centre = [0, 1, 2].map(|k| middle.iter().map(|&i| vertices[i][k]).sum::<f64>() / middle.len() as f64);
            let data = used.iter().map(|&i| moved(&vertex_data[i], [0, 1, 2].map(|k| vertices[i][k] - centre[k]), None)).collect();
            let reach = used.iter().map(|&i| dist(vertices[i], centre)).fold(0.0, f64::max);
            links.insert(name, Link { shape: shape_name.clone(), centre, data, faces, vertex_bytes, reach });
        }
        // A wheel the source lacks shows its copy all the same.
        let mut lacking: Vec<&String> =
            spec.wheel_copies.iter().filter(|(name, shown)| !wheels.contains_key(*name) && wheels.contains_key(*shown)).map(|(name, _)| name).collect();
        lacking.sort();
        for name in wheels.keys().chain(lacking) {
            // A part that shows another's mesh still loses its own triangles from the body. In a shape that
            // does not hold that mesh the copy comes from the shape that does.
            let shown = spec.wheel_copies.get(name).unwrap_or(name);
            let Some(groups) = wheels.get(shown) else { continue };
            let kept: Vec<[usize; 3]> = groups.iter().flatten().map(|&t| triangles[t]).collect();
            let (used, faces) = compact(&kept);
            let from = *baked_ids.get(&shape_name).ok_or_else(|| format!("{shape_name} is not in the baked model"))?;
            // A copy of the whole shape brings its shader and texture set along; its geometry is replaced below.
            let clone = copy_blocks(baked, &[from], nif, Some(nodes[name].0))[&from];
            let part = &parts[shown.as_str()];
            let tilt = spec.tilt.get(name).map(|degrees| {
                let radians = (-degrees).to_radians();
                (radians.cos(), radians.sin())
            });
            let turn = spec.turns.get(name).map(|turn| rotation(turn.axis, turn.deg));
            let (source, at) = if name == LENS || name == BRAKE_LENS { (&glass_data, &glass_at) } else { (&vertex_data, &vertices) };
            let data = used
                .iter()
                .map(|&i| moved(&source[i], [0, 1, 2].map(|k| at[i][k] - part.centre[k]), tilt))
                .map(|vertex| match turn {
                    Some(m) => rotated(&vertex, m, [0.0; 3]),
                    None => vertex,
                })
                .collect();
            let block = &mut nif.blocks[clone];
            block.set_field("Name", NifValue::String(format!("{name}:{commands}")));
            set_geometry(block, data, &faces, vertex_bytes);
            block.set_field(
                "Bounding Sphere",
                NifValue::Struct(IndexMap::from([
                    ("Center".to_string(), xyz([0.0; 3])),
                    ("Radius".to_string(), NifValue::Float(part.reach)),
                ])),
            );
            commands += 1;
            cut.insert(name.clone());
            report.push((name.clone(), faces.len()));
        }
        if !wheels.is_empty() || !dropped.is_empty() {
            // The vertices go with the triangles: the chassis body is fitted to every vertex a shape has.
            let gone: HashSet<usize> = wheels.values().chain([&dropped]).flatten().flatten().copied().collect();
            submesh(&mut nif.blocks[shape], |index, _| !gone.contains(&index));
            commands += 1;
            if gone.len() == triangles.len() {
                emptied.insert(shape_name);
            }
        }
    }
    let missing: Vec<&String> = parts.keys().filter(|name| !cut.contains(*name)).collect();
    if !missing.is_empty() {
        return Err(format!("nothing to cut for {missing:?}"));
    }
    let linkless: Vec<&String> = spec.chains.keys().filter(|name| !links.contains_key(name.as_str())).collect();
    if !linkless.is_empty() {
        return Err(format!("no link for {linkless:?}"));
    }
    for (name, chain) in &spec.chains {
        let link = &links[name.as_str()];
        let from = *baked_ids.get(&link.shape).ok_or_else(|| format!("{} is not in the baked model", link.shape))?;
        let pulleys: Vec<[f64; 3]> = chain.pulleys.iter().map(Pulley::yzr).collect();
        if pulleys.len() < 2 || chain.count == 0 {
            return Err(format!("{name}: a chain needs two pulleys and one link or more"));
        }
        let spacing = loop_length(&pulleys) / chain.count as f64;
        for k in 0..chain.count {
            let (y, z, angle) = link_place(&pulleys, k as f64 * spacing, spacing, chain.hinged);
            let (s, c) = angle.sin_cos();
            let (node, _) = add_node(nif, &format!("{name}{k:02}"), [chain.x.unwrap_or(link.centre[0]), y, z], top);
            nif.blocks[node].set_field("Rotation", NifValue::Matrix33([[1.0, 0.0, 0.0], [0.0, c as f32, -s as f32], [0.0, s as f32, c as f32]]));
            let clone = copy_blocks(baked, &[from], nif, Some(node))[&from];
            let block = &mut nif.blocks[clone];
            block.set_field("Name", NifValue::String(format!("{name}{k:02}:link")));
            set_geometry(block, link.data.clone(), &link.faces, link.vertex_bytes);
            block.set_field(
                "Bounding Sphere",
                NifValue::Struct(IndexMap::from([("Center".to_string(), xyz([0.0; 3])), ("Radius".to_string(), NifValue::Float(link.reach))])),
            );
        }
        report.push((name.clone(), link.faces.len()));
    }
    let listed = tree(nif);
    let mut doomed = Vec::new();
    for &id in &listed.order {
        if emptied.contains(name(&nif.blocks[id])) {
            listed.subtree(id, &mut doomed);
        }
    }
    remove(nif, &doomed);
    Ok(report)
}

/// What the cut takes out of one shape: each part's triangle groups, the dropped pieces, and the
/// vertices with the turned parts turned back, where the lamps' glass is found.
struct Taken {
    wheels: IndexMap<String, Vec<Vec<usize>>>,
    dropped: Vec<Vec<usize>>,
    glass_data: Vec<NifValue>,
    glass_at: Vec<[f64; 3]>,
}

#[allow(clippy::too_many_arguments)]
fn take(
    spec: &Spec,
    parts: &IndexMap<String, Part>,
    only: &HashMap<&str, &str>,
    drop: &Part,
    shape_name: &str,
    lit: bool,
    vertex_data: &[NifValue],
    vertices: &[[f64; 3]],
    triangles: &[[usize; 3]],
) -> Result<Taken, String> {
    let local: Vec<(&str, &Part)> = parts
        .iter()
        .filter(|(name, _)| only.get(name.as_str()).is_none_or(|holder| *holder == shape_name))
        .map(|(name, part)| (name.as_str(), part))
        .collect();
    let mut wheels = part_triangles(vertices, triangles, &local, &spec.split);
    let mut glass: Vec<(&str, Vec<usize>)> = Vec::new();
    let (mut glass_data, mut glass_at) = (Vec::new(), Vec::new());
    if lit && (spec.lenses.is_some() || !spec.brake_lenses.is_empty()) {
        glass_data = vertex_data.to_vec();
        for (name, groups) in &wheels {
            if let Some(turn) = spec.turns.get(name) {
                let m = rotation(turn.axis, turn.deg);
                for &i in groups.iter().flatten().flat_map(|&t| &triangles[t]) {
                    glass_data[i] = rotated(&vertex_data[i], m, parts[name].centre);
                }
            }
        }
        glass_at = positions(&glass_data, shape_name)?;
        let normals: Vec<f64> = glass_data.iter().map(normal_y).collect();
        if let Some(lenses) = &spec.lenses {
            glass.push((LENS, lens_triangles(&glass_at, &normals, triangles, lenses)));
        }
        if !spec.brake_lenses.is_empty() {
            let uvs: Vec<[f64; 2]> = glass_data.iter().map(uv).collect();
            glass.push((BRAKE_LENS, brake_lens_triangles(&glass_at, &normals, &uvs, triangles, &spec.brake_lenses)));
        }
    }
    for (part, picked) in glass {
        let lens: BTreeSet<usize> = picked.into_iter().collect();
        if lens.is_empty() {
            continue;
        }
        // The glass leaves whatever part held it (a fork, or the headlamp's lens when the brake lens
        // overlaps it) and goes with its own part.
        wheels = wheels
            .into_iter()
            .filter_map(|(name, groups)| {
                let kept: Vec<Vec<usize>> = groups
                    .into_iter()
                    .filter(|group| group.iter().any(|t| !lens.contains(t)))
                    .map(|group| group.into_iter().filter(|t| !lens.contains(t)).collect())
                    .collect();
                (!kept.is_empty()).then_some((name, kept))
            })
            .collect();
        wheels.insert(part.to_string(), vec![lens.into_iter().collect()]);
    }
    let mut dropped = part_triangles(vertices, triangles, &[("drop", drop)], &[]).swap_remove("drop").unwrap_or_default();
    if !spec.drop_held.is_empty() {
        let held = Part { centre: [0.0; 3], region: Region::Boxes(spec.drop_held.clone()), reach: 0.0 };
        let held = part_triangles(vertices, triangles, &[("drop", &held)], &[]).swap_remove("drop").unwrap_or_default();
        let gone: HashSet<usize> = held.iter().flatten().copied().collect();
        dropped.extend(held);
        wheels = wheels
            .into_iter()
            .filter_map(|(name, groups)| {
                let kept: Vec<Vec<usize>> = groups
                    .into_iter()
                    .map(|group| group.into_iter().filter(|t| !gone.contains(t)).collect::<Vec<_>>())
                    .filter(|group| !group.is_empty())
                    .collect();
                (!kept.is_empty()).then_some((name, kept))
            })
            .collect();
    }
    Ok(Taken { wheels, dropped, glass_data, glass_at })
}

/// The outward normal of the belt's straight from pulley a to pulley b (y, z, r): it touches both outside.
fn belt_normal(a: [f64; 3], b: [f64; 3]) -> [f64; 2] {
    let d = (b[0] - a[0]).hypot(b[1] - a[1]);
    let (uy, uz) = ((b[0] - a[0]) / d, (b[1] - a[1]) / d);
    let sn = (a[2] - b[2]) / d;
    let cs = (1.0 - sn * sn).max(0.0).sqrt();
    [-cs * uz + sn * uy, cs * uy + sn * uz]
}

/// The belt's turn round pulley i (radians, clockwise from the normal coming in to the one going out): negative
/// where the pulley is above the line between its neighbours, which the belt passes in a kink just below it.
fn turn_at(w: &[[f64; 3]], i: usize) -> f64 {
    let n = w.len();
    let [ny, nz] = belt_normal(w[(i + n - 1) % n], w[i]);
    let [oy, oz] = belt_normal(w[i], w[(i + 1) % n]);
    let turn = nz.atan2(ny) - oz.atan2(oy);
    turn - std::f64::consts::TAU * ((turn + std::f64::consts::FRAC_PI_2) / std::f64::consts::TAU).floor()
}

/// Where the belt's straight on `normal` meets pulley i: on it, or at the kink where the straights
/// either side cross.
fn meets(w: &[[f64; 3]], i: usize, normal: [f64; 2]) -> [f64; 2] {
    let n = w.len();
    let [y, z, r] = w[i];
    if turn_at(w, i) >= 0.0 {
        return [y + r * normal[0], z + r * normal[1]];
    }
    let a = belt_normal(w[(i + n - 1) % n], w[i]);
    let b = belt_normal(w[i], w[(i + 1) % n]);
    let k = r / (1.0 + a[0] * b[0] + a[1] * b[1]);
    [y + k * (a[0] + b[0]), z + k * (a[1] + b[1])]
}

/// Per pulley: the straight onto it from the one before (start, end) and the arc round it (the
/// normal's angle coming in, the turn).
fn legs(w: &[[f64; 3]]) -> Vec<([f64; 2], [f64; 2], f64, f64)> {
    let n = w.len();
    (0..n)
        .map(|i| {
            let normal = belt_normal(w[(i + n - 1) % n], w[i]);
            (meets(w, (i + n - 1) % n, normal), meets(w, i, normal), normal[1].atan2(normal[0]), turn_at(w, i).max(0.0))
        })
        .collect()
}

/// The belt's length round `pulleys` (y, z, r from the front, as [`Chain`] takes them).
pub fn loop_length(w: &[[f64; 3]]) -> f64 {
    legs(w).iter().zip(w).map(|((start, end, _, turn), p)| (end[0] - start[0]).hypot(end[1] - start[1]) + p[2] * turn).sum()
}

/// Where a link sits `s` units round its loop (y, z) and its turn about X from lying on the ground run: from the
/// rear of the top run, the way the tread runs driving forward.
fn loop_point(w: &[[f64; 3]], s: f64) -> (f64, f64, f64) {
    let mut s = s.rem_euclid(loop_length(w));
    let legs = legs(w);
    for (k, ((start, end, phi, turn), p)) in legs.iter().zip(w).enumerate() {
        let [y, z, r] = *p;
        let straight = (end[0] - start[0]).hypot(end[1] - start[1]);
        if s < straight {
            let (ty, tz) = ((end[0] - start[0]) / straight, (end[1] - start[1]) / straight);
            return (start[0] + ty * s, start[1] + tz * s, (-tz).atan2(-ty));
        }
        s -= straight;
        if s < r * turn || k + 1 == w.len() {
            let a = phi - (s / r).min(*turn);
            return (y + r * a.cos(), z + r * a.sin(), a.cos().atan2(-a.sin()));
        }
        s -= r * turn;
    }
    unreachable!("a loop has pulleys")
}

/// A link's place round its loop at rest: on it (OnLoop), or hinged, straight between its pins.
fn link_place(w: &[[f64; 3]], s: f64, spacing: f64, hinged: bool) -> (f64, f64, f64) {
    if !hinged {
        return loop_point(w, s);
    }
    let ((ay, az, _), (by, bz, _)) = (loop_point(w, s), loop_point(w, s + spacing));
    ((ay + by) / 2.0, (az + bz) / 2.0, (az - bz).atan2(ay - by))
}

/// `vertex` moved to `position` (the part's frame), turned back about X by the part's tilt.
fn moved(vertex: &NifValue, position: [f64; 3], tilt: Option<(f64, f64)>) -> NifValue {
    let NifValue::Struct(fields) = vertex else { return vertex.clone() };
    let mut fields = fields.clone();
    let turned = |[x, y, z]: [f64; 3]| match tilt {
        Some((c, s)) => [x, c * y - s * z, s * y + c * z],
        None => [x, y, z],
    };
    fields.insert("Vertex".to_string(), xyz(turned(position)));
    if let Some((c, s)) = tilt {
        for key in ["Normal", "Tangent"] {
            if let Some(v) = vec3(fields.get(key)) {
                fields.insert(key.to_string(), xyz(turned(v)));
            }
        }
        if let (Some(NifValue::Float(y)), Some(NifValue::Float(z))) = (fields.get("Bitangent Y").cloned(), fields.get("Bitangent Z").cloned()) {
            fields.insert("Bitangent Y".to_string(), NifValue::Float(c * y - s * z));
            fields.insert("Bitangent Z".to_string(), NifValue::Float(s * y + c * z));
        }
    }
    NifValue::Struct(fields)
}

/// Fits the chassis body to the hull shapes, between `hull_floor` and `hull_ceiling` and ahead of `hull_back` when any is set.
fn collide(nif: &mut NifFile, spec: &Spec) -> Result<(), String> {
    let hull = hull_ids(&name_ids(nif), spec)?;
    let mut fitted = hull.clone();
    let mut whole = Vec::new();
    if spec.hull_floor.is_some() || spec.hull_ceiling.is_some() || spec.hull_back.is_some() {
        let (floor, ceiling) = (spec.hull_floor.unwrap_or(f64::NEG_INFINITY), spec.hull_ceiling.unwrap_or(f64::INFINITY));
        let back = spec.hull_back.unwrap_or(f64::NEG_INFINITY);
        for (name, &id) in spec.hull.iter().zip(&hull) {
            // The fit reads the shapes as they are, so they are cut down to what is between the floor and the
            // ceiling for it; a shape with nothing there is left out of it.
            let block = &mut nif.blocks[id];
            let points: Vec<[f64; 3]> = block.vertex_data().iter().map(|v| position(v).unwrap_or([f64::NAN; 3])).collect();
            let within = |_: usize, t: [usize; 3]| t.iter().all(|&i| floor <= points[i][2] && points[i][2] <= ceiling && points[i][1] >= back);
            if !triangles(block).into_iter().any(|t| within(0, t)) {
                if let Some(at) = fitted.iter().position(|&f| f == id) {
                    fitted.remove(at);
                }
                continue;
            }
            whole.push((name, GEOMETRY.map(|key| block.get_field(key).cloned())));
            submesh(block, within);
        }
    }
    // ANIMSTATIC makes the generator write a keyframed body with a motion; the plugin gives it its mass.
    let params = CollisionParams {
        shape_type: ShapeType::ConvexFit,
        // None (the CLI's empty `--source-blocks`) fits every shape under the root.
        source_block_ids: (!fitted.is_empty()).then_some(fitted),
        layer: "ANIMSTATIC",
        profile: mk_core::game_profiles::detect_game(i64::from(nif.header.bs_version)),
        hull_mass: true,
        ..CollisionParams::default()
    };
    let fitted = generate_collision(nif, 0, &params);
    if !fitted.success {
        return Err(format!("collision: {}", fitted.description));
    }
    // Replacing the collision renumbered the blocks.
    let ids = name_ids(nif);
    for (name, fields) in whole {
        let block = &mut nif.blocks[ids[name.as_str()]];
        for (key, value) in GEOMETRY.iter().zip(fields) {
            if let Some(value) = value {
                block.set_field(key, value);
            }
        }
    }
    Ok(())
}

/// Gives `part`'s node (at `at`) a body of its own, beside the chassis' in the root's physics system.
fn solidify(nif: &mut NifFile, part: &str, at: [f64; 3], boxes: &[[f64; 6]]) -> Result<(), String> {
    let node = name_ids(nif)[part];
    box_bodies(nif, node, part, at, boxes)
}

/// A keyframed body on `node`, one convex piece a box.
fn box_bodies(nif: &mut NifFile, node: usize, part: &str, at: [f64; 3], boxes: &[[f64; 6]]) -> Result<(), String> {
    let label = format!("{part}:solid");
    // The generator fits one hull a source shape, so each box is a loose shape for the fit, in the node's frame.
    let shapes = boxes.iter().map(|region| {
        let corners = solid_corners(region, at).map(|corner| NifValue::Struct(IndexMap::from([("Vertex".to_string(), xyz(corner))])));
        let fields = [("Name", NifValue::String(label.clone())), ("Vertex Data", NifValue::Array(corners.to_vec()))];
        nif.add_block("BSTriShape", Some(fields.map(|(key, value)| (key.to_string(), value)).into()))
    });
    let shapes = shapes.collect();
    let params = CollisionParams {
        shape_type: ShapeType::ConvexHull,
        source_block_ids: Some(shapes),
        layer: "ANIMSTATIC",
        profile: mk_core::game_profiles::detect_game(i64::from(nif.header.bs_version)),
        // This call re-bakes the chassis too.
        hull_mass: true,
        ..CollisionParams::default()
    };
    let fitted = generate_collision(nif, node, &params);
    if !fitted.success {
        return Err(format!("solids: {part}: {}", fitted.description));
    }
    let doomed: Vec<usize> = (0..nif.blocks.len()).filter(|&id| name(&nif.blocks[id]) == label).collect();
    remove(nif, &doomed);
    Ok(())
}

/// A solid box's corners under its part's node (at `centre`), pulled in by the convex radius so the body's surface is
/// the box; a side too thin for that keeps a unit about its middle (so it comes out 8 thick).
fn solid_corners(region: &[f64; 6], centre: [f64; 3]) -> [[f64; 3]; 8] {
    let spans = [0, 1, 2].map(|k| {
        let (lo, hi) = (region[2 * k], region[2 * k + 1]);
        let (lo, hi) = if hi - lo > 2.0 * CONVEX_RADIUS + 1.0 {
            (lo + CONVEX_RADIUS, hi - CONVEX_RADIUS)
        } else {
            ((lo + hi) / 2.0 - 0.5, (lo + hi) / 2.0 + 0.5)
        };
        [lo - centre[k], hi - centre[k]]
    });
    std::array::from_fn(|i| [spans[0][i >> 2 & 1], spans[1][i >> 1 & 1], spans[2][i & 1]])
}

/// Turns every shape by `yaw` about +Z (a shape off the root's origin turns its offset with the model), scales it
/// by `scale` about the origin and moves it by `shift` and `raise` (in scaled units).
fn turn(nif: &mut NifFile, spec: &Spec) -> Result<(), String> {
    let k = spec.scale.unwrap_or(1.0);
    let [sin, cos] = yaw_sin_cos(spec.yaw);
    let rotation = [[cos, -sin, 0.0], [sin, cos, 0.0], [0.0, 0.0, 1.0]].map(|row| row.map(|v| v as f32));
    for id in tree(nif).order {
        let block = &mut nif.blocks[id];
        if !block.type_name.ends_with("TriShape") {
            continue;
        }
        let [x, y, z] = vec3(block.get_field("Translation")).ok_or_else(|| format!("{}: no translation", name(block)))?;
        block.set_field("Rotation", NifValue::Matrix33(rotation));
        let [dx, dy] = spec.shift;
        block.set_field("Translation", xyz([k * (cos * x - sin * y) + dx, k * (sin * x + cos * y) + dy, k * z + spec.raise]));
        if k != 1.0 {
            let own = value_f64(block.get_field("Scale")).unwrap_or(1.0);
            block.set_field("Scale", NifValue::Float(k * own));
        }
    }
    Ok(())
}

fn yaw_sin_cos(yaw: f64) -> [f64; 2] {
    // Python's float(round(...)) for whole quarter turns, and a plain 0.0 rather than -0.0; other
    // angles (a cab parked 6 degrees across its trailer) take the general path.
    let quarter = yaw % 90.0 == 0.0;
    [yaw.to_radians().sin(), yaw.to_radians().cos()].map(|v| if quarter { v.round_ties_even() + 0.0 } else { v })
}

fn level(nif: &mut NifFile, spec: &Spec) -> Result<(), String> {
    bake(nif);
    let [sin, cos] = yaw_sin_cos(spec.yaw);
    let m = rotation([sin, cos, 0.0], spec.roll);
    for id in tree(nif).order {
        let block = &mut nif.blocks[id];
        if !block.type_name.ends_with("TriShape") {
            continue;
        }
        let t = vec3(block.get_field("Translation")).ok_or_else(|| format!("{}: no translation", name(block)))?;
        block.set_field("Translation", xyz(m.map(|row| row[0] * t[0] + row[1] * t[1] + row[2] * t[2])));
        block.set_field("Rotation", NifValue::Matrix33(m.map(|row| row.map(|v| v as f32))));
    }
    Ok(())
}

/// The blocks under the root that move what hangs under them (turned or scaled nodes) or shapes turned or scaled.
/// `turn` keeps only each shape's own translation, so a model with any is baked first.
fn moved_under_a_node(nif: &NifFile) -> Vec<usize> {
    let listed = tree(nif);
    let near = |a: f64, b: f64| (a - b).abs() < 1e-6;
    let still_rotation = |value: Option<&NifValue>| match value {
        Some(NifValue::Matrix33(m)) => (0..3).all(|r| (0..3).all(|c| near(f64::from(m[r][c]), f64::from(u8::from(r == c))))),
        Some(NifValue::Struct(m)) => (1..=3).all(|r| (1..=3).all(|c| value_f64(m.get(&format!("m{r}{c}"))).is_none_or(|v| near(v, f64::from(u8::from(r == c)))))),
        _ => true,
    };
    let moves = |block: &NifBlock| {
        let node = block.get_field("Children").is_some();
        !((!node || vec3(block.get_field("Translation")).is_none_or(|t| t.iter().all(|&c| near(c, 0.0))))
            && value_f64(block.get_field("Scale")).is_none_or(|s| near(s, 1.0))
            && still_rotation(block.get_field("Rotation")))
    };
    listed.order.iter().copied().filter(|id| !listed.roots.contains(id) && moves(&nif.blocks[*id])).collect()
}

/// Moves every node's transform into the shapes under it. The bake passes over a block with a
/// collision object of its own, so one still moved after it loses that object and is baked: its body
/// is the static's, not the cut's.
fn bake(nif: &mut NifFile) {
    if moved_under_a_node(nif).is_empty() {
        return;
    }
    crate::processors::apply_transforms(nif, &json!({}));
    let listed = tree(nif);
    let mut doomed = Vec::new();
    for id in moved_under_a_node(nif) {
        if let Some(&NifValue::Ref(collision)) = nif.blocks[id].get_field("Collision Object")
            && let Ok(collision) = usize::try_from(collision)
        {
            listed.subtree(collision, &mut doomed);
        }
    }
    if !doomed.is_empty() {
        remove(nif, &doomed);
        crate::processors::apply_transforms(nif, &json!({}));
    }
}

/// The cut finds a shape by its name (a part's copy takes its shader from it; an emptied shape goes by it), and ""
/// names texture sets and collision objects too, so a model whose shapes have no names would get those under its
/// parts' nodes.
fn named(nif: &NifFile) -> Result<(), String> {
    let unnamed = tree(nif).order.into_iter().filter(|&id| nif.blocks[id].type_name.ends_with("TriShape") && name(&nif.blocks[id]).is_empty()).count();
    if unnamed == 0 { Ok(()) } else { Err(format!("{unnamed} shape(s) have no name: the cut finds shapes by name, so name each one")) }
}

fn remove_named(nif: &mut NifFile, spec: &Spec) {
    let listed = tree(nif);
    let mut doomed = Vec::new();
    for &root in &listed.roots {
        mark_removed(nif, &listed, root, false, &spec.remove, &mut doomed);
    }
    remove(nif, &doomed);
}

fn mark_removed(nif: &NifFile, listed: &Tree, id: usize, hit: bool, remove: &[String], doomed: &mut Vec<usize>) {
    let block = &nif.blocks[id];
    let hit = hit || remove.iter().any(|r| r == name(block) || *r == block.type_name);
    if hit {
        doomed.push(id);
    }
    let scene = |block: &NifBlock| SCHEMA.is_subtype_of(&block.type_name, "NiAVObject");
    for &child in &listed.children[id] {
        // A controller's targets are listed under it but hang under nodes: they go only with those.
        let target = !scene(block) && scene(&nif.blocks[child]);
        mark_removed(nif, listed, child, hit && !target, remove, doomed);
    }
}

/// A skinned source is cut rigid: a part cut onto a node of its own would still be drawn where its bone holds it.
/// shortcut: the vertices stay as they lie (the bind pose, as measure_model.py reads them), not where the bones hold
/// them; apply the bones' transforms if a source's shapes ever rest apart from their bind pose.
fn unskin(nif: &mut NifFile) -> Result<(), String> {
    let mut skins = Vec::new();
    for block in &mut nif.blocks {
        let Some(&NifValue::Ref(skin)) = block.get_field("Skin") else { continue };
        let Ok(skin) = usize::try_from(skin) else { continue };
        let desc = block.get_field("Vertex Desc").map_or(0, NifValue::as_i64) as u64;
        let rigid = crate::skin_retarget::rigid_vertex_desc(desc).ok_or_else(|| format!("{}: its skin is not the last vertex attribute", name(block)))?;
        if let Some(NifValue::Array(vertices)) = block.fields.get_mut("Vertex Data") {
            for vertex in vertices {
                if let NifValue::Struct(fields) = vertex {
                    fields.shift_remove("Bone Weights");
                    fields.shift_remove("Bone Indices");
                }
            }
        }
        block.original_bytes = None;
        block.set_field("Skin", NifValue::Ref(-1));
        block.set_field("Vertex Desc", NifValue::UInt(rigid));
        crate::skin::first_person::refresh_data_size(block);
        skins.push(skin);
    }
    if skins.is_empty() {
        return Ok(());
    }
    let data = skins.iter().filter_map(|&skin| match nif.blocks.get(skin)?.get_field("Data") {
        Some(&NifValue::Ref(data)) => usize::try_from(data).ok(),
        _ => None,
    });
    let mut doomed: Vec<usize> = data.chain(skins.iter().copied()).collect::<BTreeSet<_>>().into_iter().collect();
    doomed.retain(|&id| id < nif.blocks.len());
    remove(nif, &doomed);
    crate::convert_file::clear_static_shape_skinned_shader_flags(nif, &mut crate::convert_file::ConvertFileReport::default());
    Ok(())
}

fn add_node(nif: &mut NifFile, name: &str, at: [f64; 3], under: (usize, [f64; 3])) -> (usize, [f64; 3]) {
    let fields = IndexMap::from([
        ("Name".to_string(), NifValue::String(name.to_string())),
        ("Translation".to_string(), xyz([0, 1, 2].map(|k| at[k] - under.1[k]))),
    ]);
    let id = nif.add_block("NiNode", Some(fields));
    let parent = &mut nif.blocks[under.0];
    let mut list = children(parent);
    list.push(id as i32);
    set_children(parent, list);
    (id, at)
}

fn load(bytes: &[u8]) -> Result<NifFile, String> {
    let mut nif = NifFile::from_bytes(bytes, None).map_err(|error| error.to_string())?;
    nif.inflate_geometry();
    Ok(nif)
}

fn to_bytes(nif: &mut NifFile) -> Result<Vec<u8>, String> {
    nif.normalize_texture_paths();
    for block in nif.blocks.iter_mut().filter(|block| block.type_name.ends_with("ShaderProperty")) {
        if let Some(own) = own_material(name(block)) {
            block.set_field("Name", NifValue::String(own));
        }
    }
    nif.to_bytes().map_err(|error| error.to_string())
}

fn own_material(material: &str) -> Option<String> {
    let path = material.replace('/', "\\");
    let path = match path.get(..10) {
        Some(folder) if folder.eq_ignore_ascii_case("materials\\") => &path[10..],
        _ => &path,
    };
    GAME_MATERIALS.iter().any(|game| path.eq_ignore_ascii_case(game)).then(|| format!("{OWN}{path}"))
}

fn remove(nif: &mut NifFile, ids: &[usize]) {
    if !ids.is_empty() {
        detach_extra_data_refs(nif, &ids.iter().copied().collect());
        nif.remove_blocks(ids);
    }
}

/// The hierarchy `modkit nif inspect` lists: each block once, under the first block that refers to it.
struct Tree {
    roots: Vec<usize>,
    order: Vec<usize>,
    children: Vec<Vec<usize>>,
}

impl Tree {
    fn subtree(&self, id: usize, out: &mut Vec<usize>) {
        out.push(id);
        for &child in &self.children[id] {
            self.subtree(child, out);
        }
    }
}

fn tree(nif: &NifFile) -> Tree {
    fn visit(nif: &NifFile, id: usize, seen: &mut [bool], tree: &mut Tree) -> bool {
        if id >= nif.blocks.len() || seen[id] {
            return false;
        }
        seen[id] = true;
        tree.order.push(id);
        for child in nif.blocks[id].get_refs(&SCHEMA) {
            if child >= 0 && visit(nif, child as usize, seen, tree) {
                tree.children[id].push(child as usize);
            }
        }
        true
    }
    let mut roots: Vec<usize> =
        nif.header.footer_roots.iter().filter(|&&r| r >= 0 && (r as usize) < nif.blocks.len()).map(|&r| r as usize).collect();
    if roots.is_empty() && !nif.blocks.is_empty() {
        roots.push(0);
    }
    let mut listed = Tree { roots: Vec::new(), order: Vec::new(), children: vec![Vec::new(); nif.blocks.len()] };
    let mut seen = vec![false; nif.blocks.len()];
    for root in roots {
        if visit(nif, root, &mut seen, &mut listed) {
            listed.roots.push(root);
        }
    }
    listed
}

fn name(block: &NifBlock) -> &str {
    match block.get_field("Name") {
        Some(NifValue::String(name)) => name,
        _ => "",
    }
}

/// Name -> block id over the listed hierarchy; a repeated name keeps its last block, as the Python's dict did.
fn name_ids(nif: &NifFile) -> HashMap<String, usize> {
    tree(nif).order.into_iter().map(|id| (name(&nif.blocks[id]).to_string(), id)).collect()
}

fn hull_ids(ids: &HashMap<String, usize>, spec: &Spec) -> Result<Vec<usize>, String> {
    spec.hull.iter().map(|name| ids.get(name).copied().ok_or_else(|| format!("hull shape `{name}` not found"))).collect()
}

fn children(block: &NifBlock) -> Vec<i32> {
    match block.get_field("Children") {
        Some(NifValue::Array(items)) => items.iter().map(|item| item.as_i64() as i32).collect(),
        _ => Vec::new(),
    }
}

fn set_children(block: &mut NifBlock, list: Vec<i32>) {
    block.set_field("Num Children", NifValue::UInt(list.len() as u64));
    block.set_field("Children", NifValue::Array(list.into_iter().map(NifValue::Ref).collect()));
}

fn vec3(value: Option<&NifValue>) -> Option<[f64; 3]> {
    match value? {
        NifValue::Vec3(v) => Some(v.map(f64::from)),
        NifValue::Struct(f) => Some([value_f64(f.get("x"))?, value_f64(f.get("y"))?, value_f64(f.get("z"))?]),
        _ => None,
    }
}

/// A vector the way the reader gives it, so the writer rounds it as it rounds the Python's JSON.
fn xyz(v: [f64; 3]) -> NifValue {
    NifValue::Struct(["x", "y", "z"].iter().zip(v).map(|(k, c)| (k.to_string(), NifValue::Float(c))).collect())
}

fn position(vertex: &NifValue) -> Option<[f64; 3]> {
    match vertex {
        NifValue::Struct(fields) => vec3(fields.get("Vertex")),
        _ => None,
    }
}

fn normal_y(vertex: &NifValue) -> f64 {
    match vertex {
        NifValue::Struct(fields) => vec3(fields.get("Normal")).map_or(0.0, |n| n[1]),
        _ => 0.0,
    }
}

fn uv(vertex: &NifValue) -> [f64; 2] {
    match vertex {
        NifValue::Struct(fields) => match fields.get("UV") {
            Some(NifValue::Struct(uv)) => ["u", "v"].map(|k| value_f64(uv.get(k)).unwrap_or(0.0)),
            _ => [0.0; 2],
        },
        _ => [0.0; 2],
    }
}

fn positions(vertices: &[NifValue], shape: &str) -> Result<Vec<[f64; 3]>, String> {
    vertices.iter().map(|v| position(v).ok_or_else(|| format!("{shape}: a vertex without a position"))).collect()
}

fn triangles(block: &NifBlock) -> Vec<[usize; 3]> {
    let Some(NifValue::Array(items)) = block.get_field("Triangles") else { return Vec::new() };
    items
        .iter()
        .map(|t| match t {
            NifValue::Struct(f) => ["v1", "v2", "v3"].map(|k| f.get(k).map_or(0, NifValue::as_usize)),
            _ => [0; 3],
        })
        .collect()
}

fn vertex_bytes(block: &NifBlock, vertices: usize, triangles: usize) -> usize {
    let size = block.get_field("Data Size").map_or(0, NifValue::as_usize);
    size.saturating_sub(6 * triangles).checked_div(vertices).unwrap_or(0)
}

fn compact(kept: &[[usize; 3]]) -> (Vec<usize>, Vec<[usize; 3]>) {
    let used: Vec<usize> = kept.iter().flatten().copied().collect::<BTreeSet<_>>().into_iter().collect();
    let remap: HashMap<usize, usize> = used.iter().enumerate().map(|(new, &old)| (old, new)).collect();
    let faces = kept.iter().map(|t| t.map(|i| remap[&i])).collect();
    (used, faces)
}

fn set_geometry(block: &mut NifBlock, vertices: Vec<NifValue>, faces: &[[usize; 3]], vertex_bytes: usize) {
    let count = vertices.len();
    let triangle = |f: &[usize; 3]| {
        NifValue::Struct(["v1", "v2", "v3"].iter().zip(f).map(|(k, &i)| (k.to_string(), NifValue::UInt(i as u64))).collect())
    };
    block.set_field("Vertex Data", NifValue::Array(vertices));
    block.set_field("Triangles", NifValue::Array(faces.iter().map(triangle).collect()));
    block.set_field("Num Vertices", NifValue::UInt(count as u64));
    block.set_field("Num Triangles", NifValue::UInt(faces.len() as u64));
    block.set_field("Data Size", NifValue::UInt((vertex_bytes * count + 6 * faces.len()) as u64));
}

fn submesh(block: &mut NifBlock, keep: impl Fn(usize, [usize; 3]) -> bool) {
    let vertices = block.vertex_data().into_owned();
    let all = triangles(block);
    let vertex_bytes = vertex_bytes(block, vertices.len(), all.len());
    let kept: Vec<[usize; 3]> = all.iter().enumerate().filter(|&(index, t)| keep(index, *t)).map(|(_, t)| *t).collect();
    let (used, faces) = compact(&kept);
    set_geometry(block, used.iter().map(|&i| vertices[i].clone()).collect(), &faces, vertex_bytes);
}

#[cfg(test)]
mod tests;
