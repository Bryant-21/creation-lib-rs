//! Binds a BSTriShape to cloth bones generated from `BSClothExtraData`: sim particles are clustered into at most
//! [`MAX_CLOTH_BONES`] bones (one NiNode per cluster centroid), the shape becomes skinned, and every render vertex is
//! weighted 1.0 to its nearest cluster bone. Each bone's inverse bind is `translation = -bone_world_translation` with
//! identity rotation, so the mesh renders in place.

use std::path::Path;

use super::access::{array, field, vec3_lenient};
use super::skinning::{
    IDENTITY4, Mat4, add_bone_node, convert_to_sub_index_tri_shape, make_shape_skinned,
    set_vertex_weights,
};
use crate::model::NifFile;

/// `Bone Indices` is `byte[4]`; 240 leaves headroom below the 255 limit.
pub const MAX_CLOTH_BONES: usize = 240;

pub struct ClothSkinBindOptions<'a> {
    /// Sim particle positions; when absent they are read from `nif_path`.
    pub sim_positions: Option<&'a [[f32; 3]]>,
    pub nif_path: Option<&'a Path>,
    pub bone_prefix: &'a str,
    pub root_node_id: usize,
}

impl Default for ClothSkinBindOptions<'_> {
    fn default() -> Self {
        Self {
            sim_positions: None,
            nif_path: None,
            bone_prefix: "Cloth",
            root_node_id: 0,
        }
    }
}

fn dist2(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d = [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    (d[0] * d[0] + d[1] * d[1]) + d[2] * d[2]
}

fn nearest(point: [f32; 3], candidates: &[[f32; 3]]) -> usize {
    let mut best = (0, f32::INFINITY);
    for (index, candidate) in candidates.iter().enumerate() {
        let d = dist2(point, *candidate);
        if d < best.1 {
            best = (index, d);
        }
    }
    best.0
}

fn cluster_sim_particles(points: &[[f32; 3]], max_clusters: usize) -> Vec<usize> {
    let n = points.len();
    if n <= max_clusters {
        return (0..n).collect();
    }
    let stride = n.div_ceil(max_clusters);
    let seeds: Vec<[f32; 3]> = points.iter().step_by(stride).copied().collect();
    let raw: Vec<usize> = points.iter().map(|p| nearest(*p, &seeds)).collect();
    let mut used: Vec<usize> = raw.clone();
    used.sort_unstable();
    used.dedup();
    raw.iter()
        .map(|r| used.binary_search(r).expect("raw id is in used"))
        .collect()
}

pub fn load_sim_positions(nif_path: &Path) -> Result<Vec<[f32; 3]>, String> {
    let bytes = source_vfs::read(nif_path).map_err(|e| format!("{}: {e}", nif_path.display()))?;
    let blob = crate::cloth::extract_cloth_blob(&bytes).map_err(|e| e.to_string())?;
    let json = havok_native::api::cloth_inspect_full_json(&blob).map_err(|e| e.to_string())?;
    let cloth: serde_json::Value = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    let sim_cloths = cloth["sim_cloths"].as_array().filter(|a| !a.is_empty());
    let Some(sim_cloths) = sim_cloths else {
        return Err(format!("{}: hclClothData has no sim_cloths", nif_path.display()));
    };
    let particles = sim_cloths[0]["particles"].as_array().filter(|a| !a.is_empty());
    let Some(particles) = particles else {
        return Err(format!("{}: sim cloth has no particles", nif_path.display()));
    };
    Ok(particles
        .iter()
        .filter_map(|p| {
            let position = p["position"].as_array().filter(|a| a.len() >= 3)?;
            Some([
                position[0].as_f64()? as f32,
                position[1].as_f64()? as f32,
                position[2].as_f64()? as f32,
            ])
        })
        .collect())
}

/// Skin `shape_id` to cloth-particle bones; returns bone names in shape-local order.
pub fn cloth_skin_bind(
    nif: &mut NifFile,
    shape_id: usize,
    options: &ClothSkinBindOptions,
) -> Result<Vec<String>, String> {
    let loaded;
    let sim_points: &[[f32; 3]] = match (options.sim_positions, options.nif_path) {
        (Some(positions), _) => positions,
        (None, Some(path)) => {
            loaded = load_sim_positions(path)?;
            &loaded
        }
        (None, None) => {
            return Err("cloth_skin_bind requires either sim_positions or nif_path".into());
        }
    };
    if sim_points.is_empty() {
        return Err("BSClothExtraData has no sim particles".into());
    }
    let shape = nif
        .get_block(shape_id)
        .ok_or_else(|| format!("shape block {shape_id} not found"))?;
    let vertex_data = array(shape.get_field("Vertex Data"));
    if vertex_data.is_empty() {
        return Err(format!("shape {shape_id} has no vertex data"));
    }
    let render_positions: Vec<[f32; 3]> = vertex_data
        .iter()
        .map(|vd| {
            let p = vec3_lenient(field(vd, "Vertex"));
            [p[0] as f32, p[1] as f32, p[2] as f32]
        })
        .collect();

    let cluster_of = cluster_sim_particles(sim_points, MAX_CLOTH_BONES);
    let n_clusters = cluster_of.iter().max().map_or(0, |m| m + 1);
    if n_clusters > 255 {
        return Err(format!(
            "cluster count {n_clusters} exceeds uint8 bone index limit 255"
        ));
    }
    let mut centroids = vec![[0f32; 3]; n_clusters];
    let mut counts = vec![0f32; n_clusters];
    for (point, cluster) in sim_points.iter().zip(&cluster_of) {
        for axis in 0..3 {
            centroids[*cluster][axis] += point[axis];
        }
        counts[*cluster] += 1.0;
    }
    for (centroid, count) in centroids.iter_mut().zip(&counts) {
        for axis in centroid.iter_mut() {
            *axis /= *count;
        }
    }

    let mut bone_ids = Vec::with_capacity(n_clusters);
    let mut bone_names = Vec::with_capacity(n_clusters);
    for (index, centroid) in centroids.iter().enumerate() {
        let name = format!("{}_{index:03}", options.bone_prefix);
        let id = add_bone_node(nif, &name, *centroid, None, 1.0, options.root_node_id)?;
        bone_ids.push(id);
        bone_names.push(name);
    }
    let inv_binds: Vec<Mat4> = centroids
        .iter()
        .map(|c| {
            let mut m = IDENTITY4;
            for axis in 0..3 {
                m[axis][3] = -c[axis];
            }
            m
        })
        .collect();
    make_shape_skinned(nif, shape_id, &bone_ids, options.root_node_id, Some(&inv_binds))?;

    let weights = vec![[1.0f32, 0.0, 0.0, 0.0]; render_positions.len()];
    let indices: Vec<[i32; 4]> = render_positions
        .iter()
        .map(|p| [nearest(*p, &centroids) as i32, 0, 0, 0])
        .collect();
    set_vertex_weights(nif, shape_id, &weights, &indices)?;
    // Promote last so the skin writes land on a plain BSTriShape first.
    convert_to_sub_index_tri_shape(nif, shape_id)?;
    Ok(bone_names)
}
