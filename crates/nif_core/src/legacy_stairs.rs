//! FO4's character controller steps up a ledge when the touched triangle has a stairs MATT (`bhkCharacterController::IsStep`
//! → `GetMaterialIsStairs`) or the body is on the STAIRHELPER layer. The source games flagged stairs in their own Havok
//! material, so a rebuild that keeps neither leaves stairs the player cannot climb. Walking down, the controller drops off
//! every tread unless a STAIRHELPER ramp spans the nosings, so vanilla stairs carry both.

use havok_native::collision::compound::{CompoundChild, CompoundChildKind};
use havok_native::collision::multi_body::MultiBodyShape;
use havok_native::math::cross;
use rustc_hash::FxHashMap;

use crate::model::{NifFile, NifValue};
use crate::skyrim_collision::shape_from_children;

const STONE_STAIRS: u32 = 0x962A_ECF5;
const METAL_STAIRS: u32 = 0xC0EB_623D;
const WOOD_STAIRS: u32 = 0x7000_682E;
const DIRT_STAIRS: u32 = 0x4FE3_937B;
const GRASS_STAIRS: u32 = 0xAE69_7D67;
const GLASS_STAIRS: u32 = 0x970E_CC3C;
const SNOW_STAIRS: u32 = 0x38A6_5A44;
const CONCRETE_STAIRS: u32 = 0x55CB_E58B;
// The same surfaces without the stairs flag (Material_Stone, Material_Metal, ...).
const STONE: u32 = 0xDF02_F237;
const METAL: u32 = 0x0640_03D4;
const WOOD: u32 = 0x1DD9_C611;
const DIRT: u32 = 0xB923_3EAA;
const GRASS: u32 = 0x6E2F_68EE;
const GLASS: u32 = 0xDEE9_4842;
const SNOW: u32 = 0x17C7_7AAF;
const CONCRETE: u32 = 0x3657_B01A;
/// Every Fallout4.esm MATT flagged as stairs, by the CRC its collision carries.
const FO4_STAIRS_MATERIALS: [u32; 12] = [
    STONE_STAIRS,
    METAL_STAIRS,
    WOOD_STAIRS,
    DIRT_STAIRS,
    GRASS_STAIRS,
    GLASS_STAIRS,
    SNOW_STAIRS,
    CONCRETE_STAIRS,
    0xB21D_96A4, // MaterialMetalStairsB
    0x3057_FDEE, // StoneBrokenStairs
    0x6A38_30DF, // StoneAsStairs
    0xE221_8D18, // WoodAsStairs
];
pub(crate) const FO4_STAIRHELPER_LAYER: u8 = 31;
const FO4_WALKABLE_LAYERS: [u64; 2] = [1, 2];

const GAME_UNIT: f32 = 1.0 / 69.991_25;
const TREAD_MIN_UP: f32 = 0.961; // cos 16°
const RISER_MAX_UP: f32 = 0.342; // sin 20°
const MIN_RISE: f32 = 4.0 * GAME_UNIT;
/// A stairs material lets the controller ride any riser up, so only step-sized ones get it.
const MAX_RISE: f32 = 32.0 * GAME_UNIT;
const LEVEL_TOLERANCE: f32 = GAME_UNIT;
const WELD_KEYS_PER_UNIT: f32 = 1000.0;
/// Two nosings fix a slope a landing could fake, so a ramp needs a third to confirm it.
const MIN_RAMP_STEPS: usize = 3;
const RAMP_MIN_ALIGN: f32 = 0.985; // cos 10°
const RAMP_NOSING_TOLERANCE: f32 = 2.0 * GAME_UNIT;
const RAMP_MIN_WIDTH: f32 = 8.0 * GAME_UNIT;
/// Vanilla helper slabs are 5-15 units thick.
const RAMP_THICKNESS: f32 = 8.0 * GAME_UNIT;
const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

/// A source Havok material: FO3/FNV `Fallout3HavokMaterial`, Oblivion `OblivionHavokMaterial` or
/// Skyrim `SkyrimHavokMaterial` (a name CRC).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LegacyMaterial {
    Fallout(u64),
    Oblivion(u64),
    Skyrim(u32),
}

impl LegacyMaterial {
    pub(crate) fn read(value: Option<&NifValue>) -> Option<Self> {
        let Some(NifValue::Struct(fields)) = value else {
            return None;
        };
        let id = |key: &str| match fields.get(key)? {
            NifValue::UInt(id) => Some(*id),
            NifValue::Int(id) => u64::try_from(*id).ok(),
            _ => None,
        };
        id("Material:FO")
            .map(Self::Fallout)
            .or_else(|| id("Material:OB").map(Self::Oblivion))
            .or_else(|| id("Material:SK").and_then(|crc| u32::try_from(crc).ok()).map(Self::Skyrim))
    }

    fn is_stairs(self) -> bool {
        match self {
            Self::Fallout(id) => (64..128).contains(&id),
            Self::Oblivion(id) => (15..30).contains(&id),
            // Stairs stone, wood, metal, glass, snow, broken stone; stone and wood as stairs.
            Self::Skyrim(crc) => matches!(
                crc,
                899_511_101
                    | 1_461_712_277
                    | 551_270_354
                    | 880_200_008
                    | 1_560_365_355
                    | 2_892_392_795
                    | 1_886_078_335
                    | 1_803_571_212
            ),
        }
    }

    /// The FO4 MATTs of the same surface, `[plain, stairs]`, so footsteps keep their sound.
    fn surface(self) -> [u32; 2] {
        match self {
            Self::Fallout(id) => match id & 31 {
                2 | 18 => [DIRT, DIRT_STAIRS],
                3 | 24 => [GLASS, GLASS_STAIRS],
                4 => [GRASS, GRASS_STAIRS],
                9 | 12 => [WOOD, WOOD_STAIRS],
                19 => [CONCRETE, CONCRETE_STAIRS],
                5 | 11 | 13..=17 | 20..=23 | 25..=29 => [METAL, METAL_STAIRS],
                _ => [STONE, STONE_STAIRS],
            },
            Self::Oblivion(id) => match if (15..30).contains(&id) { id - 15 } else { id } {
                2 => [DIRT, DIRT_STAIRS],
                3 => [GLASS, GLASS_STAIRS],
                4 => [GRASS, GRASS_STAIRS],
                9 | 12 => [WOOD, WOOD_STAIRS],
                14 => [SNOW, SNOW_STAIRS],
                5 | 11 | 13 | 30 => [METAL, METAL_STAIRS],
                _ => [STONE, STONE_STAIRS],
            },
            // FO4's stone, wood, dirt, grass, glass and snow keep Skyrim's CRCs; its metal and stairs do not.
            Self::Skyrim(crc) => match crc {
                // Dirt, mud, gravel, sand, ash.
                3_106_094_762 | 1_486_385_281 | 428_587_608 | 2_168_343_821 | 534_864_873 => {
                    [DIRT, DIRT_STAIRS]
                }
                // Glass, stairs glass, ice, ice form, bottle, small bottle.
                3_739_830_338 | 880_200_008 | 873_356_572 | 2_431_524_493 | 493_553_910
                | 2_025_794_648 => [GLASS, GLASS_STAIRS],
                1_848_600_814 => [GRASS, GRASS_STAIRS],
                // Wood, heavy, light, stairs, as stairs; barrel, basket, carriage wheel.
                500_811_281 | 3_070_783_559 | 365_420_259 | 1_461_712_277 | 1_803_571_212
                | 732_141_076 | 790_784_366 | 322_207_473 => [WOOD, WOOD_STAIRS],
                // Snow, stairs snow.
                398_949_039 | 1_560_365_355 => [SNOW, SNOW_STAIRS],
                // Metal solid, heavy, light, chain, stairs; chain, pots and pans.
                1_288_358_971 | 2_229_413_539 | 346_811_165 | 438_912_228 | 551_270_354
                | 3_074_114_406 | 2_742_858_142 => [METAL, METAL_STAIRS],
                _ => [STONE, STONE_STAIRS],
            },
        }
    }

    fn plain_material(self) -> u32 {
        self.surface()[0]
    }

    fn stairs_material(self) -> u32 {
        self.surface()[1]
    }
}

pub(crate) fn is_stairs_material(crc: u32) -> bool {
    FO4_STAIRS_MATERIALS.contains(&crc)
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ChildMaterials {
    Uniform(Option<LegacyMaterial>),
    /// Packed tri-strips sub-shapes own consecutive vertex runs; a triangle takes its first vertex's.
    PerVertex(Vec<Option<LegacyMaterial>>),
}

impl ChildMaterials {
    fn of_triangle(&self, triangle: [u32; 3]) -> Option<LegacyMaterial> {
        match self {
            Self::Uniform(material) => *material,
            Self::PerVertex(materials) => materials.get(triangle[0] as usize).copied().flatten(),
        }
    }
}

/// A body to install: its shape, FO4 MATT CRC, and whether it is a STAIRHELPER ramp.
pub(crate) type SplitBody = (MultiBodyShape, Option<u32>, bool);

#[derive(Clone, Copy, PartialEq)]
enum Face {
    Tread,
    Riser,
    Other,
}

pub(crate) struct Steps {
    pub(crate) faces: Vec<bool>,
    /// One STAIRHELPER slab per straight run, as its convex hull's corners.
    pub(crate) ramps: Vec<Vec<[f32; 3]>>,
}

struct Step {
    lower: usize,
    upper: usize,
    /// Horizontal, from the lower tread towards the upper one.
    ascend: [f32; 3],
    risers: Vec<usize>,
}

/// The triangles of stepped flights: risers of step height between flat treads (the lower tread in front of the riser, the
/// upper one behind it), in runs of at least two steps so a lone curb stays plain, plus the treads they join. Also the
/// ramps over their straight runs.
pub(crate) fn step_faces(vertices: &[[f32; 3]], triangles: &[[u32; 3]], up: [f32; 3]) -> Steps {
    let mut marked = vec![false; triangles.len()];
    let none = |faces| Steps { faces, ramps: Vec::new() };
    let Some(up) = normalize(up) else {
        return none(marked);
    };
    let height: Vec<f32> = vertices.iter().map(|vertex| dot(*vertex, up)).collect();
    let faces: Vec<Face> = triangles
        .iter()
        .map(|triangle| {
            if triangle
                .iter()
                .any(|&corner| corner as usize >= vertices.len())
            {
                return Face::Other;
            }
            let [a, b, c] = triangle.map(|corner| corner as usize);
            let Some(normal) = normalize(cross(
                sub(vertices[b], vertices[a]),
                sub(vertices[c], vertices[a]),
            )) else {
                return Face::Other;
            };
            let facing = dot(normal, up).abs();
            let rise =
                height[a].max(height[b]).max(height[c]) - height[a].min(height[b]).min(height[c]);
            if facing >= TREAD_MIN_UP {
                Face::Tread
            } else if facing <= RISER_MAX_UP && (MIN_RISE..=MAX_RISE).contains(&rise) {
                Face::Riser
            } else {
                Face::Other
            }
        })
        .collect();
    if !faces.contains(&Face::Riser) {
        return none(marked);
    }

    // Source collision duplicates vertices across sub-shapes, so faces meet by position.
    let mut weld_keys: FxHashMap<[i32; 3], u32> = FxHashMap::default();
    let weld: Vec<u32> = vertices
        .iter()
        .map(|vertex| {
            let next = weld_keys.len() as u32;
            *weld_keys
                .entry(vertex.map(|value| (value * WELD_KEYS_PER_UNIT).round() as i32))
                .or_insert(next)
        })
        .collect();
    let welded = |triangle: &[u32; 3]| triangle.map(|corner| weld[corner as usize]);

    let mut patch: Vec<usize> = (0..triangles.len()).collect();
    let mut edges: FxHashMap<(u32, u32), usize> = FxHashMap::default();
    for (index, triangle) in triangles.iter().enumerate() {
        if faces[index] != Face::Tread {
            continue;
        }
        let [a, b, c] = welded(triangle);
        for (from, to) in [(a, b), (b, c), (c, a)] {
            let other = *edges.entry((from.min(to), from.max(to))).or_insert(index);
            let (left, right) = (root(&mut patch, index), root(&mut patch, other));
            patch[left.max(right)] = left.min(right);
        }
    }
    // (welded vertex, tread patch, tread triangle), sorted by vertex.
    let mut touching: Vec<(u32, usize, usize)> = Vec::new();
    for (index, triangle) in triangles.iter().enumerate() {
        if faces[index] == Face::Tread {
            let owner = root(&mut patch, index);
            touching.extend(welded(triangle).map(|vertex| (vertex, owner, index)));
        }
    }
    touching.sort_unstable();
    let treads_at = |vertex: u32| {
        let start = touching.partition_point(|&(seen, _, _)| seen < vertex);
        touching[start..]
            .iter()
            .take_while(move |&&(seen, _, _)| seen == vertex)
    };

    let mut links = Vec::new();
    for (index, triangle) in triangles.iter().enumerate() {
        if faces[index] != Face::Riser {
            continue;
        }
        let corners = triangle.map(|corner| corner as usize);
        let [a, b, c] = corners.map(|corner| vertices[corner]);
        let Some(normal) = normalize(cross(sub(b, a), sub(c, a))) else {
            continue;
        };
        let low = corners
            .iter()
            .map(|&corner| height[corner])
            .fold(f32::INFINITY, f32::min);
        let high = corners
            .iter()
            .map(|&corner| height[corner])
            .fold(f32::NEG_INFINITY, f32::max);
        let treads_level_with = |level: f32| -> Vec<(usize, f32)> {
            corners
                .iter()
                .filter(|&&corner| (height[corner] - level).abs() <= LEVEL_TOLERANCE)
                .flat_map(|&corner| treads_at(weld[corner]))
                .map(|&(_, owner, tread)| {
                    let centroid = [0, 1, 2].map(|axis| {
                        triangles[tread]
                            .iter()
                            .map(|&corner| vertices[corner as usize][axis])
                            .sum::<f32>()
                            / 3.0
                    });
                    (owner, dot(sub(centroid, a), normal))
                })
                .collect()
        };
        let (below, above) = (treads_level_with(low), treads_level_with(high));
        if let Some((lower, upper, upper_side)) = below.iter().find_map(|&(lower, lower_side)| {
            above
                .iter()
                .find(|&&(upper, upper_side)| upper != lower && lower_side * upper_side < 0.0)
                .map(|&(upper, upper_side)| (lower, upper, upper_side))
        }) && let Some(across) = normalize(sub(normal, scale(up, dot(normal, up))))
        {
            links.push((index, lower, upper, scale(across, upper_side.signum())));
        }
    }

    let mut entered = vec![false; triangles.len()];
    let mut left = vec![false; triangles.len()];
    for &(_, lower, upper, _) in &links {
        left[lower] = true;
        entered[upper] = true;
    }
    let mut on_flight = vec![false; weld_keys.len()];
    let mut steps: Vec<Step> = Vec::new();
    for &(riser, lower, upper, ascend) in &links {
        if entered[lower] || left[upper] {
            marked[riser] = true;
            for vertex in welded(&triangles[riser]) {
                on_flight[vertex as usize] = true;
            }
            match steps.iter_mut().find(|step| (step.lower, step.upper) == (lower, upper)) {
                Some(step) => step.risers.push(riser),
                None => steps.push(Step {
                    lower,
                    upper,
                    ascend,
                    risers: vec![riser],
                }),
            }
        }
    }
    for (index, triangle) in triangles.iter().enumerate() {
        if faces[index] != Face::Tread {
            continue;
        }
        let owner = root(&mut patch, index);
        marked[index] = entered[owner] && left[owner]
            || (entered[owner] || left[owner])
                && welded(triangle)
                    .iter()
                    .any(|&vertex| on_flight[vertex as usize]);
    }
    let ramps = ramps(vertices, triangles, &height, up, &steps);
    Steps {
        faces: marked,
        ramps,
    }
}

/// A thin slab per straight run of at least [`MIN_RAMP_STEPS`] steps, its top face from the first nosing to the last as
/// vanilla's helpers lie. A run ends where the stairs turn or a nosing leaves the line, so a landing or a turn never gets a
/// ramp across it.
fn ramps(
    vertices: &[[f32; 3]],
    triangles: &[[u32; 3]],
    height: &[f32],
    up: [f32; 3],
    steps: &[Step],
) -> Vec<Vec<[f32; 3]>> {
    let aligned = |a: usize, b: usize| dot(steps[a].ascend, steps[b].ascend) >= RAMP_MIN_ALIGN;
    let next: Vec<Option<usize>> = (0..steps.len())
        .map(|from| {
            (0..steps.len()).find(|&to| steps[to].lower == steps[from].upper && aligned(from, to))
        })
        .collect();
    let mut has_previous = vec![false; steps.len()];
    for &to in next.iter().flatten() {
        has_previous[to] = true;
    }
    let corners = |step: usize| {
        steps[step]
            .risers
            .iter()
            .flat_map(|&riser| triangles[riser])
            .map(|corner| corner as usize)
    };
    // (along `axis`, height) of the step's top edge.
    let nosing = |step: usize, axis: [f32; 3]| {
        let top = corners(step)
            .map(|corner| height[corner])
            .fold(f32::NEG_INFINITY, f32::max);
        let along: Vec<f32> = corners(step)
            .filter(|&corner| height[corner] >= top - LEVEL_TOLERANCE)
            .map(|corner| dot(vertices[corner], axis))
            .collect();
        (along.iter().sum::<f32>() / along.len() as f32, top)
    };

    let mut ramps = Vec::new();
    let mut visited = vec![false; steps.len()];
    for first in 0..steps.len() {
        if has_previous[first] {
            continue;
        }
        let mut chain = Vec::new();
        let mut step = Some(first);
        while let Some(current) = step {
            if visited[current] {
                break;
            }
            visited[current] = true;
            chain.push(current);
            step = next[current];
        }
        let mut start = 0;
        while start + MIN_RAMP_STEPS <= chain.len() {
            let axis = steps[chain[start]].ascend;
            let (s0, z0) = nosing(chain[start], axis);
            let (s1, z1) = nosing(chain[start + 1], axis);
            let mut end = start + 1;
            if s1 - s0 > LEVEL_TOLERANCE {
                let slope = (z1 - z0) / (s1 - s0);
                while let Some(&candidate) = chain.get(end + 1) {
                    let (s, z) = nosing(candidate, axis);
                    let on_line = (z - z0 - slope * (s - s0)).abs() <= RAMP_NOSING_TOLERANCE;
                    if !aligned(chain[start], candidate) || !on_line {
                        break;
                    }
                    end += 1;
                }
            }
            if end + 1 - start < MIN_RAMP_STEPS {
                start += 1;
                continue;
            }
            let across = cross(up, axis);
            let (mut left, mut right) = (f32::NEG_INFINITY, f32::INFINITY);
            for &step in &chain[start..=end] {
                let sideways: Vec<f32> = corners(step)
                    .map(|corner| dot(vertices[corner], across))
                    .collect();
                left = left.max(sideways.iter().copied().fold(f32::INFINITY, f32::min));
                right = right.min(sideways.iter().copied().fold(f32::NEG_INFINITY, f32::max));
            }
            if right - left >= RAMP_MIN_WIDTH {
                let (bottom, top) = (nosing(chain[start], axis), nosing(chain[end], axis));
                let mut slab = Vec::with_capacity(8);
                for (along, rise) in [bottom, top] {
                    for sideways in [left, right] {
                        for drop in [0.0, RAMP_THICKNESS] {
                            slab.push([0, 1, 2].map(|k| {
                                axis[k] * along + across[k] * sideways + up[k] * (rise - drop)
                            }));
                        }
                    }
                }
                ramps.push(slab);
            }
            start = end + 1;
        }
    }
    ramps
}

/// Splits off the faces a FO4 character needs stairs on (those with a source stairs material, plus [`step_faces`]) and adds
/// a STAIRHELPER ramp over each straight run. Returns the bodies to install, or the shape alone when there are no stairs.
/// A second body needs its own NiNode, which `can_host_child` says the parent can hold.
// shortcut: a plain body takes the one surface most of its faces carry, so the dirt patches of a rock
// cliff sound like rock; split per source sub-shape if mixed surfaces matter.
pub(crate) fn split_stairs(
    shape: MultiBodyShape,
    materials: &[ChildMaterials],
    up: [f32; 3],
    can_host_child: bool,
) -> Vec<SplitBody> {
    let children = match shape {
        MultiBodyShape::Compound { children } => children,
        MultiBodyShape::CompressedMesh {
            vertices,
            triangles,
        } => vec![CompoundChild {
            transform: IDENTITY,
            kind: CompoundChildKind::CompressedMesh {
                vertices,
                triangles,
            },
        }],
        MultiBodyShape::Polytope { vertices } => {
            vec![CompoundChild {
                transform: IDENTITY,
                kind: CompoundChildKind::Polytope { vertices },
            }]
        }
        other => return vec![(other, None, false)],
    };
    let unknown = ChildMaterials::Uniform(None);
    let mut votes: Vec<(u32, usize)> = Vec::new();
    let mut plain_votes: Vec<(u32, usize)> = Vec::new();
    let mut masks = Vec::with_capacity(children.len());
    let mut ramps = Vec::new();
    for (index, child) in children.iter().enumerate() {
        let materials = materials.get(index).unwrap_or(&unknown);
        let mask = match &child.kind {
            CompoundChildKind::CompressedMesh {
                vertices,
                triangles,
            } => {
                let steps = step_faces(vertices, triangles, up);
                ramps.extend(steps.ramps);
                let mut mask = steps.faces;
                for (stairs, triangle) in mask.iter_mut().zip(triangles) {
                    let material = materials.of_triangle(*triangle);
                    *stairs |= material.is_some_and(LegacyMaterial::is_stairs);
                    vote(&mut votes, &mut plain_votes, *stairs, material);
                }
                mask
            }
            // shortcut: a convex child is stairs only by its source material; detecting steps on convex
            // pieces needs their hull faces, worth it if box-built flights turn up unclimbable.
            CompoundChildKind::Polytope { .. } => {
                let material = materials.of_triangle([0; 3]);
                let stairs = material.is_some_and(LegacyMaterial::is_stairs);
                vote(&mut votes, &mut plain_votes, stairs, material);
                vec![stairs]
            }
            CompoundChildKind::SourcePolytope { .. } => vec![false],
        };
        masks.push(mask);
    }
    let plain = winner(&plain_votes);
    let Some(material) = winner(&votes) else {
        return vec![(shape_from_children(children), plain, false)];
    };
    let helpers = ramps
        .into_iter()
        .map(|vertices| (MultiBodyShape::Polytope { vertices }, Some(material), true));
    if masks
        .iter()
        .all(|mask| !mask.is_empty() && !mask.contains(&false))
    {
        let stairs = (shape_from_children(children), Some(material), false);
        return std::iter::once(stairs)
            .chain(helpers.filter(|_| can_host_child))
            .collect();
    }
    // shortcut: a parent without children (geometry) keeps one plain body; host the stairs node beside
    // it if such meshes turn up with stairs.
    if !can_host_child {
        return vec![(shape_from_children(children), plain, false)];
    }
    let (mut rest, mut flight) = (Part::default(), Part::default());
    for (child, mask) in children.into_iter().zip(masks) {
        match child.kind {
            CompoundChildKind::CompressedMesh {
                vertices,
                triangles,
            } => {
                let (mut steps, mut others) = (Vec::new(), Vec::new());
                for (triangle, stairs) in triangles.into_iter().zip(mask) {
                    if stairs {
                        steps.push(triangle)
                    } else {
                        others.push(triangle)
                    }
                }
                rest.add_mesh(&vertices, others);
                flight.add_mesh(&vertices, steps);
            }
            kind if mask.first() == Some(&true) => flight.convexes.push(CompoundChild {
                transform: child.transform,
                kind,
            }),
            kind => rest.convexes.push(CompoundChild {
                transform: child.transform,
                kind,
            }),
        }
    }
    [
        (rest.into_shape(), plain, false),
        (flight.into_shape(), Some(material), false),
    ]
    .into_iter()
    .chain(helpers)
    .collect()
}

/// One body of a split. Its mesh pieces merge into one mesh: a system of several bodies cannot take
/// a compound of meshes (the Havok merge patches one flat-convex marker per mesh body).
#[derive(Default)]
struct Part {
    vertices: Vec<[f32; 3]>,
    triangles: Vec<[u32; 3]>,
    convexes: Vec<CompoundChild>,
}

impl Part {
    /// Legacy decode bakes every transform into the vertices, so pieces concatenate as they are.
    fn add_mesh(&mut self, vertices: &[[f32; 3]], triangles: Vec<[u32; 3]>) {
        let mut remap = vec![u32::MAX; vertices.len()];
        for triangle in triangles {
            let triangle = triangle.map(|corner| {
                let slot = &mut remap[corner as usize];
                if *slot == u32::MAX {
                    *slot = self.vertices.len() as u32;
                    self.vertices.push(vertices[corner as usize]);
                }
                *slot
            });
            self.triangles.push(triangle);
        }
    }

    fn into_shape(mut self) -> MultiBodyShape {
        if !self.triangles.is_empty() {
            self.convexes.push(CompoundChild {
                transform: IDENTITY,
                kind: CompoundChildKind::CompressedMesh {
                    vertices: self.vertices,
                    triangles: self.triangles,
                },
            });
        }
        shape_from_children(self.convexes)
    }
}

pub(crate) fn source_has_stairs_material(nif: &NifFile) -> bool {
    let stairs = |value: Option<&NifValue>| {
        LegacyMaterial::read(value).is_some_and(LegacyMaterial::is_stairs)
    };
    let sub_shape_stairs = |sub_shape: &NifValue| match sub_shape {
        NifValue::Struct(fields) => stairs(fields.get("Material")),
        _ => false,
    };
    nif.blocks
        .iter()
        .filter(|block| {
            block.type_name.starts_with("bhk") || block.type_name == "hkPackedNiTriStripsData"
        })
        .any(|block| {
            stairs(block.get_field("Material"))
                || match block.get_field("Sub Shapes") {
                    Some(NifValue::Array(sub_shapes)) => sub_shapes.iter().any(sub_shape_stairs),
                    _ => false,
                }
        })
}

/// Whether the FO4 collision lets a character climb steps: a stairs MATT body on a walkable layer or a
/// STAIRHELPER body. Reads each body's own material, not per-primitive ones.
pub(crate) fn output_has_stairs(nif: &NifFile) -> bool {
    nif.blocks
        .iter()
        .filter(|block| block.type_name == "bhkPhysicsSystem")
        .any(|block| {
            let Some(blob) = block
                .get_field("Binary Data")
                .and_then(|data| crate::cloth::byte_array_to_bytes(data).ok())
            else {
                return false;
            };
            let Ok(summary) = havok_native::api::havok_collision_summary(&blob) else {
                return false;
            };
            let Ok(summary) = serde_json::from_str::<serde_json::Value>(&summary) else {
                return false;
            };
            summary["bodies"].as_array().is_some_and(|bodies| {
                bodies.iter().any(|body| {
                    let layer = body["layer"].as_u64().unwrap_or(0);
                    let material = body["material_crc"]
                        .as_u64()
                        .and_then(|crc| u32::try_from(crc).ok());
                    layer == u64::from(FO4_STAIRHELPER_LAYER)
                        || FO4_WALKABLE_LAYERS.contains(&layer)
                            && material.is_some_and(|crc| FO4_STAIRS_MATERIALS.contains(&crc))
                })
            })
        })
}

fn vote(
    stairs_votes: &mut Vec<(u32, usize)>,
    plain_votes: &mut Vec<(u32, usize)>,
    stairs: bool,
    material: Option<LegacyMaterial>,
) {
    let (votes, crc) = match material {
        _ if stairs => (
            stairs_votes,
            material.map_or(STONE_STAIRS, LegacyMaterial::stairs_material),
        ),
        Some(material) => (plain_votes, material.plain_material()),
        None => return,
    };
    match votes.iter_mut().find(|(seen, _)| *seen == crc) {
        Some((_, count)) => *count += 1,
        None => votes.push((crc, 1)),
    }
}

fn winner(votes: &[(u32, usize)]) -> Option<u32> {
    votes
        .iter()
        .max_by_key(|(crc, count)| (*count, std::cmp::Reverse(*crc)))
        .map(|&(crc, _)| crc)
}

fn root(parent: &mut [usize], mut node: usize) -> usize {
    while parent[node] != node {
        parent[node] = parent[parent[node]];
        node = parent[node];
    }
    node
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale(a: [f32; 3], factor: f32) -> [f32; 3] {
    a.map(|component| component * factor)
}

fn normalize(value: [f32; 3]) -> Option<[f32; 3]> {
    let length = dot(value, value).sqrt();
    (length > 0.0 && length.is_finite()).then(|| value.map(|component| component / length))
}

#[cfg(test)]
mod tests {
    use super::*;

    const UP: [f32; 3] = [0.0, 0.0, 1.0];

    fn quads(corners: &[[[f32; 3]; 4]]) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
        let mut vertices = Vec::new();
        let mut triangles = Vec::new();
        for quad in corners {
            let base = vertices.len() as u32;
            vertices.extend(quad.map(|corner| corner.map(|value| value * GAME_UNIT)));
            triangles.push([base, base + 1, base + 2]);
            triangles.push([base, base + 2, base + 3]);
        }
        (vertices, triangles)
    }

    fn flight(steps: usize, rise: f32) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
        let mut treads = vec![24.0; steps];
        if let Some(landing) = treads.last_mut() {
            *landing = 72.0;
        }
        stairs(&treads, rise)
    }

    /// Risers of `rise` game units, each followed by a tread `treads[i]` units deep, after a two-quad
    /// floor; 64 units wide.
    fn stairs(treads: &[f32], rise: f32) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
        let width = 64.0;
        let mut corners = Vec::new();
        let mut quad = |quad: [[f32; 3]; 4]| corners.push(quad);
        quad([
            [-96.0, 0.0, 0.0],
            [-48.0, 0.0, 0.0],
            [-48.0, width, 0.0],
            [-96.0, width, 0.0],
        ]);
        quad([
            [-48.0, 0.0, 0.0],
            [0.0, 0.0, 0.0],
            [0.0, width, 0.0],
            [-48.0, width, 0.0],
        ]);
        let (mut x, mut z) = (0.0, 0.0);
        for &tread in treads {
            quad([
                [x, 0.0, z],
                [x, width, z],
                [x, width, z + rise],
                [x, 0.0, z + rise],
            ]);
            quad([
                [x, 0.0, z + rise],
                [x, width, z + rise],
                [x + tread, width, z + rise],
                [x + tread, 0.0, z + rise],
            ]);
            (x, z) = (x + tread, z + rise);
        }
        quads(&corners)
    }

    fn ramp_tops(ramps: &[Vec<[f32; 3]>]) -> Vec<[f32; 4]> {
        ramps
            .iter()
            .map(|slab| {
                let (low, high) = (slab[0], slab[4]);
                [low[0], low[2], high[0], high[2]].map(|value| (value / GAME_UNIT).round())
            })
            .collect()
    }

    #[test]
    fn a_straight_run_gets_a_thin_ramp_from_its_first_nosing_to_its_last() {
        let (vertices, triangles) = flight(3, 16.0);
        let ramps = step_faces(&vertices, &triangles, UP).ramps;
        let expected: Vec<[f32; 3]> = [
            [0.0, 0.0, 16.0],
            [0.0, 0.0, 8.0],
            [0.0, 64.0, 16.0],
            [0.0, 64.0, 8.0],
            [48.0, 0.0, 48.0],
            [48.0, 0.0, 40.0],
            [48.0, 64.0, 48.0],
            [48.0, 64.0, 40.0],
        ]
        .into_iter()
        .map(|corner| corner.map(|value| value * GAME_UNIT))
        .collect();
        assert_eq!(ramps.len(), 1);
        for (corner, expected) in ramps[0].iter().zip(&expected) {
            assert!(
                (0..3).all(|axis| (corner[axis] - expected[axis]).abs() < 1e-4),
                "{:?}",
                ramps[0]
            );
        }

        let (vertices, triangles) = flight(2, 16.0);
        assert!(
            step_faces(&vertices, &triangles, UP).ramps.is_empty(),
            "two nosings cannot tell a flight from a landing"
        );
    }

    #[test]
    fn a_landing_ends_one_ramp_and_the_next_flight_starts_another() {
        let (vertices, triangles) = stairs(&[24.0, 24.0, 96.0, 24.0, 24.0, 72.0], 16.0);
        assert_eq!(
            ramp_tops(&step_faces(&vertices, &triangles, UP).ramps),
            [[0.0, 16.0, 48.0, 48.0], [144.0, 64.0, 192.0, 96.0]]
        );
    }

    #[test]
    fn a_flight_gets_its_risers_and_treads_but_a_lone_curb_and_a_wall_stay_plain() {
        let (vertices, triangles) = flight(3, 16.0);
        let marked = step_faces(&vertices, &triangles, UP).faces;
        // Quads: far floor, near floor, then riser/tread pairs up to the landing.
        let marked_quads: Vec<bool> = marked
            .chunks(2)
            .map(|pair| pair.iter().all(|&m| m))
            .collect();
        assert_eq!(
            marked_quads,
            [false, true, true, true, true, true, true, true],
            "{marked:?}"
        );
        assert!(
            !marked[..2].contains(&true),
            "floor away from the first riser stays plain: {marked:?}"
        );

        let (vertices, triangles) = flight(1, 16.0);
        assert!(
            !step_faces(&vertices, &triangles, UP).faces.contains(&true),
            "a single step is a curb"
        );

        let (vertices, triangles) = flight(3, 48.0);
        assert!(
            !step_faces(&vertices, &triangles, UP).faces.contains(&true),
            "48-unit ledges are walls"
        );

        // Four 16-unit shelves off a back panel split per shelf: every board sits in front of it.
        let shelves: Vec<[[f32; 3]; 4]> = (0..4)
            .flat_map(|shelf| {
                let z = shelf as f32 * 16.0;
                [
                    [
                        [0.0, 0.0, z],
                        [24.0, 0.0, z],
                        [24.0, 64.0, z],
                        [0.0, 64.0, z],
                    ],
                    [
                        [0.0, 0.0, z],
                        [0.0, 64.0, z],
                        [0.0, 64.0, z + 16.0],
                        [0.0, 0.0, z + 16.0],
                    ],
                ]
            })
            .collect();
        let (vertices, triangles) = quads(&shelves);
        assert!(
            !step_faces(&vertices, &triangles, UP).faces.contains(&true),
            "stacked shelves are not steps"
        );
    }

    #[test]
    fn steps_follow_the_collision_node_up_axis() {
        let (vertices, triangles) = flight(3, 16.0);
        let y_up: Vec<[f32; 3]> = vertices.iter().map(|v| [v[0], v[2], -v[1]]).collect();
        assert_eq!(
            step_faces(&y_up, &triangles, [0.0, 1.0, 0.0]).faces,
            step_faces(&vertices, &triangles, UP).faces
        );
        assert!(!step_faces(&y_up, &triangles, UP).faces.contains(&true));
    }

    fn mesh(vertices: Vec<[f32; 3]>, triangles: Vec<[u32; 3]>) -> MultiBodyShape {
        MultiBodyShape::CompressedMesh {
            vertices,
            triangles,
        }
    }

    fn mesh_parts(shape: &MultiBodyShape) -> (&[[f32; 3]], &[[u32; 3]]) {
        let MultiBodyShape::CompressedMesh {
            vertices,
            triangles,
        } = shape
        else {
            panic!("expected a mesh")
        };
        (vertices, triangles)
    }

    #[test]
    fn a_plain_body_takes_the_surface_most_of_its_faces_carry() {
        let (vertices, triangles) = flight(1, 16.0);
        let surface = |materials: Vec<Option<LegacyMaterial>>| {
            let bodies = split_stairs(
                mesh(vertices.clone(), triangles.clone()),
                &[ChildMaterials::PerVertex(materials)],
                UP,
                true,
            );
            assert_eq!(bodies.len(), 1);
            bodies[0].1
        };
        let heavy_stone = Some(LegacyMaterial::Fallout(10));
        let dirt = Some(LegacyMaterial::Fallout(2));
        let mut mostly_stone = vec![heavy_stone; vertices.len()];
        mostly_stone[0] = dirt;
        assert_eq!(surface(mostly_stone), Some(STONE));
        assert_eq!(surface(vec![dirt; vertices.len()]), Some(DIRT));
        assert_eq!(surface(vec![None; vertices.len()]), None);
    }

    #[test]
    fn a_flight_inside_a_mesh_becomes_its_own_stairs_body_in_the_source_surface() {
        let (mut vertices, mut triangles) = flight(3, 16.0);
        let base = vertices.len() as u32;
        vertices.extend(
            [
                [200.0, 0.0, 0.0],
                [200.0, 64.0, 0.0],
                [200.0, 64.0, 128.0],
                [200.0, 0.0, 128.0],
            ]
            .map(|v| v.map(|c| c * GAME_UNIT)),
        );
        triangles.extend([[base, base + 1, base + 2], [base, base + 2, base + 3]]);
        let heavy_metal = ChildMaterials::Uniform(Some(LegacyMaterial::Fallout(11)));
        let bodies = split_stairs(mesh(vertices, triangles.clone()), &[heavy_metal], UP, true);
        assert_eq!(
            bodies.iter().map(|body| (body.1, body.2)).collect::<Vec<_>>(),
            [(Some(METAL), false), (Some(METAL_STAIRS), false), (Some(METAL_STAIRS), true)]
        );
        assert!(matches!(bodies[2].0, MultiBodyShape::Polytope { .. }), "the ramp is one convex slab");
        let (_, rest) = mesh_parts(&bodies[0].0);
        let (steps_vertices, steps) = mesh_parts(&bodies[1].0);
        assert_eq!(rest.len() + steps.len(), triangles.len());
        assert_eq!(rest.len(), 4, "the far floor and the wall stay plain");
        assert!(
            steps
                .iter()
                .flatten()
                .all(|&corner| (corner as usize) < steps_vertices.len())
        );

        let (vertices, triangles) = flight(3, 16.0);
        let parent_without_children = split_stairs(
            mesh(vertices, triangles),
            &[ChildMaterials::Uniform(None)],
            UP,
            false,
        );
        assert_eq!(parent_without_children.len(), 1);
        assert_eq!(parent_without_children[0].1, None);
    }

    #[test]
    fn each_body_of_a_split_takes_its_mesh_pieces_as_one_mesh() {
        let (vertices, triangles) = flight(3, 16.0);
        let piece = || CompoundChild {
            transform: IDENTITY,
            kind: CompoundChildKind::CompressedMesh {
                vertices: vertices.clone(),
                triangles: triangles.clone(),
            },
        };
        let compound = MultiBodyShape::Compound {
            children: vec![piece(), piece()],
        };
        let bodies = split_stairs(
            compound,
            &[ChildMaterials::Uniform(None), ChildMaterials::Uniform(None)],
            UP,
            true,
        );
        assert_eq!(bodies.iter().map(|body| body.2).collect::<Vec<_>>(), [false, false, true, true]);
        assert_eq!(mesh_parts(&bodies[0].0).1.len(), 4, "both far floors");
        assert_eq!(mesh_parts(&bodies[1].0).1.len(), 2 * (triangles.len() - 2));
    }

    #[test]
    fn source_stairs_sub_shapes_split_by_vertex_run() {
        let flat = |x: f32| {
            [
                [x, 0.0, 0.0],
                [x + 1.0, 0.0, 0.0],
                [x + 1.0, 1.0, 0.0],
                [x, 1.0, 0.0],
            ]
        };
        let vertices: Vec<[f32; 3]> = flat(0.0).into_iter().chain(flat(5.0)).collect();
        let triangles = vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]];
        let sheet_metal_stairs = Some(LegacyMaterial::Fallout(81));
        let mut per_vertex = vec![sheet_metal_stairs; 4];
        per_vertex.extend([Some(LegacyMaterial::Fallout(17)); 4]);
        let bodies = split_stairs(
            mesh(vertices.clone(), triangles.clone()),
            &[ChildMaterials::PerVertex(per_vertex)],
            UP,
            true,
        );
        assert_eq!(bodies.len(), 2);
        assert_eq!(mesh_parts(&bodies[0].0).0, &vertices[4..]);
        assert_eq!(mesh_parts(&bodies[1].0), (&vertices[..4], &triangles[..2]));
        assert_eq!(bodies[1].1, Some(METAL_STAIRS));

        let all = split_stairs(
            mesh(vertices, triangles),
            &[ChildMaterials::Uniform(sheet_metal_stairs)],
            UP,
            true,
        );
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].1, Some(METAL_STAIRS));
    }

}
