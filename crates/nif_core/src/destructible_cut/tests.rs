use super::*;

#[test]
fn a_flat_square_gets_a_two_unit_thick_hull() {
    let square = [[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 10.0, 0.0], [0.0, 10.0, 0.0]];
    let (points, volume) = hull(&square);
    assert_eq!(points.len(), 8);
    assert!((volume - 200.0).abs() < 1e-6, "{volume}");
    let body = weigh(vec![points]);
    assert!(body.centre.iter().zip([5.0, 5.0, 0.0]).all(|(a, b)| (a - b).abs() < 1e-6), "{:?}", body.centre);
}

/// A 64 x 32 x 16 box, drawn and solid, on a node away from the model's origin.
fn box_model(layer: u32) -> Vec<u8> {
    let ints = |values: &[i32]| values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
    let floats = |values: &[f32]| values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
    let points: Vec<V> = (0..8).map(|i| [f64::from(i & 1) * 64.0 - 32.0, f64::from(i >> 1 & 1) * 32.0 - 16.0, f64::from(i >> 2) * 16.0 - 8.0]).collect();
    let mut body = weigh(vec![points.clone()]);
    body.mass = 10.0;
    let blob = physics(&[body], layer).unwrap();
    let mut out = Writer::default();
    let (root, node, shape) = (out.add("NiNode", Vec::new()), out.add("NiNode", Vec::new()), out.add("BSTriShape", Vec::new()));
    let shader = out.add("BSLightingShaderProperty", ints(&[0, -1, 0, -1, 0, 0, 0, 0, 0, 0, -1, 0, 0, 0, 0, -1])) as i32;
    let system = out.add("bhkPhysicsSystem", [ints(&[blob.len() as i32]), blob].concat()) as i32;
    let collision = out.add("bhkNPCollisionObject", [ints(&[node as i32]), vec![0x80, 0], ints(&[system, 0])].concat()) as i32;

    let triangles = hull_faces(&points);
    let vertices: Vec<u8> = points.iter().flat_map(|p| floats(&[p[0] as f32, p[1] as f32, p[2] as f32, 0.0])).collect();
    let indices: Vec<u8> = triangles.iter().flatten().flat_map(|&v| (v as u16).to_le_bytes()).collect();
    let full_precision_of_four_words = (1u64 << 54) | 4;
    out.blocks[shape] = [
        out.av(b"Box", &eye(), &[], -1),
        floats(&[0.0, 0.0, 0.0, 40.0]),
        ints(&[-1, shader, -1]),
        full_precision_of_four_words.to_le_bytes().to_vec(),
        ints(&[triangles.len() as i32]),
        (points.len() as u16).to_le_bytes().to_vec(),
        ints(&[(vertices.len() + indices.len()) as i32]),
        vertices,
        indices,
    ]
    .concat();
    let mut place = eye();
    place[3] = [100.0, 0.0, 8.0, 1.0];
    out.blocks[node] = [out.av(b"Node", &place, &[], collision), ints(&[1, shape as i32])].concat();
    out.blocks[root] = [out.av(b"Model", &eye(), &[], -1), ints(&[1, node as i32])].concat();
    out.save()
}

#[test]
fn only_a_merged_model_lists_its_collision_corners() {
    let class = Class { pieces: "parts".into(), max_pieces: 1, mass: [1.0, 100.0], density: 500.0, material: "wood".into(), topples: false, flattens: false };
    let runtime = |layer| cut(&box_model(layer), &Row::default(), &class).unwrap().runtime;
    let merged = runtime(STATIC_LAYER);
    assert_eq!(merged["merged"], true);
    let corners = [68.0, 132.0].iter().flat_map(|x| [-16.0, 16.0].iter().flat_map(move |y| [0.0, 16.0].iter().flat_map(move |z| [*x, *y, *z]))).collect::<Vec<f64>>();
    assert_eq!(merged["corners"], json!(corners));
    let loose = runtime(u32::from(CLUTTER));
    assert_eq!(loose["merged"], false);
    assert!(loose.get("corners").is_none());
}
