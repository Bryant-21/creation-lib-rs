use super::*;

#[test]
fn vhgt_rejects_short_payload() {
    let bytes = vec![0u8; 1095];
    assert!(matches!(
        parse_heightmap(&bytes),
        Err(LandError::VhgtTruncated(1095))
    ));
}

#[test]
fn vhgt_rejects_long_payload() {
    let bytes = vec![0u8; 1097];
    assert!(matches!(
        parse_heightmap(&bytes),
        Err(LandError::VhgtTrailing(1))
    ));
}

// Five neighbouring cells of one made-up landscape: a slope with a bump on it.
// Cell k's last column is cell k+1's first column, so the seams agree.
const SYNTHETIC_CELLS: i32 = 5;
const HEIGHT_UNIT: f32 = 8.0;
const VERTEX_SPACING: f32 = 128.0;

fn world_height_units(world_x: i32, world_y: i32) -> i32 {
    let (dx, dy) = (world_x as f32 - 80.0, world_y as f32 - 16.0);
    let bump = 40.0 * (-(dx * dx + dy * dy) / 900.0).exp();
    (0.25 * world_x as f32 + 0.5 * world_y as f32 + bump).round() as i32
}

fn synthetic_heightmap(cell: i32) -> LandHeightMap {
    let height = |r: usize, c: usize| world_height_units(cell * 32 + c as i32, r as i32);
    let mut deltas = [[0i8; 33]; 33];
    for r in 0..33 {
        for c in 0..33 {
            let previous = match (r, c) {
                (0, 0) => height(0, 0),
                (_, 0) => height(r - 1, 0),
                _ => height(r, c - 1),
            };
            deltas[r][c] = i8::try_from(height(r, c) - previous).expect("delta fits i8");
        }
    }
    LandHeightMap {
        base: height(0, 0) as f32 * HEIGHT_UNIT,
        deltas,
    }
}

fn decoded_column(map: &LandHeightMap, c: usize) -> Vec<i32> {
    let mut column_start = (map.base / HEIGHT_UNIT) as i32;
    (0..33)
        .map(|r| {
            if r > 0 {
                column_start += map.deltas[r][0] as i32;
            }
            let mut value = column_start;
            for k in 1..=c {
                value += map.deltas[r][k] as i32;
            }
            value
        })
        .collect()
}

fn synthetic_normals(cell: i32) -> LandVertexNormals {
    let slope = |dx: i32, dy: i32, r: usize, c: usize| {
        let (x, y) = (cell * 32 + c as i32, r as i32);
        let span = 2.0 * VERTEX_SPACING;
        (world_height_units(x + dx, y + dy) - world_height_units(x - dx, y - dy)) as f32 * HEIGHT_UNIT
            / span
    };
    let mut normals = [[(0i8, 0i8, 0i8); 33]; 33];
    for r in 0..33 {
        for c in 0..33 {
            let (nx, ny, nz) = (-slope(1, 0, r, c), -slope(0, 1, r, c), 1.0f32);
            let length = (nx * nx + ny * ny + nz * nz).sqrt();
            normals[r][c] = (
                (nx / length * 127.0).round() as i8,
                (ny / length * 127.0).round() as i8,
                (nz / length * 127.0).round() as i8,
            );
        }
    }
    LandVertexNormals { normals }
}

#[test]
fn vhgt_synthetic_cells_roundtrip_and_share_seams() {
    let maps: Vec<_> = (0..SYNTHETIC_CELLS).map(synthetic_heightmap).collect();
    for (cell, map) in maps.iter().enumerate() {
        let bytes = write_heightmap(map);
        assert_eq!(bytes.len(), 1096, "cell {cell}");
        let parsed = parse_heightmap(&bytes).expect("parse");
        assert_eq!(&parsed, map, "cell {cell}");
        assert_eq!(write_heightmap(&parsed), bytes, "cell {cell}: VHGT byte-roundtrip mismatch");
    }
    for pair in maps.windows(2) {
        assert_eq!(decoded_column(&pair[0], 32), decoded_column(&pair[1], 0), "seam");
    }
}

#[test]
fn vnml_synthetic_cells_roundtrip() {
    for cell in 0..SYNTHETIC_CELLS {
        let normals = synthetic_normals(cell);
        let bytes = write_vertex_normals(&normals);
        assert_eq!(bytes.len(), 3267, "cell {cell}");
        let parsed = parse_vertex_normals(&bytes).expect("parse");
        assert_eq!(parsed, normals, "cell {cell}");
        assert_eq!(write_vertex_normals(&parsed), bytes, "cell {cell}: VNML byte-roundtrip mismatch");
    }
}

#[test]
fn vhgt_yaml_synthetic_cells_roundtrip() {
    for cell in 0..SYNTHETIC_CELLS {
        let map = synthetic_heightmap(cell);
        let from_yaml = heightmap_from_yaml(&heightmap_to_yaml(&map)).expect("from_yaml");
        assert_eq!(from_yaml, map, "cell {cell}: yaml roundtrip mismatch");
        assert_eq!(write_heightmap(&from_yaml), write_heightmap(&map), "cell {cell}");
    }
}

#[test]
fn vnml_yaml_synthetic_cells_roundtrip() {
    for cell in 0..SYNTHETIC_CELLS {
        let normals = synthetic_normals(cell);
        let from_yaml = vertex_normals_from_yaml(&vertex_normals_to_yaml(&normals)).expect("from_yaml");
        assert_eq!(from_yaml, normals, "cell {cell}: yaml roundtrip mismatch");
        assert_eq!(write_vertex_normals(&from_yaml), write_vertex_normals(&normals), "cell {cell}");
    }
}
