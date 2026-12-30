use indexmap::IndexMap;
use nif_core_native::convert_file::{ConvertFileOptions, convert_nif_file};
use nif_core_native::model::{NifFile, NifValue};

fn key(time: f64, value: f64, incoming: f64, outgoing: f64) -> NifValue {
    NifValue::Struct(IndexMap::from([
        ("Time".into(), NifValue::Float(time)),
        ("Value".into(), NifValue::Float(value)),
        ("Forward".into(), NifValue::Float(incoming)),
        ("Backward".into(), NifValue::Float(outgoing)),
    ]))
}

fn keys(nif: &NifFile, id: usize) -> &[NifValue] {
    let NifValue::Struct(data) = nif.blocks[id].get_field("Data").unwrap() else {
        panic!("key group");
    };
    let NifValue::Array(keys) = &data["Keys"] else {
        panic!("keys");
    };
    keys
}

fn curve_minimum(keys: &[NifValue]) -> f64 {
    keys.windows(2)
        .flat_map(|pair| {
            let field = |key: &NifValue, name: &str| {
                let NifValue::Struct(key) = key else {
                    panic!("key")
                };
                let NifValue::Float(value) = key[name] else {
                    panic!("float")
                };
                value
            };
            let p = field(&pair[0], "Value");
            let q = field(&pair[1], "Value");
            let outgoing = field(&pair[0], "Backward");
            let incoming = field(&pair[1], "Forward");
            (0..=1000).map(move |step| {
                let t = step as f64 / 1000.0;
                (((outgoing + incoming - 2.0 * (q - p)) * t + 3.0 * (q - p)
                    - 2.0 * outgoing
                    - incoming)
                    * t
                    + outgoing)
                    * t
                    + p
            })
        })
        .fold(f64::INFINITY, f64::min)
}

#[test]
fn fo76_light_dimmer_blackouts_do_not_become_negative_lights() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.nif");
    let output = temp.path().join("converted.nif");
    let mut nif = NifFile::new("fo76");
    let light = nif.add_block("NiPointLight", None);
    let controller = nif.add_block("NiLightDimmerController", None);
    let interpolator = nif.add_block("NiFloatInterpolator", None);
    let data = nif.add_block("NiFloatData", None);
    let unrelated = nif.add_block("NiFloatData", None);
    nif.blocks[0].set_field("Num Children", NifValue::UInt(1));
    nif.blocks[0].set_field(
        "Children",
        NifValue::Array(vec![NifValue::Ref(light as i32)]),
    );
    nif.blocks[light].set_field("Controller", NifValue::Ref(controller as i32));
    nif.blocks[controller].set_field("Target", NifValue::Ref(light as i32));
    nif.blocks[controller].set_field("Interpolator", NifValue::Ref(interpolator as i32));
    nif.blocks[interpolator].set_field("Data", NifValue::Ref(data as i32));
    let source_keys = vec![
        key(2.8333335, 0.0, -4.995, -205.1163),
        key(4.2333336, 0.0, 0.0, 0.0),
        key(4.5666666, 0.0, 0.0, 0.0),
        key(6.3666668, 0.0, 39.05357, 4.995),
        key(6.4333334, 4.995, 4.995, -4.995),
        key(6.4666667, 0.0, -4.995, -305.0795),
        key(8.5333338, 0.0, 0.0, 0.0),
    ];
    let group = NifValue::Struct(IndexMap::from([
        ("Num Keys".into(), NifValue::UInt(source_keys.len() as u64)),
        ("Interpolation".into(), NifValue::UInt(2)),
        ("Keys".into(), NifValue::Array(source_keys)),
    ]));
    nif.blocks[data].set_field("Data", group.clone());
    nif.blocks[unrelated].set_field("Data", group);
    nif.save(Some(source.clone())).unwrap();
    let original = NifFile::load(source.clone()).unwrap();
    assert!(curve_minimum(keys(&original, data)) < -45.0);

    let report = convert_nif_file(
        &source,
        &output,
        "fo76",
        "fo4",
        None,
        &ConvertFileOptions::default(),
    )
    .unwrap();
    assert!(report.supported, "{:?}", report.errors);
    let converted = NifFile::load(output).unwrap();
    assert!(curve_minimum(keys(&converted, data)) >= 0.0);
    assert_eq!(keys(&converted, unrelated), keys(&original, unrelated));
    let mut expected = keys(&original, data).to_vec();
    for (index, tangent) in [(0, "Backward"), (3, "Forward"), (5, "Backward")] {
        let NifValue::Struct(key) = &mut expected[index] else {
            panic!("key")
        };
        key.insert(tangent.into(), NifValue::Float(0.0));
    }
    assert_eq!(keys(&converted, data), expected);
    assert!(
        report
            .changes
            .iter()
            .any(|change| change.contains("light dimmer"))
    );
    let copy = temp.path().join("copy.nif");
    convert_nif_file(
        &source,
        &copy,
        "fo76",
        "fo76",
        None,
        &ConvertFileOptions::default(),
    )
    .unwrap();
    assert_eq!(std::fs::read(copy).unwrap(), std::fs::read(source).unwrap());
}

#[test]
fn fo76_model_lights_in_candela_become_fo4_dimmers() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.nif");
    let output = temp.path().join("converted.nif");
    let mut nif = NifFile::new("fo76");
    let mut light = |dimmer: f64, radius: f64| {
        let id = nif.add_block("NiPointLight", None);
        nif.blocks[id].set_field("Dimmer", NifValue::Float(dimmer));
        nif.blocks[id].set_field(
            "Specular Color",
            NifValue::Struct(IndexMap::from([
                ("r".into(), NifValue::Float(radius)),
                ("g".into(), NifValue::Float(0.0)),
                ("b".into(), NifValue::Float(0.0)),
            ])),
        );
        id
    };
    let fire = light(464.0, 4000.0);
    let lamp = light(1.0, 200.0);
    let flash = light(0.0, 600.0);
    let controller = nif.add_block("NiLightDimmerController", None);
    let interpolator = nif.add_block("NiFloatInterpolator", None);
    let data = nif.add_block("NiFloatData", None);
    nif.blocks[0].set_field("Num Children", NifValue::UInt(3));
    nif.blocks[0].set_field(
        "Children",
        NifValue::Array([fire, lamp, flash].map(|id| NifValue::Ref(id as i32)).to_vec()),
    );
    nif.blocks[flash].set_field("Controller", NifValue::Ref(controller as i32));
    nif.blocks[controller].set_field("Target", NifValue::Ref(flash as i32));
    nif.blocks[controller].set_field("Interpolator", NifValue::Ref(interpolator as i32));
    nif.blocks[interpolator].set_field("Data", NifValue::Ref(data as i32));
    nif.blocks[data].set_field(
        "Data",
        NifValue::Struct(IndexMap::from([
            ("Num Keys".into(), NifValue::UInt(2)),
            ("Interpolation".into(), NifValue::UInt(2)),
            (
                "Keys".into(),
                NifValue::Array(vec![key(0.0, 2000.0, 0.0, 0.0), key(1.0, 0.0, 0.0, 0.0)]),
            ),
        ])),
    );
    nif.save(Some(source.clone())).unwrap();
    let report =
        convert_nif_file(&source, &output, "fo76", "fo4", None, &ConvertFileOptions::default()).unwrap();
    assert!(report.supported, "{:?}", report.errors);
    let converted = NifFile::load(output).unwrap();
    let dimmer = |id: usize| match converted.blocks[id].get_field("Dimmer") {
        Some(NifValue::Float(value)) => *value,
        other => panic!("{other:?}"),
    };
    assert!((dimmer(fire) - 0.0284).abs() < 0.001, "{}", dimmer(fire));
    assert_eq!(dimmer(lamp), 1.0);
    let NifValue::Struct(first) = &keys(&converted, data)[0] else { panic!("key") };
    let NifValue::Float(peak) = first["Value"] else { panic!("float") };
    assert!((peak - 5.44).abs() < 0.01, "{peak}");
}
