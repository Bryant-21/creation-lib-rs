//! FBX export (Outfit-Studio style): welded control points, per-corner normals/UVs, skeleton, skin clusters, material stubs.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;

use fbxcel::low::FbxVersion;
use fbxcel::low::v7400::AttributeValue;
use fbxcel::tree::v7400::{NodeId, Tree};
use fbxcel::writer::v7400::binary::{FbxFooter, Writer};

use crate::FbxError;
use crate::math::{Mat4, Trs, mul, rotation_matrix_to_euler};

#[derive(Debug, Clone, Copy)]
pub struct FbxExportOptions {
    pub include_skeleton: bool,
    pub include_weights: bool,
    pub include_materials: bool,
    pub axis_conversion: bool,
}

impl Default for FbxExportOptions {
    fn default() -> Self {
        Self { include_skeleton: true, include_weights: true, include_materials: true, axis_conversion: true }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExportBone {
    pub name: String,
    /// Index into `ExportScene::bones`; `None` attaches to the skeleton root.
    pub parent: Option<usize>,
    pub translation: Option<[f64; 3]>,
    pub rotation: Option<[[f64; 3]; 3]>,
    pub scale: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct ExportSkin {
    pub bone_names: Vec<String>,
    pub weights: Vec<Vec<(usize, f32)>>,
}

#[derive(Debug, Clone, Default)]
pub struct ExportShape {
    pub name: String,
    pub vertices: Vec<[f32; 3]>,
    pub normals: Option<Vec<[f32; 3]>>,
    pub uvs: Option<Vec<[f32; 2]>>,
    pub triangles: Vec<[u32; 3]>,
    pub translation: Option<[f64; 3]>,
    pub rotation: Option<[[f64; 3]; 3]>,
    pub scale: Option<f64>,
    pub material_name: String,
    pub skin: Option<ExportSkin>,
}

#[derive(Debug, Clone, Default)]
pub struct ExportScene {
    pub bones: Vec<ExportBone>,
    pub shapes: Vec<ExportShape>,
}

/// Weld vertices sharing a position (rounded to 1e-6): returns `(orig -> welded, welded positions)`.
pub fn build_weld_map(vertices: &[[f32; 3]]) -> (Vec<usize>, Vec<[f32; 3]>) {
    let mut seen: HashMap<[i64; 3], usize> = HashMap::new();
    let (mut map, mut positions) = (Vec::with_capacity(vertices.len()), Vec::new());
    for v in vertices {
        let key = v.map(|c| (f64::from(c) * 1_000_000.0).round_ties_even() as i64);
        let next = positions.len();
        let welded = *seen.entry(key).or_insert_with(|| {
            positions.push(*v);
            next
        });
        map.push(welded);
    }
    (map, positions)
}

struct Builder {
    tree: Tree,
    objects: NodeId,
    connections: NodeId,
    next_id: i64,
}

fn name_attr(name: &str, class: &str) -> AttributeValue {
    AttributeValue::String(format!("{name}\0\u{1}{class}"))
}

fn s(v: &str) -> AttributeValue {
    AttributeValue::String(v.to_owned())
}

fn axis_swizzle(v: [f64; 3]) -> [f64; 3] {
    [v[1], v[2], v[0]]
}

/// Flatten for the file: FBX matrices are row-vector, i.e. the column-major flattening of ours.
fn matrix_attr(m: &Mat4) -> Vec<f64> {
    (0..4).flat_map(|c| (0..4).map(move |r| m[r][c])).collect()
}

struct NodeInfo {
    id: i64,
    parent: Option<usize>,
    trs: Trs,
}

impl Builder {
    fn child(&mut self, parent: NodeId, name: &str, attrs: Vec<AttributeValue>) -> NodeId {
        let id = self.tree.append_new(parent, name);
        for a in attrs {
            self.tree.append_attribute(id, a);
        }
        id
    }

    fn fresh(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }

    fn connect(&mut self, child: i64, parent: i64) {
        self.child(self.connections, "C", vec![s("OO"), child.into(), parent.into()]);
    }

    fn model(&mut self, name: &str, kind: &str, trs: &Trs, axis_pre: bool) -> i64 {
        let id = self.fresh();
        let node = self.child(self.objects, "Model", vec![id.into(), name_attr(name, "Model"), s(kind)]);
        self.child(node, "Version", vec![232i32.into()]);
        let props = self.child(node, "Properties70", vec![]);
        let vec3 = |b: &mut Self, label: &str, ty: &str, v: [f64; 3]| {
            b.child(props, "P", vec![s(label), s(ty), s(if ty == "Vector3D" { "Vector" } else { "" }), s("A"), v[0].into(), v[1].into(), v[2].into()]);
        };
        if axis_pre {
            self.child(props, "P", vec![s("RotationActive"), s("bool"), s(""), s(""), 1i32.into()]);
            vec3(self, "PreRotation", "Vector3D", trs.pre_rotation);
        }
        vec3(self, "Lcl Translation", "Lcl Translation", trs.translation);
        vec3(self, "Lcl Rotation", "Lcl Rotation", trs.rotation);
        vec3(self, "Lcl Scaling", "Lcl Scaling", trs.scaling);
        self.child(node, "Shading", vec![true.into()]);
        self.child(node, "Culling", vec![s("CullingOff")]);
        id
    }
}

fn block_trs(translation: Option<[f64; 3]>, rotation: Option<[[f64; 3]; 3]>, scale: Option<f64>) -> Trs {
    let mut trs = Trs::default();
    if let Some(t) = translation {
        trs.translation = axis_swizzle(t);
    }
    if let Some(r) = rotation {
        trs.rotation = rotation_matrix_to_euler(&r);
    }
    if let Some(sc) = scale {
        trs.scaling = [sc; 3];
    }
    trs
}

/// Root-level nodes get the Y-up -> Z-up (3ds Max) conversion the SDK's `ConvertScene` applies.
fn convert_to_max(trs: &mut Trs) {
    let rx = crate::math::euler_matrix([90.0, 0.0, 0.0], 0);
    let t = trs.translation;
    trs.translation = std::array::from_fn(|r| (0..3).map(|c| rx[r][c] * t[c]).sum());
    trs.pre_rotation = [90.0, 0.0, 0.0];
}

fn global_matrix(nodes: &[NodeInfo], index: usize) -> Mat4 {
    let local = nodes[index].trs.local_matrix();
    match nodes[index].parent {
        Some(p) => mul(&global_matrix(nodes, p), &local),
        None => local,
    }
}

pub fn write_fbx(scene: &ExportScene, options: FbxExportOptions) -> Result<Vec<u8>, FbxError> {
    let mut tree = Tree::default();
    let root = tree.root().node_id();
    let header = tree.append_new(root, "FBXHeaderExtension");
    let mut b = Builder { objects: root, connections: root, next_id: 1000, tree };
    b.child(header, "FBXHeaderVersion", vec![1003i32.into()]);
    b.child(header, "FBXVersion", vec![7400i32.into()]);
    b.child(header, "Creator", vec![s("ModBox21 fbx_native")]);
    let globals = b.child(root, "GlobalSettings", vec![]);
    b.child(globals, "Version", vec![1000i32.into()]);
    let props = b.child(globals, "Properties70", vec![]);
    // Up/Front/Coord axis of the 3ds Max system after conversion, else the SDK default (Y up).
    let (up, front, front_sign) = if options.axis_conversion { (2, 1, -1) } else { (1, 2, 1) };
    for (label, value) in [("UpAxis", up), ("UpAxisSign", 1), ("FrontAxis", front), ("FrontAxisSign", front_sign), ("CoordAxis", 0), ("CoordAxisSign", 1)] {
        b.child(props, "P", vec![s(label), s("int"), s("Integer"), s(""), value.into()]);
    }
    b.child(root, "Documents", vec![]);
    b.child(root, "References", vec![]);
    b.objects = b.child(root, "Objects", vec![]);
    b.connections = b.child(root, "Connections", vec![]);

    let mut nodes: Vec<NodeInfo> = Vec::new();
    let mut bone_ids: HashMap<String, (usize, i64)> = HashMap::new();
    let mut registered: Vec<Option<usize>> = vec![None; scene.bones.len()];

    if options.include_skeleton {
        let mut trs = Trs::default();
        if options.axis_conversion {
            convert_to_max(&mut trs);
        }
        let skeleton = b.model("NifSkeleton", "Null", &trs, options.axis_conversion);
        let attr_id = b.fresh();
        let attr = b.child(b.objects, "NodeAttribute", vec![attr_id.into(), name_attr("NifSkeleton", "NodeAttribute"), s("Null")]);
        b.child(attr, "TypeFlags", vec![s("Skeleton")]);
        b.connect(attr_id, skeleton);
        b.connect(skeleton, 0);
        nodes.push(NodeInfo { id: skeleton, parent: None, trs });
        let skeleton_index = 0;

        for (i, bone) in scene.bones.iter().enumerate() {
            if bone_ids.contains_key(&bone.name) {
                continue;
            }
            let trs = block_trs(bone.translation, bone.rotation, bone.scale);
            let id = b.model(&bone.name, "LimbNode", &trs, false);
            let attr_id = b.fresh();
            let attr = b.child(b.objects, "NodeAttribute", vec![attr_id.into(), name_attr(&bone.name, "NodeAttribute"), s("LimbNode")]);
            b.child(attr, "TypeFlags", vec![s("Skeleton")]);
            b.connect(attr_id, id);
            nodes.push(NodeInfo { id, parent: Some(skeleton_index), trs });
            registered[i] = Some(nodes.len() - 1);
            bone_ids.insert(bone.name.clone(), (nodes.len() - 1, id));
        }
        // Parents may appear after their children in block order, so link in a second pass.
        for (i, bone) in scene.bones.iter().enumerate() {
            let Some(node) = registered[i] else { continue };
            let parent = bone.parent.and_then(|p| registered.get(p).copied().flatten()).unwrap_or(skeleton_index);
            nodes[node].parent = Some(parent);
            b.connect(nodes[node].id, nodes[parent].id);
        }
    }

    for shape in &scene.shapes {
        if shape.vertices.is_empty() || shape.triangles.is_empty() {
            continue;
        }
        let (weld, welded) = build_weld_map(&shape.vertices);
        let corners: Vec<i32> = shape.triangles.iter().flatten().map(|v| *v as i32).collect();
        let geometry_id = b.fresh();
        let geometry = b.child(b.objects, "Geometry", vec![geometry_id.into(), name_attr(&shape.name, "Geometry"), s("Mesh")]);
        let flat: Vec<f64> = welded.iter().flat_map(|p| axis_swizzle(p.map(f64::from))).collect();
        b.child(geometry, "Vertices", vec![flat.into()]);
        let polygons: Vec<i32> = shape
            .triangles
            .iter()
            .flat_map(|t| [weld[t[0] as usize] as i32, weld[t[1] as usize] as i32, !(weld[t[2] as usize] as i32)])
            .collect();
        b.child(geometry, "PolygonVertexIndex", vec![polygons.into()]);
        b.child(geometry, "GeometryVersion", vec![124i32.into()]);
        let mut layer_elements: Vec<(&str, i32)> = Vec::new();
        if let Some(normals) = &shape.normals {
            let el = b.child(geometry, "LayerElementNormal", vec![0i32.into()]);
            b.child(el, "Version", vec![101i32.into()]);
            b.child(el, "Name", vec![s("")]);
            b.child(el, "MappingInformationType", vec![s("ByPolygonVertex")]);
            b.child(el, "ReferenceInformationType", vec![s("IndexToDirect")]);
            let direct: Vec<f64> = normals.iter().flat_map(|n| axis_swizzle(n.map(f64::from))).collect();
            b.child(el, "Normals", vec![direct.into()]);
            b.child(el, "NormalsIndex", vec![corners.clone().into()]);
            layer_elements.push(("LayerElementNormal", 0));
        }
        if let Some(uvs) = &shape.uvs {
            let el = b.child(geometry, "LayerElementUV", vec![0i32.into()]);
            b.child(el, "Version", vec![101i32.into()]);
            b.child(el, "Name", vec![s(&format!("{}UV", shape.name))]);
            b.child(el, "MappingInformationType", vec![s("ByPolygonVertex")]);
            b.child(el, "ReferenceInformationType", vec![s("IndexToDirect")]);
            let direct: Vec<f64> = uvs.iter().flat_map(|uv| uv.map(f64::from)).collect();
            b.child(el, "UV", vec![direct.into()]);
            b.child(el, "UVIndex", vec![corners.clone().into()]);
            layer_elements.push(("LayerElementUV", 0));
        }
        if options.include_materials {
            let el = b.child(geometry, "LayerElementMaterial", vec![0i32.into()]);
            b.child(el, "Version", vec![101i32.into()]);
            b.child(el, "Name", vec![s("")]);
            b.child(el, "MappingInformationType", vec![s("AllSame")]);
            b.child(el, "ReferenceInformationType", vec![s("IndexToDirect")]);
            b.child(el, "Materials", vec![vec![0i32].into()]);
            layer_elements.push(("LayerElementMaterial", 0));
        }
        let layer = b.child(geometry, "Layer", vec![0i32.into()]);
        b.child(layer, "Version", vec![100i32.into()]);
        for (kind, index) in layer_elements {
            let le = b.child(layer, "LayerElement", vec![]);
            b.child(le, "Type", vec![s(kind)]);
            b.child(le, "TypedIndex", vec![index.into()]);
        }

        let mut trs = block_trs(shape.translation, shape.rotation, shape.scale);
        if options.axis_conversion {
            convert_to_max(&mut trs);
        }
        let model = b.model(&shape.name, "Mesh", &trs, options.axis_conversion);
        b.connect(geometry_id, model);
        b.connect(model, 0);
        nodes.push(NodeInfo { id: model, parent: None, trs });
        let mesh_index = nodes.len() - 1;

        if options.include_materials {
            let material_id = b.fresh();
            let material = b.child(b.objects, "Material", vec![material_id.into(), name_attr(&shape.material_name, "Material"), s("")]);
            b.child(material, "Version", vec![102i32.into()]);
            b.child(material, "ShadingModel", vec![s("phong")]);
            b.connect(material_id, model);
        }

        if let (true, Some(skin), false) = (options.include_weights, &shape.skin, bone_ids.is_empty()) {
            add_skinning(&mut b, shape, skin, &weld, geometry_id, &nodes, mesh_index, &bone_ids);
        }
    }

    let mut out = Writer::new(Cursor::new(Vec::new()), FbxVersion::V7_4).map_err(|e| FbxError::Invalid(e.to_string()))?;
    out.write_tree(&b.tree).map_err(|e| FbxError::Invalid(e.to_string()))?;
    let cursor = out.finalize_and_flush(&FbxFooter::default()).map_err(|e| FbxError::Invalid(e.to_string()))?;
    Ok(cursor.into_inner())
}

#[allow(clippy::too_many_arguments)]
fn add_skinning(
    b: &mut Builder,
    shape: &ExportShape,
    skin: &ExportSkin,
    weld: &[usize],
    geometry_id: i64,
    nodes: &[NodeInfo],
    mesh_index: usize,
    bone_ids: &HashMap<String, (usize, i64)>,
) {
    // bone index -> welded vertex -> max weight, in first-seen order.
    let mut per_bone: HashMap<usize, Vec<(usize, f32)>> = HashMap::new();
    let mut slot: HashMap<(usize, usize), usize> = HashMap::new();
    for (vi, influences) in skin.weights.iter().enumerate() {
        let welded = weld.get(vi).copied().unwrap_or(vi);
        for &(bone, weight) in influences {
            if weight <= 0.0 {
                continue;
            }
            let bucket = per_bone.entry(bone).or_default();
            match slot.get(&(bone, welded)) {
                Some(&i) => bucket[i].1 = bucket[i].1.max(weight),
                None => {
                    slot.insert((bone, welded), bucket.len());
                    bucket.push((welded, weight));
                }
            }
        }
    }
    if per_bone.is_empty() {
        return;
    }
    let skin_id = b.fresh();
    let skin_node = b.child(b.objects, "Deformer", vec![skin_id.into(), name_attr(&format!("{}_skin", shape.name), "Deformer"), s("Skin")]);
    b.child(skin_node, "Version", vec![101i32.into()]);
    b.child(skin_node, "Link_DeformAcuracy", vec![50.0f64.into()]);
    let mesh_global = matrix_attr(&global_matrix(nodes, mesh_index));
    let mut clusters = 0;
    for (bone_index, bone_name) in skin.bone_names.iter().enumerate() {
        let (Some(entries), Some(&(joint_index, joint_id))) = (per_bone.get(&bone_index), bone_ids.get(bone_name)) else { continue };
        let cluster_id = b.fresh();
        let cluster = b.child(b.objects, "Deformer", vec![cluster_id.into(), name_attr(&format!("{bone_name}_cluster"), "SubDeformer"), s("Cluster")]);
        b.child(cluster, "Version", vec![100i32.into()]);
        b.child(cluster, "Mode", vec![s("TotalOne")]);
        b.child(cluster, "Indexes", vec![entries.iter().map(|e| e.0 as i32).collect::<Vec<_>>().into()]);
        b.child(cluster, "Weights", vec![entries.iter().map(|e| f64::from(e.1)).collect::<Vec<_>>().into()]);
        b.child(cluster, "Transform", vec![mesh_global.clone().into()]);
        b.child(cluster, "TransformLink", vec![matrix_attr(&global_matrix(nodes, joint_index)).into()]);
        b.connect(joint_id, cluster_id);
        b.connect(cluster_id, skin_id);
        clusters += 1;
    }
    if clusters > 0 {
        b.connect(skin_id, geometry_id);
    }
}

pub fn write_fbx_file(scene: &ExportScene, options: FbxExportOptions, path: &Path) -> Result<(), FbxError> {
    let bytes = write_fbx(scene, options)?;
    std::fs::write(path, bytes).map_err(|e| FbxError::Invalid(format!("Failed to write {}: {e}", path.display())))
}
