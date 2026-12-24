use std::collections::{BTreeMap, HashMap};

use crate::atlas::AtlasList;
use crate::descriptors::{BBox, QuadDesc};
use crate::input::{StaticDesc, WorldspaceInput};
use crate::objects::geometry::LodGeometry;
use crate::objects::static_desc::{ShapeDesc, ShapeFlags, atlas_build_key};
use crate::progress::{ObjectModelTelemetry, ObjectSimplifyStats};
use crate::settings::{Fo76BtoMultiboundMode, ObjectSettings};

#[derive(Clone)]
pub struct SegmentDesc {
    pub id: i32,
    pub start_triangle: u32,
    pub num_triangles: u16,
}

pub struct MultiBoundAabb {
    pub position: [f32; 3],
    pub extent: [f32; 3],
}

pub struct BtoAlpha {
    pub flags: u16,
    pub threshold: u8,
}

pub enum BtoShader {
    Lighting {
        texture_set: [String; 10],
        flags1: u32,
        flags2: u32,
        clamp: u32,
        backlight: Option<f32>,
        grayscale_scale: Option<f32>,
        specular_strength: f32,
        smoothness: f32,
    },
}

pub struct BtoShape {
    pub geometry: LodGeometry,
    pub segments: Vec<SegmentDesc>,
    pub segment_count: i32,
    pub translation: [f32; 3],
    pub scale: f32,
    pub center: [f32; 3],
    pub radius: f32,
    pub multibound: MultiBoundAabb,
    pub name_index_at: bool,
    pub shader: BtoShader,
    pub alpha: Option<BtoAlpha>,
    pub enable_parent: u32,
}

const ROOT_CHILD_LIMIT: usize = 8192;
const BUCKET_LIMIT: usize = 60_000;
const SEGMENT_LIMIT: usize = 65_535;

const PRESERVED_TEXTURES: [&str; 9] = [
    r"Textures\White.dds",
    r"Textures\Gray.dds",
    r"Textures\Grey.dds",
    r"Textures\Black.dds",
    r"Textures\Brightyellow.dds",
    r"Textures\Default_n.dds",
    r"Textures\Shared\FlatWhite01_d.dds",
    r"Textures\Shared\FlatFlat_n.dds",
    r"Textures\Shared\White01_s.dds",
];

pub fn generate_segments(quad: &QuadDesc, shape_x: f32, shape_y: f32, num_triangles: u16) -> Vec<SegmentDesc> {
    let mut id = 0;
    if quad.quad_level == 4 {
        let cell = quad.quad_offset / quad.quad_level as f32;
        let last = quad.quad_level - 1;
        let i = ((shape_x / cell) as i32).clamp(0, last);
        let j = ((shape_y / cell) as i32).clamp(0, last);
        id = quad.quad_level * i + j;
    }
    vec![SegmentDesc { id, start_triangle: 0, num_triangles }]
}

pub fn transform_shape(quad: &QuadDesc, stat: &StaticDesc, shape: &mut ShapeDesc, atlas: &AtlasList, settings: &ObjectSettings) -> bool {
    transform(quad, stat, shape, atlas, settings, None)
}

pub fn transform_shape_with_world(
    quad: &QuadDesc,
    stat: &StaticDesc,
    shape: &mut ShapeDesc,
    atlas: &AtlasList,
    settings: &ObjectSettings,
    world: &WorldspaceInput,
) -> bool {
    transform(quad, stat, shape, atlas, settings, Some(world))
}

fn mul4(a: &[[f32; 4]; 4], b: &[[f32; 4]; 4]) -> [[f32; 4]; 4] {
    std::array::from_fn(|i| {
        std::array::from_fn(|j| (((0.0 + a[i][0] * b[0][j]) + a[i][1] * b[1][j]) + a[i][2] * b[2][j]) + a[i][3] * b[3][j])
    })
}

fn mul3(a: &[[f32; 3]; 3], b: &[[f32; 3]; 3]) -> [[f32; 3]; 3] {
    std::array::from_fn(|i| std::array::from_fn(|j| ((0.0 + a[i][0] * b[0][j]) + a[i][1] * b[1][j]) + a[i][2] * b[2][j]))
}

fn apply(m: &[[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    std::array::from_fn(|i| (m[i][0] * v[0] + m[i][1] * v[1]) + m[i][2] * v[2])
}

fn apply_offset(m: &[[f32; 3]; 3], v: [f32; 3], t: [f32; 3]) -> [f32; 3] {
    std::array::from_fn(|i| ((m[i][0] * v[0] + m[i][1] * v[1]) + m[i][2] * v[2]) + t[i])
}

fn transform(
    quad: &QuadDesc,
    stat: &StaticDesc,
    shape: &mut ShapeDesc,
    atlas: &AtlasList,
    settings: &ObjectSettings,
    world: Option<&WorldspaceInput>,
) -> bool {
    if shape.geometry.triangles.is_empty() {
        return false;
    }
    let t = [stat.pos[0] - 4096.0 * quad.x as f32, stat.pos[1] - 4096.0 * quad.y as f32, stat.pos[2]];
    shape.x = t[0];
    shape.y = t[1];

    let r = shape.rotation;
    let n = mul4(&stat.part_transform, &shape.node_transform);
    let nr: [[f32; 3]; 3] = std::array::from_fn(|i| [n[i][0], n[i][1], n[i][2]]);
    let nt = [n[0][3], n[1][3], n[2][3]];
    // Directions use Nr·R while positions use R·Nr; the written direction bytes follow this order.
    let m = mul3(&nr, &r);
    let s_node = shape.node_scale * stat.part_scale;
    let s_ref = stat.scale;
    let level = quad.quad_level as f32;

    let mut bbox = BBox::empty();
    for v in &mut shape.geometry.vertices {
        let v1 = v.map(|c| s_node * c);
        let v3 = apply_offset(&nr, v1, nt).map(|c| s_ref * c);
        let w = apply_offset(&r, v3, t);
        bbox.grow_vertex(w);
        *v = w.map(|c| c / level);
    }
    shape.bounding_box = bbox;
    let g = &mut shape.geometry;
    for d in g.normals.iter_mut().chain(g.tangents.iter_mut()).chain(g.bitangents.iter_mut()) {
        *d = apply(&m, *d);
    }

    shape.flags.remove(ShapeFlags::IS_HIGH_DETAIL);
    if settings.no_vertex_colors && !shape.flags.contains(ShapeFlags::IS_PASSTHRU) {
        shape.flags.remove(ShapeFlags::HAS_VERTEX_COLOR);
        shape.geometry.vertex_colors.clear();
    }

    let tol_min = 0.0 - (settings.uv_range - 1.0);
    let tol_max = 1.0 + (settings.uv_range - 1.0);
    let force = shape.flags.contains(ShapeFlags::IS_GRASS) || shape.texture_clamp_mode != 3;
    shape.textures_key = atlas_build_key(atlas, &shape.textures[..3], shape.alpha_threshold);
    let exempt = shape.name.to_lowercase().contains("noatlas") || shape.static_model.to_lowercase().contains("noatlas");
    if !exempt && let Some(rect) = atlas.get(&shape.textures_key) {
        let outside = |c: f32| c < tol_min || c > tol_max;
        if !force && shape.geometry.uvcoords.iter().any(|uv| outside(uv[0]) || outside(uv[1])) {
            return true;
        }
        for uv in &mut shape.geometry.uvcoords {
            let (u, v) = rect.uv_atlas(uv[0], uv[1]);
            *uv = [u, v];
        }
        let old = std::mem::take(&mut shape.textures);
        let (diffuse, normal, specular) = (&old[0], &old[1], &old[7]);
        for (slot, texture) in old.iter().enumerate() {
            if texture.is_empty() {
                continue;
            }
            shape.textures[slot] = if texture.eq_ignore_ascii_case(diffuse) {
                rect.atlas_diffuse.clone()
            } else if texture.eq_ignore_ascii_case(normal) {
                rect.atlas_normal.clone()
            } else if !specular.is_empty() && texture.eq_ignore_ascii_case(specular) {
                rect.atlas_specular.clone()
            } else if PRESERVED_TEXTURES.iter().any(|p| texture.eq_ignore_ascii_case(p)) {
                texture.clone()
            } else {
                String::new()
            };
        }
        if shape.flags.intersects(ShapeFlags::IS_GREYSCALE_TO_PALETTE | ShapeFlags::IS_GREYSCALE_TO_ALPHA) {
            shape.textures[3] = old[3].clone();
        }
        shape.textures_key = atlas_build_key(atlas, &shape.textures[..3], shape.alpha_threshold);
        shape.flags.remove(ShapeFlags::IS_HIGH_DETAIL);
        shape.texture_clamp_mode = 0;
        shape.specular_strength = 1.0;
        shape.smoothness = 1.0;
    }

    if settings.remove_unseen_faces
        && let Some(world) = world
        && !shape.geometry.vertices.is_empty()
    {
        let visible: Vec<bool> = shape.geometry.vertices.iter().map(|&v| !vertex_hidden(world, quad, v, level)).collect();
        let before = shape.geometry.triangles.len();
        shape.geometry.triangles.retain(|tri| tri.iter().any(|&i| visible[i as usize]));
        if shape.geometry.triangles.len() != before {
            shape.geometry.remove_unused();
        }
        if shape.geometry.triangles.is_empty() {
            return false;
        }
    }

    let num_triangles = (shape.geometry.triangles.len() % 65_536) as u16;
    shape.segments = generate_segments(quad, shape.x, shape.y, num_triangles);
    true
}

/// Under the cell's water, or below its terrain surface.
fn vertex_hidden(world: &WorldspaceInput, quad: &QuadDesc, v: [f32; 3], level: f32) -> bool {
    let (x, y, z) = (v[0] * level, v[1] * level, v[2] * level);
    let cell_x = quad.x.saturating_add((x / 4096.0).floor() as i32);
    let cell_y = quad.y.saturating_add((y / 4096.0).floor() as i32);
    let Some(cell) = world.cell(cell_x, cell_y) else {
        return false;
    };
    let water = cell.water_height;
    if !water.is_nan() && water < 16_777_216.0 && water > z {
        return true;
    }
    if cell.heights.len() != 33 * 33 {
        return false;
    }
    let post = |l: f32| {
        let f = (l / 128.0).clamp(0.0, 32.0);
        let base = (f.floor() as usize).min(31);
        (base, (f - base as f32).clamp(0.0, 1.0))
    };
    let (x0, fx) = post(x.rem_euclid(4096.0));
    let (y0, fy) = post(y.rem_euclid(4096.0));
    let height = |c: usize, r: usize| cell.heights[c + 33 * r];
    let (h00, h10, h01, h11) = (height(x0, y0), height(x0 + 1, y0), height(x0, y0 + 1), height(x0 + 1, y0 + 1));
    let pmin = h00.min(h10).min(h01).min(h11);
    let pmax = h00.max(h10).max(h01).max(h11);
    let a = h00 + (h10 - h00) * fx;
    let b = h01 + (h11 - h01) * fx;
    let h = a + (b - a) * fy;
    z < pmin || (z <= pmax && z < h)
}

pub fn build_bto(quad: &mut QuadDesc, shapes: Vec<ShapeDesc>, settings: &ObjectSettings) -> Vec<BtoShape> {
    build_tile(quad, shapes, settings, BuildMode::Generated).shapes
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuildMode {
    Generated,
    Source,
}

pub(crate) struct TileBuild {
    pub shapes: Vec<BtoShape>,
    pub simplify: ObjectSimplifyStats,
    pub models: Vec<ObjectModelTelemetry>,
}

pub(crate) fn build_tile(quad: &mut QuadDesc, shapes: Vec<ShapeDesc>, settings: &ObjectSettings, mode: BuildMode) -> TileBuild {
    let mut simplify = ObjectSimplifyStats::default();
    let mut models: BTreeMap<String, ObjectModelTelemetry> = BTreeMap::new();
    let mut prepared = Vec::new();
    for mut shape in shapes {
        if mode == BuildMode::Generated && !shape.geometry.triangles.is_empty() {
            shape.geometry.remove_unused();
        }
        let triangles = shape.geometry.triangles.len() as u64;
        if triangles == 0 {
            continue;
        }
        let model = models
            .entry(shape.static_model.clone())
            .or_insert_with(|| ObjectModelTelemetry { model: shape.static_model.clone(), ..Default::default() });
        model.shape_count += 1;
        model.triangles_before += triangles;
        model.triangles_after += triangles;
        simplify.shapes_considered += 1;
        simplify.triangles_before += triangles;
        simplify.triangles_after += triangles;
        prepared.push(bto_shape(quad, shape, settings));
    }
    let multibound = settings.fo76_bto_multibound_mode;
    let merged = if mode == BuildMode::Generated || settings.fo76_bto_merge_atlassed_shapes {
        merge_shapes(prepared, quad, multibound)
    } else {
        prepared
    };
    let shapes = fit_root_children(merged, ROOT_CHILD_LIMIT, quad, multibound, &mut simplify);
    TileBuild { shapes, simplify, models: models.into_values().collect() }
}

fn bto_shape(quad: &mut QuadDesc, shape: ShapeDesc, settings: &ObjectSettings) -> BtoShape {
    let n = shape.geometry.triangles.len();
    let segments = generate_segments(quad, shape.x, shape.y, n.min(SEGMENT_LIMIT) as u16);
    let translation = shape.bto_translation.unwrap_or([quad.x as f32 * 4096.0, quad.y as f32 * 4096.0, 0.0]);
    let scale = shape.bto_scale.unwrap_or(quad.quad_level as f32);

    let flags = shape.flags;
    let (mut flags1, mut flags2) = (0x8040_0001u32, 0x1u32);
    for (flag, bits1, bits2) in [
        (ShapeFlags::CASTS_SHADOWS, 0x200, 0),
        (ShapeFlags::IS_DECAL, 0x0400_0000 | 0x0800_0000, 0x8),
        (ShapeFlags::IS_GREYSCALE_TO_PALETTE, 0x10, 0),
        (ShapeFlags::IS_GREYSCALE_TO_ALPHA, 0x20, 0),
        (ShapeFlags::HAS_LOD_FLAG, 0, 0x4),
        (ShapeFlags::HAS_VERTEX_COLOR, 0, 0x20),
        (ShapeFlags::IS_DOUBLE_SIDED, 0, 0x10),
    ] {
        if flags.contains(flag) {
            flags1 |= bits1;
            flags2 |= bits2;
        }
    }
    let greyscale = flags.intersects(ShapeFlags::IS_GREYSCALE_TO_PALETTE | ShapeFlags::IS_GREYSCALE_TO_ALPHA);
    let is_alpha = flags.contains(ShapeFlags::IS_ALPHA);
    let threshold = if settings.use_alpha_threshold { shape.alpha_threshold } else { settings.alpha_threshold };

    quad.out_values.total_tri_count = quad.out_values.total_tri_count.wrapping_add(n as u32);
    quad.out_values.reduced_tri_count = quad.out_values.reduced_tri_count.wrapping_add(n as u32);

    let mut out = BtoShape {
        geometry: shape.geometry,
        segments,
        segment_count: quad.quad_level,
        translation,
        scale,
        center: [0.0; 3],
        radius: 0.0,
        multibound: MultiBoundAabb { position: [0.0; 3], extent: [0.0; 3] },
        name_index_at: is_alpha,
        shader: BtoShader::Lighting {
            texture_set: shape.textures,
            flags1,
            flags2,
            clamp: shape.texture_clamp_mode,
            backlight: settings.use_backlight.then_some(shape.backlight_power),
            grayscale_scale: greyscale.then_some(shape.grayscale_to_palette_scale),
            specular_strength: shape.specular_strength,
            smoothness: shape.smoothness,
        },
        alpha: is_alpha.then_some(BtoAlpha { flags: 4844, threshold }),
        enable_parent: shape.enable_parent,
    };
    refresh_bounds(&mut out, quad, settings.fo76_bto_multibound_mode);
    out
}

fn local_box(geometry: &LodGeometry) -> BBox {
    let mut bbox = BBox::empty();
    for &v in &geometry.vertices {
        bbox.grow_vertex(v);
    }
    bbox
}

fn refresh_bounds(shape: &mut BtoShape, quad: &QuadDesc, mode: Fo76BtoMultiboundMode) {
    let bbox = local_box(&shape.geometry);
    shape.center = bbox.center(false);
    shape.radius = bbox.radius();
    shape.multibound = multibound(quad, mode, &bbox, shape.translation, shape.scale);
}

fn multibound(quad: &QuadDesc, mode: Fo76BtoMultiboundMode, bbox: &BBox, t: [f32; 3], s: f32) -> MultiBoundAabb {
    let lo: [f32; 3] = std::array::from_fn(|i| t[i] + bbox.min[i] * s);
    let mut hi: [f32; 3] = std::array::from_fn(|i| t[i] + bbox.max[i] * s);
    if hi[2] < 0.0 {
        hi[2] = 0.0;
    }
    match mode {
        Fo76BtoMultiboundMode::Shape => MultiBoundAabb {
            position: std::array::from_fn(|i| (lo[i] + hi[i]) / 2.0),
            extent: std::array::from_fn(|i| (hi[i] - lo[i]) / 2.0),
        },
        Fo76BtoMultiboundMode::Tile => {
            let half = quad.quad_offset.max(4096.0) / 2.0;
            MultiBoundAabb {
                position: [quad.x as f32 * 4096.0 + half, quad.y as f32 * 4096.0 + half, (lo[2] + hi[2]) / 2.0],
                extent: [half + 4096.0, half + 4096.0, ((hi[2] - lo[2]) / 2.0).max(65_536.0)],
            }
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
struct MergeKey {
    name_index_at: bool,
    textures: [String; 10],
    flags: [u32; 3],
    backlight: Option<u32>,
    grayscale: Option<u32>,
    specular: [u32; 2],
    alpha: Option<(u16, u8)>,
    enable_parent: u32,
    translation: [u32; 3],
    scale: u32,
    segment_count: i32,
    attributes: [bool; 4],
}

impl MergeKey {
    fn of(shape: &BtoShape) -> Self {
        let BtoShader::Lighting { texture_set, flags1, flags2, clamp, backlight, grayscale_scale, specular_strength, smoothness } =
            &shape.shader;
        let g = &shape.geometry;
        Self {
            name_index_at: shape.name_index_at,
            textures: texture_set.clone(),
            flags: [*flags1, *flags2, *clamp],
            backlight: backlight.map(f32::to_bits),
            grayscale: grayscale_scale.map(f32::to_bits),
            specular: [specular_strength.to_bits(), smoothness.to_bits()],
            alpha: shape.alpha.as_ref().map(|a| (a.flags, a.threshold)),
            enable_parent: shape.enable_parent,
            translation: shape.translation.map(f32::to_bits),
            scale: shape.scale.to_bits(),
            segment_count: shape.segment_count,
            attributes: [!g.uvcoords.is_empty(), !g.normals.is_empty(), !g.tangents.is_empty(), !g.vertex_colors.is_empty()],
        }
    }
}

fn can_take(bucket: &BtoShape, shape: &BtoShape) -> bool {
    let Some(first) = shape.segments.first() else {
        return false;
    };
    let held: usize = bucket.segments.iter().filter(|s| s.id == first.id).map(|s| usize::from(s.num_triangles)).sum();
    bucket.geometry.vertices.len() + shape.geometry.vertices.len() <= BUCKET_LIMIT
        && bucket.geometry.triangles.len() + shape.geometry.triangles.len() <= BUCKET_LIMIT
        && held + usize::from(first.num_triangles) <= SEGMENT_LIMIT
}

fn join(bucket: &mut BtoShape, shape: BtoShape) {
    let base_vertex = bucket.geometry.vertices.len() as u32;
    let base_triangle = bucket.geometry.triangles.len() as u32;
    let (dst, src) = (&mut bucket.geometry, shape.geometry);
    dst.vertices.extend(src.vertices);
    dst.uvcoords.extend(src.uvcoords);
    dst.normals.extend(src.normals);
    dst.tangents.extend(src.tangents);
    dst.bitangents.extend(src.bitangents);
    dst.vertex_colors.extend(src.vertex_colors);
    dst.triangles.extend(src.triangles.iter().map(|t| t.map(|i| i + base_vertex)));
    for segment in shape.segments {
        let start = segment.start_triangle + base_triangle;
        match bucket.segments.last_mut() {
            Some(last) if last.id == segment.id && last.start_triangle + u32::from(last.num_triangles) == start => {
                last.num_triangles = last.num_triangles.saturating_add(segment.num_triangles);
            }
            _ => bucket.segments.push(SegmentDesc { id: segment.id, start_triangle: start, num_triangles: segment.num_triangles }),
        }
    }
}

fn merge_shapes(shapes: Vec<BtoShape>, quad: &QuadDesc, mode: Fo76BtoMultiboundMode) -> Vec<BtoShape> {
    if shapes.len() <= 1 {
        return shapes;
    }
    let mut passthrough = Vec::new();
    let mut groups: Vec<Vec<BtoShape>> = Vec::new();
    let mut group_of: HashMap<MergeKey, usize> = HashMap::new();
    for shape in shapes {
        if shape.segments.len() != 1 {
            passthrough.push(shape);
            continue;
        }
        let group = *group_of.entry(MergeKey::of(&shape)).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[group].push(shape);
    }
    let mut out = Vec::new();
    for mut group in groups {
        group.sort_by_key(|s| s.segments[0].id);
        let mut buckets: Vec<BtoShape> = Vec::new();
        for shape in group {
            match buckets.iter_mut().find(|bucket| can_take(bucket, &shape)) {
                Some(bucket) => join(bucket, shape),
                None => buckets.push(shape),
            }
        }
        for mut bucket in buckets {
            refresh_bounds(&mut bucket, quad, mode);
            out.push(bucket);
        }
    }
    out.extend(passthrough);
    out
}

/// Keeps a tile under the engine's root-child limit: merges the smallest shapes first, then drops the least
/// important.
pub(crate) fn fit_root_children(
    shapes: Vec<BtoShape>,
    limit: usize,
    quad: &QuadDesc,
    mode: Fo76BtoMultiboundMode,
    simplify: &mut ObjectSimplifyStats,
) -> Vec<BtoShape> {
    if shapes.len() <= limit {
        return shapes;
    }
    let mut shapes = merge_smallest(shapes, limit, quad, mode);
    if shapes.len() > limit {
        let priority = |s: &BtoShape| if s.radius.is_finite() { s.radius } else { 0.0 };
        shapes.sort_by(|a, b| {
            priority(b).total_cmp(&priority(a)).then(b.geometry.triangles.len().cmp(&a.geometry.triangles.len()))
        });
        let dropped = shapes.split_off(limit);
        simplify.shapes_skipped += dropped.len() as u64;
        let triangles: u64 = dropped.iter().map(|s| s.geometry.triangles.len() as u64).sum();
        simplify.triangles_after = simplify.triangles_after.saturating_sub(triangles);
    }
    shapes
}

struct OpenBucket {
    members: Vec<usize>,
    vertices: usize,
    triangles: usize,
    by_segment: HashMap<i32, usize>,
}

fn merge_smallest(shapes: Vec<BtoShape>, limit: usize, quad: &QuadDesc, mode: Fo76BtoMultiboundMode) -> Vec<BtoShape> {
    let needed = shapes.len() - limit;
    let mut order: Vec<usize> = (0..shapes.len()).filter(|&i| shapes[i].segments.len() == 1).collect();
    order.sort_by_key(|&i| shapes[i].geometry.triangles.len());
    let mut buckets: Vec<OpenBucket> = Vec::new();
    let mut open: HashMap<MergeKey, usize> = HashMap::new();
    let mut merges = 0;
    for i in order {
        if merges == needed {
            break;
        }
        let shape = &shapes[i];
        let key = MergeKey::of(shape);
        let (vertices, triangles, id) = (shape.geometry.vertices.len(), shape.geometry.triangles.len(), shape.segments[0].id);
        if let Some(&b) = open.get(&key) {
            let bucket = &mut buckets[b];
            let held = bucket.by_segment.get(&id).copied().unwrap_or(0);
            if bucket.vertices + vertices <= BUCKET_LIMIT
                && bucket.triangles + triangles <= BUCKET_LIMIT
                && held + triangles <= SEGMENT_LIMIT
            {
                bucket.members.push(i);
                bucket.vertices += vertices;
                bucket.triangles += triangles;
                *bucket.by_segment.entry(id).or_default() += triangles;
                merges += 1;
                continue;
            }
        }
        open.insert(key, buckets.len());
        buckets.push(OpenBucket { members: vec![i], vertices, triangles, by_segment: HashMap::from([(id, triangles)]) });
    }
    let mut slots: Vec<Option<BtoShape>> = shapes.into_iter().map(Some).collect();
    for bucket in buckets.into_iter().filter(|b| b.members.len() > 1) {
        let mut members: Vec<BtoShape> = bucket.members.iter().filter_map(|&i| slots[i].take()).collect();
        members.sort_by_key(|s| s.segments[0].id);
        let mut members = members.into_iter();
        let Some(mut merged) = members.next() else { continue };
        for member in members {
            join(&mut merged, member);
        }
        refresh_bounds(&mut merged, quad, mode);
        slots[bucket.members[0]] = Some(merged);
    }
    slots.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::identity_part_transform;
    use crate::objects::static_desc::ShaderKind;
    use crate::settings::LodSettings;

    pub(crate) fn quad(level: i32, x: i32, y: i32, offset: f32) -> QuadDesc {
        QuadDesc {
            z_order: 0,
            x,
            y,
            quad_level: level,
            quad_index: 0,
            quad_offset: offset,
            static_indices: Vec::new(),
            statics: Vec::new(),
            out_values: Default::default(),
        }
    }

    pub(crate) fn triangle_shape(vertices: [[f32; 3]; 3]) -> ShapeDesc {
        let mut geometry = LodGeometry::new();
        geometry.vertices = vertices.to_vec();
        geometry.uvcoords = vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]];
        geometry.normals = vec![[0.0, 0.0, 1.0]; 3];
        geometry.tangents = vec![[1.0, 0.0, 0.0]; 3];
        geometry.bitangents = vec![[0.0, 1.0, 0.0]; 3];
        geometry.triangles = vec![[0, 1, 2]];
        ShapeDesc {
            name: "shape".into(),
            static_model: "meshes\\a.nif".into(),
            geometry,
            flags: ShapeFlags::empty(),
            textures: Default::default(),
            source_materials: Vec::new(),
            textures_key: String::new(),
            texture_clamp_mode: 0,
            alpha_threshold: 128,
            alpha_flags: 4844,
            backlight_power: 0.0,
            specular_strength: 1.0,
            smoothness: 1.0,
            grayscale_to_palette_scale: 1.0,
            enable_parent: 0,
            shader_type: ShaderKind::Lighting,
            x: 0.0,
            y: 0.0,
            bounding_box: BBox::empty(),
            segments: Vec::new(),
            uv_scale: [1.0, 1.0],
            uv_offset: [0.0, 0.0],
            ref_flags: 0,
            node_transform: identity_part_transform(),
            node_scale: 1.0,
            translation: [0.0; 3],
            rotation: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            bto_translation: None,
            bto_scale: None,
        }
    }

    fn reference(pos: [f32; 3], scale: f32) -> StaticDesc {
        StaticDesc {
            ref_id: "00000101".into(),
            ref_flags: 0,
            enable_parent: 0,
            cell: (0, 0),
            pos,
            rot: [0.0; 3],
            scale,
            color: 1.0,
            alpha_threshold: 128,
            is_billboard: false,
            is_grass: false,
            base_name: String::new(),
            base_flags: 0,
            material_name: String::new(),
            full_model: String::new(),
            lod_models: [None, None, None, None],
            part_transform: identity_part_transform(),
            part_scale: 1.0,
            material_swap: Default::default(),
            hideable_by_id: true,
        }
    }

    fn settings() -> ObjectSettings {
        LodSettings::fo4_default().objects
    }

    fn fixture_shape(vertices: [[f32; 3]; 3], texture: &str, segment_id: i32, scale: f32) -> BtoShape {
        let mut geometry = LodGeometry::new();
        geometry.vertices = vertices.to_vec();
        geometry.triangles = vec![[0, 1, 2]];
        let mut texture_set: [String; 10] = Default::default();
        texture_set[0] = texture.into();
        BtoShape {
            geometry,
            segments: vec![SegmentDesc { id: segment_id, start_triangle: 0, num_triangles: 1 }],
            segment_count: 32,
            translation: [0.0; 3],
            scale,
            center: [0.0; 3],
            radius: 6.0,
            multibound: MultiBoundAabb { position: [0.0; 3], extent: [0.0; 3] },
            name_index_at: false,
            shader: BtoShader::Lighting {
                texture_set,
                flags1: 0x8040_0001,
                flags2: 5,
                clamp: 0,
                backlight: None,
                grayscale_scale: None,
                specular_strength: 1.0,
                smoothness: 1.0,
            },
            alpha: None,
            enable_parent: 0,
        }
    }

    fn leg_triangle(i: usize) -> [[f32; 3]; 3] {
        let i = i as f32;
        [[i, i, 0.0], [i + 8.0, i, 0.0], [i, i + 8.0, 0.0]]
    }

    #[test]
    fn level_four_segment_ids_follow_the_cell() {
        let segments = generate_segments(&quad(4, 0, 0, 16384.0), 8192.5, 4096.5, 50);
        assert_eq!(segments.len(), 1);
        assert_eq!((segments[0].id, segments[0].start_triangle, segments[0].num_triangles), (9, 0, 50));
        assert_eq!(generate_segments(&quad(8, 0, 0, 16384.0), 8192.5, 4096.5, 3)[0].id, 0);
        assert_eq!(generate_segments(&quad(4, 0, 0, 16384.0), -10.0, f32::NAN, 3)[0].id, 0);
        assert_eq!(generate_segments(&quad(4, 0, 0, 16384.0), 1e30, 1e30, 3)[0].id, 15);
    }

    #[test]
    fn over_limit_tiles_merge_the_smallest_shapes_first() {
        let shapes: Vec<BtoShape> = (0..80).map(|i| fixture_shape(leg_triangle(i), "tex/a.dds", 0, 32.0)).collect();
        let mut stats = ObjectSimplifyStats::default();
        let fitted = fit_root_children(shapes, 64, &quad(32, 0, 0, 16384.0), Fo76BtoMultiboundMode::Shape, &mut stats);
        assert_eq!(fitted.len(), 64);
        assert_eq!(fitted.iter().map(|s| s.geometry.triangles.len()).sum::<usize>(), 80);
        assert_eq!(stats.shapes_skipped, 0);
        assert_eq!(fitted[0].geometry.triangles.len(), 17);
        assert_eq!(fitted[0].segments.len(), 1);
        assert_eq!(fitted[0].segments[0].num_triangles, 17);
    }

    #[test]
    fn fitted_segments_stay_ascending() {
        let shapes: Vec<BtoShape> =
            (0..40).map(|i| fixture_shape(leg_triangle(i), "tex/a.dds", (i % 4) as i32, 32.0)).collect();
        let mut stats = ObjectSimplifyStats::default();
        let fitted = fit_root_children(shapes, 8, &quad(32, 0, 0, 16384.0), Fo76BtoMultiboundMode::Shape, &mut stats);
        assert!(fitted.len() <= 8);
        for shape in &fitted {
            assert!(shape.segments.windows(2).all(|w| w[0].id < w[1].id));
            let sum: usize = shape.segments.iter().map(|s| usize::from(s.num_triangles)).sum();
            assert_eq!(sum, shape.geometry.triangles.len());
            if shape.geometry.triangles.len() > 1 {
                assert!(shape.radius > 6.0);
            }
        }
        let first: Vec<(i32, u32, u16)> = fitted[0].segments.iter().map(|s| (s.id, s.start_triangle, s.num_triangles)).collect();
        assert_eq!(first, vec![(0, 0, 9), (1, 9, 8), (2, 17, 8), (3, 25, 8)]);
    }

    #[test]
    fn the_cap_keeps_big_structures() {
        let shapes: Vec<ShapeDesc> = (0..8208)
            .map(|i| {
                let leg = if i == 8207 { 4096.0 } else { 8.0 };
                let mut shape = triangle_shape([[0.0, 0.0, 0.0], [leg, 0.0, 0.0], [0.0, leg, 0.0]]);
                shape.static_model = format!("model{i}");
                shape.enable_parent = i + 1;
                shape
            })
            .collect();
        let mut q = quad(32, 0, 0, 16384.0);
        // Bypasses the compaction pass, which belongs to the shape loader.
        let prepared: Vec<BtoShape> = shapes.into_iter().map(|s| bto_shape(&mut q, s, &settings())).collect();
        let mut stats = ObjectSimplifyStats { triangles_after: 8208, ..Default::default() };
        let merged = merge_shapes(prepared, &q, Fo76BtoMultiboundMode::Shape);
        let fitted = fit_root_children(merged, ROOT_CHILD_LIMIT, &q, Fo76BtoMultiboundMode::Shape, &mut stats);
        assert_eq!(fitted.len(), 8192);
        assert_eq!((stats.shapes_skipped, stats.triangles_after), (16, 8192));
        assert!(fitted.iter().any(|s| s.radius > 1000.0));
    }

    #[test]
    fn generated_shapes_merge_and_source_shapes_merge_when_enabled() {
        let mut q = quad(16, 0, 0, 16384.0);
        let a = triangle_shape([[0.0, 0.0, 0.0], [128.0, 0.0, 0.0], [0.0, 128.0, 0.0]]);
        let b = triangle_shape([[0.0, 0.0, 10.0], [128.0, 0.0, 10.0], [0.0, 128.0, 0.0]]);
        let prepared = vec![bto_shape(&mut q, a.clone(), &settings()), bto_shape(&mut q, b.clone(), &settings())];
        let merged = merge_shapes(prepared, &q, Fo76BtoMultiboundMode::Shape);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].geometry.triangles.len(), 2);
        assert_eq!(merged[0].segments.len(), 1);
        assert_eq!(merged[0].segments[0].num_triangles, 2);
        assert_eq!(q.out_values.total_tri_count, 2);

        let mut q = quad(4, 0, 0, 16384.0);
        let mut far = b;
        far.x = 5000.0;
        let mut source = settings();
        source.fo76_bto_merge_atlassed_shapes = true;
        let built = build_tile(&mut q, vec![a, far], &source, BuildMode::Source);
        assert_eq!(built.shapes.len(), 1);
        assert_eq!(built.shapes[0].geometry.triangles.len(), 2);
        assert_eq!(built.shapes[0].segments.iter().map(|s| s.id).collect::<Vec<_>>(), vec![0, 4]);
        assert_eq!(built.simplify.triangles_after, 2);
    }

    #[test]
    fn decimation_settings_leave_geometry_untouched() {
        let mut shape = triangle_shape([[0.0; 3]; 3]);
        let g = &mut shape.geometry;
        g.vertices = (0..17 * 17).map(|k| [(k % 17) as f32, (k / 17) as f32, 0.0]).collect();
        g.uvcoords = vec![[0.0, 0.0]; 289];
        g.normals = vec![[0.0, 0.0, 1.0]; 289];
        g.tangents = vec![[1.0, 0.0, 0.0]; 289];
        g.bitangents = vec![[0.0, 1.0, 0.0]; 289];
        g.triangles = (0..16u32)
            .flat_map(|j| (0..16u32).flat_map(move |i| {
                let k = j * 17 + i;
                [[k, k + 1, k + 17], [k + 1, k + 18, k + 17]]
            }))
            .collect();
        let mut objects = settings();
        objects.meshopt_decimate_object_lod = true;
        objects.qem_decimate_full_model_lod = true;
        objects.meshopt_lod_model_ratios = [0.1; 4];
        objects.meshopt_quad_tri_budgets = [8; 4];
        objects.meshopt_target_errors = [0.05; 4];
        let built = build_tile(&mut quad(16, 0, 0, 16384.0), vec![shape], &objects, BuildMode::Generated);
        assert_eq!(built.shapes.len(), 1);
        let out = &built.shapes[0];
        assert_eq!((out.geometry.triangles.len(), out.geometry.vertices.len()), (512, 289));
        assert_eq!(out.segments.iter().map(|s| usize::from(s.num_triangles)).sum::<usize>(), 512);
        assert_eq!((built.simplify.triangles_before, built.simplify.triangles_after, built.simplify.shapes_simplified), (512, 512, 0));
    }

    #[test]
    fn specular_pairs_stay_per_shape() {
        let mut q = quad(4, 0, 0, 16384.0);
        let shapes: Vec<BtoShape> = [(0.0, 0.5), (0.25, 0.5), (1.0, 1.0)]
            .into_iter()
            .map(|(strength, smoothness)| {
                let mut shape = triangle_shape([[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0, 10.0, 0.0]]);
                shape.specular_strength = strength;
                shape.smoothness = smoothness;
                bto_shape(&mut q, shape, &settings())
            })
            .collect();
        let merged = merge_shapes(shapes, &q, Fo76BtoMultiboundMode::Shape);
        let pairs: Vec<(f32, f32)> = merged
            .iter()
            .map(|s| match &s.shader {
                BtoShader::Lighting { specular_strength, smoothness, .. } => (*specular_strength, *smoothness),
            })
            .collect();
        assert_eq!(pairs, vec![(0.0, 0.5), (0.25, 0.5), (1.0, 1.0)]);
    }

    #[test]
    fn shader_constants_and_bounds() {
        let mut q = quad(16, -9, 5, 16384.0);
        let mut shape = triangle_shape([[0.0, 0.0, 0.0], [10.0, 0.0, 1.0], [0.0, 10.0, 2.0]]);
        shape.flags = ShapeFlags::HAS_LOD_FLAG;
        shape.textures[0] = r"textures\terrain\dlc03farharbor\objects\dlc03farharbor.objects.dds".into();
        let out = bto_shape(&mut q, shape, &settings());
        let BtoShader::Lighting { flags1, flags2, clamp, texture_set, .. } = &out.shader;
        assert_eq!((*flags1, *flags2, *clamp), (0x8040_0001, 5, 0));
        assert!(texture_set[2].is_empty());
        assert!(!out.name_index_at && out.alpha.is_none());
        assert_eq!((out.scale, out.translation), (16.0, [-36864.0, 20480.0, 0.0]));
        assert_eq!(out.center, [5.0, 5.0, 1.0]);
        assert_eq!(out.radius, 51f32.sqrt());
        assert_eq!(out.multibound.position, [-36784.0, 20560.0, 16.0]);
        assert_eq!(out.multibound.extent, [80.0, 80.0, 16.0]);

        let mut alpha = triangle_shape([[0.0, 0.0, 0.0], [10.0, 0.0, 1.0], [0.0, 10.0, 2.0]]);
        alpha.flags = ShapeFlags::IS_ALPHA;
        alpha.alpha_threshold = 200;
        let out = bto_shape(&mut q, alpha, &settings());
        assert!(out.name_index_at);
        assert_eq!(out.alpha.map(|a| (a.flags, a.threshold)), Some((4844, 200)));
    }

    #[test]
    fn transform_composes_node_part_scale_rotation_and_offset() {
        let q = quad(16, 0, 0, 16384.0);
        let list = AtlasList::new();
        let mut shape = triangle_shape([[0.0, 0.0, 0.0], [5.0, 0.0, 0.0], [0.0, 5.0, 0.0]]);
        assert!(transform_shape(&q, &reference([100.0, 200.0, 50.0], 2.0), &mut shape, &list, &settings()));
        assert_eq!((shape.x, shape.y), (100.0, 200.0));
        assert_eq!(shape.geometry.vertices[0], [6.25, 12.5, 3.125]);

        let mut shape = triangle_shape([[0.0, 0.0, 0.0], [5.0, 0.0, 0.0], [0.0, 5.0, 0.0]]);
        shape.node_transform[0][3] = 11.0;
        shape.node_transform[1][3] = 22.0;
        shape.node_transform[2][3] = 33.0;
        assert!(transform_shape(&q, &reference([1000.0, 2000.0, 0.0], 2.0), &mut shape, &list, &settings()));
        assert_eq!(shape.geometry.vertices, vec![[63.875, 127.75, 4.125], [64.5, 127.75, 4.125], [63.875, 128.375, 4.125]]);
        assert_eq!((shape.bounding_box.min[0], shape.bounding_box.max[1]), (1022.0, 2054.0));
    }

    #[test]
    fn directions_use_node_times_ref_rotation() {
        let q = quad(16, 0, 0, 16384.0);
        let mut shape = triangle_shape([[0.0, 0.0, 16.0], [1.0, 0.0, 16.0], [0.0, 1.0, 16.0]]);
        shape.rotation = [[0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]];
        shape.node_transform =
            [[1.0, 0.0, 0.0, 0.0], [0.0, 0.0, -1.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]];
        assert!(transform_shape(&q, &reference([0.0; 3], 1.0), &mut shape, &AtlasList::new(), &settings()));
        assert_eq!(shape.geometry.vertices[0], [1.0, 0.0, 0.0]);
        let normal = shape.geometry.normals[0];
        assert_eq!(normal, [0.0, -1.0, 0.0]);
        assert!(normal[0].is_sign_positive() && normal[2].is_sign_positive());
    }

    #[test]
    fn atlas_remap_moves_uvs_and_textures() {
        let q = quad(16, 0, 0, 16384.0);
        let mut list = AtlasList::new();
        let rect = crate::atlas::AtlasRect::from_map_row(256, 256, 0, 0, 4096, 4096, r"Textures\Terrain\W\Objects\WObjects.dds", false);
        list.insert("diff_d.dds,diff_n.dds".into(), rect.clone());
        let mut shape = triangle_shape([[0.0, 0.0, 0.0], [5.0, 0.0, 0.0], [0.0, 5.0, 0.0]]);
        shape.geometry.uvcoords[0] = [0.5, 0.5];
        shape.textures[0] = "diff_d.dds".into();
        shape.textures[1] = "diff_n.dds".into();
        shape.textures[4] = "glow_g.dds".into();
        assert!(transform_shape(&q, &reference([0.0; 3], 1.0), &mut shape, &list, &settings()));
        let (u, v) = rect.uv_atlas(0.5, 0.5);
        assert!((shape.geometry.uvcoords[0][0] - u).abs() < 1e-3 && (shape.geometry.uvcoords[0][1] - v).abs() < 1e-3);
        assert_eq!(shape.texture_clamp_mode, 0);
        assert_eq!(shape.textures[0], rect.atlas_diffuse);
        assert_eq!(shape.textures[1], rect.atlas_normal);
        assert!(shape.textures[4].is_empty());
    }

    #[test]
    fn buried_triangles_are_dropped() {
        let cell = crate::input::CellInput {
            x: 0,
            y: 0,
            heights: vec![10.0; 33 * 33],
            vertex_colors: vec![[255; 3]; 33 * 33],
            layers: Vec::new(),
            hidden_quadrants: [false; 4],
            water_height: f32::MIN,
        };
        let world = WorldspaceInput::from_cells("W", vec![cell]);
        let mut shape = triangle_shape([[0.0, 0.0, 0.0], [128.0, 0.0, 0.0], [0.0, 128.0, 0.0]]);
        let q = quad(4, 0, 0, 16384.0);
        let mut culling = settings();
        culling.remove_unseen_faces = true;
        assert!(!transform_shape_with_world(&q, &reference([0.0; 3], 1.0), &mut shape, &AtlasList::new(), &culling, &world));
    }
}
