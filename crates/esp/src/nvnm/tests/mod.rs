use super::synthetic::{SyntheticMeshSpec, synthetic_fo4_payload};
use super::*;

fn synthetic_cases() -> Vec<(&'static str, NvnmPayload)> {
    let exterior = NvnmParent::Exterior {
        world: 0x0000_0C00,
        grid_x: -3,
        grid_y: 5,
    };
    [
        (
            "interior_two_triangles",
            SyntheticMeshSpec {
                cols: 1,
                rows: 1,
                ..Default::default()
            },
        ),
        (
            "interior_edge_links_and_door",
            SyntheticMeshSpec {
                edge_links: 2,
                door_refs: 1,
                ..Default::default()
            },
        ),
        (
            "interior_waypoints",
            SyntheticMeshSpec {
                waypoints: 2,
                ..Default::default()
            },
        ),
        (
            "interior_cover_without_grid",
            SyntheticMeshSpec {
                cols: 20,
                rows: 10,
                cover: 10,
                ..Default::default()
            },
        ),
        (
            "interior_cover_waypoints_grid7",
            cover_grid_spec(),
        ),
        (
            "exterior_edge_links_doors_grid3",
            SyntheticMeshSpec {
                parent: exterior,
                cols: 6,
                rows: 6,
                edge_links: 3,
                door_refs: 2,
                grid_divisor: 3,
                ..Default::default()
            },
        ),
        (
            "interior_large_grid12",
            SyntheticMeshSpec {
                cols: 40,
                rows: 30,
                waypoints: 5,
                grid_divisor: 12,
                ..Default::default()
            },
        ),
    ]
    .into_iter()
    .map(|(name, spec)| (name, synthetic_fo4_payload(&spec)))
    .collect()
}

fn cover_grid_spec() -> SyntheticMeshSpec {
    SyntheticMeshSpec {
        parent: NvnmParent::Interior { cell: 0x0000_0802 },
        cols: 12,
        rows: 8,
        origin: (-512.0, 128.0),
        cover: 40,
        waypoints: 3,
        grid_divisor: 7,
        ..Default::default()
    }
}

#[test]
fn nvnm_synthetic_byte_roundtrip() {
    for (name, payload) in synthetic_cases() {
        let bytes = write_nvnm(&payload);
        let parsed = parse_nvnm(&bytes).unwrap_or_else(|e| panic!("{name}: parse: {e}"));
        assert_eq!(parsed, payload, "{name}: parsed payload differs");
        assert_eq!(write_nvnm(&parsed), bytes, "{name}: byte-roundtrip mismatch");
    }
}

fn make_nvnm_with_triangles(
    parent: NvnmParent,
    verts: &[(f32, f32, f32)],
    triangle_rows: &[[u8; 21]],
) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&15u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    match parent {
        NvnmParent::Interior { cell } => {
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(&cell.to_le_bytes());
        }
        NvnmParent::Exterior {
            world,
            grid_x,
            grid_y,
        } => {
            v.extend_from_slice(&world.to_le_bytes());
            v.extend_from_slice(&grid_y.to_le_bytes());
            v.extend_from_slice(&grid_x.to_le_bytes());
        }
    }
    v.extend_from_slice(&(verts.len() as u32).to_le_bytes());
    for &(x, y, z) in verts {
        v.extend_from_slice(&x.to_le_bytes());
        v.extend_from_slice(&y.to_le_bytes());
        v.extend_from_slice(&z.to_le_bytes());
    }
    v.extend_from_slice(&(triangle_rows.len() as u32).to_le_bytes());
    for row in triangle_rows {
        v.extend_from_slice(row);
    }
    v.extend_from_slice(&0u32.to_le_bytes()); // edge_links count
    v.extend_from_slice(&0u32.to_le_bytes()); // door_refs count
    v.extend_from_slice(&0u32.to_le_bytes()); // cover_array count
    v.extend_from_slice(&0u32.to_le_bytes()); // cover_triangle_mappings count
    v.extend_from_slice(&0u32.to_le_bytes()); // waypoints count
    v.extend_from_slice(&0u32.to_le_bytes()); // navmesh_grid divisor (0 = no grid)
    v
}

#[test]
fn nvnm_triangles_roundtrip() {
    // 21-byte triangle row: v0,v1,v2 (u16), l0,l1,l2 (i16), 9-byte cover_marker
    // (flags occupies cover_marker[5..7] = row offset 17..19).
    let mut row = [0u8; 21];
    row[0..2].copy_from_slice(&0u16.to_le_bytes());
    row[2..4].copy_from_slice(&1u16.to_le_bytes());
    row[4..6].copy_from_slice(&2u16.to_le_bytes());
    row[6..8].copy_from_slice(&(-1i16).to_le_bytes());
    row[8..10].copy_from_slice(&5i16.to_le_bytes());
    row[10..12].copy_from_slice(&(-2i16).to_le_bytes());
    row[12] = 0xAA;
    row[13] = 0xBB;
    row[14] = 0xCC;
    row[15] = 0xDD;
    row[16] = 0xEE;
    row[17] = 0x34;
    row[18] = 0x12;
    row[19] = 0xFA;
    row[20] = 0xCE;

    let bytes = make_nvnm_with_triangles(
        NvnmParent::Exterior {
            world: 0x0125DA15,
            grid_x: 0,
            grid_y: 0,
        },
        &[(0.0, 0.0, 0.0), (1.0, 0.0, 0.0), (0.0, 1.0, 0.0)],
        &[row],
    );
    let parsed = parse_nvnm(&bytes).expect("parse");
    assert_eq!(parsed.triangles.len(), 1);
    let t = &parsed.triangles[0];
    assert_eq!(t.vertices, [0, 1, 2]);
    assert_eq!(t.links, [-1, 5, -2]);
    assert_eq!(
        t.cover_marker,
        [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x34, 0x12, 0xFA, 0xCE]
    );
    assert_eq!(t.flags, 0x1234);
    let rewritten = write_nvnm(&parsed);
    assert_eq!(rewritten, bytes);
}

fn make_nvnm_with_door_refs(
    parent: NvnmParent,
    verts: &[(f32, f32, f32)],
    triangle_rows: &[[u8; 21]],
    edge_link_rows: &[[u8; 11]],
    door_refs: &[(i16, [u8; 4], u32)],
) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&15u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    match parent {
        NvnmParent::Interior { cell } => {
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(&cell.to_le_bytes());
        }
        NvnmParent::Exterior {
            world,
            grid_x,
            grid_y,
        } => {
            v.extend_from_slice(&world.to_le_bytes());
            v.extend_from_slice(&grid_y.to_le_bytes());
            v.extend_from_slice(&grid_x.to_le_bytes());
        }
    }
    v.extend_from_slice(&(verts.len() as u32).to_le_bytes());
    for &(x, y, z) in verts {
        v.extend_from_slice(&x.to_le_bytes());
        v.extend_from_slice(&y.to_le_bytes());
        v.extend_from_slice(&z.to_le_bytes());
    }
    v.extend_from_slice(&(triangle_rows.len() as u32).to_le_bytes());
    for row in triangle_rows {
        v.extend_from_slice(row);
    }
    v.extend_from_slice(&(edge_link_rows.len() as u32).to_le_bytes());
    for row in edge_link_rows {
        v.extend_from_slice(row);
    }
    v.extend_from_slice(&(door_refs.len() as u32).to_le_bytes());
    for &(triangle_index, padding, form_id) in door_refs {
        v.extend_from_slice(&triangle_index.to_le_bytes());
        v.extend_from_slice(&padding);
        v.extend_from_slice(&form_id.to_le_bytes());
    }
    v.extend_from_slice(&0u32.to_le_bytes()); // cover_array count
    v.extend_from_slice(&0u32.to_le_bytes()); // cover_triangle_mappings count
    v.extend_from_slice(&0u32.to_le_bytes()); // waypoints count
    v.extend_from_slice(&0u32.to_le_bytes()); // navmesh_grid divisor (0 = no grid)
    v
}

#[test]
fn nvnm_door_refs_roundtrip() {
    let bytes = make_nvnm_with_door_refs(
        NvnmParent::Interior { cell: 0x99 },
        &[],
        &[],
        &[],
        &[(0x0010, [0x01, 0x02, 0x03, 0x04], 0x01ABCDEF)],
    );
    let parsed = parse_nvnm(&bytes).expect("parse");
    assert_eq!(parsed.door_refs.len(), 1);
    let d = &parsed.door_refs[0];
    assert_eq!(d.triangle_index, 0x0010);
    assert_eq!(d.padding, [0x01, 0x02, 0x03, 0x04]);
    assert_eq!(d.door_ref_form_id, 0x01ABCDEF);
    let rewritten = write_nvnm(&parsed);
    assert_eq!(rewritten, bytes);
}

#[test]
fn nvnm_yaml_synthetic_roundtrip() {
    for (name, payload) in synthetic_cases() {
        let from_yaml = nvnm_from_yaml(&nvnm_to_yaml(&payload))
            .unwrap_or_else(|e| panic!("{name}: from_yaml: {e:?}"));
        assert_eq!(from_yaml, payload, "{name}: yaml roundtrip mismatch");
        assert_eq!(
            write_nvnm(&from_yaml),
            write_nvnm(&payload),
            "{name}: byte-roundtrip mismatch after yaml roundtrip"
        );
    }
}

// Vec::with_capacity DoS guard: attacker-controlled u32 counts must not trigger huge allocations before the truncation check fires.

#[test]
fn nvnm_huge_vertex_count_is_truncation_error_not_panic() {
    // A header with vertex_count = u32::MAX and no vertex bytes must return Truncated, not panic allocating
    // u32::MAX * 12 bytes.
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&15u32.to_le_bytes()); // version
    bytes.extend_from_slice(&0u32.to_le_bytes()); // flags
    bytes.extend_from_slice(&0u32.to_le_bytes()); // parent_world = 0 → interior
    bytes.extend_from_slice(&0x12345u32.to_le_bytes()); // cell
    bytes.extend_from_slice(&u32::MAX.to_le_bytes()); // vertex count
    let result = parse_nvnm(&bytes);
    assert!(matches!(result, Err(NvnmError::Truncated { .. })));
}


#[test]
fn nvnm_triangle_flags_yaml_edit_lands_in_bytes() {
    // Regression: the parser exposes triangle.flags as a view of cover_marker[5..7]. If a YAML editor changes
    // `flags`, write_nvnm must sync it back into cover_marker, otherwise the edit is silently overwritten by the
    // stale bytes.
    let bytes = write_nvnm(&synthetic_fo4_payload(&cover_grid_spec()));
    let mut parsed = parse_nvnm(&bytes).expect("parse");
    assert!(!parsed.triangles.is_empty());
    let new_flags = !parsed.triangles[0].flags;
    parsed.triangles[0].flags = new_flags;
    // cover_marker[5..7] still holds the OLD flags here: the writer must use t.flags as the source of truth.
    let rewritten = write_nvnm(&parsed);
    let reparsed = parse_nvnm(&rewritten).expect("parse rewritten");
    assert_eq!(reparsed.triangles[0].flags, new_flags);
    assert_eq!(
        &reparsed.triangles[0].cover_marker[5..7],
        &new_flags.to_le_bytes()
    );
}
