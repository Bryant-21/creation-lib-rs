//! Replays the `g4/authoring` goldens (authoring.py + validate.py) against `mod_authoring`.
//! Goldens were recorded on Windows: backslash paths and upper-case `.STRINGS` are kept as captured.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use esp_authoring_core::error::{EspError, EspResult};
use esp_authoring_core::export::export_plugin_text;
use esp_authoring_core::import::text_to_value;
use esp_authoring_core::export::TextFormat;
use esp_authoring_core::mod_authoring::{
    NewPluginOptions, build_plugin, get_plugin_ext, new_mod_yaml, new_plugin_file, serialize_plugin,
    validate_authoring,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

type StepResult = Result<Value, (String, String)>;

struct Replay {
    case: &'static str,
    steps: Vec<Value>,
    next: usize,
    tmp: String,
    failures: Vec<String>,
}

impl Replay {
    fn load(parity: &Path, case: &'static str, tmp: &Path) -> Self {
        let path = authoring_dir(parity).join(format!("{case}.json"));
        let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let doc: Value = serde_json::from_str(&text).unwrap();
        Self {
            case,
            steps: doc["steps"].as_array().unwrap().clone(),
            next: 0,
            tmp: tmp.to_string_lossy().into_owned(),
            failures: Vec::new(),
        }
    }

    fn norm(&self, value: Value) -> Value {
        match value {
            Value::String(s) => Value::String(s.replace(&self.tmp, "<TMP>")),
            Value::Array(items) => Value::Array(items.into_iter().map(|v| self.norm(v)).collect()),
            Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, self.norm(v))).collect()),
            other => other,
        }
    }

    /// Compares the next golden step (matched by `op`) with `actual`.
    fn check(&mut self, op: &str, actual: StepResult) {
        let index = self.next;
        self.next += 1;
        let Some(step) = self.steps.get(index) else {
            self.failures.push(format!("{}[{index}] {op}: no golden step", self.case));
            return;
        };
        if step["op"] != op {
            self.failures.push(format!("{}[{index}]: golden op {} != replay op {op}", self.case, step["op"]));
            return;
        }
        let mismatch = match (step.get("error"), actual) {
            (None, Ok(value)) => common::json_mismatch(&step["return_value"], &self.norm(value)),
            (Some(expected), Err((kind, message))) => {
                let message = self.norm(Value::String(message));
                let expected_kind = expected["type"].as_str().unwrap();
                let kind_ok = kind == expected_kind
                    || (kind == "OSError" && matches!(expected_kind, "FileNotFoundError" | "FileExistsError"));
                let message_ok = message == expected["message"];
                (!(kind_ok && message_ok)).then(|| format!("error {kind}: {message} != {expected}"))
            }
            (None, Err((kind, message))) => Some(format!("unexpected error {kind}: {message}")),
            (Some(expected), Ok(value)) => Some(format!("expected error {expected}, got {value}")),
        };
        if let Some(why) = mismatch {
            self.failures.push(format!("{}[{index}] {op} {}: {why}", self.case, step["args"]));
        }
    }

    fn finish(self) {
        assert_eq!(self.next, self.steps.len(), "{}: replayed {} of {} golden steps", self.case, self.next, self.steps.len());
        assert!(self.failures.is_empty(), "{} failures in {}:\n{}", self.failures.len(), self.case, self.failures.join("\n"));
        eprintln!("{}: {}/{} cases passed", self.case, self.steps.len(), self.steps.len());
    }
}

/// Python exception name recorded for `err`; `message` is `str(exception)`.
fn py_error(err: EspError) -> (String, String) {
    match err {
        EspError::Value(m) => ("ValueError".into(), m),
        EspError::Key(m) => ("KeyError".into(), format!("'{m}'")),
        EspError::Runtime(m) => ("RuntimeError".into(), m),
        EspError::Io(m) => ("OSError".into(), m),
    }
}

fn ok<T>(result: EspResult<T>, value: impl FnOnce(T) -> Value) -> StepResult {
    result.map(value).map_err(py_error)
}

fn parity_dir() -> Option<PathBuf> {
    let dir = common::parity_dir()?;
    Some(dir.parent().unwrap().to_path_buf())
}

fn fixtures(parity: &Path, name: &str) -> PathBuf {
    parity.join("c13").join("g3").join("fixtures").join(name)
}

fn authoring_dir(parity: &Path) -> PathBuf {
    parity.join("c13").join("g4").join("authoring")
}

/// `plugin_facts`: size + sha256 + lossless export of a fresh load (game left unset).
fn plugin_facts(path: &Path) -> EspResult<Value> {
    let bytes = fs::read(path).map_err(|e| EspError::io(e.to_string()))?;
    let scratch = tempfile::tempdir().map_err(|e| EspError::io(e.to_string()))?;
    let out = scratch.path().join("lossless.json");
    export_plugin_text(&path.to_string_lossy(), &out.to_string_lossy(), None, "lossless", "json")
        .map_err(|e| EspError::runtime(e.to_string()))?;
    let lossless: Value = serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
    Ok(json!({
        "name": path.file_name().unwrap().to_string_lossy(),
        "size": bytes.len(),
        "sha256": hex::encode(Sha256::digest(&bytes)),
        "lossless": lossless,
    }))
}

fn tree(root: &Path) -> Value {
    fn walk(dir: &Path, root: &Path, out: &mut serde_json::Map<String, Value>) {
        let mut entries: Vec<_> = fs::read_dir(dir).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, root, out);
                continue;
            }
            let rel = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            let bytes = fs::read(&path).unwrap();
            let value = match String::from_utf8(bytes.clone()) {
                Ok(text) => Value::String(text.replace("\r\n", "\n")),
                Err(_) => json!({"$sha256": hex::encode(Sha256::digest(&bytes)), "size": bytes.len()}),
            };
            out.insert(rel, value);
        }
    }
    let mut out = serde_json::Map::new();
    walk(root, root, &mut out);
    Value::Object(out)
}

fn put(path: &Path, content: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

#[test]
fn get_plugin_ext_replay() {
    let Some(parity) = parity_dir() else { return eprintln!("skipping: MK_PARITY_DIR unset") };
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let mut replay = Replay::load(&parity, "get_plugin_ext", d);
    let long_comment = format!("# {}\nplugin: X.esm\n", "x".repeat(2100));
    let cases: Vec<(&str, Vec<(&str, String)>)> = vec![
        ("yaml_esm", vec![("yaml/plugin.yaml", "plugin: X.esm\ngame: fo4\n".into())]),
        ("yaml_esl_upper", vec![("yaml/plugin.yaml", "plugin: X.ESL\n".into())]),
        ("yaml_esp_mixed", vec![("yaml/plugin.yaml", "game: fo4\nplugin:   My Mod.EsP  \nheader: {}\n".into())]),
        ("yaml_unsupported_ext_falls_to_sibling", vec![("yaml/plugin.yaml", "plugin: X.txt\n".into()), ("A.esm", String::new())]),
        ("yaml_without_plugin_line_sibling_esl", vec![("yaml/plugin.yaml", "game: fo4\n".into()), ("A.esl", String::new()), ("B.esp", String::new())]),
        ("siblings_order_esl_then_esp_then_esm", vec![("b.esm", String::new()), ("a.esp", String::new()), ("z.esl", String::new())]),
        ("siblings_esp_esm", vec![("b.esm", String::new()), ("a.esp", String::new())]),
        ("siblings_only_esm", vec![("b.esm", String::new())]),
        ("empty_dir", vec![]),
        ("plugin_line_beyond_2048_chars", vec![("yaml/plugin.yaml", long_comment)]),
        ("plugin_line_not_at_line_start", vec![("yaml/plugin.yaml", "  plugin: X.esm\n".into())]),
        ("plugin_line_in_comment_then_real", vec![("yaml/plugin.yaml", "# plugin: Y.esl\nplugin: X.esm\n".into())]),
        ("quoted_plugin_value", vec![("yaml/plugin.yaml", "plugin: \"X.esm\"\n".into())]),
        ("utf8_bom_yaml", vec![("yaml/plugin.yaml", "\u{feff}plugin: X.esl\n".into())]),
    ];
    for (name, files) in &cases {
        let root = d.join(name);
        fs::create_dir_all(&root).unwrap();
        for (rel, content) in files {
            put(&root.join(rel), content.as_bytes());
        }
        replay.check("get_plugin_ext", Ok(json!(get_plugin_ext(&root, None))));
    }
    let root = d.join("custom_yaml_dir");
    put(&root.join("authoring/plugin.yaml"), b"plugin: X.esl\n");
    put(&root.join("S.esm"), b"");
    replay.check("get_plugin_ext_explicit_yaml_dir", Ok(json!(get_plugin_ext(&root, Some(&root.join("authoring"))))));
    replay.check("get_plugin_ext_nonexistent_mod_dir", Ok(json!(get_plugin_ext(&d.join("nope"), None))));
    replay.finish();
}

#[test]
fn new_mod_yaml_replay() {
    let Some(parity) = parity_dir() else { return eprintln!("skipping: MK_PARITY_DIR unset") };
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let mut replay = Replay::load(&parity, "new_mod_yaml", d);
    let run = |replay: &mut Replay, name: &str, mod_name: &str, game: &str, ext: &str, prefix: &str| {
        let mod_dir = d.join(name);
        fs::create_dir_all(&mod_dir).unwrap();
        let result = new_mod_yaml(mod_name, &mod_dir, game, ext, prefix);
        let step = ok(result, |p| json!({"returned": p.strip_prefix(&mod_dir).unwrap().to_string_lossy().replace('\\', "/"), "tree": tree(&mod_dir)}));
        replay.check("new_mod_yaml", step);
    };
    run(&mut replay, "fo4_default_esl", "B21_Mod", "fo4", "esl", "");
    run(&mut replay, "fo4_esp", "B21_Mod", "fo4", "esp", "");
    run(&mut replay, "fo4_esm_prefix", "B21_Mod", "fo4", "esm", "B21");
    run(&mut replay, "fo4_esl_prefix", "B21_Mod", "fo4", "esl", "Author Name");
    run(&mut replay, "skyrimse_esp", "B21_Sky", "skyrimse", "esp", "B21");
    run(&mut replay, "starfield_esm", "B21_Star", "starfield", "esm", "");
    run(&mut replay, "fo76_esp", "B21_76", "fo76", "esp", "");
    run(&mut replay, "fnv_esp", "B21_NV", "fnv", "esp", "");
    run(&mut replay, "oblivion_esp", "B21_Obl", "oblivion", "esp", "");
    run(&mut replay, "bad_ext", "B21_Bad", "fo4", "exe", "");
    run(&mut replay, "unknown_game", "B21_Bad", "nogame", "esl", "");
    let existing = d.join("exists");
    fs::create_dir_all(existing.join("yaml")).unwrap();
    replay.check("new_mod_yaml_dir_exists", ok(new_mod_yaml("B21_X", &existing, "fo4", "esl", ""), |_| json!(null)));
    replay.finish();
}

#[test]
fn new_plugin_file_replay() {
    let Some(parity) = parity_dir() else { return eprintln!("skipping: MK_PARITY_DIR unset") };
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let mut replay = Replay::load(&parity, "new_plugin_file", d);
    let run = |replay: &mut Replay, name: &str, game: &str, options: NewPluginOptions| {
        let out = d.join(name);
        let step = new_plugin_file(&out, game, &options)
            .and_then(|summary| {
                let mut summary = serde_json::to_value(summary).unwrap();
                summary["output"] = json!(format!("<TMP>/{name}"));
                Ok(json!({"summary": summary, "file": plugin_facts(&out)?}))
            })
            .map_err(py_error);
        replay.check("new_plugin_file", step);
    };
    let opts = |ext: &str| NewPluginOptions::new(ext);
    run(&mut replay, "a.esp", "fo4", opts("esp"));
    run(&mut replay, "b.esm", "fo4", opts("esm"));
    run(&mut replay, "c.esl", "fo4", opts("esl"));
    run(&mut replay, "d.esp", "fo4", NewPluginOptions { set_light: Some(true), ..opts("esp") });
    run(&mut replay, "e.esm", "fo4", NewPluginOptions { set_master: Some(false), ..opts("esm") });
    run(&mut replay, "f.esl", "fo4", NewPluginOptions { set_light: Some(false), ..opts("esl") });
    run(&mut replay, "g.esp", "fo4", NewPluginOptions { set_master: Some(true), set_light: Some(true), ..opts("esp") });
    run(&mut replay, "h.esp", "fo4", NewPluginOptions { include_base_master: false, ..opts("esp") });
    run(&mut replay, "i.esp", "fo4", NewPluginOptions { masters: ["Child.esp", "FALLOUT4.esm", "child.esp", "Other.esm"].map(String::from).to_vec(), ..opts("esp") });
    run(&mut replay, "j.esp", "fo4", NewPluginOptions { masters: vec!["Other.esm".into()], include_base_master: false, ..opts("esp") });
    run(&mut replay, "k.esp", "fo4", NewPluginOptions { set_medium: true, set_update: true, set_localized: true, ..opts("esp") });
    run(&mut replay, "l.esl", "fo4", opts("esl"));
    run(&mut replay, "m.esp", "skyrimse", opts("esp"));
    run(&mut replay, "n.esm", "starfield", opts("esm"));
    run(&mut replay, "o.esp", "fo76", opts("esp"));
    run(&mut replay, "p.esp", "fnv", opts("esp"));
    run(&mut replay, "q.esp", "fo3", opts("esp"));
    run(&mut replay, "r.esp", "oblivion", opts("esp"));
    run(&mut replay, "s.esp", "fo4", opts("bad"));
    run(&mut replay, "t.esp", "nogame", opts("esp"));
    fs::write(d.join("u.esp"), b"old").unwrap();
    replay.check("exists_no_force", ok(new_plugin_file(&d.join("u.esp"), "fo4", &opts("esp")), |_| json!(null)));
    run(&mut replay, "u.esp", "fo4", NewPluginOptions { force: true, ..opts("esp") });
    run(&mut replay, "sub/dir/v.esp", "fo4", opts("esp"));
    replay.finish();
}

#[test]
fn serialize_deserialize_replay() {
    let Some(parity) = parity_dir() else { return eprintln!("skipping: MK_PARITY_DIR unset") };
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let inputs = authoring_dir(&parity).join("inputs");
    let mut replay = Replay::load(&parity, "serialize_deserialize", d);
    fs::copy(parity.join("f2").join("F2Fixture.esp"), d.join("F2Fixture.esp")).unwrap();
    for name in ["Base.esm", "Child.esp", "Clean.esp", "Bad.esp", "Child2.esp"] {
        fs::copy(fixtures(&parity, name), d.join(name)).unwrap();
    }
    let ser = |replay: &mut Replay, name: &str, src: &str| {
        let out = d.join(format!("out_{name}"));
        let mut msgs: Vec<String> = Vec::new();
        let result = serialize_plugin(&d.join(src), &out, "fo4", Some(&mut |m| msgs.push(m.to_string())));
        let step = ok(result, |p| json!({"returned": p.strip_prefix(&out).unwrap().to_string_lossy().replace('\\', "/"), "progress": msgs, "tree": tree(&out)}));
        replay.check("serialize", step);
    };
    for (name, src) in [("F2Fixture", "F2Fixture.esp"), ("Base", "Base.esm"), ("Child", "Child.esp"), ("Clean", "Clean.esp"), ("Bad", "Bad.esp")] {
        ser(&mut replay, name, src);
    }
    replay.check("serialize_missing_file", ok(serialize_plugin(&d.join("Nope.esp"), &d.join("o1"), "fo4", None), |_| json!(null)));
    replay.check("serialize_unknown_game", ok(serialize_plugin(&d.join("Base.esm"), &d.join("o2"), "nogame", None), |_| json!(null)));
    replay.check(
        "serialize_ignored_kwargs",
        ok(serialize_plugin(&d.join("Base.esm"), &d.join("o3"), "fo4", None), |p| json!(p.to_string_lossy().replace('\\', "/").ends_with("o3/yaml"))),
    );

    let built = d.join("built");
    let de = |replay: &mut Replay, source: &Path, name: &str, game: &str, data_folder: Option<&Path>| {
        let out = built.join(name);
        let mut msgs: Vec<String> = Vec::new();
        let step = build_plugin(source, &out, game, data_folder, Some(&mut |m| msgs.push(m.to_string())))
            .and_then(|p| Ok(json!({"returned": file_of(&p), "progress": msgs, "file": plugin_facts(&p)?})))
            .map_err(py_error);
        replay.check("deserialize", step);
    };
    let y = |name: &str| d.join(format!("out_{name}")).join("yaml");
    de(&mut replay, &y("F2Fixture"), "F2Fixture.esp", "fo4", None);
    de(&mut replay, &y("Base"), "Base.esm", "fo4", None);
    de(&mut replay, &y("Child"), "Child_nodata.esp", "fo4", None);
    de(&mut replay, &y("Child"), "Child_with_data_folder.esp", "fo4", Some(d));
    de(&mut replay, &y("Child"), "Child_data_folder_without_master.esp", "fo4", Some(&d.join("empty_data")));
    de(&mut replay, &y("Clean"), "Clean.esp", "fo4", Some(d));
    de(&mut replay, &y("Bad"), "Bad.esp", "fo4", Some(d));
    de(&mut replay, &y("Base"), "Base_as_skyrimse.esm", "skyrimse", None);
    fs::write(built.join("Replace.esp"), b"stale").unwrap();
    de(&mut replay, &y("Clean"), "Replace.esp", "fo4", Some(d));
    for whole in ["Clean.whole.yaml", "Clean.whole.json", "Clean.whole.yml"] {
        fs::copy(inputs.join(whole), d.join(whole)).unwrap();
    }
    de(&mut replay, &d.join("Clean.whole.yaml"), "FromWholeYaml.esp", "fo4", None);
    de(&mut replay, &d.join("Clean.whole.json"), "FromWholeJson.esp", "fo4", None);
    de(&mut replay, &d.join("Clean.whole.yml"), "FromWholeYml.esp", "skyrimse", None);
    fs::write(d.join("notes.txt"), "hello").unwrap();
    replay.check("deserialize_unsupported_suffix", ok(build_plugin(&d.join("notes.txt"), &built.join("x.esp"), "fo4", None, None), |_| json!(null)));
    if !d.join("Clean.whole.YAML").exists() {
        fs::copy(d.join("Clean.whole.yaml"), d.join("Clean.whole.YAML")).unwrap();
    }
    de(&mut replay, &d.join("Clean.whole.YAML"), "FromWholeUpperSuffix.esp", "fo4", None);
    replay.check("deserialize_whole_file_unknown_game", ok(build_plugin(&d.join("Clean.whole.yaml"), &built.join("y.esp"), "nogame", None, None), |_| json!(null)));
    for sentinel in ["spriggit-meta.json", "RecordData.yaml"] {
        let legacy = d.join(format!("legacy_{}", sentinel.split('.').next().unwrap()));
        put(&legacy.join(sentinel), b"{}");
        put(&legacy.join("plugin.yaml"), b"plugin: X.esp\n");
        replay.check("deserialize_legacy_format", ok(build_plugin(&legacy, &built.join("z.esp"), "fo4", None, None), |_| json!(null)));
    }
    fs::create_dir_all(d.join("empty_authoring")).unwrap();
    replay.check("deserialize_no_plugin_yaml", ok(build_plugin(&d.join("empty_authoring"), &built.join("w.esp"), "fo4", None, None), |_| json!(null)));
    replay.check("deserialize_dir_missing", ok(build_plugin(&d.join("does_not_exist"), &built.join("w2.esp"), "fo4", None, None), |_| json!(null)));
    replay.check("deserialize_unknown_game", ok(build_plugin(&y("Clean"), &built.join("w3.esp"), "nogame", None, None), |_| json!(null)));

    let json_manifest = d.join("json_manifest");
    copy_dir(&y("Clean"), &json_manifest);
    let manifest_text = fs::read_to_string(json_manifest.join("plugin.yaml")).unwrap();
    fs::rename(json_manifest.join("plugin.yaml"), json_manifest.join("plugin.yaml.bak")).unwrap();
    let doc = text_to_value(&manifest_text, TextFormat::Yaml).unwrap();
    fs::write(json_manifest.join("plugin.json"), serde_json::to_string(&doc).unwrap()).unwrap();
    de(&mut replay, &json_manifest, "FromPluginJsonManifest.esp", "fo4", Some(d));
    de(&mut replay, &y("Clean"), "Clean_again.esp", "fo4", Some(d));
    replay.check(
        "rebuild_is_byte_identical",
        Ok(json!(fs::read(built.join("Clean.esp")).unwrap() == fs::read(built.join("Clean_again.esp")).unwrap())),
    );
    ser(&mut replay, "roundtrip_Clean", "built/Clean.esp");
    let mut names: Vec<String> = fs::read_dir(d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    replay.check("keep_yaml_dirs_for_validate", Ok(json!(names)));
    replay.finish();
}

fn file_of(path: &Path) -> String {
    path.file_name().unwrap().to_string_lossy().into_owned()
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn validate_authoring_replay() {
    let Some(parity) = parity_dir() else { return eprintln!("skipping: MK_PARITY_DIR unset") };
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let inputs = authoring_dir(&parity).join("inputs_validate");
    let mut replay = Replay::load(&parity, "validate_authoring", d);
    fs::create_dir_all(d.join("empty_yaml")).unwrap();
    let steps = replay.steps.clone();
    for step in &steps {
        let op = step["op"].as_str().unwrap();
        let name = step["args"]["dir"].as_str().unwrap();
        let dir = match name {
            "empty_dir_no_manifest" => d.join("empty_yaml"),
            "dir_missing" => d.join("missing"),
            "t_two_refs_nested" => inputs.join("t_two_refs_same_line_and_nested").join("yaml"),
            other => inputs.join(other).join("yaml"),
        };
        let result = validate_authoring(&dir);
        let actual = if op == "validate_authoring_str_path" {
            ok(result, |(errors, checked)| json!([errors, checked]))
        } else {
            ok(result, |(errors, checked)| json!({"errors": errors, "checked": checked, "types": ["list", "int"]}))
        };
        replay.check(op, actual);
    }
    replay.finish();
}
