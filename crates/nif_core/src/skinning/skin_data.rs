#[derive(Debug, Clone, PartialEq)]
pub struct SubSegmentInfo {
    pub start_index: i64,
    pub num_primitives: i64,
    pub user_index: i64,
    pub bone_id: u32,
    pub cut_offsets: Vec<f32>,
}

impl SubSegmentInfo {
    pub fn new(start_index: i64, num_primitives: i64, user_index: i64) -> Self {
        Self { start_index, num_primitives, user_index, bone_id: 0xFFFF_FFFF, cut_offsets: Vec::new() }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SegmentInfo {
    pub start_index: i64,
    pub num_primitives: i64,
    pub sub_segments: Vec<SubSegmentInfo>,
    pub user_index: i64,
}

#[derive(Debug, Clone, Default)]
pub struct SkinData {
    pub vertices: Vec<[f32; 3]>,
    pub triangles: Vec<[u32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub bone_names: Vec<String>,
    pub weights: super::Weights,
    pub bone_indices: super::BoneIndices,
    /// Per-triangle segment index, -1 = unassigned.
    pub segment_ids: Vec<i32>,
    pub max_bones_per_vertex: usize,
    pub segments: Vec<SegmentInfo>,
    pub ssf_file: String,
    pub vertex_colors: Option<Vec<[f32; 4]>>,
    pub bone_parents: Vec<i32>,
    pub inv_bind_transforms: Vec<[[f32; 4]; 4]>,
}

impl SkinData {
    pub fn empty(max_bones_per_vertex: usize) -> Self {
        Self { max_bones_per_vertex, ..Self::default() }
    }

    pub fn from_geometry(vertices: Vec<[f32; 3]>, triangles: Vec<[u32; 3]>, max_bones_per_vertex: usize) -> Self {
        let n = vertices.len();
        Self {
            normals: vec![[0.0; 3]; n],
            uvs: vec![[0.0; 2]; n],
            weights: vec![vec![0.0; max_bones_per_vertex]; n],
            bone_indices: vec![vec![0; max_bones_per_vertex]; n],
            segment_ids: vec![-1; triangles.len()],
            vertices,
            triangles,
            max_bones_per_vertex,
            ..Self::default()
        }
    }

    pub fn num_vertices(&self) -> usize {
        self.vertices.len()
    }

    pub fn num_triangles(&self) -> usize {
        self.triangles.len()
    }

    pub fn get_vertex_weights(&self, vertex_idx: usize) -> Vec<(&str, f32)> {
        if vertex_idx >= self.num_vertices() {
            return Vec::new();
        }
        let mut out: Vec<(&str, f32)> = Vec::new();
        for (w, bi) in self.weights[vertex_idx].iter().zip(&self.bone_indices[vertex_idx]) {
            if *w > 0.0 && *bi >= 0 && (*bi as usize) < self.bone_names.len() {
                out.push((self.bone_names[*bi as usize].as_str(), *w));
            }
        }
        out.sort_by(|a, b| b.1.total_cmp(&a.1));
        out
    }
}
