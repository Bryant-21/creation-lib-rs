use super::*;

fn vertex(p: [f32; 3]) -> NifValue {
    NifValue::Struct(IndexMap::from([
        ("Vertex".to_string(), NifValue::Vec3(p)),
        ("Unused W".to_string(), NifValue::UInt(0)),
        (
            "UV".to_string(),
            NifValue::Struct(IndexMap::from([("u".to_string(), NifValue::Float(0.0)), ("v".to_string(), NifValue::Float(0.0))])),
        ),
        ("Normal".to_string(), NifValue::Vec3([0.0, 0.0, 1.0])),
        ("Bitangent Y".to_string(), NifValue::Float(0.0)),
    ]))
}

fn cube(centre: [f32; 3], half: [f32; 3], first: usize) -> (Vec<[f32; 3]>, Vec<[usize; 3]>) {
    let corners = (0..8)
        .map(|k| [0, 1, 2].map(|axis| centre[axis] + if k >> axis & 1 == 1 { half[axis] } else { -half[axis] }))
        .collect();
    let faces = [[0, 1, 3], [0, 3, 2], [4, 6, 7], [4, 7, 5], [0, 4, 5], [0, 5, 1], [2, 3, 7], [2, 7, 6], [0, 2, 6], [0, 6, 4], [1, 5, 7], [1, 7, 3]];
    (corners, faces.iter().map(|f: &[usize; 3]| f.map(|i| i + first)).collect())
}

/// The body, two wheels and a seat, nose on +X: (centre, half size) of each cube.
const FUSED: [([f32; 3], [f32; 3]); 4] = [
    ([0.0, 0.0, 30.0], [40.0, 20.0, 10.0]),
    ([30.0, 0.0, 10.0], [5.0, 5.0, 5.0]),
    ([-30.0, 0.0, 10.0], [5.0, 5.0, 5.0]),
    ([-10.0, 0.0, 45.0], [3.0, 3.0, 3.0]),
];

fn fused_model() -> Vec<u8> {
    model(&[("Body", &FUSED)])
}

fn model(shapes: &[(&str, &[([f32; 3], [f32; 3])])]) -> Vec<u8> {
    let mut nif = NifFile::new("fo4");
    let mut children = Vec::new();
    for &(name, cubes) in shapes {
        children.push(nif.add_block("BSTriShape", Some(shape_fields(name, cubes))) as i32);
    }
    let bsx = nif.add_block(
        "BSXFlags",
        Some(IndexMap::from([("Name".to_string(), NifValue::String("BSX".to_string())), ("Integer Data".to_string(), NifValue::UInt(642))])),
    );
    let root = &mut nif.blocks[0];
    root.set_field("Num Extra Data List", NifValue::UInt(1));
    root.set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(bsx as i32)]));
    set_children(root, children);
    nif.to_bytes().unwrap()
}

fn shape_fields(name: &str, cubes: &[([f32; 3], [f32; 3])]) -> IndexMap<String, NifValue> {
    let (mut points, mut faces) = (Vec::new(), Vec::new());
    for &(centre, half) in cubes {
        let (p, f) = cube(centre, half, points.len());
        points.extend(p);
        faces.extend(f);
    }
    let triangle = |f: &[usize; 3]| NifValue::Struct(["v1", "v2", "v3"].iter().zip(f).map(|(k, &i)| (k.to_string(), NifValue::UInt(i as u64))).collect());
    IndexMap::from([
        ("Name".to_string(), NifValue::String(name.to_string())),
        ("Translation".to_string(), NifValue::Vec3([0.0; 3])),
        ("Rotation".to_string(), NifValue::Matrix33([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]])),
        ("Scale".to_string(), NifValue::Float(1.0)),
        ("Shader Property".to_string(), NifValue::Ref(-1)),
        ("Alpha Property".to_string(), NifValue::Ref(-1)),
        ("Skin".to_string(), NifValue::Ref(-1)),
        ("Vertex Desc".to_string(), NifValue::Int(193_514_046_685_700)),
        ("Num Triangles".to_string(), NifValue::UInt(faces.len() as u64)),
        ("Num Vertices".to_string(), NifValue::UInt(points.len() as u64)),
        ("Data Size".to_string(), NifValue::UInt(0)),
        ("Vertex Data".to_string(), NifValue::Array(points.iter().map(|&p| vertex(p)).collect())),
        ("Triangles".to_string(), NifValue::Array(faces.iter().map(triangle).collect())),
    ])
}

const FUSED_SPEC: &str = r#"{
    "_comment": "nose on +X, so the wheels are on the Y axis after the turn",
    "source": "meshes/Test/Fused.nif",
    "output": "meshes/Test/Cut.nif",
    "yaw": 90,
    "hull": ["Body"],
    "hull_after_cut": true,
    "wheels": {"WheelF": [0.0, 30.0, 10.0], "WheelR": [0.0, -30.0, 10.0]},
    "wheel_radius": 10.0,
    "wheel_width": 10.0,
    "boxes": {"Seat": {"centre": [0.0, -10.0, 45.0], "boxes": [[-5, 5, -15, -5, 40, 50]]}}
}"#;

#[test]
fn each_part_takes_the_piece_inside_it_onto_a_node_at_its_centre() {
    let spec = Spec::parse(FUSED_SPEC).unwrap();
    let cut = cut(&fused_model(), &[], &spec).unwrap();
    assert_eq!(cut.parts, [("WheelF".to_string(), 12), ("WheelR".to_string(), 12), ("Seat".to_string(), 12)]);

    let nif = load(&cut.bytes).unwrap();
    let ids = name_ids(&nif);
    let shape = |name: &str| &nif.blocks[ids[name]];
    for (node, at, clone, half) in
        [("WheelF", [0.0, 30.0, 10.0], "WheelF:0", 5.0), ("WheelR", [0.0, -30.0, 10.0], "WheelR:1", 5.0), ("Seat", [0.0, -10.0, 45.0], "Seat:2", 3.0)]
    {
        assert_eq!(vec3(shape(node).get_field("Translation")), Some(at), "{node}");
        assert_eq!(children(shape(node)), [ids[clone] as i32], "{node}");
        let vertices = positions(&shape(clone).vertex_data(), clone).unwrap();
        assert_eq!((vertices.len(), triangles(shape(clone)).len()), (8, 12), "{clone}");
        assert!(vertices.iter().flatten().all(|v| (v.abs() - half).abs() < 0.01), "{clone}: {vertices:?}");
    }
    let body = positions(&shape("Body").vertex_data(), "Body").unwrap();
    assert_eq!((body.len(), triangles(shape("Body")).len()), (8, 12));
    assert!(body.iter().all(|p| p[0].abs() == 20.0 && p[1].abs() == 40.0), "{body:?}");
    assert_eq!(nif.blocks[ids["BSX"]].get_field("Integer Data").map(NifValue::as_i64), Some(706));
    assert!(nif.blocks.iter().any(|b| b.type_name == "bhkPhysicsSystem"));
}

#[test]
fn solids_give_a_part_a_body_of_its_own_beside_the_chassis() {
    assert_eq!(solid_corners(&[0.0, 10.0, 0.0, 20.0, 0.0, 3.0], [1.0; 3])[0], [2.5, 2.5, 0.0]);
    assert_eq!(solid_corners(&[0.0, 10.0, 0.0, 20.0, 0.0, 3.0], [0.0; 3])[7], [6.5, 16.5, 2.0]);

    let solid = FUSED_SPEC.replacen("\"hull\":", "\"solids\": {\"Seat\": [[-20, 20, -30, 10, 40, 60], [-20, 20, 10, 50, 40, 43]]}, \"hull\":", 1);
    let plain = load(&cut(&fused_model(), &[], &Spec::parse(FUSED_SPEC).unwrap()).unwrap().bytes).unwrap();
    let nif = load(&cut(&fused_model(), &[], &Spec::parse(&solid).unwrap()).unwrap().bytes).unwrap();
    assert_eq!(shape_counts(&nif), shape_counts(&plain));
    assert_eq!(nif.blocks.iter().filter(|b| b.type_name == "bhkPhysicsSystem").count(), 1);
    assert_eq!(nif.blocks.iter().filter(|b| b.type_name == "bhkNPCollisionObject").count(), 2);

    let ids = name_ids(&nif);
    let (chassis, _) = body_pieces(&nif, 0);
    let (seat, pieces) = body_pieces(&nif, ids["Seat"]);
    assert_eq!((chassis, seat), (0, 1));
    assert_eq!(body_pieces(&plain, 0).1, body_pieces(&nif, 0).1, "the chassis' hull is the same");
    // Hull vertices, with the convex radius inside the boxes, about the node at (0, -10, 45).
    let wanted = [[[-16.5, -16.5, -1.5], [16.5, 16.5, 11.5]], [[-16.5, 23.5, -4.0], [16.5, 56.5, -3.0]]];
    assert_eq!(pieces.len(), wanted.len());
    for (piece, want) in pieces.iter().zip(wanted) {
        assert!((0..2).all(|end| (0..3).all(|k| (piece[end][k] - want[end][k]).abs() < 0.05)), "{piece:?}, not {want:?}");
    }

    let nowhere = solid.replacen("{\"Seat\": [[-20", "{\"Sat\": [[-20", 1);
    assert!(cut(&fused_model(), &[], &Spec::parse(&nowhere).unwrap()).err().unwrap().contains("Sat is not a part"));
}

fn body_pieces(nif: &NifFile, node: usize) -> (i64, Vec<[[f64; 3]; 2]>) {
    let object = &nif.blocks[nif.ref_index(node, "Collision Object").expect("a collision object")];
    let body = object.get_field("Body ID").unwrap().as_i64();
    let text = havok_native::api::havok_collision_preview(&physics_blob(&nif.blocks[nif.ref_index(object.block_id, "Data").unwrap()]), 69.99125, Some(body as usize)).unwrap();
    let preview: serde_json::Value = serde_json::from_str(&text).unwrap();
    let bounds = |mesh: &serde_json::Value| {
        let corners: Vec<[f64; 3]> = mesh["mesh"]["vertices"].as_array().unwrap().iter().map(|v| ["x", "y", "z"].map(|k| v[k].as_f64().unwrap())).collect();
        [f64::min, f64::max].map(|pick| [0, 1, 2].map(|k| corners.iter().map(|c| c[k]).reduce(pick).unwrap()))
    };
    (body, preview["meshes"].as_array().unwrap().iter().map(bounds).collect())
}

/// The model's one shape under a node at `offset` that carries a collision object of its own, shifted back so it shows where it did.
fn under_collision_node(bytes: &[u8], offset: [f32; 3]) -> Vec<u8> {
    let mut nif = load(bytes).unwrap();
    let shape = children(&nif.blocks[0])[0] as usize;
    let local: Vec<NifValue> = positions(&nif.blocks[shape].vertex_data(), "shape")
        .unwrap()
        .into_iter()
        .map(|p| vertex([0, 1, 2].map(|k| p[k] as f32 - offset[k])))
        .collect();
    nif.blocks[shape].set_field("Vertex Data", NifValue::Array(local));
    let node = nif.add_block(
        "NiNode",
        Some(IndexMap::from([
            ("Name".to_string(), NifValue::String("Collides".to_string())),
            ("Translation".to_string(), NifValue::Vec3(offset)),
            ("Rotation".to_string(), NifValue::Matrix33([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]])),
            ("Scale".to_string(), NifValue::Float(1.0)),
        ])),
    );
    let collision = nif.add_block("bhkNPCollisionObject", Some(IndexMap::from([("Target".to_string(), NifValue::Ref(node as i32))])));
    nif.blocks[node].set_field("Collision Object", NifValue::Ref(collision as i32));
    set_children(&mut nif.blocks[node], vec![shape as i32]);
    set_children(&mut nif.blocks[0], vec![node as i32]);
    to_bytes(&mut nif).unwrap()
}

#[test]
fn a_shape_under_a_translated_collision_node_cuts_where_it_shows() {
    let spec = Spec::parse(FUSED_SPEC).unwrap();
    let source = under_collision_node(&fused_model(), [10.0, -4.0, 5.0]);
    assert!(load(&source).unwrap().blocks.iter().any(|b| b.type_name == "bhkNPCollisionObject"));
    let (moved, plain) = (cut(&source, &[], &spec).unwrap(), cut(&fused_model(), &[], &spec).unwrap());
    assert_eq!(moved.parts, plain.parts);
    let body = |nif: &NifFile| positions(&nif.blocks[name_ids(nif)["Body"]].vertex_data(), "Body").unwrap();
    let nif = load(&moved.bytes).unwrap();
    assert_eq!(body(&nif), body(&load(&plain.bytes).unwrap()));
    let collisions: Vec<usize> = nif.blocks.iter().filter(|b| b.type_name == "bhkNPCollisionObject").map(|b| b.block_id).collect();
    assert_eq!(collisions.len(), 1, "only the chassis body's");
    assert_eq!(nif.blocks[0].get_field("Collision Object"), Some(&NifValue::Ref(collisions[0] as i32)));
}

#[test]
fn parts_hang_under_parents_listed_after_them() {
    let spec = Spec::parse(&FUSED_SPEC.replace(r#""hull": ["Body"],"#, r#""hull": ["Body"], "parents": {"WheelF": "Seat", "Seat": "WheelR"},"#)).unwrap();
    let nif = load(&cut(&fused_model(), &[], &spec).unwrap().bytes).unwrap();
    let ids = name_ids(&nif);
    let parent = |child: &str| nif.blocks.iter().filter(|b| children(b).contains(&(ids[child] as i32))).map(name).collect::<Vec<_>>();
    assert_eq!((parent("WheelF"), parent("Seat")), (vec!["Seat"], vec!["WheelR"]));
    assert_eq!(vec3(nif.blocks[ids["WheelF"]].get_field("Translation")), Some([0.0, 40.0, -35.0]));
    let looped = Spec::parse(&FUSED_SPEC.replace(r#""hull": ["Body"],"#, r#""hull": ["Body"], "parents": {"WheelF": "Seat", "Seat": "WheelF"},"#)).unwrap();
    assert!(cut(&fused_model(), &[], &looped).err().unwrap().contains("loop"));
}

#[test]
fn a_skinned_source_cuts_rigid() {
    let mut nif = load(&fused_model()).unwrap();
    let shape = children(&nif.blocks[0])[0] as usize;
    let bone = nif.add_block("NiNode", Some(IndexMap::from([("Name".to_string(), NifValue::String("Bn_Car".to_string()))])));
    let identity = NifValue::Matrix33([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);
    let bind = NifValue::Struct(IndexMap::from([("Rotation".to_string(), identity), ("Translation".to_string(), NifValue::Vec3([0.0; 3])), ("Scale".to_string(), NifValue::Float(1.0))]));
    let data = nif.add_block("BSSkin::BoneData", Some(IndexMap::from([("Num Bones".to_string(), NifValue::UInt(1)), ("Bone List".to_string(), NifValue::Array(vec![bind]))])));
    let skin = nif.add_block(
        "BSSkin::Instance",
        Some(IndexMap::from([
            ("Skeleton Root".to_string(), NifValue::Ref(0)),
            ("Data".to_string(), NifValue::Ref(data as i32)),
            ("Num Bones".to_string(), NifValue::UInt(1)),
            ("Bones".to_string(), NifValue::Array(vec![NifValue::Ref(bone as i32)])),
        ])),
    );
    set_children(&mut nif.blocks[0], vec![shape as i32, bone as i32]);
    let block = &mut nif.blocks[shape];
    block.set_field("Skin", NifValue::Ref(skin as i32));
    // The rigid layout's 4 words plus the skin's 3, last.
    block.set_field("Vertex Desc", NifValue::Int((0x4B << 44) | 0x4003_0207));
    if let Some(NifValue::Array(vertices)) = block.fields.get_mut("Vertex Data") {
        for vertex in vertices {
            let NifValue::Struct(fields) = vertex else { unreachable!() };
            fields.insert("Bone Weights".to_string(), NifValue::Array(vec![NifValue::Float(1.0), NifValue::Float(0.0), NifValue::Float(0.0), NifValue::Float(0.0)]));
            fields.insert("Bone Indices".to_string(), NifValue::Array(vec![NifValue::UInt(0); 4]));
        }
    }
    let skinned = load(&to_bytes(&mut nif).unwrap()).unwrap();
    assert!(skinned.blocks.iter().any(|b| b.type_name == "BSSkin::Instance"));
    let s = &skinned.blocks[shape];
    eprintln!("DEBUG desc {:?} size {:?} v0 {:?}", s.get_field("Vertex Desc"), s.get_field("Data Size"), s.vertex_data().first());

    let spec = Spec::parse(FUSED_SPEC).unwrap();
    let (rigid, plain) = (cut(&to_bytes(&mut skinned.clone()).unwrap(), &[], &spec).unwrap(), cut(&fused_model(), &[], &spec).unwrap());
    assert_eq!(rigid.parts, plain.parts);
    let nif = load(&rigid.bytes).unwrap();
    assert!(!nif.blocks.iter().any(|b| b.type_name.starts_with("BSSkin")));
    for block in nif.blocks.iter().filter(|b| b.type_name == "BSTriShape") {
        assert_eq!(block.get_field("Skin"), Some(&NifValue::Ref(-1)), "{}", name(block));
        assert_eq!(block.get_field("Vertex Desc").map_or(0, NifValue::as_i64) >> 44 & 0x40, 0, "{}", name(block));
    }
    let body = |nif: &NifFile| positions(&nif.blocks[name_ids(nif)["Body"]].vertex_data(), "Body").unwrap();
    assert_eq!(body(&nif), body(&load(&plain.bytes).unwrap()));
}

/// A lent part: another copy's seat cube (centre (-10, 0, 45), half 3), turned, doubled and lifted 100, then turned with the
/// model, is a cube about (20, 0, 190), half 6. `take` is in the lender's frame under a translated collision node too.
#[test]
fn an_extra_lends_the_part_inside_take_turned_scaled_and_moved() {
    let mut lender = load(&fused_model()).unwrap();
    let shape = children(&lender.blocks[0])[0] as usize;
    lender.blocks[shape].set_field("Name", NifValue::String("Lent".to_string()));
    let lender = to_bytes(&mut lender).unwrap();
    let spec = Spec::parse(&FUSED_SPEC.replacen(
        "\"yaw\": 90,",
        r#""yaw": 90, "extra": [{"source": "meshes/Test/Lender.nif", "take": [[-14, -6, -4, 4, 41, 49]], "yaw": 90, "scale": 2, "at": [0, 0, 100]}],"#,
        1,
    ))
    .unwrap();
    for lender in [under_collision_node(&lender, [10.0, -4.0, 5.0]), lender] {
        let cut = cut(&fused_model(), &[lender], &spec).unwrap();
        let nif = load(&cut.bytes).unwrap();
        let lent = positions(&nif.blocks[name_ids(&nif)["Lent"]].vertex_data(), "Lent").unwrap();
        assert_eq!(lent.len(), 8, "only the seat cube comes: {lent:?}");
        for p in lent {
            assert!([(p[0] - 20.0).abs(), p[1].abs(), (p[2] - 190.0).abs()].iter().all(|d| (d - 6.0).abs() < 0.05), "{p:?}");
        }
    }
}

#[test]
fn roll_levels_the_source_and_leaves_the_extras() {
    let spec = Spec::parse(
        r#"{"source": "a", "output": "b", "extra": ["meshes/Test/Seat.nif"], "roll": 90, "yaw": 90, "hull": ["Body"]}"#,
    )
    .unwrap();
    let seat = model(&[("Seat", &[([0.0, 0.0, 50.0], [2.0, 4.0, 8.0])])]);
    let nif = load(&cut(&model(&[("Body", &FUSED[..1])]), &[seat], &spec).unwrap().bytes).unwrap();
    for (name, centre, half) in [("Body", [30.0, 0.0, 0.0], [10.0, 40.0, 20.0]), ("Seat", [0.0, 0.0, 50.0], [4.0, 2.0, 8.0])] {
        for p in positions(&nif.blocks[name_ids(&nif)[name]].vertex_data(), name).unwrap() {
            assert!((0..3).all(|k| ((p[k] - centre[k]).abs() - half[k]).abs() < 0.05), "{name}: {p:?}");
        }
    }
}

/// The controller manager targets the shapes and keeps the bake from turning them; without it the model cuts the same.
#[test]
fn removing_a_controller_keeps_the_shapes_it_targets() {
    let mut nif = load(&fused_model()).unwrap();
    let shape = children(&nif.blocks[0])[0] as usize;
    let node = nif.add_block("NiNode", Some(IndexMap::from([("Name".to_string(), NifValue::String("Hull".to_string()))])));
    set_children(&mut nif.blocks[node], vec![shape as i32]);
    let targets = nif.add_block(
        "NiMultiTargetTransformController",
        Some(IndexMap::from([
            ("Target".to_string(), NifValue::Ref(0)),
            ("Num Extra Targets".to_string(), NifValue::UInt(1)),
            ("Extra Targets".to_string(), NifValue::Array(vec![NifValue::Ref(shape as i32)])),
        ])),
    );
    let manager = nif.add_block(
        "NiControllerManager",
        Some(IndexMap::from([("Next Controller".to_string(), NifValue::Ref(targets as i32)), ("Target".to_string(), NifValue::Ref(0))])),
    );
    nif.blocks[0].set_field("Controller", NifValue::Ref(manager as i32));
    set_children(&mut nif.blocks[0], vec![node as i32]);
    let tree = tree(&nif);
    assert!(tree.children[targets].contains(&shape), "the manager's tree lists the shape first");

    let spec = Spec::parse(&FUSED_SPEC.replacen("\"yaw\": 90,", r#""yaw": 90, "remove": ["NiControllerManager"],"#, 1)).unwrap();
    let cut = cut(&to_bytes(&mut nif).unwrap(), &[], &spec).unwrap();
    assert_eq!(cut.parts, [("WheelF".to_string(), 12), ("WheelR".to_string(), 12), ("Seat".to_string(), 12)]);
    let nif = load(&cut.bytes).unwrap();
    assert!(!nif.blocks.iter().any(|b| b.type_name.contains("Controller")));
    let body = positions(&nif.blocks[name_ids(&nif)["Body"]].vertex_data(), "Body").unwrap();
    assert!(body.iter().all(|p| p[0].abs() == 20.0 && p[1].abs() == 40.0), "turned: {body:?}");
}

#[test]
fn a_copy_from_another_shape_replaces_the_wheels_own_mesh() {
    let spec = Spec::parse(&FUSED_SPEC.replacen(
        r#""wheels": {"#,
        r#""wheel_copies": {"WheelM": "WheelR"}, "wheels": {"WheelM": [0.0, 0.0, 10.0], "#,
        1,
    ))
    .unwrap();
    let source = model(&[("Body", &FUSED), ("Rims", &[([0.0, 0.0, 10.0], [2.0, 2.0, 2.0])])]);
    let cut = cut(&source, &[], &spec).unwrap();
    assert!(cut.parts.contains(&("WheelM".to_string(), 12)), "{:?}", cut.parts);
    let nif = load(&cut.bytes).unwrap();
    let ids = name_ids(&nif);
    assert!(!ids.contains_key("Rims"), "the bare rim's shape is left empty and goes");
    let shown = ids.iter().find(|(name, _)| name.starts_with("WheelM:")).map(|(_, &id)| id).expect("WheelM's shape");
    let vertices = positions(&nif.blocks[shown].vertex_data(), "WheelM").unwrap();
    assert!(vertices.iter().flatten().all(|v| (v.abs() - 5.0).abs() < 0.01), "{vertices:?}");
}

/// `x` puts the other side's tread on its own centre line.
#[test]
fn a_chain_lays_its_link_round_the_loop() {
    const PLATE: ([f32; 3], [f32; 3]) = ([125.0, -150.0, 2.0], [10.0, 5.0, 2.0]);
    const HORN: ([f32; 3], [f32; 3]) = ([125.0, -150.0, 6.0], [1.0, 1.0, 2.0]);
    let bytes = model(&[("Body", &[([0.0, 0.0, 60.0], [100.0, 200.0, 20.0])]), ("Tracks", &[PLATE, HORN])]);
    let spec = Spec::parse(
        r#"{"source": "a.nif", "output": "b.nif", "yaw": 0, "hull": ["Body"], "drop": [[110, 140, -160, -140, -1, 9]],
            "chains": {"ChainR": {"link": [110, 140, -160, -140, -1, 9], "pulleys": [[100, 20, 18], [-100, 20, 18, "TrackWheelR2"]], "count": 8},
                       "ChainL": {"link": [110, 140, -160, -140, -1, 9], "pulleys": [[100, 20, 18], [-100, 20, 18]], "count": 8, "x": -125, "hinged": true}}}"#,
    )
    .unwrap();
    let cut = cut(&bytes, &[], &spec).unwrap();
    assert_eq!(cut.parts, [("ChainR".to_string(), 24), ("ChainL".to_string(), 24)]);
    let nif = load(&cut.bytes).unwrap();
    let ids = name_ids(&nif);
    assert!(!ids.contains_key("Tracks"), "the dropped tread's emptied shape goes");
    let w = [[100.0, 20.0, 18.0], [-100.0, 20.0, 18.0]];
    let spacing = loop_length(&w) / 8.0;
    for k in 0..8 {
        let (y, z, angle) = loop_point(&w, k as f64 * spacing);
        let at = vec3(nif.blocks[ids[&format!("ChainR{k:02}")]].get_field("Translation")).unwrap();
        assert!((at[0] - 125.0).abs() < 0.01 && (at[1] - y).abs() < 0.01 && (at[2] - z).abs() < 0.01, "ChainR{k:02} at {at:?}, loop ({y}, {z})");
        // Read back as the m11.. fields: m23 is the matrix's row 3, column 2 (Matrix33[2][1]).
        let Some(NifValue::Struct(m)) = nif.blocks[ids[&format!("ChainR{k:02}")]].get_field("Rotation").cloned() else { panic!("no rotation") };
        let (sin, cos) = (value_f64(m.get("m23")).unwrap(), value_f64(m.get("m22")).unwrap());
        assert!((sin - angle.sin()).abs() < 1e-5 && (cos - angle.cos()).abs() < 1e-5, "ChainR{k:02}: {m:?}");
        let left = vec3(nif.blocks[ids[&format!("ChainL{k:02}")]].get_field("Translation")).unwrap();
        assert!((left[0] + 125.0).abs() < 0.01, "ChainL{k:02} at {left:?}");
    }
    let link = positions(&nif.blocks[ids["ChainR00:link"]].vertex_data(), "ChainR00:link").unwrap();
    assert_eq!(link.len(), 16);
    let middle = [0, 1, 2].map(|k| link.iter().map(|p| p[k]).sum::<f64>() / 16.0);
    assert!(middle.iter().all(|c| c.abs() < 0.01), "{middle:?}");
}

/// A cube plus the loose triangles (corners, normal Y and UV of all three), each with vertices of its own.
fn lit_model(loose: &[([[f32; 3]; 3], f32, [f64; 2])]) -> Vec<u8> {
    let mut nif = NifFile::new("fo4");
    let shader = nif.add_block("BSLightingShaderProperty", None);
    let mut fields = shape_fields("Body", &[([0.0, 0.0, 30.0], [40.0, 20.0, 10.0])]);
    fields.insert("Shader Property".to_string(), NifValue::Ref(shader as i32));
    let Some(NifValue::Array(vertices)) = fields.get_mut("Vertex Data") else { panic!("no vertices") };
    let first = vertices.len();
    for (corners, normal_y, [u, v]) in loose {
        for &corner in corners {
            let NifValue::Struct(mut vertex) = vertex(corner) else { unreachable!() };
            vertex.insert("Normal".to_string(), NifValue::Vec3([0.0, *normal_y, 0.0]));
            vertex.insert("UV".to_string(), NifValue::Struct(IndexMap::from([("u".to_string(), NifValue::Float(*u)), ("v".to_string(), NifValue::Float(*v))])));
            vertices.push(NifValue::Struct(vertex));
        }
    }
    let total = vertices.len() as u64;
    fields.insert("Num Vertices".to_string(), NifValue::UInt(total));
    let Some(NifValue::Array(faces)) = fields.get_mut("Triangles") else { panic!("no triangles") };
    for k in 0..loose.len() {
        let corner = |n: usize| NifValue::UInt((first + 3 * k + n) as u64);
        faces.push(NifValue::Struct(IndexMap::from([("v1".to_string(), corner(0)), ("v2".to_string(), corner(1)), ("v3".to_string(), corner(2))])));
    }
    let total = faces.len() as u64;
    fields.insert("Num Triangles".to_string(), NifValue::UInt(total));
    let body = nif.add_block("BSTriShape", Some(fields));
    let bsx = nif.add_block(
        "BSXFlags",
        Some(IndexMap::from([("Name".to_string(), NifValue::String("BSX".to_string())), ("Integer Data".to_string(), NifValue::UInt(642))])),
    );
    let root = &mut nif.blocks[0];
    root.set_field("Num Extra Data List", NifValue::UInt(1));
    root.set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(bsx as i32)]));
    set_children(root, vec![body as i32]);
    nif.to_bytes().unwrap()
}

const BRAKE_SPEC: &str = r#"{
    "source": "meshes/Test/Lit.nif", "output": "meshes/Test/Cut.nif", "yaw": 0, "hull": ["Body"], "hull_after_cut": true,
    "brake_lenses": [
        {"box": [-10, 10, -30, -18, 25, 35], "uv": [0.5, 0.8, 0.4, 0.5]},
        {"box": [20, 40, -30, -18, 25, 35], "uv": [0.1, 0.2, 0.1, 0.2]}
    ]}"#;

#[test]
fn brake_lenses_take_the_rear_facing_triangles_inside_a_box_and_its_uv_rectangle() {
    let tri = |x: f32, normal_y: f32, uv: [f64; 2]| ([[x - 2.0, -25.0, 30.0], [x + 2.0, -25.0, 30.0], [x, -25.0, 34.0]], normal_y, uv);
    let loose = [
        tri(0.0, -1.0, [0.6, 0.45]),   // in: lamp 1
        tri(0.0, 1.0, [0.6, 0.45]),    // out: faces front
        tri(0.0, -0.2, [0.6, 0.45]),   // out: faces back too little
        tri(12.0, -1.0, [0.6, 0.45]),  // out: a corner past lamp 1's box, short of lamp 2's
        tri(0.0, -1.0, [0.1, 0.45]),   // out: UV outside lamp 1's rectangle
        tri(30.0, -1.0, [0.15, 0.15]), // in: lamp 2
        tri(30.0, -1.0, [0.6, 0.45]),  // out: lamp 2's box, lamp 1's UV
        tri(0.0, -0.5, [0.55, 0.41]),  // in: lamp 1
    ];
    let spec = Spec::parse(BRAKE_SPEC).unwrap();
    assert_eq!(spec.node_names(), [BRAKE_LENS]);
    let cut = cut(&lit_model(&loose), &[], &spec).unwrap();
    assert_eq!(cut.parts, [(BRAKE_LENS.to_string(), 3)]);

    let nif = load(&cut.bytes).unwrap();
    let ids = name_ids(&nif);
    let glass = &nif.blocks[ids[&format!("{BRAKE_LENS}:0")]];
    assert_eq!(children(&nif.blocks[ids[BRAKE_LENS]]), [ids[&format!("{BRAKE_LENS}:0")] as i32]);
    let mut texels: Vec<(i64, i64)> = glass.vertex_data().iter().map(|v| uv(v).map(|c| (c * 100.0).round() as i64)).map(|[u, v]| (u, v)).collect();
    texels.sort();
    texels.dedup();
    assert_eq!((glass.vertex_data().len(), triangles(glass).len(), texels), (9, 3, vec![(15, 15), (55, 41), (60, 45)]));
    assert_eq!(triangles(&nif.blocks[ids["Body"]]).len(), 17);
}

#[test]
fn a_lens_on_a_turned_part_is_found_where_the_part_turns_back_to() {
    let lamp = [[-8.0, 10.0, 38.0], [-8.0, 10.0, 42.0], [-12.0, 10.0, 40.0]]; // turned back: (-2, 10, 48), (2, 10, 48), (0, 10, 52)
    let bracket = [[-10.0, 6.0, 36.0], [-10.0, 8.0, 36.0], [-10.0, 7.0, 38.0]];
    let spec = Spec::parse(
        r#"{"source": "meshes/Test/Lit.nif", "output": "meshes/Test/Cut.nif", "yaw": 0, "hull": ["Body"], "hull_after_cut": true,
            "boxes": {"Fork": {"centre": [0, 0, 40], "boxes": [[-15, -5, 5, 15, 35, 45]]}},
            "turns": {"Fork": {"axis": [0, 1, 0], "deg": 90}}, "parents": {"B21Veh_Lens": "Fork"},
            "lenses": {"radius": 3, "at": [[0, 10, 50]]}}"#,
    )
    .unwrap();
    let cut = cut(&lit_model(&[(lamp, 1.0, [0.0; 2]), (bracket, 0.0, [0.0; 2])]), &[], &spec).unwrap();
    assert_eq!(cut.parts, [("Fork".to_string(), 1), (LENS.to_string(), 1)]);

    let nif = load(&cut.bytes).unwrap();
    let ids = name_ids(&nif);
    assert_eq!(vec3(nif.blocks[ids[LENS]].get_field("Translation")), Some([0.0, 10.0, 10.0]));
    assert!(children(&nif.blocks[ids["Fork"]]).contains(&(ids[LENS] as i32)));
    let glass = positions(&nif.blocks[ids[&format!("{LENS}:1")]].vertex_data(), LENS).unwrap();
    let mut corners: Vec<[i64; 3]> = glass.iter().map(|p| p.map(|c| c.round() as i64)).collect();
    corners.sort();
    assert_eq!(corners, [[-2, 0, -2], [0, 0, 2], [2, 0, -2]]);
}

fn face_normal(vertices: &[NifValue], [a, b, c]: [usize; 3]) -> [f64; 3] {
    let [a, b, c] = [a, b, c].map(|i| position(&vertices[i]).unwrap());
    let (u, v) = ([0, 1, 2].map(|k| b[k] - a[k]), [0, 1, 2].map(|k| c[k] - a[k]));
    [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]]
}

fn faces_away(vertices: &[NifValue], face: [usize; 3], centre: [f64; 3]) -> bool {
    let n = face_normal(vertices, face);
    let middle = [0, 1, 2].map(|k| face.iter().map(|&i| position(&vertices[i]).unwrap()[k]).sum::<f64>() / 3.0 - centre[k]);
    n[0] * middle[0] + n[1] * middle[1] + n[2] * middle[2] > 0.0
}

#[test]
fn mirror_rebuilds_the_wrecked_side_from_the_intact_one() {
    // About x = 0: the wrecked +X wing (lower and shorter) goes and the -X wing is copied across; a bar across the plane
    // keeps its -X half and gets that half's reflection.
    let (mut points, mut faces) = (Vec::new(), Vec::new());
    for (centre, half) in [
        ([0.0, 0.0, 10.0], [8.0, 20.0, 8.0]),
        ([-40.0, 0.0, 40.0], [20.0, 5.0, 2.0]),
        ([35.0, 0.0, 30.0], [15.0, 5.0, 2.0]),
        ([0.0, 0.0, 50.0], [30.0, 1.0, 1.0]),
    ] {
        let (p, f) = cube(centre, half, points.len());
        points.extend(p);
        faces.extend(f);
    }
    let mut vertices: Vec<NifValue> = points.iter().map(|&p| vertex(p)).collect();
    let body = faces[..12].to_vec();
    let away = faces_away(&vertices, faces[12], [-40.0, 0.0, 40.0]);

    let kept = mirrored(&mut vertices, &faces, [0.0, 0.0, 0.0], &[[2.0, 100.0, -10.0, 10.0, 20.0, 60.0]]);
    assert_eq!(&kept[..12], &body[..], "the body is not in the boxes");
    let used: Vec<[f64; 3]> = kept.iter().flatten().map(|&i| position(&vertices[i]).unwrap()).collect();
    assert!(!used.iter().any(|p| p[0] > 2.0 && p[2] < 35.0 && p[2] > 20.0), "the wrecked wing is gone");
    let has = |q: [f64; 3]| used.iter().any(|p| (0..3).all(|k| (p[k] - q[k]).abs() < 1e-4));
    for p in used.iter().filter(|p| p[2] > 20.0) {
        assert!(has([-p[0], p[1], p[2]]), "{p:?} has no reflection");
    }
    assert!(has([60.0, 5.0, 42.0]) && has([30.0, -1.0, 51.0]), "the wing and the bar reach across");
    let copy: Vec<[usize; 3]> = kept
        .iter()
        .copied()
        .filter(|f| f.iter().all(|&i| position(&vertices[i]).is_some_and(|p| p[0] > 19.0 && p[2] < 45.0)))
        .collect();
    assert_eq!(copy.len(), 12);
    assert!(copy.iter().all(|&f| faces_away(&vertices, f, [40.0, 0.0, 40.0]) == away));
}

#[test]
fn round_turns_a_flat_tyres_upper_half_into_its_lower() {
    // A 16-sided band about an X axle through (0, 0, 10), bottom squashed flat; a rim inside it and a fork outside the cylinder stay.
    let ring = |k: usize, x: f32| {
        let (s, c) = (k as f32 * std::f32::consts::PI / 8.0).sin_cos();
        let s = if k % 8 == 0 { 0.0 } else { s };
        [x, 10.0 * c, 10.0 + (10.0 * s).max(-5.0)]
    };
    let mut points: Vec<[f32; 3]> = (0..16).flat_map(|k| [ring(k, -2.0), ring(k, 2.0)]).collect();
    let mut faces: Vec<[usize; 3]> = (0..16)
        .flat_map(|k| {
            let (a, c) = (2 * k, 2 * ((k + 1) % 16));
            [[a, c, c + 1], [a, c + 1, a + 1]]
        })
        .collect();
    for (centre, half) in [([0.0, 0.0, 10.0], [1.0, 3.0, 3.0]), ([5.0, 0.0, 20.0], [1.0, 1.0, 10.0])] {
        let (p, f) = cube(centre, half, points.len());
        points.extend(p);
        faces.extend(f);
    }
    let mut vertices: Vec<NifValue> = points.iter().map(|&p| vertex(p)).collect();
    let axle = [0.0, 0.0, 10.0];
    let away = faces_away(&vertices, faces[0], axle);
    let others = faces[32..].to_vec();

    let round = Round { at: axle, axis: None, radius: 11.0, width: 6.0 };
    let kept = rounded(&mut vertices, &faces, &round);
    for face in &others {
        assert!(kept.contains(face), "{face:?} moved");
    }
    let band: Vec<[usize; 3]> = kept.iter().copied().filter(|f| !others.contains(f)).collect();
    assert_eq!(band.len(), 32, "the upper 8 segments and their turned copy");
    for &i in band.iter().flatten() {
        let p = position(&vertices[i]).unwrap();
        assert!(((p[1]).hypot(p[2] - 10.0) - 10.0).abs() < 1e-4, "{p:?} is off the round");
    }
    let lowest = band.iter().flatten().map(|&i| position(&vertices[i]).unwrap()[2]).fold(f64::INFINITY, f64::min);
    assert!(lowest.abs() < 1e-4, "the tyre reaches the hub's height below it: {lowest}");
    for &face in &band {
        let middle = [0, 1, 2].map(|k| face.iter().map(|&i| position(&vertices[i]).unwrap()[k]).sum::<f64>() / 3.0);
        assert_eq!(faces_away(&vertices, face, [middle[0], 0.0, 10.0]), away, "{face:?}");
    }
}

#[test]
fn round_carries_a_tyre_stopping_short_of_the_axle_on_to_it() {
    let step = std::f32::consts::TAU / 22.0;
    let ring = |k: usize, x: f32| {
        let (s, c) = (k as f32 * step).sin_cos();
        vertex([x, 10.0 * c, 10.0 + 10.0 * s])
    };
    let mut vertices: Vec<NifValue> = (10..=21).flat_map(|k| [ring(k, -2.0), ring(k, 2.0)]).collect();
    let faces: Vec<[usize; 3]> = (0..11).flat_map(|k| [[2 * k, 2 * k + 2, 2 * k + 3], [2 * k, 2 * k + 3, 2 * k + 1]]).collect();
    let kept = rounded(&mut vertices, &faces, &Round { at: [0.0, 0.0, 10.0], axis: None, radius: 11.0, width: 6.0 });
    let points: Vec<[f64; 3]> = kept.iter().flatten().map(|&i| position(&vertices[i]).unwrap()).collect();
    assert!(points.iter().all(|p| (p[1].hypot(p[2] - 10.0) - 10.0).abs() < 1e-3), "{points:?}");
    let angle = |i: usize| {
        let p = position(&vertices[i]).unwrap();
        (p[2] - 10.0).atan2(p[1]).to_degrees()
    };
    for band in 0..22 {
        let middle = (f64::from(band) + 0.5) * 360.0 / 22.0;
        let covered = kept.iter().any(|face| {
            let off = face.map(|i| (angle(i) - middle + 540.0).rem_euclid(360.0) - 180.0);
            off.iter().any(|&d| d <= 0.0) && off.iter().any(|&d| d >= 0.0) && off.iter().all(|d| d.abs() < 30.0)
        });
        assert!(covered, "band {band} ({middle} degrees) is open");
    }
}

#[test]
fn clip_cuts_each_edge_once_and_blends_its_attributes() {
    let with_uv = |p: [f32; 3], u: f64, v: f64| {
        let mut vertex = vertex(p);
        if let NifValue::Struct(fields) = &mut vertex {
            fields.insert("UV".to_string(), NifValue::Struct(IndexMap::from([("u".to_string(), NifValue::Float(u)), ("v".to_string(), NifValue::Float(v))])));
        }
        vertex
    };
    let mut vertices =
        vec![with_uv([-1.0, 0.0, 0.0], 0.0, 0.0), with_uv([1.0, 0.0, 0.0], 1.0, 0.0), with_uv([-1.0, 1.0, 0.0], 0.0, 1.0), with_uv([1.0, 1.0, 0.0], 1.0, 1.0)];
    let kept = clip(&mut vertices, &[[0, 1, 2], [1, 3, 2]], |p| p[0]);
    assert_eq!(vertices.len(), 7, "three edges cross, the shared one once");
    assert_eq!(kept.len(), 3);
    assert!(kept.iter().flatten().all(|&i| position(&vertices[i]).unwrap()[0] <= 1e-9));
    let NifValue::Struct(middle) = &vertices[5] else { panic!() };
    assert_eq!(position(&vertices[5]), Some([0.0, 0.5, 0.0]));
    assert_eq!(middle.get("UV").and_then(|uv| match uv {
        NifValue::Struct(f) => Some((value_f64(f.get("u"))?, value_f64(f.get("v"))?)),
        _ => None,
    }), Some((0.5, 0.5)));
}

fn physics_blob(block: &NifBlock) -> Vec<u8> {
    match block.get_field("Binary Data") {
        Some(NifValue::Struct(binary)) => match binary.get("Data") {
            Some(NifValue::Bytes(bytes)) => bytes.clone(),
            Some(NifValue::Array(items)) => items.iter().map(|v| v.as_i64() as u8).collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn shape_counts(nif: &NifFile) -> Vec<(String, usize, usize)> {
    tree(nif)
        .order
        .into_iter()
        .map(|id| &nif.blocks[id])
        .filter(|block| block.type_name.ends_with("TriShape"))
        .map(|block| (name(block).to_string(), block.vertex_data().len(), triangles(block).len()))
        .collect()
}

#[test]
fn a_cut_flap_and_the_wing_it_leaves_are_both_closed() {
    // The negative half size turns the cube's faces outward.
    let wing = model(&[("Wing", &[([50.0, 0.0, 0.0], [-40.0, 20.0, 4.0])])]);
    let spec: Surfaces = serde_json::from_str(
        r#"{"surfaces": {"FlapR": {"hinge": [[20, -10, 0], [80, -10, 0]], "boxes": [[20, 80, -30, 0, -10, 10]], "cut": true}}}"#,
    )
    .unwrap();
    let nif = load(&add_surfaces(&wing, &spec).unwrap().bytes).unwrap();
    let volume = |name: &str| {
        let block = &nif.blocks[name_ids(&nif)[name]];
        let points = positions(&block.vertex_data(), name).unwrap();
        triangles(block)
            .iter()
            .map(|f| {
                let [a, b, c] = f.map(|i| points[i]);
                (a[0] * (b[1] * c[2] - b[2] * c[1]) + a[1] * (b[2] * c[0] - b[0] * c[2]) + a[2] * (b[0] * c[1] - b[1] * c[0])) / 6.0
            })
            .sum::<f64>()
    };
    let (flap, rest) = (volume("FlapR:0"), volume("Wing"));
    assert!((flap - 4800.0).abs() < 1.0, "flap {flap}");
    assert!((rest - 20800.0).abs() < 1.0, "wing {rest}");
}

fn shown_points(bytes: &[u8]) -> Vec<(String, Vec<[f64; 3]>)> {
    let mut nif = load(bytes).unwrap();
    crate::processors::apply_transforms(&mut nif, &json!({"apply_animated": true, "apply_collision": true, "apply_controller_manager": true}));
    tree(&nif)
        .order
        .into_iter()
        .filter(|&id| nif.blocks[id].type_name.ends_with("TriShape"))
        .map(|id| (name(&nif.blocks[id]).to_string(), positions(&nif.blocks[id].vertex_data(), "").unwrap()))
        .collect()
}

fn lowest_point(bytes: &[u8]) -> f64 {
    shown_points(bytes).iter().flat_map(|(_, points)| points.iter().map(|p| p[2])).fold(f64::INFINITY, f64::min)
}

/// The root's one child is the turn node and carries the collision; the plugin keyframes a root's collision as the chassis.
fn assert_hung(nif: &NifFile) -> usize {
    let ids = name_ids(nif);
    let turn = ids[WRECK_TURN];
    assert_eq!(children(&nif.blocks[0]), [turn as i32]);
    assert_eq!(nif.blocks[0].get_field("Collision Object").map(NifValue::as_i64), Some(-1));
    let collision = nif.blocks[turn].get_field("Collision Object").map(NifValue::as_i64).unwrap();
    assert!(collision >= 0 && nif.blocks[collision as usize].type_name.ends_with("CollisionObject"));
    assert_eq!(nif.blocks[collision as usize].get_field("Target").map(NifValue::as_i64), Some(turn as i64));
    assert_ne!(nif.blocks[ids["BSX"]].get_field("Integer Data").map_or(0, NifValue::as_i64) & 8, 0, "BSX Complex");
    turn
}

#[test]
fn a_hulk_hangs_turned_under_one_node_and_rests_where_the_vehicle_stood() {
    let mut hulk = load(&model(&[("Hulk", &[([20.0, 0.0, 30.0], [10.0, 5.0, 5.0])])])).unwrap();
    assert!(generate_collision(&mut hulk, 0, &CollisionParams::default()).success);
    let hulk = to_bytes(&mut hulk).unwrap();
    let spec = Spec::parse(&FUSED_SPEC.replacen('{', r#"{"wreck": {"output": "meshes/Test/Wreck.nif", "source": "meshes/Test/Hulk.nif"},"#, 1)).unwrap();
    let drivable = cut(&fused_model(), &[], &spec).unwrap().bytes;
    assert_eq!(lowest_point(&drivable), 5.0);

    let wrecked = wreck(&drivable, Some(&hulk), &spec).unwrap();
    assert_hung(&load(&wrecked).unwrap());
    let points: Vec<[f64; 3]> = shown_points(&wrecked).into_iter().flat_map(|(_, p)| p).collect();
    assert!(points.iter().all(|p| p[0].abs() <= 5.01 && (9.99..=30.01).contains(&p[1])), "{points:?}");
    assert!((lowest_point(&wrecked) - 5.0).abs() < 0.01);
    let raised = Spec::parse(&FUSED_SPEC.replacen('{', r#"{"wreck": {"output": "w.nif", "source": "h.nif", "raise": 2},"#, 1)).unwrap();
    assert!((lowest_point(&wreck(&drivable, Some(&hulk), &raised).unwrap()) - 27.0).abs() < 0.01);
    assert!(wreck(&drivable, None, &spec).unwrap_err().contains("meshes/Test/Hulk.nif"));
}

fn car_model() -> Vec<u8> {
    let body: &[([f32; 3], [f32; 3])] = &[([0.0, 0.0, 30.0], [20.0, 50.0, 12.0])];
    let wheels: Vec<([f32; 3], [f32; 3])> = [[-25.0, 35.0], [25.0, 35.0], [-25.0, -35.0], [25.0, -35.0]].iter().map(|&[x, y]| ([x, y, 10.0], [4.0, 9.0, 9.0])).collect();
    let mut nif = load(&model(&[("Body", body), ("Tyres", &wheels), ("Glass", &[([0.0, 10.0, 45.0], [15.0, 2.0, 3.0])])])).unwrap();
    let ids = name_ids(&nif);
    let lit = nif.add_block("BSLightingShaderProperty", Some(IndexMap::from([("Name".to_string(), NifValue::String("Materials\\Test\\Body.bgsm".to_string()))])));
    let glass = nif.add_block("BSEffectShaderProperty", Some(IndexMap::from([("Name".to_string(), NifValue::String("Materials\\Test\\Glass.bgem".to_string()))])));
    nif.blocks[ids["Body"]].set_field("Shader Property", NifValue::Ref(lit as i32));
    nif.blocks[ids["Glass"]].set_field("Shader Property", NifValue::Ref(glass as i32));
    to_bytes(&mut nif).unwrap()
}

const CAR_SPEC: &str = r#"{
    "source": "meshes/Test/Car.nif", "output": "meshes/Test/Car01.nif", "yaw": 0, "hull": ["Body"],
    "wheels": {"WheelFL": [-25, 35, 10], "WheelFR": [25, 35, 10], "WheelRL": [-25, -35, 10], "WheelRR": [25, -35, 10]},
    "wheel_radius": 10, "wheel_width": 8, "split": ["WheelFL", "WheelFR", "WheelRL", "WheelRR"],
    "wreck": {"output": "meshes/Test/Wrecks/Car01.nif"}
}"#;

#[test]
fn a_made_wreck_loses_its_glass_and_a_wheel_and_rests_charred_on_the_ground() {
    let spec = Spec::parse(CAR_SPEC).unwrap();
    let drivable = cut(&car_model(), &[], &spec).unwrap().bytes;
    assert!((lowest_point(&drivable) - 1.0).abs() < 0.01);

    let wrecked = wreck(&drivable, None, &spec).unwrap();
    assert_eq!(wrecked, wreck(&drivable, None, &spec).unwrap(), "the same vehicle wrecks the same every run");
    let nif = load(&wrecked).unwrap();
    let turn = assert_hung(&nif);
    assert!(nif.blocks.iter().all(|b| b.type_name != "BSEffectShaderProperty"), "the glass is gone");
    let shapes = shown_points(&wrecked);
    let wheels = shapes.iter().filter(|(name, _)| name.starts_with("Wheel")).count();
    assert_eq!((shapes.len(), wheels), (4, 3), "{:?}", shapes.iter().map(|(n, _)| n).collect::<Vec<_>>());
    let mut held = children(&nif.blocks[turn]);
    held.sort_unstable();
    let of_type = |kind: &str| nif.blocks.iter().enumerate().filter(|(_, b)| b.type_name == kind).map(|(id, _)| id as i32).collect::<Vec<_>>();
    assert_eq!(held, of_type("BSTriShape"));
    assert_eq!(of_type("NiNode"), [turn as i32], "the part nodes are gone");
    assert!(of_type("bhkNPCollisionObject").len() == 1 && of_type("bhkPhysicsSystem").len() == 1);
    assert!((lowest_point(&wrecked) - 1.0).abs() < 0.05, "{}", lowest_point(&wrecked));

    for block in nif.blocks.iter().filter(|b| b.type_name == "BSTriShape") {
        assert_ne!(block.get_field("Vertex Desc").map_or(0, NifValue::as_i64) as u64 >> 44 & 0x20, 0, "{}: no colour", name(block));
        for vertex in block.vertex_data().iter() {
            let NifValue::Struct(fields) = vertex else { panic!() };
            let Some(NifValue::Struct(colour)) = fields.get("Vertex Colors") else { panic!("{}: a vertex without colour", name(block)) };
            let [r, g, b] = ["r", "g", "b"].map(|k| colour.get(k).map_or(255, NifValue::as_i64));
            assert!(r <= 145 && r >= g && g >= b, "{}: not burnt, {r} {g} {b}", name(block));
        }
    }
    let lit = nif.blocks.iter().find(|b| b.type_name == "BSLightingShaderProperty").unwrap();
    assert_ne!(lit.get_field("Shader Flags 2").map_or(0, NifValue::as_i64) & 0x20, 0, "Vertex_Colors");
    let body = |shapes: &[(String, Vec<[f64; 3]>)]| shapes.iter().find(|(name, _)| name == "Body").unwrap().1.clone();
    let (before, after) = (body(&shown_points(&drivable)), body(&shapes));
    let pairs = (0..after.len()).flat_map(|i| (0..after.len()).map(move |j| (i, j)));
    let warped = pairs.map(|(i, j)| (dist(after[i], after[j]) - dist(before[i], before[j])).abs()).fold(0.0, f64::max);
    assert!(warped > 1.0, "the body only moved as one piece: {warped}");
}

#[test]
fn a_two_wheeler_lies_down_a_boat_lists_and_a_hover_car_rests() {
    let bike = Spec::parse(r#"{"source": "b.nif", "output": "meshes/Test/Bike01.nif", "yaw": 0, "hull": ["Body"],
        "wheels": {"WheelF": [0, 35, 10], "WheelR": [0, -35, 10]}, "wheel_radius": 10, "wheel_width": 8, "split": ["WheelF", "WheelR"],
        "wreck": {"output": "meshes/Test/Wrecks/Bike01.nif"}}"#)
    .unwrap();
    let frame: &[([f32; 3], [f32; 3])] = &[([0.0, 0.0, 30.0], [4.0, 40.0, 15.0])];
    let wheels: &[([f32; 3], [f32; 3])] = &[([0.0, 35.0, 10.0], [3.0, 9.0, 9.0]), ([0.0, -35.0, 10.0], [3.0, 9.0, 9.0])];
    let drivable = cut(&model(&[("Body", frame), ("Wheels", wheels)]), &[], &bike).unwrap().bytes;
    let laid = shown_points(&wreck(&drivable, None, &bike).unwrap());
    let heights: Vec<f64> = laid.iter().flat_map(|(_, p)| p.iter().map(|p| p[2])).collect();
    let tall = heights.iter().fold(f64::NEG_INFINITY, |a, &b| a.max(b)) - heights.iter().fold(f64::INFINITY, |a, &b| a.min(b));
    assert!(tall < 30.0, "it still stands {tall} tall");
    assert_eq!(laid.len(), 3, "a two-wheeler keeps both wheels");

    let boat = Spec::parse(r#"{"source": "b.nif", "output": "meshes/Test/Boat01.nif", "yaw": 0, "hull": ["Body"], "wreck": {"output": "meshes/Test/Wrecks/Boat01.nif"}}"#).unwrap();
    let drivable = cut(&model(&[("Body", &[([0.0, 0.0, 0.0], [20.0, 60.0, 10.0])])]), &[], &boat).unwrap().bytes;
    let heights: Vec<f64> = shown_points(&wreck(&drivable, None, &boat).unwrap()).into_iter().flat_map(|(_, p)| p.into_iter().map(|p| p[2])).collect();
    let (low, high) = heights.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), &z| (a.min(z), b.max(z)));
    assert!(high - low > 21.0 && (low + high) / 2.0 < -1.5, "not listing and lower: {low} to {high}");
    let hover = Spec::parse(&r#"{"source": "b.nif", "output": "meshes/Test/Boat01.nif", "yaw": 0, "hull": ["Body"], "wreck": {"output": "w.nif", "on_land": true}}"#).unwrap();
    assert!((lowest_point(&wreck(&drivable, None, &hover).unwrap()) + 10.0).abs() < 0.05, "a hover car rests on its own ground");
}

#[test]
fn a_half_takes_its_side_of_the_plane_cut_along_it() {
    let spec = Spec::parse(&FUSED_SPEC.replace(
        r#""wheel_radius""#,
        r#""halves": {"Door": {"centre": [-10, 0, 30], "planes": [[1, 0, 0, 0]], "within": [[-25, 25, -45, 45, 19, 41]]}}, "wheel_radius""#,
    ))
    .unwrap();
    let cut = cut(&fused_model(), &[], &spec).unwrap();
    let nif = load(&cut.bytes).unwrap();
    let ids = name_ids(&nif);
    let clone = nif.blocks.iter().find(|b| name(b).starts_with("Door:")).expect("a Door shape");
    let door = positions(&clone.vertex_data(), "Door").unwrap();
    assert!(door.iter().all(|p| p[0] - 10.0 <= 0.01), "{door:?}");
    assert!(door.iter().any(|p| (p[0] + 10.0).abs() < 0.01) && door.iter().any(|p| (p[0] - 10.0).abs() < 0.01), "{door:?}");
    let body = positions(&nif.blocks[ids["Body"]].vertex_data(), "Body").unwrap();
    assert!(body.iter().all(|p| p[0] >= -0.01), "{body:?}");
    assert!(cut.parts.iter().any(|(name, count)| name == "WheelF" && *count == 12), "the wheels stay whole: {:?}", cut.parts);
}

#[test]
fn a_sliced_wheel_is_cut_out_of_the_body_round_its_tyre() {
    let spec = |sliced: &str| {
        Spec::parse(&format!(
            r#"{{"source": "a.nif", "output": "b.nif", "yaw": 0, "hull": ["Body"], "hull_after_cut": true,
                "wheels": {{"WheelF": [0, 30, 10]}}, "wheel_sizes": {{"WheelF": [8, 10]}}, "sliced": {sliced}}}"#
        ))
        .unwrap()
    };
    let source = model(&[("Body", &[([0.0, 0.0, 10.0], [5.0, 40.0, 5.0])])]);
    let off_axis = |p: &[f64; 3]| (p[1] - 30.0).hypot(p[2] - 10.0);

    let sliced = cut(&source, &[], &spec(r#"["WheelF"]"#)).unwrap();
    let nif = load(&sliced.bytes).unwrap();
    let wheel = nif.blocks.iter().find(|b| name(b).starts_with("WheelF:")).expect("a WheelF shape");
    let wheel = positions(&wheel.vertex_data(), "WheelF").unwrap();
    let body = positions(&nif.blocks[name_ids(&nif)["Body"]].vertex_data(), "Body").unwrap();
    // The wheel's shape is in its node's frame, the node on the hub; the prism's corners reach 8.5 / cos 7.5 deg.
    assert!(wheel.iter().all(|p| p[1].hypot(p[2]) <= 8.6 && p[0].abs() <= 5.5), "{wheel:?}");
    assert!(wheel.iter().any(|p| p[1] > 8.4) && wheel.iter().any(|p| p[1] < -8.4), "it reaches the prism on both sides: {wheel:?}");
    assert!(body.iter().all(|p| off_axis(p) >= 8.4), "nothing of the tyre stays: {body:?}");
    assert!(body.iter().any(|p| p[1] < 0.0) && body.iter().any(|p| p[1] > 39.0), "the bar either side stays: {body:?}");

    assert!(cut(&source, &[], &spec("[]")).is_err_and(|e| e.contains("nothing to cut")), "unsliced, the fused piece stays whole");
    assert_eq!(Spec::parse(r#"{"source": "a", "output": "b", "yaw": 0, "hull": [], "sliced": ["Door"]}"#).map(|s| parts_of(&s).err()), Ok(Some("sliced `Door` is not a wheel".into())));
}

#[test]
fn picks_take_the_painted_triangles() {
    let spec = Spec::parse(FUSED_SPEC).unwrap();
    let before = preview(&fused_model(), &[], &spec).unwrap();
    let body = &before.shapes[0];
    let seat = before.parts.iter().position(|p| p == "Seat").unwrap();
    let painted: Vec<[f64; 3]> = (0..body.triangles.len())
        .filter(|&t| body.part[t] == Some(seat))
        .take(2)
        .map(|t| {
            let c = body.triangles[t].map(|i| body.positions[i]);
            [0, 1, 2].map(|k| (c[0][k] + c[1][k] + c[2][k]) / 3.0)
        })
        .collect();
    let picks = format!(r#""picks": {{"Cushion": {{"centre": [0, -10, 48], "points": {painted:?}}}}}, "wheel_radius""#);
    let spec = Spec::parse(&FUSED_SPEC.replace(r#""wheel_radius""#, &picks)).unwrap();
    let cut = cut(&fused_model(), &[], &spec).unwrap();
    assert_eq!(cut.parts, [("Cushion".to_string(), 2), ("WheelF".to_string(), 12), ("WheelR".to_string(), 12), ("Seat".to_string(), 10)]);
}

/// Two modules of a ship: a turned one joins the hull past half-float range with its gear on a node of its own, its decals left out.
#[test]
fn an_assembly_joins_turned_modules_and_hangs_their_parts() {
    let module = model(&[("Plate", &[([10.0, 0.0, 0.0], [1.0; 3])]), ("Leg", &[([0.0, 20.0, 0.0], [2.0; 3])]), ("Decal", &[([0.0; 3], [3.0; 3])])]);
    let spec = Spec::parse(
        r#"{"source": "meshes/Test/Hull.nif", "output": "meshes/Test/Ship.nif", "yaw": 0, "hull": [],
            "extra": [{"source": "meshes/Test/Module.nif", "at": [3000, 0, 0], "angle": [0, 0, 90], "parts": {"Gear1": ["leg"]}},
                      {"source": "meshes/Test/Module.nif", "at": [0, 500, 0], "parts": {"Gear2": [""]}}],
            "assembly": {"ratio": 0.9, "max_error": 0.001, "skip": ["decal"], "parts": {"Gear1": [3000, 0, 0], "Gear2": [0, 500, 0]}, "folded": {"Gear1": [0, 0.70710678, 0, 0.70710678]}, "hidden": ["Gear1"],
                         "hull": [[-50, 50, -20, 20, 0, 40], [2900, 3100, -50, 50, 0, 40]]},
            "nodes": {"Muzzle": {"at": [0, 60, 30]}}}"#,
    )
    .unwrap();
    let thinned = |module: &[u8]| thin(module, 0.9, 0.001).unwrap();
    let cut = cut(&thinned(&fused_model()), &[thinned(&module), thinned(&module)], &spec).unwrap();
    assert_eq!(cut.parts, [("Gear1".to_string(), 12), ("Gear2".to_string(), 24)], "a part that is a whole module leaves its decal out too");

    let nif = load(&cut.bytes).unwrap();
    let ids = name_ids(&nif);
    let shapes = nif.blocks.iter().filter(|b| b.type_name == "BSTriShape").count();
    assert_eq!(shapes, 3, "the hull and the plate are one shape, each gear its own");
    let body = positions(&nif.blocks[ids["Body:0"]].vertex_data(), "Body:0").unwrap();
    // A reference turned 90 degrees faces +X, so the plate at the module's +X lands at -Y.
    assert!(body.iter().any(|p| dist(*p, [3001.0, -9.0, 1.0]) < 0.01), "{body:?}");
    let gear = &nif.blocks[ids["Gear1"]];
    assert_eq!(vec3(gear.get_field("Translation")), Some([3000.0, 0.0, 0.0]));
    assert_eq!(gear.get_field("Flags").map_or(0, NifValue::as_i64) & 1, 1);
    let Some(NifValue::Struct(turn)) = gear.get_field("Rotation") else { panic!("no rotation") };
    assert!((value_f64(turn.get("m31")).unwrap() - 1.0).abs() < 1e-5, "turned about Y, up faces +X: {turn:?}");
    let leg = positions(&nif.blocks[children(gear)[0] as usize].vertex_data(), "leg").unwrap();
    assert!(leg.iter().all(|p| dist(*p, [20.0, 0.0, 0.0]) < 4.0), "{leg:?}");
    assert!(ids.contains_key("Muzzle"));
    assert_eq!(body_pieces(&nif, 0).1.len(), 2);
}

/// A controller manager keeps the bake off the nodes, so one that goes must go before the source is levelled.
#[test]
fn roll_carries_a_moved_node_whose_controller_goes() {
    let mut nif = load(&under_collision_node(&model(&[("Body", &FUSED[..1])]), [0.0, 0.0, 30.0])).unwrap();
    let manager = nif.add_block("NiControllerManager", Some(IndexMap::from([("Target".to_string(), NifValue::Ref(0))])));
    nif.blocks[0].set_field("Controller", NifValue::Ref(manager as i32));
    let source = to_bytes(&mut nif).unwrap();
    let spec = |remove: &str| Spec::parse(&format!(r#"{{"source": "a", "output": "b", "roll": 90, "yaw": 90, "remove": [{remove}], "hull": ["Body"]}}"#)).unwrap();
    let body = |source: &[u8], spec: &Spec| {
        let nif = load(&cut(source, &[], spec).unwrap().bytes).unwrap();
        positions(&nif.blocks[name_ids(&nif)["Body"]].vertex_data(), "Body").unwrap()
    };
    let plain = body(&model(&[("Body", &FUSED[..1])]), &spec(""));
    for (p, q) in body(&source, &spec(r#""NiControllerManager""#)).iter().zip(&plain) {
        assert!((0..3).all(|k| (p[k] - q[k]).abs() < 0.05), "{p:?} {q:?}");
    }
}

#[test]
fn drop_shapes_takes_whole_pieces_of_that_shape_only() {
    let boxes = [([0.0, 0.0, 50.0], [2.0, 2.0, 2.0]), ([0.0, 30.0, 50.0], [2.0, 2.0, 2.0])];
    let source = model(&[("Body", &boxes), ("Hose", &boxes)]);
    let spec = Spec::parse(r#"{"source": "a", "output": "b", "yaw": 0, "drop_shapes": {"Hose": [[-3, 3, -3, 28.5, 40, 60]]}, "hull": ["Body"]}"#).unwrap();
    let nif = load(&cut(&source, &[], &spec).unwrap().bytes).unwrap();
    let count = |name: &str| triangles(&nif.blocks[name_ids(&nif)[name]]).len();
    assert_eq!((count("Body"), count("Hose")), (24, 12));
}
