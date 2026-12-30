//! Fewer combined shapes for an exterior CELL. Every combined shape is its own draw and its own previs target, and a
//! material used across a CELL gets one in each group file whose references carry it.
//!
//! Joining moves whole shapes between the CELL's group files. The files, their references and the collision stay as
//! planned: a file keeps at least one shape, since shipped ones always hold one.

use std::hash::{Hash, Hasher};

use rustc_hash::{FxHashMap, FxHasher};

use crate::f32ops::Vec3;
use crate::group::{Bucket, MAX_BUCKET_VERTICES, Row, RowKey};
use crate::precombine::{NON_OCCLUDER_GROUP_BIT, SMALL_GROUP_BIT};
use crate::shader;

/// Keeps a shadow-only shape from sharing the texture set of the shape its first row comes from.
const SHADOW_ONLY_SOURCE: usize = usize::MAX;
const CELL_SIZE: f32 = 4096.0;
/// The triangles one saved draw may cost. A joined shape is drawn whole as soon as a corner of it is in view, and the
/// chance of that is taken to grow with its size. Over 384 camera views in six places of the Commonwealth, 1000 left
/// 18 to 30% fewer shapes in view for 6 to 15% more triangles; 4000 saved at most 5 points more for up to twice the triangles.
const DRAW_WORTH: f32 = 1000.0;
/// The game picks one detail level for a whole shape by the distance to its centre: with the default settings the
/// nearest piece of a shape this wide still loses its full detail no closer than 1700 units, against 2000 for a small one.
const MAX_JOINED_DIAGONAL: f32 = 3000.0;

struct Unit {
    /// (group, bucket), the first one hosting nothing yet.
    members: Vec<(usize, usize)>,
    vertices: u32,
    triangles: u32,
    min: Vec3,
    max: Vec3,
}

impl Unit {
    fn new(at: (usize, usize), bucket: &Bucket) -> Self {
        let mut unit = Self {
            members: vec![at],
            vertices: bucket.iter().map(|r| r.shape.vertex_count * r.instances.len() as u32).sum(),
            triangles: bucket.iter().map(|r| r.shape.triangle_count * r.instances.len() as u32).sum(),
            min: [f32::INFINITY; 3],
            max: [f32::NEG_INFINITY; 3],
        };
        for row in bucket {
            let positions = row.shape.positions();
            for instance in &row.instances {
                let placed = instance.compose(&row.shape.transform);
                for point in positions.iter().map(|p| placed.apply(p)) {
                    unit.min = [0, 1, 2].map(|a| unit.min[a].min(point[a]));
                    unit.max = [0, 1, 2].map(|a| unit.max[a].max(point[a]));
                }
            }
        }
        unit
    }

    fn diagonal(min: Vec3, max: Vec3) -> f32 {
        (0..3).map(|a| (max[a] - min[a]).powi(2)).sum::<f32>().sqrt()
    }

    fn drawn(triangles: u32, diagonal: f32) -> f32 {
        triangles as f32 * (diagonal / CELL_SIZE).min(1.0)
    }

    /// The triangles drawn for nothing once both are one shape, or `None` when they may not be.
    fn waste(&self, other: &Self) -> Option<f32> {
        if self.vertices + other.vertices > MAX_BUCKET_VERTICES {
            return None;
        }
        let own = [self, other].map(|u| Self::diagonal(u.min, u.max));
        let min = [0, 1, 2].map(|a| self.min[a].min(other.min[a]));
        let max = [0, 1, 2].map(|a| self.max[a].max(other.max[a]));
        let joined = Self::diagonal(min, max);
        if joined > MAX_JOINED_DIAGONAL && joined > own[0].max(own[1]) {
            return None;
        }
        let waste = Self::drawn(self.triangles + other.triangles, joined)
            - Self::drawn(self.triangles, own[0])
            - Self::drawn(other.triangles, own[1]);
        (waste <= DRAW_WORTH).then_some(waste)
    }

    fn absorb(&mut self, other: Self) {
        self.members.extend(other.members);
        self.vertices += other.vertices;
        self.triangles += other.triangles;
        self.min = [0, 1, 2].map(|a| self.min[a].min(other.min[a]));
        self.max = [0, 1, 2].map(|a| self.max[a].max(other.max[a]));
    }
}

/// Joins the cheapest pair until none is worth a draw; the first of equal pairs wins, so the result depends only on
/// the order of `units`.
fn cluster(mut units: Vec<Unit>) -> Vec<Unit> {
    let mut costs: Vec<Vec<Option<f32>>> =
        (0..units.len()).map(|a| (0..a).map(|b| units[a].waste(&units[b])).collect()).collect();
    loop {
        let mut best: Option<(f32, usize, usize)> = None;
        for (a, row) in costs.iter().enumerate() {
            for (b, cost) in row.iter().enumerate() {
                if let Some(cost) = *cost
                    && best.is_none_or(|(least, ..)| cost < least)
                {
                    best = Some((cost, a, b));
                }
            }
        }
        let Some((_, a, b)) = best else { return units };
        let absorbed = units.remove(a);
        units[b].absorb(absorbed);
        costs.remove(a);
        for row in &mut costs[a..] {
            row.remove(a);
        }
        for other in 0..units.len() {
            if other != b {
                costs[other.max(b)][other.min(b)] = units[other].waste(&units[b]);
            }
        }
    }
}

/// Clusters each key's buckets, keys in first-seen order; only clusters of several buckets are returned.
fn clusters<K: Hash + Eq>(groups: &[Vec<Bucket>], key: impl Fn(usize, &Bucket) -> Option<K>) -> Vec<Unit> {
    let mut index: FxHashMap<K, usize> = FxHashMap::default();
    let mut keyed: Vec<Vec<(usize, usize)>> = Vec::new();
    for (g, buckets) in groups.iter().enumerate() {
        for (b, bucket) in buckets.iter().enumerate() {
            if let Some(key) = key(g, bucket) {
                let slot = *index.entry(key).or_insert_with(|| {
                    keyed.push(Vec::new());
                    keyed.len() - 1
                });
                keyed[slot].push((g, b));
            }
        }
    }
    keyed
        .into_iter()
        .filter(|members| members.len() > 1)
        .flat_map(|members| cluster(members.into_iter().map(|(g, b)| Unit::new((g, b), &groups[g][b])).collect()))
        .filter(|unit| unit.members.len() > 1)
        .collect()
}

/// Adds rows to a bucket; a source already in it only gains placements, so its geometry is held once.
fn append<'a>(bucket: &mut Bucket<'a>, rows: impl IntoIterator<Item = Row<'a>>) {
    for row in rows {
        let held = bucket.iter_mut().find(|held| {
            std::ptr::eq(held.shape, row.shape)
                && held.data_offset == row.data_offset
                && held.shader.grayscale.to_bits() == row.shader.grayscale.to_bits()
        });
        match held {
            Some(held) => held.instances.extend(row.instances),
            None => bucket.push(row),
        }
    }
}

/// What decides how a shape looks. The material CRC leaves some fields out, such as the emissive colour; the material's
/// file name does not show, and the palette scale is stored with each placement.
fn look(row: &Row) -> u64 {
    let mut hasher = FxHasher::default();
    row.shader.hash_fields(&["Name", "Grayscale to Palette Scale"], &mut hasher);
    for texture in row.shader.textures.iter().flatten() {
        texture.to_ascii_lowercase().hash(&mut hasher);
    }
    hasher.finish()
}

fn join_key(mesh_id: u32, bucket: &Bucket) -> Option<(RowKey, u64, u32)> {
    let row = &bucket[0];
    (shader::is_lighting(&row.shader) && !shader::order_dependent(&row.shader, row.alpha))
        .then(|| (row.key(), look(row), mesh_id & NON_OCCLUDER_GROUP_BIT))
}

/// Joins shapes of one look across the group files of one exterior CELL.
pub(crate) fn join_groups(mesh_ids: &[u32], groups: &mut [Vec<Bucket>]) {
    let mut joined = clusters(groups, |g, bucket| join_key(mesh_ids[g], bucket));
    let mut shapes: Vec<usize> = groups.iter().map(Vec::len).collect();
    for &(g, _) in joined.iter().flat_map(|unit| &unit.members) {
        shapes[g] -= 1;
    }
    let mut hosts = Vec::with_capacity(joined.len());
    for unit in &joined {
        // The file of small references may stop drawing at a distance, so only small shapes stay in one.
        let small = |g: usize| mesh_ids[g] & SMALL_GROUP_BIT != 0;
        let host = unit.members.iter().map(|m| m.0).min_by_key(|&g| (small(g), shapes[g], g)).unwrap();
        shapes[host] += 1;
        hosts.push(host);
    }
    for g in (0..groups.len()).filter(|&g| shapes[g] == 0) {
        let kept = joined
            .iter()
            .enumerate()
            .flat_map(|(u, unit)| unit.members.iter().enumerate().filter(|(_, m)| m.0 == g).map(move |(i, m)| (u, i, m.1)))
            .min_by_key(|&(.., b)| groups[g][b].iter().map(|r| r.shape.triangle_count * r.instances.len() as u32).sum::<u32>());
        if let Some((unit, member, _)) = kept {
            joined[unit].members.remove(member);
        }
    }

    let mut taken: Vec<Vec<Option<Bucket>>> =
        groups.iter_mut().map(|buckets| std::mem::take(buckets).into_iter().map(Some).collect()).collect();
    for (unit, host) in joined.iter().zip(hosts) {
        let slot = unit.members.iter().find(|m| m.0 == host).expect("a host is a member").1;
        let mut bucket = Bucket::new();
        append(&mut bucket, taken[host][slot].take().expect("a shape joins once"));
        for &(g, b) in unit.members.iter().filter(|&&m| m != (host, slot)) {
            append(&mut bucket, taken[g][b].take().expect("a shape joins once"));
        }
        taken[host][slot] = Some(bucket);
    }
    for (buckets, taken) in groups.iter_mut().zip(taken) {
        buckets.extend(taken.into_iter().flatten());
    }
}

/// Lets one shape that only shadow passes draw cast for several solid ones, whatever their materials. A shape that finds
/// no partner keeps casting its own shadow.
pub(crate) fn share_shadows(mesh_ids: &[u32], groups: &mut [Vec<Bucket>]) {
    let shared = clusters(groups, |_, bucket| {
        let row = &bucket[0];
        row.shader.casts_solid_shadow(row.alpha).then(|| (row.shape.vertex_desc, row.shader.double_sided()))
    });
    for unit in shared {
        let host = unit.members.iter().map(|m| m.0).min_by_key(|&g| (mesh_ids[g] & SMALL_GROUP_BIT != 0, g)).unwrap();
        let mut stand_in = Bucket::new();
        for (g, b) in unit.members {
            append(&mut stand_in, groups[g][b].iter().cloned());
            groups[g][b].iter_mut().for_each(|row| row.shader.stop_casting());
        }
        let shader = stand_in[0].shader.shadow_only();
        for row in &mut stand_in {
            row.source_index = SHADOW_ONLY_SOURCE;
            row.alpha = None;
            row.shader = shader.clone();
        }
        groups[host].push(stand_in);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::f32ops::Transform;
    use crate::group::RetainedShape;
    use crate::group::tests::{empty_model, retained};
    use crate::shader::Alpha;
    use std::sync::Arc;

    fn solid(material: u32) -> RetainedShape {
        let mut shape = retained(100, 50, None);
        let shader = Arc::get_mut(&mut shape.shader).unwrap();
        shader.textures = Some(vec!["Wall_d.dds".into()]);
        shader.material_crc32 = material;
        shape
    }

    fn at(x: f32) -> Transform {
        Transform { translation: [x, 0.0, 0.0], ..Transform::IDENTITY }
    }

    fn row<'a>(model: &'a crate::group::SourceModel, shape: &'a RetainedShape, data_offset: u32, places: &[f32]) -> Row<'a> {
        Row {
            source_index: 0,
            model,
            shape,
            shader: shape.shader.as_ref().clone(),
            alpha: None,
            instances: places.iter().map(|&x| at(x)).collect(),
            data_offset,
            leaf: None,
        }
    }

    /// (material, source, place) of every placement, sorted.
    fn placements(groups: &[Vec<Bucket>]) -> Vec<(u32, u32, i32)> {
        let mut all: Vec<_> = groups
            .iter()
            .flatten()
            .flatten()
            .flat_map(|r| r.instances.iter().map(|i| (r.shader.material_crc32, r.data_offset, i.translation[0] as i32)))
            .collect();
        all.sort_unstable();
        all
    }

    #[test]
    fn a_look_shared_by_group_files_becomes_one_shape_and_every_file_keeps_one() {
        let model = empty_model();
        let (wall, roof, sign) = (solid(1), solid(2), solid(3));
        let mut groups = vec![
            vec![vec![row(&model, &wall, 10, &[0.0])], vec![row(&model, &roof, 20, &[0.0])]],
            vec![vec![row(&model, &wall, 10, &[300.0, 600.0])], vec![row(&model, &sign, 30, &[300.0])]],
            vec![vec![row(&model, &wall, 11, &[900.0])], vec![row(&model, &roof, 20, &[900.0])]],
        ];
        let before = placements(&groups);
        join_groups(&[1, 2, 3], &mut groups);
        assert_eq!(placements(&groups), before);
        assert_eq!(groups.iter().map(Vec::len).collect::<Vec<_>>(), [1, 1, 1]);
        let walls = groups.iter().flatten().find(|b| b[0].shader.material_crc32 == 1).unwrap();
        assert_eq!(walls.iter().map(|r| (r.data_offset, r.instances.len())).collect::<std::collections::BTreeMap<_, _>>(), [(10, 3), (11, 1)].into());
    }

    #[test]
    fn a_file_whose_only_shape_would_leave_keeps_it() {
        let model = empty_model();
        let wall = solid(1);
        let mut groups: Vec<_> = (0..3).map(|i| vec![vec![row(&model, &wall, 10, &[i as f32 * 100.0])]]).collect();
        let before = placements(&groups);
        join_groups(&[1, 2, 3], &mut groups);
        assert_eq!(placements(&groups), before);
        assert!(groups.iter().all(|g| g.len() == 1));
    }

    #[test]
    fn shapes_that_look_different_or_blend_or_lie_far_apart_stay_apart() {
        let model = empty_model();
        let (wall, other) = (solid(1), solid(2));
        let apart = |second: Row<'_>, ids: [u32; 2]| {
            let mut groups = vec![
                vec![vec![row(&model, &wall, 10, &[0.0])], vec![row(&model, &other, 90, &[0.0])]],
                vec![vec![second], vec![row(&model, &other, 91, &[9000.0])]],
            ];
            join_groups(&ids, &mut groups);
            groups.iter().map(Vec::len).sum::<usize>() == 4
        };
        let near = || row(&model, &wall, 10, &[100.0]);
        assert!(!apart(near(), [1, 2]));
        assert!(!apart(near(), [1, SMALL_GROUP_BIT | 2]));
        assert!(apart(near(), [1, NON_OCCLUDER_GROUP_BIT | 2]));
        assert!(apart(row(&model, &wall, 10, &[9000.0]), [1, 2]));
        assert!(apart(Row { alpha: Some(Alpha { flags: 0x200, threshold: 128 }), ..near() }, [1, 2]));
        for (first, second) in [(0x10, 0), (0, 0x10)] {
            let mut two_sided = near();
            two_sided.shader.flags2 = first;
            two_sided.shader.flags1 = second << 12;
            assert!(apart(two_sided, [1, 2]));
        }
        let mut glowing = near();
        glowing.shader.fields.insert("Emissive Multiple".into(), nif_core_native::model::NifValue::Float(2.0));
        assert!(apart(glowing, [1, 2]), "the material CRC leaves the emissive fields out");

        let blend = || Some(Alpha { flags: 1, threshold: 0 });
        let mut blended = vec![
            vec![vec![Row { alpha: blend(), ..near() }], vec![row(&model, &other, 90, &[0.0])]],
            vec![vec![Row { alpha: blend(), ..near() }], vec![row(&model, &other, 91, &[9000.0])]],
        ];
        join_groups(&[1, 2], &mut blended);
        assert_eq!(blended.iter().map(Vec::len).sum::<usize>(), 4);
    }

    #[test]
    fn a_joined_shape_leaves_the_small_reference_file_and_fits_its_vertex_count() {
        let model = empty_model();
        let (wall, roof) = (solid(1), solid(2));
        let mut groups = vec![
            vec![vec![row(&model, &wall, 10, &[0.0])], vec![row(&model, &roof, 20, &[0.0])]],
            vec![vec![row(&model, &wall, 10, &[50.0])], vec![row(&model, &roof, 21, &[9000.0])]],
        ];
        join_groups(&[SMALL_GROUP_BIT | 1, 2], &mut groups);
        assert_eq!(groups.iter().map(Vec::len).collect::<Vec<_>>(), [1, 2]);

        let places = vec![0.0; 400];
        let mut full = vec![
            vec![vec![row(&model, &wall, 10, &places)], vec![row(&model, &roof, 20, &[0.0])]],
            vec![vec![row(&model, &wall, 10, &places)], vec![row(&model, &roof, 21, &[9000.0])]],
        ];
        join_groups(&[1, 2], &mut full);
        assert_eq!(full.iter().map(Vec::len).sum::<usize>(), 4);
    }

    fn caster(material: u32, flags2: u32) -> RetainedShape {
        let mut shape = solid(material);
        let shader = Arc::get_mut(&mut shape.shader).unwrap();
        (shader.flags1, shader.flags2) = (1 << 9, 1 | flags2);
        shader.fields.insert("Name".into(), nif_core_native::model::NifValue::String(format!("Materials\\{material}.BGSM")));
        shape
    }

    fn is_stand_in(bucket: &Bucket) -> bool {
        bucket[0].shader.flags1 & 1 << 20 != 0
    }

    #[test]
    fn solid_shapes_of_different_materials_cast_through_one_shape_nothing_else_shows() {
        let model = empty_model();
        let (wall, roof, fence, tree) = (caster(1, 0), caster(2, 0), caster(3, 1 << 4), caster(4, shader::TREE_ANIM));
        let mut see_through = caster(5, 0);
        Arc::get_mut(&mut see_through.shader).unwrap().non_occluder = true;
        let mut silent = caster(6, 0);
        Arc::get_mut(&mut silent.shader).unwrap().flags1 = 0;
        let holes = Some(Alpha { flags: 0x200, threshold: 128 });
        let mut groups = vec![
            vec![vec![row(&model, &wall, 10, &[0.0])], vec![row(&model, &fence, 30, &[0.0])], vec![row(&model, &tree, 40, &[0.0])]],
            vec![
                vec![row(&model, &roof, 20, &[50.0])],
                vec![Row { alpha: holes, ..row(&model, &roof, 21, &[60.0]) }],
                vec![row(&model, &see_through, 50, &[0.0])],
                vec![row(&model, &silent, 60, &[0.0])],
            ],
        ];
        let before = groups.clone();
        share_shadows(&[SMALL_GROUP_BIT | 1, 2], &mut groups);

        assert_eq!(groups.iter().map(Vec::len).collect::<Vec<_>>(), [3, 5], "the large file takes the new shape");
        let stand_in = groups[1].last().unwrap();
        assert_eq!(stand_in.iter().map(|r| r.data_offset).collect::<Vec<_>>(), [10, 20]);
        let nif_flags = |r: &Row| (r.shader.flags1, r.shader.flags2, r.shader.fields["Name"].clone());
        let unnamed = nif_core_native::model::NifValue::String(String::new());
        assert_eq!(nif_flags(&stand_in[0]), (1 << 9 | 1 << 20 | 1 << 31, 1 | 1 << 7 | 1 << 18, unnamed.clone()));
        for (g, b) in [(0, 0), (1, 0)] {
            assert_eq!(nif_flags(&groups[g][b][0]), (0, 1, unnamed.clone()));
        }
        for (g, b) in [(0, 1), (0, 2), (1, 1), (1, 2), (1, 3)] {
            assert_eq!(nif_flags(&groups[g][b][0]), nif_flags(&before[g][b][0]), "shape {g} {b} casts as before");
        }
        assert_eq!(groups.iter().flatten().filter(|b| is_stand_in(b)).count(), 1);
    }

    #[test]
    fn one_and_two_sided_shapes_get_their_own_shadow_shapes() {
        let model = empty_model();
        let shapes = [caster(1, 0), caster(2, 0), caster(3, 1 << 4), caster(4, 1 << 4)];
        let mut groups = vec![shapes.iter().zip(1..).map(|(s, id)| vec![row(&model, s, id, &[0.0])]).collect::<Vec<_>>()];
        share_shadows(&[1], &mut groups);
        let stand_ins: Vec<_> = groups[0].iter().filter(|b| is_stand_in(b)).collect();
        assert_eq!(stand_ins.len(), 2);
        assert_eq!(stand_ins.iter().map(|b| b.iter().map(|r| r.data_offset).collect::<Vec<_>>()).collect::<Vec<_>>(), [vec![1, 2], vec![3, 4]]);
        assert_eq!(stand_ins.iter().map(|b| b[0].shader.double_sided()).collect::<Vec<_>>(), [false, true]);
    }
}
