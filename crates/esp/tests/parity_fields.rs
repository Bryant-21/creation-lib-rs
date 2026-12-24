mod common;

use std::fs;
use std::path::Path;

use common::{parity_dir, hex_decode, hex_encode, json_mismatch};
use esp_authoring_core::editor::fields::{self, Field, FieldKind, FieldValue};
use esp_authoring_core::record_view::{RecordView, SubrecordView};
use serde_json::{Value, json};

fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).unwrap()
}

fn num(v: f64) -> Value {
    if v.is_finite() { json!(v) } else { json!({"$f": format!("{v:?}")}) }
}

fn value_json(v: &FieldValue) -> Value {
    match v {
        FieldValue::None => Value::Null,
        FieldValue::Int(i) => i64::try_from(*i).map_or_else(|_| json!(u64::try_from(*i).unwrap()), |i| json!(i)),
        FieldValue::Float(f) => num(*f),
        FieldValue::Text(t) => json!(t),
        FieldValue::Bytes(b) => json!({"$hex": hex_encode(b)}),
        FieldValue::List(items) => Value::Array(items.iter().map(value_json).collect()),
        FieldValue::Rows(rows) => Value::Array(rows.iter().map(|r| Value::Array(r.iter().map(|c| json!({"$field": field_json(c)})).collect())).collect()),
    }
}

fn options(rows: &[(i64, String)]) -> Value {
    Value::Array(rows.iter().map(|(v, l)| json!([v, l])).collect())
}

/// Golden field graph. The golden `enum_def.id` is always null (the capture read `.id`, but the Python EnumDef has `.name`). `notes` is dropped by both sides: the embedded schema has none (finding).
fn field_json(f: &Field) -> Value {
    let spec = f.spec.as_ref().map(|s| {
        json!({"sig": s.sig, "codec": s.codec, "kind": serde_json::to_value(s.kind).unwrap(),
               "n_fields": s.fields.as_ref().map_or(0, Vec::len), "repeatable": s.repeatable})
    });
    json!({
        "name": f.name, "signature": f.signature, "kind": f.kind.as_str(), "value": value_json(&f.value), "raw": hex_encode(&f.raw),
        "spec": spec, "enum_options": options(&f.enum_options), "flag_options": options(&f.flag_options),
        "struct_layout": f.struct_layout,
        "enum_def": f.enum_def.as_ref().map(|d| json!({"id": null, "n": d.labels.len()})),
        "formlink_target": f.formlink_target,
        "components": f.components.iter().map(field_json).collect::<Vec<_>>(),
        "rows": f.rows.iter().map(|r| r.iter().map(field_json).collect::<Vec<_>>()).collect::<Vec<_>>(),
        "element_field_names": f.element_field_specs.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
        "element_layout": f.element_layout,
    })
}

fn strip_notes(v: &mut Value, dropped: &mut usize) {
    match v {
        Value::Object(map) => {
            if map.remove("notes").is_some_and(|n| n != json!("")) {
                *dropped += 1;
            }
            map.values_mut().for_each(|x| strip_notes(x, dropped));
        }
        Value::Array(items) => items.iter_mut().for_each(|x| strip_notes(x, dropped)),
        _ => {}
    }
}

fn from_json(v: &Value) -> FieldValue {
    match v {
        Value::Null => FieldValue::None,
        Value::Number(n) if n.is_f64() => FieldValue::Float(n.as_f64().unwrap()),
        Value::Number(n) => FieldValue::Int(n.as_i64().map_or_else(|| n.as_u64().unwrap() as i128, i128::from)),
        Value::String(s) => s.strip_prefix("hex:").map_or_else(|| FieldValue::Text(s.clone()), |h| FieldValue::Bytes(hex_decode(h))),
        Value::Array(items) => FieldValue::List(items.iter().map(from_json).collect()),
        Value::Object(map) => FieldValue::Bytes(hex_decode(map["$hex"].as_str().unwrap())),
        Value::Bool(b) => FieldValue::Int(*b as i128),
    }
}

/// Mirror of the capture script's `bump`.
fn bump(f: &Field) -> (Field, FieldValue) {
    let mut g = f.clone();
    let editable = |k: FieldKind| matches!(k, FieldKind::Int | FieldKind::Float | FieldKind::Enum | FieldKind::FlagSet | FieldKind::FormId);
    if let Some(c) = g.components.iter_mut().find(|c| editable(c.kind)) {
        c.value = match &c.value {
            FieldValue::Float(v) => FieldValue::Float(v + 1.0),
            FieldValue::Int(v) => FieldValue::Int(v + 1),
            _ => FieldValue::Int(1),
        };
        let value = c.value.clone();
        return (g, value);
    }
    if let Some(last) = g.rows.last() {
        let clone = fields::clone_array_row(last);
        g.rows.push(clone);
        return (g, FieldValue::Text("append-row".into()));
    }
    let value = match g.kind {
        FieldKind::Int | FieldKind::Enum | FieldKind::FlagSet | FieldKind::FormId | FieldKind::LString => {
            let FieldValue::Int(v) = g.value else { return (g.clone(), FieldValue::Int(1)) };
            FieldValue::Int(v + 1)
        }
        FieldKind::Float => FieldValue::Float(if let FieldValue::Float(v) = g.value { v + 0.5 } else { 0.5 }),
        FieldKind::String => FieldValue::Text("Edited".into()),
        FieldKind::Bytes => FieldValue::Bytes(vec![0xde, 0xad]),
        _ => g.value.clone(),
    };
    (g, value)
}

fn check(failures: &mut Vec<String>, case: &str, what: &str, expected: &Value, actual: &Value) {
    if let Some(diff) = json_mismatch(expected, actual) {
        failures.push(format!("{case} {what}: {diff}"));
    }
}

fn run_case(case: &Value, failures: &mut Vec<String>, notes_dropped: &mut usize) -> usize {
    let name = case["case"].as_str().unwrap();
    let game = case["game"].as_str().unwrap();
    let subrecords: Vec<SubrecordView> =
        case["subrecords"].as_array().unwrap().iter().map(|s| SubrecordView::new(s["signature"].as_str().unwrap(), &hex_decode(s["data_hex"].as_str().unwrap()))).collect();
    let record = RecordView {
        signature: case["record"].as_str().unwrap().to_owned(),
        form_id: None,
        raw_form_id: None,
        form_version: None,
        editor_id: None,
        subrecords,
        children: None,
    };

    let decoded = fields::decode_record(&record, game, case["is_localized"].as_bool().unwrap()).unwrap();
    let mut expected = case["decoded"].clone();
    strip_notes(&mut expected, notes_dropped);
    check(failures, name, "decoded", &expected, &Value::Array(decoded.iter().map(field_json).collect()));

    assert!(decoded.iter().filter_map(|f| f.enum_def.as_ref()).all(|d| !d.id.is_empty()), "{name}: enum_def without id");
    let mut checked = decoded.len();
    for (f, golden) in decoded.iter().zip(case["encoded"].as_array().unwrap()) {
        let what = |part: &str| format!("{}:{part}", f.signature);
        let hex_of = |v: &Value| v["return_value"].clone();
        check(failures, name, &what("identity"), &hex_of(&golden["identity"]), &json!(hex_encode(&fields::encode_field(f, &f.value))));

        let (edited, newval) = bump(f);
        check(failures, name, &what("edited_value"), &golden["edited_value"], &value_json(&newval));
        check(failures, name, &what("edited"), &hex_of(&golden["edited"]), &json!(hex_encode(&fields::encode_field(&edited, &newval))));

        if f.kind == FieldKind::Array {
            let row = fields::make_array_row(f, game).unwrap();
            let mut want = golden["make_array_row"]["return_value"].clone();
            strip_notes(&mut want, notes_dropped);
            check(failures, name, &what("make_array_row"), &want, &Value::Array(row.iter().map(field_json).collect()));
            if let Some(first) = f.rows.first() {
                let mut want = golden["clone_array_row"]["return_value"].clone();
                strip_notes(&mut want, notes_dropped);
                check(failures, name, &what("clone_array_row"), &want, &Value::Array(fields::clone_array_row(first).iter().map(field_json).collect()));
            }
        }
        checked += 1;
    }
    checked
}

fn run_codecs(cases: &[Value], failures: &mut Vec<String>) {
    for (i, case) in cases.iter().enumerate() {
        let func = case["fn"].as_str().unwrap();
        let name = format!("codecs#{i} {func}");
        if let Some(results) = case.get("results") {
            for (input, want) in results.as_object().unwrap() {
                let got = match func {
                    "_parse_struct_codec" => json!(fields::parse_struct_codec(input)),
                    "_parse_array_struct_codec" => json!(fields::parse_array_struct_codec(input)),
                    _ => json!(fields::parse_fixed_string_codec(input)),
                };
                check(failures, &name, input, want, &got);
            }
            continue;
        }
        let args: Vec<FieldValue> = case["args"].as_array().unwrap().iter().map(from_json).collect();
        let layout = |at: usize| match &args[at] {
            FieldValue::Text(t) => Some(t.clone()),
            _ => None,
        };
        let raw = |at: usize| match &args[at] {
            FieldValue::Bytes(b) => b.clone(),
            other => panic!("{name}: arg {at} is {other:?}"),
        };
        let got = match func {
            "decode_bytes" => value_json(&FieldValue::Bytes(fields::decode_bytes(&raw(0)))),
            "encode_bytes" => value_json(&FieldValue::Bytes(fields::encode_bytes(&args[0]))),
            "decode_struct" => value_json(&fields::decode_struct(&raw(0), layout(1).as_deref())),
            "encode_struct" => value_json(&FieldValue::Bytes(fields::encode_struct(&args[0], layout(1).as_deref()))),
            "decode_array" => value_json(&fields::decode_array(&raw(0), layout(1).as_deref())),
            "encode_array" => value_json(&FieldValue::Bytes(fields::encode_array(&args[0], layout(1).as_deref()))),
            other => panic!("unhandled codec fn {other}"),
        };
        match case.get("return_value") {
            Some(want) => check(failures, &name, "return_value", want, &got),
            None => failures.push(format!("{name}: golden is an error {}, Rust returned {got}", case["error"])),
        }
    }
}

#[test]
fn fields_match_golden() {
    let Some(dir) = parity_dir() else { return };
    let dir = dir.join("g3").join("fields");
    let mut failures = Vec::new();
    let mut notes_dropped = 0;
    let (mut cases, mut checked) = (0, 0);
    let mut paths: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|e| e == "json")).collect();
    paths.sort();
    for path in paths {
        let golden = read(&path);
        if path.file_name().is_some_and(|n| n == "codecs.json") {
            let list = golden["cases"].as_array().unwrap();
            run_codecs(list, &mut failures);
            checked += list.len();
        } else {
            cases += 1;
            checked += run_case(&golden, &mut failures, &mut notes_dropped);
        }
    }
    eprintln!("parity_fields: {cases} record cases, {checked} items compared, {notes_dropped} golden non-empty `notes` ignored");
    assert_eq!(cases, 16, "expected 16 record cases");
    assert!(failures.is_empty(), "{} mismatches:\n{}", failures.len(), failures.join("\n"));
}
