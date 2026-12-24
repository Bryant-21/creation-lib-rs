use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;

use fbxcel::low::v7400::AttributeValue;
use fbxcel::tree::any::AnyTree;
use fbxcel::tree::v7400::{NodeHandle, Tree};

use crate::FbxError;
use crate::math::{IDENTITY, Mat4, Trs};

#[derive(Debug, Clone)]
pub struct FbxMeshData {
    pub name: String,
    pub vertices: Vec<[f32; 3]>,
    pub triangles: Vec<[u32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub bone_names: Vec<String>,
    pub bone_indices: Vec<[i32; 4]>,
    pub weights: Vec<[f32; 4]>,
    pub bone_parents: Vec<i32>,
    pub translation: [f64; 3],
    /// SDK `Get(row, col)` of the local matrix, i.e. the transpose of the column-vector rotation.
    pub rotation: [[f64; 3]; 3],
    pub scale: f64,
    /// The model's materials' names, in the order its triangles index them.
    pub materials: Vec<String>,
    pub triangle_materials: Vec<u32>,
}

struct Doc<'a> {
    objects: HashMap<i64, NodeHandle<'a>>,
    /// child id -> parent ids (Connections `OO`, in file order)
    parents: HashMap<i64, Vec<i64>>,
    children: HashMap<i64, Vec<i64>>,
}

fn object_name(node: &NodeHandle<'_>) -> String {
    match node.attributes().get(1) {
        Some(AttributeValue::String(s)) => s.split('\0').next().unwrap_or("").to_owned(),
        _ => String::new(),
    }
}

fn object_id(node: &NodeHandle<'_>) -> Option<i64> {
    node.attributes().first().and_then(AttributeValue::get_i64)
}

fn f64_array(node: Option<NodeHandle<'_>>) -> Vec<f64> {
    match node.and_then(|n| n.attributes().first()) {
        Some(AttributeValue::ArrF64(v)) => v.clone(),
        Some(AttributeValue::ArrF32(v)) => v.iter().map(|x| f64::from(*x)).collect(),
        _ => Vec::new(),
    }
}

fn i32_array(node: Option<NodeHandle<'_>>) -> Vec<i32> {
    match node.and_then(|n| n.attributes().first()) {
        Some(AttributeValue::ArrI32(v)) => v.clone(),
        Some(AttributeValue::ArrI64(v)) => v.iter().map(|x| *x as i32).collect(),
        _ => Vec::new(),
    }
}

fn string_attr(node: Option<NodeHandle<'_>>) -> String {
    match node.and_then(|n| n.attributes().first()) {
        Some(AttributeValue::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn number(v: &AttributeValue) -> Option<f64> {
    match v {
        AttributeValue::F64(x) => Some(*x),
        AttributeValue::F32(x) => Some(f64::from(*x)),
        AttributeValue::I32(x) => Some(f64::from(*x)),
        AttributeValue::I64(x) => Some(*x as f64),
        _ => None,
    }
}

fn property<'a>(model: &NodeHandle<'a>, name: &str) -> Option<&'a [AttributeValue]> {
    let props = model.first_child_by_name("Properties70")?;
    props
        .children_by_name("P")
        .map(|p| p.attributes())
        .find(|a| matches!(a.first(), Some(AttributeValue::String(s)) if s == name))
}

fn vec3_prop(model: &NodeHandle<'_>, name: &str) -> Option<[f64; 3]> {
    let a = property(model, name)?;
    Some([number(a.get(4)?)?, number(a.get(5)?)?, number(a.get(6)?)?])
}

fn is_object(doc: &Doc<'_>, id: i64, class: &str, subclass: Option<&str>) -> bool {
    doc.objects.get(&id).is_some_and(|n| {
        n.name() == class && subclass.is_none_or(|s| matches!(n.attributes().get(2), Some(AttributeValue::String(v)) if v == s))
    })
}

impl<'a> Doc<'a> {
    fn new(tree: &'a Tree) -> Self {
        let root = tree.root();
        let mut doc = Doc { objects: HashMap::new(), parents: HashMap::new(), children: HashMap::new() };
        if let Some(objects) = root.first_child_by_name("Objects") {
            for obj in objects.children() {
                if let Some(id) = object_id(&obj) {
                    doc.objects.insert(id, obj);
                }
            }
        }
        if let Some(conns) = root.first_child_by_name("Connections") {
            for c in conns.children_by_name("C") {
                let a = c.attributes();
                let (Some(AttributeValue::String(kind)), Some(child), Some(parent)) =
                    (a.first(), a.get(1).and_then(AttributeValue::get_i64), a.get(2).and_then(AttributeValue::get_i64))
                else {
                    continue;
                };
                if kind == "OO" {
                    doc.parents.entry(child).or_default().push(parent);
                    doc.children.entry(parent).or_default().push(child);
                }
            }
        }
        doc
    }

    fn local_trs(model: &NodeHandle<'_>) -> Trs {
        let mut trs = Trs::default();
        for (name, slot) in [
            ("Lcl Translation", &mut trs.translation),
            ("Lcl Rotation", &mut trs.rotation),
            ("Lcl Scaling", &mut trs.scaling),
            ("PreRotation", &mut trs.pre_rotation),
            ("PostRotation", &mut trs.post_rotation),
        ] {
            if let Some(v) = vec3_prop(model, name) {
                *slot = v;
            }
        }
        if let Some(o) = property(model, "RotationOrder").and_then(|a| a.get(4)).and_then(number) {
            trs.rotation_order = o as i32;
        }
        trs
    }

    fn model_parent(&self, id: i64) -> Option<i64> {
        self.parents.get(&id)?.iter().copied().find(|p| is_object(self, *p, "Model", None))
    }

    fn name(&self, id: i64) -> String {
        self.objects.get(&id).map(object_name).unwrap_or_default()
    }

    fn kids(&self, id: i64) -> impl Iterator<Item = i64> + '_ {
        self.children.get(&id).into_iter().flatten().copied()
    }
}

struct Layer {
    values: Vec<f64>,
    indices: Vec<i32>,
    by_control_point: bool,
    by_polygon: bool,
}

fn layer(geometry: &NodeHandle<'_>, element: &str, direct: &str, index: &str) -> Option<Layer> {
    let el = geometry.first_child_by_name(element)?;
    let mapping = string_attr(el.first_child_by_name("MappingInformationType"));
    let reference = string_attr(el.first_child_by_name("ReferenceInformationType"));
    let indices = if reference == "Direct" { Vec::new() } else { i32_array(el.first_child_by_name(index)) };
    Some(Layer {
        values: f64_array(el.first_child_by_name(direct)),
        indices,
        by_control_point: mapping == "ByVertice" || mapping == "ByVertex",
        by_polygon: mapping == "ByPolygon",
    })
}

impl Layer {
    fn fetch<const N: usize>(&self, corner: usize, control_point: usize, polygon: usize) -> Option<[f64; N]> {
        let slot = if self.by_control_point {
            control_point
        } else if self.by_polygon {
            polygon
        } else {
            corner
        };
        let slot = if self.indices.is_empty() { slot } else { usize::try_from(*self.indices.get(slot)?).ok()? };
        let chunk = self.values.get(slot * N..slot * N + N)?;
        Some(std::array::from_fn(|i| chunk[i]))
    }
}

fn transform_position(p: [f32; 3], m: &Mat4) -> [f32; 3] {
    let p = p.map(f64::from);
    std::array::from_fn(|r| (m[r][0] * p[0] + m[r][1] * p[1] + m[r][2] * p[2] + m[r][3]) as f32)
}

fn transform_normal(n: [f32; 3], m: &Mat4) -> [f32; 3] {
    let n = n.map(f64::from);
    let t: [f64; 3] = std::array::from_fn(|r| m[r][0] * n[0] + m[r][1] * n[1] + m[r][2] * n[2]);
    let len = (t[0] * t[0] + t[1] * t[1] + t[2] * t[2]).sqrt();
    if len <= 1e-8 { [0.0; 3] } else { t.map(|v| (v / len) as f32) }
}

fn round6(v: f32) -> i64 {
    (f64::from(v) * 1e6).round() as i64
}

struct Skinning {
    influences: HashMap<usize, Vec<(usize, f64)>>,
    bone_names: Vec<String>,
    bone_parents: Vec<i32>,
}

fn collect_skinning(doc: &Doc<'_>, geometry_id: i64) -> Skinning {
    let mut out = Skinning { influences: HashMap::new(), bone_names: Vec::new(), bone_parents: Vec::new() };
    let mut bone_ids: Vec<i64> = Vec::new();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    for skin in doc.kids(geometry_id).filter(|s| is_object(doc, *s, "Deformer", Some("Skin"))) {
        for cluster in doc.kids(skin) {
            let Some(cluster_node) = doc.objects.get(&cluster) else { continue };
            let Some(bone) = doc.kids(cluster).find(|c| is_object(doc, *c, "Model", None)) else { continue };
            let bone_name = doc.name(bone);
            let next = out.bone_names.len();
            let bone_index = *by_name.entry(bone_name.clone()).or_insert_with(|| {
                out.bone_names.push(bone_name);
                out.bone_parents.push(-1);
                bone_ids.push(bone);
                next
            });
            let cps = i32_array(cluster_node.first_child_by_name("Indexes"));
            let ws = f64_array(cluster_node.first_child_by_name("Weights"));
            for (cp, w) in cps.iter().zip(&ws) {
                if *w > 0.0 {
                    out.influences.entry(*cp as usize).or_default().push((bone_index, *w));
                }
            }
        }
    }
    for (index, bone) in bone_ids.iter().enumerate() {
        let mut parent = doc.model_parent(*bone);
        while let Some(p) = parent {
            if let Some(i) = by_name.get(&doc.name(p)) {
                out.bone_parents[index] = *i as i32;
                break;
            }
            parent = doc.model_parent(p);
        }
    }
    out
}

fn extract_mesh(doc: &Doc<'_>, model_id: i64, bake: bool) -> Option<FbxMeshData> {
    let geometry_id = doc.kids(model_id).find(|c| is_object(doc, *c, "Geometry", Some("Mesh")))?;
    let geometry = doc.objects.get(&geometry_id)?;
    let model = doc.objects.get(&model_id)?;
    let control_points = f64_array(geometry.first_child_by_name("Vertices"));
    if control_points.is_empty() {
        return None;
    }
    let polygon_indices = i32_array(geometry.first_child_by_name("PolygonVertexIndex"));
    let normals = layer(geometry, "LayerElementNormal", "Normals", "NormalsIndex");
    let uvs = layer(geometry, "LayerElementUV", "UV", "UVIndex");
    let material_layer = geometry.first_child_by_name("LayerElementMaterial");
    let polygon_materials = i32_array(material_layer.and_then(|el| el.first_child_by_name("Materials")));
    let all_same = material_layer.is_none_or(|el| string_attr(el.first_child_by_name("MappingInformationType")) != "ByPolygon");
    let material_of = |polygon: usize| u32::try_from(*polygon_materials.get(if all_same { 0 } else { polygon }).unwrap_or(&0)).unwrap_or(0);
    let skinning = collect_skinning(doc, geometry_id);
    let trs = Doc::local_trs(model);
    let local = trs.local_matrix();
    let matrix = if bake { local } else { IDENTITY };

    let (mut verts, mut norms, mut uv_out, mut source_cp) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut unique: HashMap<[i64; 8], u32> = HashMap::new();
    let (mut triangles, mut triangle_materials) = (Vec::new(), Vec::new());
    let (mut polygon, mut corner_base) = (0usize, 0usize);
    let mut polygon_cps: Vec<usize> = Vec::new();
    for (corner, raw) in polygon_indices.iter().enumerate() {
        let cp = if *raw < 0 { !*raw } else { *raw } as usize;
        polygon_cps.push(cp);
        if *raw >= 0 {
            continue;
        }
        if polygon_cps.len() >= 3 {
            let mut ids = Vec::with_capacity(polygon_cps.len());
            for (k, &cp) in polygon_cps.iter().enumerate() {
                let p = control_points.get(cp * 3..cp * 3 + 3)?;
                let mut position = [p[0] as f32, p[1] as f32, p[2] as f32];
                let mut normal = normals
                    .as_ref()
                    .and_then(|l| l.fetch::<3>(corner_base + k, cp, polygon))
                    .map_or([0.0; 3], |n| n.map(|v| v as f32));
                let uv = uvs
                    .as_ref()
                    .and_then(|l| l.fetch::<2>(corner_base + k, cp, polygon))
                    .map_or([0.0; 2], |u| u.map(|v| v as f32));
                if bake {
                    position = transform_position(position, &matrix);
                    normal = transform_normal(normal, &matrix);
                }
                let key = [
                    round6(position[0]),
                    round6(position[1]),
                    round6(position[2]),
                    round6(normal[0]),
                    round6(normal[1]),
                    round6(normal[2]),
                    round6(uv[0]),
                    round6(uv[1]),
                ];
                let next = verts.len() as u32;
                let id = *unique.entry(key).or_insert_with(|| {
                    verts.push(position);
                    norms.push(normal);
                    uv_out.push(uv);
                    source_cp.push(cp);
                    next
                });
                ids.push(id);
            }
            for k in 1..ids.len() - 1 {
                triangles.push([ids[0], ids[k], ids[k + 1]]);
                triangle_materials.push(material_of(polygon));
            }
        }
        polygon += 1;
        corner_base = corner + 1;
        polygon_cps.clear();
    }
    if verts.is_empty() || triangles.is_empty() {
        return None;
    }

    let mut weights = vec![[0.0f32; 4]; verts.len()];
    let mut bone_indices = vec![[0i32; 4]; verts.len()];
    for (v, cp) in source_cp.iter().enumerate() {
        let Some(infl) = skinning.influences.get(cp) else { continue };
        let mut sorted = infl.clone();
        sorted.sort_by(|a, b| b.1.total_cmp(&a.1));
        sorted.truncate(4);
        let total: f64 = sorted.iter().map(|(_, w)| w).sum();
        if total <= 1e-8 {
            continue;
        }
        for (slot, (bone, w)) in sorted.iter().enumerate() {
            bone_indices[v][slot] = *bone as i32;
            weights[v][slot] = (w / total) as f32;
        }
    }

    let name = doc.name(model_id);
    Some(FbxMeshData {
        name: if name.is_empty() { format!("FBX_Mesh_{model_id}") } else { name },
        vertices: verts,
        triangles,
        normals: norms,
        uvs: uv_out,
        bone_names: skinning.bone_names,
        bone_indices,
        weights,
        bone_parents: skinning.bone_parents,
        translation: trs.translation,
        rotation: std::array::from_fn(|r| std::array::from_fn(|c| local[c][r])),
        scale: trs.scaling[0],
        materials: doc.kids(model_id).filter(|c| is_object(doc, *c, "Material", None)).map(|c| doc.name(c)).collect(),
        triangle_materials,
    })
}

fn depth_first(doc: &Doc<'_>, id: i64, out: &mut Vec<i64>) {
    out.push(id);
    for child in doc.kids(id).filter(|c| is_object(doc, *c, "Model", None)) {
        depth_first(doc, child, out);
    }
}

pub fn extract_fbx_meshes_from_bytes(bytes: &[u8], bake_transforms: bool) -> Result<Vec<FbxMeshData>, FbxError> {
    let AnyTree::V7400(_, tree, _) = AnyTree::from_seekable_reader(Cursor::new(bytes))
        .map_err(|e| FbxError::Invalid(format!("Failed to import FBX scene: {e}")))?
    else {
        return Err(FbxError::Invalid("unsupported FBX version".into()));
    };
    let doc = Doc::new(&tree);
    let mut order = Vec::new();
    // Object id 0 is the scene root; models connected to it start the walk.
    depth_first(&doc, 0, &mut order);
    Ok(order.into_iter().filter_map(|id| extract_mesh(&doc, id, bake_transforms)).collect())
}

/// The file's unit in centimetres (GlobalSettings' UnitScaleFactor; 1 when it gives none).
pub fn fbx_unit_scale(bytes: &[u8]) -> Result<f64, FbxError> {
    let AnyTree::V7400(_, tree, _) = AnyTree::from_seekable_reader(Cursor::new(bytes))
        .map_err(|e| FbxError::Invalid(format!("Failed to import FBX scene: {e}")))?
    else {
        return Err(FbxError::Invalid("unsupported FBX version".into()));
    };
    let settings = tree.root().first_child_by_name("GlobalSettings");
    Ok(settings.and_then(|s| property(&s, "UnitScaleFactor")).and_then(|a| number(a.get(4)?)).filter(|cm| *cm > 0.0).unwrap_or(1.0))
}

pub fn extract_fbx_meshes(path: &Path, bake_transforms: bool) -> Result<Vec<FbxMeshData>, FbxError> {
    let bytes = source_vfs::read(path).map_err(|_| FbxError::NotFound(path.display().to_string()))?;
    extract_fbx_meshes_from_bytes(&bytes, bake_transforms)
}
