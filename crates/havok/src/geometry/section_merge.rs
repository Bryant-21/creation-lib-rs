#[derive(Debug, Clone, PartialEq)]
pub struct MeshSection {
    pub vertices: Vec<[f32; 3]>,
    pub triangles: Vec<[u32; 3]>,
}

pub fn merge_sections(sections: &[MeshSection]) -> MeshSection {
    let total_verts: usize = sections.iter().map(|s| s.vertices.len()).sum();
    let total_tris: usize = sections.iter().map(|s| s.triangles.len()).sum();

    let mut vertices: Vec<[f32; 3]> = Vec::with_capacity(total_verts);
    let mut triangles: Vec<[u32; 3]> = Vec::with_capacity(total_tris);
    let mut base: u32 = 0;

    for sec in sections {
        vertices.extend_from_slice(&sec.vertices);
        for tri in &sec.triangles {
            triangles.push([tri[0] + base, tri[1] + base, tri[2] + base]);
        }
        base += sec.vertices.len() as u32;
    }

    MeshSection {
        vertices,
        triangles,
    }
}

/// Splits a merged mesh into sections of at most `max_verts` vertices.
/// A triangle spanning a section boundary is not split; it goes to the section of its first vertex.
pub fn split_sections(mesh: &MeshSection, max_verts: usize) -> Vec<MeshSection> {
    if mesh.vertices.is_empty() || max_verts == 0 {
        return vec![];
    }

    let n = mesh.vertices.len();
    let mut vertex_bin: Vec<usize> = Vec::with_capacity(n);
    let mut bin_count = 0usize;
    let mut current_bin_size = 0usize;

    for _ in 0..n {
        if current_bin_size >= max_verts {
            bin_count += 1;
            current_bin_size = 0;
        }
        vertex_bin.push(bin_count);
        current_bin_size += 1;
    }
    let num_bins = bin_count + 1;

    let mut bin_local: Vec<std::collections::HashMap<usize, u32>> =
        vec![std::collections::HashMap::new(); num_bins];
    let mut bin_verts: Vec<Vec<[f32; 3]>> = vec![Vec::new(); num_bins];

    for (gi, &v) in mesh.vertices.iter().enumerate() {
        let bin = vertex_bin[gi];
        let local_idx = bin_verts[bin].len() as u32;
        bin_local[bin].insert(gi, local_idx);
        bin_verts[bin].push(v);
    }

    let mut bin_tris: Vec<Vec<[u32; 3]>> = vec![Vec::new(); num_bins];
    for tri in &mesh.triangles {
        let bin = vertex_bin[tri[0] as usize];
        let map = &bin_local[bin];
        let la = *map.get(&(tri[0] as usize)).unwrap_or(&0);
        let lb = *map.get(&(tri[1] as usize)).unwrap_or(&0);
        let lc = *map.get(&(tri[2] as usize)).unwrap_or(&0);
        bin_tris[bin].push([la, lb, lc]);
    }

    bin_verts
        .into_iter()
        .zip(bin_tris.into_iter())
        .filter(|(v, t)| !v.is_empty() || !t.is_empty())
        .map(|(vertices, triangles)| MeshSection {
            vertices,
            triangles,
        })
        .collect()
}
