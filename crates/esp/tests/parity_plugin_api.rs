//! Replays the recorded `g4/plugin_api` goldens (`creation_lib.esp.plugin.Plugin`) through `plugin_api::Plugin`.
//! Skips when `MK_PARITY_DIR` is unset.

mod common;

/// A loaded plugin keeps its HEDR bytes for the save; records added since the load must still move
/// the saved next object id past them.
#[test]
fn reloaded_plugin_saves_the_next_object_id_past_added_records() {
    use esp_authoring_core::plugin_api::{LoadOptions, Plugin};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Next.esp");
    let mut plugin = Plugin::new("Next.esp", "fo4").unwrap();
    plugin.add_master("Fallout4.esm", 0).unwrap();
    plugin.save(Some(&path)).unwrap();
    drop(plugin);
    let options = LoadOptions { game: Some("fo4".into()), ..Default::default() };
    let mut plugin = Plugin::load(&path, &options).unwrap();
    let record = serde_json::json!({"signature": "KYWD", "form_id": "000900", "form_version": 131, "eid": "Added", "fields": [{"Type": "AttachPoint"}]});
    plugin.upsert_authoring_record(&record).unwrap();
    plugin.save(None).unwrap();
    drop(plugin);
    assert_eq!(Plugin::load(&path, &options).unwrap().header().unwrap().next_object_id, 0x901);
}

/// Decoupling a total conversion: an override re-keyed to an own FormID takes its references and its
/// new EDID with it, and a dropped override leaves no record of the master behind.
#[test]
fn rekey_and_drop_turns_overrides_into_own_records() {
    use esp_authoring_core::plugin_api::{LoadOptions, Plugin};
    use std::collections::{HashMap, HashSet};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Decouple.esm");
    let mut plugin = Plugin::new("Decouple.esm", "fo4").unwrap();
    plugin.add_master("Fallout4.esm", 0).unwrap();
    let vanilla = |id: &str| serde_json::json!({"reference": {"plugin": "Fallout4.esm", "object_id": id}});
    for record in [
        serde_json::json!({"signature": "MISC", "form_id": "001234:Fallout4.esm", "form_version": 131, "eid": "Baseball",
            "fields": [{"Name": "Cricket Ball"}]}),
        serde_json::json!({"signature": "GMST", "form_id": "0C27BF:Fallout4.esm", "form_version": 131, "eid": "fBarterMax",
            "fields": [{"Value": {"variant": "float", "value": 4.375}}]}),
        serde_json::json!({"signature": "FLST", "form_id": "000900", "form_version": 131, "eid": "LondonBalls",
            "fields": [{"FormID": vanilla("001234")}, {"FormID": vanilla("000F99")}]}),
    ] {
        plugin.upsert_authoring_record(&record).unwrap();
    }
    plugin.save(Some(&path)).unwrap();
    drop(plugin);

    let options = LoadOptions { game: Some("fo4".into()), ..Default::default() };
    let mut plugin = Plugin::load(&path, &options).unwrap();
    let rekey = HashMap::from([(0x0000_1234, 0x0100_0901)]);
    let names = HashMap::from([(0x0100_0901, "FOLON_Baseball".to_owned())]);
    let report = plugin.rekey_and_drop(&rekey, &HashSet::from([0x000C_27BF]), &names).unwrap();
    assert_eq!((report.rekeyed, report.dropped), (1, 1));
    plugin.save(None).unwrap();
    drop(plugin);

    let plugin = Plugin::load(&path, &options).unwrap();
    let records: Vec<_> = plugin.records().unwrap().into_iter().map(|r| (r.form_id, r.editor_id.unwrap_or_default())).collect();
    assert_eq!(records.len(), 2, "{records:X?}");
    assert!(records.contains(&(0x0100_0901, "FOLON_Baseball".into())), "{records:X?}");
    assert!(records.iter().all(|(id, _)| id >> 24 == 1), "an override of Fallout4.esm survived: {records:X?}");
    let list = plugin.read_authoring_record(0x0100_0900, false).unwrap().unwrap().to_string();
    assert!(list.contains("000901") && list.contains("000F99") && !list.contains("001234"), "{list}");
}

/// The engine's template loader skips every subrecord up to STOP, so a WEAP whose authored
/// templates lack the decoder's `Marker` must still get one before DNAM.
#[test]
fn authored_object_templates_end_in_stop_before_dnam() {
    use esp_authoring_core::plugin_api::Plugin;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Templates.esp");
    let mut plugin = Plugin::new("Templates.esp", "fo4").unwrap();
    plugin.add_master("Fallout4.esm", 0).unwrap();
    let record = serde_json::json!({"signature": "WEAP", "form_id": "000900", "form_version": 131, "eid": "Gun", "fields": [
        {"ObjectTemplates": [{"Default": true, "IsEditorOnly": true, "Name": "Default", "ParentCombinationIndex": -1, "Keywords": [], "Includes": [], "Properties": []}]},
        {"Data": {"Value": 750, "Weight": 3.0}},
    ]});
    plugin.upsert_authoring_record(&record).unwrap();
    plugin.save(Some(&path)).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let at = |sig: &[u8]| bytes.windows(4).position(|w| w == sig).unwrap_or_else(|| panic!("{}", String::from_utf8_lossy(sig)));
    assert!(at(b"OBTS") < at(b"STOP") && at(b"STOP") < at(b"DNAM"));
}

mod plugin_api {
    use std::collections::{BTreeMap, HashMap};
    use std::fs;
    use std::path::{Path, PathBuf};

    use esp_authoring_core::error::EspError;
    use esp_authoring_core::plugin_api::{
        LoadOptions, NewRecord, Plugin, RecordIndexRow, RecordSummary, SearchOptions,
        replace_plugin_with_localized_sidecars,
    };
    use esp_authoring_core::plugin_runtime::plugin_handle_export_plugin_text_native;
    use esp_authoring_core::record_view::FormRef;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    use crate::common::{parity_dir, json_mismatch};

    type StepResult = Result<Value, EspError>;
    type Lookup<'a> = &'a dyn Fn(&str) -> Option<&'a Plugin>;

    struct Replay {
        case: String,
        steps: Vec<Value>,
        next: usize,
        dir: PathBuf,
        dir_text: String,
        _guard: tempfile::TempDir,
        failures: Vec<String>,
        not_applicable: Vec<String>,
    }

    fn scratch_root() -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("tmp")
            .join("plugin_api");
        fs::create_dir_all(&root).unwrap();
        root
    }

    impl Replay {
        /// `None` when the parity dir is not configured.
        fn new(case: &str, copy: &[&str]) -> Option<Replay> {
            let parity = parity_dir()?;
            let golden: Value = serde_json::from_str(
                &fs::read_to_string(parity.join("g4/plugin_api").join(format!("{case}.json")))
                    .unwrap(),
            )
            .unwrap();
            let guard = tempfile::Builder::new()
                .prefix(case)
                .tempdir_in(scratch_root())
                .unwrap();
            let dir = guard.path().to_path_buf();
            for name in copy {
                let from = [
                    parity.join("g3/fixtures").join(name),
                    parity.join("g4/fixtures").join(name),
                ]
                .into_iter()
                .find(|p| p.exists())
                .unwrap_or_else(|| panic!("fixture {name} missing"));
                fs::copy(from, dir.join(name)).unwrap();
            }
            Some(Replay {
                case: case.to_owned(),
                steps: golden["steps"].as_array().unwrap().clone(),
                next: 0,
                dir_text: dir.to_string_lossy().into_owned(),
                dir,
                _guard: guard,
                failures: Vec::new(),
                not_applicable: Vec::new(),
            })
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.join(name)
        }

        fn load(&self, name: &str) -> Plugin {
            Plugin::load(&self.path(name), &LoadOptions::default()).unwrap()
        }

        /// Next golden step as `(op, args)`.
        fn next_step(&mut self) -> Option<(String, Value)> {
            let step = self.steps.get(self.next)?;
            self.next += 1;
            Some((
                step["op"].as_str().unwrap().to_owned(),
                step["args"].clone(),
            ))
        }

        /// Marks the current step as one with no Rust counterpart (Python object-model artefact) after checking the golden constant.
        fn not_applicable(&mut self, op: &str, expected_constant: Value) {
            let golden = &self.steps[self.next - 1];
            if golden.get("return_value") != Some(&expected_constant) {
                self.failures.push(format!(
                    "{op}: golden changed, expected constant {expected_constant}"
                ));
            }
            self.not_applicable.push(op.to_owned());
        }

        fn normalize(&self, value: Value) -> Value {
            match value {
                Value::String(text) => Value::String(text.replace(&self.dir_text, "<TMP>")),
                Value::Array(items) => {
                    Value::Array(items.into_iter().map(|v| self.normalize(v)).collect())
                }
                Value::Object(map) => Value::Object(
                    map.into_iter()
                        .map(|(k, v)| (k, self.normalize(v)))
                        .collect(),
                ),
                other => other,
            }
        }

        /// Relative to the scratch dir with Windows separators.
        fn relative(&self, path: &str) -> String {
            let path = path.replace('/', "\\");
            path.strip_prefix(&self.dir_text)
                .map(|rest| rest.trim_start_matches('\\').to_owned())
                .unwrap_or(path)
        }

        fn check(&mut self, op: &str, result: StepResult, plugins: Lookup) {
            let expected = self.steps[self.next - 1].clone();
            let tag = format!("[{} #{} {op}]", self.case, self.next - 1);
            if expected["op"] != op {
                self.failures
                    .push(format!("{tag} op mismatch, golden {}", expected["op"]));
                return;
            }
            match (expected.get("return_value"), expected.get("error"), result) {
                (Some(want), _, Ok(got)) => {
                    if let Some(diff) = json_mismatch(want, &self.normalize(got)) {
                        self.failures.push(format!("{tag} return_value {diff}"));
                    }
                }
                (Some(want), _, Err(err)) => self
                    .failures
                    .push(format!("{tag} expected {want}, got error {err}")),
                (None, Some(want), Err(err)) => {
                    let (kind, message) = error_parts(&err);
                    let got =
                        json!({"type": kind, "message": self.normalize(Value::String(message))});
                    if let Some(diff) = json_mismatch(want, &got) {
                        self.failures.push(format!("{tag} error {diff}"));
                    }
                }
                (None, Some(want), Ok(got)) => self
                    .failures
                    .push(format!("{tag} expected error {want}, got {got}")),
                (None, None, _) => self
                    .failures
                    .push(format!("{tag} golden has neither value nor error")),
            }
            if let Some(after) = expected.get("plugin_after").and_then(Value::as_object) {
                for (name, want) in after {
                    let Some(plugin) = plugins(name) else {
                        self.failures
                            .push(format!("{tag} plugin_after {name}: plugin not provided"));
                        continue;
                    };
                    let text = plugin_handle_export_plugin_text_native(
                        plugin.handle(),
                        "lossless",
                        "json",
                    )
                    .unwrap();
                    let got = self.normalize(serde_json::from_str(&text).unwrap());
                    if let Some(diff) = json_mismatch(want, &got) {
                        self.failures
                            .push(format!("{tag} plugin_after {name}: {diff}"));
                    }
                }
            }
        }

        fn finish(self) {
            assert_eq!(
                self.next,
                self.steps.len(),
                "{}: golden steps left unreplayed",
                self.case
            );
            let total = self.steps.len();
            let ok = total - self.not_applicable.len() - self.failures.len().min(total);
            eprintln!(
                "plugin_api {}: {ok}/{total} replayed and matched, {} not applicable {:?}, {} failed",
                self.case,
                self.not_applicable.len(),
                self.not_applicable,
                self.failures.len()
            );
            assert!(
                self.failures.is_empty(),
                "{} failures:\n{}",
                self.case,
                self.failures.join("\n")
            );
        }
    }

    fn error_parts(err: &EspError) -> (&'static str, String) {
        match err {
            EspError::Value(m) => ("ValueError", m.clone()),
            EspError::Io(m) => ("OSError", m.clone()),
            EspError::Key(m) => ("KeyError", format!("'{m}'")),
            EspError::Runtime(m) => ("RuntimeError", m.clone()),
        }
    }

    fn u32_arg(args: &Value, key: &str) -> u32 {
        args[key].as_u64().unwrap_or_else(|| panic!("arg {key}")) as u32
    }

    fn str_arg<'a>(args: &'a Value, key: &str) -> &'a str {
        args[key].as_str().unwrap_or_else(|| panic!("arg {key}"))
    }

    fn string_list(args: &Value, key: &str) -> Option<Vec<String>> {
        args.get(key)
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| v.as_str().unwrap().to_owned()).collect())
    }

    fn summary_json(summary: Option<RecordSummary>) -> Value {
        match summary {
            Some(s) => {
                json!({"form_id": s.form_id, "signature": s.signature, "editor_id": s.editor_id})
            }
            None => Value::Null,
        }
    }

    fn rows_json(rows: Vec<RecordIndexRow>) -> Value {
        Value::Array(
            rows.into_iter()
                .map(|(a, b, c, d, e)| json!([a, b, c, d, e]))
                .collect(),
        )
    }

    /// `jsonable` for `dict[int, str]`: sorted pairs, or `{}` when empty.
    fn int_map_json(map: &BTreeMap<u32, String>) -> Value {
        if map.is_empty() {
            json!({})
        } else {
            Value::Array(map.iter().map(|(k, v)| json!([k, v])).collect())
        }
    }

    fn bylang_json(map: &BTreeMap<String, BTreeMap<u32, String>>) -> Value {
        Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), int_map_json(v)))
                .collect(),
        )
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn sub(
        signature: &str,
        data: &[u8],
        semantic: Option<&str>,
    ) -> (String, Vec<u8>, Option<String>) {
        (
            signature.to_owned(),
            data.to_vec(),
            semantic.map(str::to_owned),
        )
    }

    fn le4(value: u32) -> Vec<u8> {
        value.to_le_bytes().to_vec()
    }

    fn zstr(text: &str) -> Vec<u8> {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        bytes
    }

    fn mrec(
        signature: &str,
        form_id: u32,
        edid: Option<&str>,
        full: Option<&str>,
        extra: Vec<(String, Vec<u8>, Option<String>)>,
    ) -> NewRecord {
        let mut subrecords = Vec::new();
        subrecords.extend(edid.map(|e| sub("EDID", &zstr(e), None)));
        subrecords.extend(full.map(|f| sub("FULL", &zstr(f), None)));
        subrecords.extend(extra);
        NewRecord {
            signature: signature.to_owned(),
            form_id,
            subrecords,
            ..NewRecord::default()
        }
    }

    fn found_by_edid(plugin: &Plugin, edid_lower: &str) -> RecordSummary {
        let key = plugin.eid_index().unwrap()[edid_lower][0].clone();
        let form_id = u32::from_str_radix(key.rsplit(':').next().unwrap(), 16).unwrap();
        plugin.record_summary(form_id).unwrap().unwrap()
    }

    #[test]
    fn props_and_queries() {
        let Some(mut r) = Replay::new(
            "props_and_queries",
            &[
                "Base.esm",
                "Child.esp",
                "Clean.esp",
                "MissingMaster.esp",
                "Search.esp",
                "Corrupt.esp",
            ],
        ) else {
            return;
        };
        let mut plugins: HashMap<String, Plugin> = ["Base.esm", "Child.esp", "Clean.esp"]
            .iter()
            .map(|n| (n.to_string(), r.load(n)))
            .collect();
        while let Some((op, args)) = r.next_step() {
            let plugin_arg = || &plugins[str_arg(&args, "plugin")];
            let result: StepResult = (|| {
                let (base, child) = (&plugins["Base.esm"], &plugins["Child.esp"]);
                Ok(match op.as_str() {
                    "props" => {
                        let p = plugin_arg();
                        let header = p.header()?;
                        json!({
                            "plugin_name": p.name(), "game": p.game(), "masters": header.masters, "header_masters": header.masters,
                            "master_sizes": header.master_sizes, "version": header.version, "next_object_id": header.next_object_id,
                            "author": header.author, "description": header.description, "flags": header.flags,
                            "is_localized": header.is_localized, "is_localized_prop": p.is_localized()?, "header_size": p.header_size()?,
                            "record_count": p.record_count()?, "len": p.record_count()?, "group_signatures": p.group_signatures()?,
                        })
                    }
                    "records" => Value::Array(
                        plugin_arg()
                            .records()?
                            .into_iter()
                            .map(|s| summary_json(Some(s)))
                            .collect(),
                    ),
                    "record_index_rows_all" => {
                        rows_json(plugin_arg().record_index_rows(None, None)?)
                    }
                    "record_index_rows_sig_upper" | "record_index_rows_sig_lower" => {
                        let sigs = string_list(&args, "signatures").unwrap();
                        let sigs: Vec<&str> = sigs.iter().map(String::as_str).collect();
                        rows_json(base.record_index_rows(Some(&sigs), None)?)
                    }
                    "record_index_rows_form_keys"
                    | "record_index_rows_both_filters"
                    | "record_index_rows_child_key_forms" => {
                        let keys = string_list(&args, "form_keys").unwrap();
                        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
                        let sigs = string_list(&args, "signatures");
                        let sigs: Option<Vec<&str>> = sigs
                            .as_ref()
                            .map(|s| s.iter().map(String::as_str).collect());
                        let target = if op == "record_index_rows_child_key_forms" {
                            child
                        } else {
                            base
                        };
                        rows_json(target.record_index_rows(sigs.as_deref(), Some(&keys))?)
                    }
                    "get_record_by_form_id" => {
                        summary_json(plugin_arg().record_summary(u32_arg(&args, "form_id"))?)
                    }
                    "get_referenced_form_ids" => {
                        json!(base.referenced_form_ids(u32_arg(&args, "form_id"))?)
                    }
                    "get_referencing_form_ids" => {
                        json!(base.referencing_form_ids(u32_arg(&args, "form_id"))?)
                    }
                    "get_form_id_chain" => json!(base.form_id_chain(u32_arg(&args, "form_id"))?),
                    "get_referencing_child_to_master" => {
                        json!(child.referencing_form_ids(u32_arg(&args, "form_id"))?)
                    }
                    "get_addon_nodes_by_index_id" => Value::Array(
                        base.addon_nodes_by_index_id(u32_arg(&args, "index_id"))?
                            .into_iter()
                            .map(|s| summary_json(Some(s)))
                            .collect(),
                    ),
                    "get_addon_node_by_index_id" => summary_json(
                        base.addon_nodes_by_index_id(u32_arg(&args, "index_id"))?
                            .into_iter()
                            .next(),
                    ),
                    "normalize_form_id" => {
                        let mut out = Vec::new();
                        for raw in [
                            0u32,
                            0x802,
                            0x0000_0802,
                            0x0100_0800,
                            0xFF00_0800,
                            0x0200_0800,
                            0x14,
                        ] {
                            let f = child.normalize_form_id(raw)?;
                            out.push(json!({"raw": raw, "ref": {"plugin_name": f.plugin, "object_id": f.object_id}}));
                        }
                        Value::Array(out)
                    }
                    "encode_form_ref" => {
                        let pair = args["ref"].as_array().unwrap();
                        let form_ref =
                            FormRef::new(pair[0].as_str(), pair[1].as_u64().unwrap() as u32);
                        json!(child.encode_form_ref(&form_ref, false)?)
                    }
                    "encode_form_ref_unknown_no_add" => json!(
                        child.encode_form_ref(&FormRef::new(Some("Unknown.esm"), 0x10), false)?
                    ),
                    "encode_form_ref_unknown_add_missing" => json!(
                        child.encode_form_ref(&FormRef::new(Some("Unknown.esm"), 0x10), true)?
                    ),
                    "load_game_override" => {
                        let opts = LoadOptions {
                            game: Some("skyrimse".into()),
                            ..LoadOptions::default()
                        };
                        json!(Plugin::load(&r.path("Base.esm"), &opts)?.game())
                    }
                    "load_lazy_index" => {
                        let opts = LoadOptions {
                            lazy_index: true,
                            ..LoadOptions::default()
                        };
                        let p = Plugin::load(&r.path("Base.esm"), &opts)?;
                        json!({"name": p.name(), "rc": p.record_count()?, "eid": p.eid_index()?, "rows": rows_json(p.record_index_rows(None, None)?),
                               "stats": p.index_stats()?})
                    }
                    "load_missing_master_plugin" => {
                        let p =
                            Plugin::load(&r.path("MissingMaster.esp"), &LoadOptions::default())?;
                        json!({"masters": p.masters()?, "rc": p.record_count()?})
                    }
                    "load_missing_file" => {
                        Plugin::load(&r.path("Nope.esp"), &LoadOptions::default())?;
                        Value::Null
                    }
                    "load_corrupt" => {
                        Plugin::load(&r.path("Corrupt.esp"), &LoadOptions::default())?;
                        Value::Null
                    }
                    "to_bytes_sha" => json!(sha256_hex(&base.to_bytes()?)),
                    "to_bytes_equals_disk" => {
                        json!(base.to_bytes()? == fs::read(r.path("Base.esm")).unwrap())
                    }
                    "from_bytes_roundtrip" => {
                        let disk = fs::read(r.path("Child.esp")).unwrap();
                        let p = Plugin::from_bytes(&disk, "Child.esp", Some("fo4"))?;
                        json!({"name": p.name(), "game": p.game(), "rc": p.record_count()?, "same": p.to_bytes()? == disk})
                    }
                    "from_bytes_garbage" => {
                        Plugin::from_bytes(b"garbage-bytes", "X.esp", Some("fo4"))?;
                        Value::Null
                    }
                    other => panic!("unhandled op {other}"),
                })
            })();
            let lookup = |n: &str| plugins.get(n);
            r.check(&op, result, &lookup);
        }
        plugins.clear();
        r.finish();
    }

    #[test]
    fn search_and_indexes() {
        let Some(mut r) = Replay::new(
            "search_and_indexes",
            &["Search.esp", "Base.esm", "Child.esp"],
        ) else {
            return;
        };
        let (search, base, child) = (
            r.load("Search.esp"),
            r.load("Base.esm"),
            r.load("Child.esp"),
        );
        let mut child_phase = false;
        while let Some((op, args)) = r.next_step() {
            child_phase |= op == "collect_assets_with_masters";
            let result: StepResult = (|| {
                let hits_for_key = |fk: &str| {
                    if fk.starts_with("Base") || !child_phase {
                        &base
                    } else {
                        &child
                    }
                };
                Ok(match op.as_str() {
                    "search_records" => {
                        let mut options = SearchOptions::default();
                        if let Some(mode) = args.get("mode").and_then(Value::as_str) {
                            options.mode = mode.to_owned();
                        }
                        options.match_full = args
                            .get("match_full")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        options.read_full = args
                            .get("read_full")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        options.case_sensitive = args
                            .get("case_sensitive")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        options.limit = args
                            .get("limit")
                            .and_then(Value::as_u64)
                            .map(|n| n as usize);
                        options.signatures = string_list(&args, "signatures").unwrap_or_default();
                        let hits = search.search_records(str_arg(&args, "pattern"), &options)?;
                        Value::Array(
                            hits.into_iter()
                                .map(|h| json!({"form_id": h.form_id, "signature": h.signature, "editor_id": h.editor_id, "full_name": h.full_name}))
                                .collect(),
                        )
                    }
                    "eid_index" => json!(search.eid_index()?),
                    "index_stats" => json!(search.index_stats()?),
                    "assets_by_kind" => json!(search.assets_by_kind(str_arg(&args, "kind"))?),
                    "collect_assets_all" => {
                        Value::Array(search.collect_assets(&[], None, None, None)?)
                    }
                    "collect_assets_kinds" => Value::Array(search.collect_assets(
                        &[],
                        string_list(&args, "asset_kinds"),
                        None,
                        None,
                    )?),
                    "collect_assets_signatures" => Value::Array(search.collect_assets(
                        &[],
                        None,
                        string_list(&args, "signatures"),
                        None,
                    )?),
                    "collect_assets_form_keys" => Value::Array(search.collect_assets(
                        &[],
                        None,
                        None,
                        string_list(&args, "form_keys"),
                    )?),
                    "collect_assets_with_masters" => {
                        Value::Array(child.collect_assets(&[&base], None, None, None)?)
                    }
                    "eid_index_child" => json!(child.eid_index()?),
                    "index_stats_child" => json!(child.index_stats()?),
                    "index_stats_base" => json!(base.index_stats()?),
                    "get_referenced_form_keys" => json!(
                        hits_for_key(str_arg(&args, "form_key"))
                            .referenced_form_keys(str_arg(&args, "form_key"))?
                    ),
                    "get_referencing_form_keys" => json!(
                        hits_for_key(str_arg(&args, "form_key"))
                            .referencing_form_keys(str_arg(&args, "form_key"))?
                    ),
                    "get_referenced_form_keys_by_subrecord"
                    | "get_referenced_form_keys_by_subrecord_other"
                    | "get_referenced_form_keys_by_subrecord_lvlo" => {
                        json!(base.referenced_form_keys_by_subrecord(
                            str_arg(&args, "form_key"),
                            str_arg(&args, "sub")
                        )?)
                    }
                    "search_records_no_handle" => Value::Null,
                    other => panic!("unhandled op {other}"),
                })
            })();
            if op == "search_records_no_handle" {
                r.not_applicable(&op, json!([]));
                continue;
            }
            r.check(&op, result, &|_| None);
        }
        r.finish();
    }

    #[test]
    fn header_and_masters() {
        let Some(mut r) = Replay::new(
            "header_and_masters",
            &["Base.esm", "Child.esp", "Clean.esp"],
        ) else {
            return;
        };
        let mut p = Plugin::new("B21_Hdr.esp", "fo4").unwrap();
        p.add_master("Fallout4.esm", 0).unwrap();
        let child = r.load("Child.esp");
        let q = Plugin::new("B21_Chain.esp", "fo4").unwrap();
        let q2 = Plugin::new("B21_Chain2.esp", "fo4").unwrap();
        q2.add_master("Other.esm", 0).unwrap();
        while let Some((op, args)) = r.next_step() {
            let result: StepResult = (|| {
                Ok(match op.as_str() {
                    "new_state" => {
                        let h = p.header()?;
                        json!({"masters": h.masters, "version": h.version, "next": h.next_object_id, "flags": h.flags, "header_size": p.header_size()?,
                               "game": p.game(), "name": p.name(), "rc": p.record_count()?})
                    }
                    "header_set" => {
                        let attr = str_arg(&args, "attr");
                        p.set_header_field(attr, &args["value"])?;
                        let h = p.header()?;
                        match attr {
                            "author" => json!(h.author),
                            "description" => json!(h.description),
                            "flags" => json!(h.flags),
                            "version" => json!(h.version),
                            "next_object_id" => json!(h.next_object_id),
                            "is_localized" => json!(h.is_localized),
                            other => panic!("attr {other}"),
                        }
                    }
                    "header_masters_assign" | "masters_prop_assign" => {
                        p.set_header_field("masters", &args["value"])?;
                        Value::Null
                    }
                    "header_master_sizes_assign" => {
                        p.set_header_field("master_sizes", &args["value"])?;
                        Value::Null
                    }
                    "add_master" => {
                        p.add_master(
                            str_arg(&args, "name"),
                            args.get("size").and_then(Value::as_u64).unwrap_or(0),
                        )?;
                        let h = p.header()?;
                        json!([h.masters, h.master_sizes])
                    }
                    "add_master_duplicate" | "add_master_case_variant" => {
                        p.add_master(str_arg(&args, "name"), 0)?;
                        json!(p.masters()?)
                    }
                    "set_masters_reorder" => {
                        let pairs: Vec<(String, u64)> = args["masters"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|m| (m[0].as_str().unwrap().to_owned(), m[1].as_u64().unwrap()))
                            .collect();
                        p.set_masters(&pairs)?;
                        json!(p.masters()?)
                    }
                    "header_size_set" => {
                        p.set_header_size(u32_arg(&args, "value"))?;
                        Value::Null
                    }
                    "allocate_form_id" => json!([
                        p.allocate_form_id()?,
                        p.allocate_form_id()?,
                        p.allocate_form_id()?
                    ]),
                    "next_object_id_after_allocate" => json!(p.header()?.next_object_id),
                    "new_record" => {
                        let fid = p.allocate_form_id()?;
                        json!({"sig": str_arg(&args, "signature"), "fid": fid, "fv": if p.header_size()? == 24 { json!(0) } else { Value::Null }})
                    }
                    "new_record_explicit_fid" => {
                        json!({"sig": str_arg(&args, "signature"), "fid": u32_arg(&args, "form_id")})
                    }
                    "new_plugin_defaults" => {
                        let t = Plugin::new("B21_G.esp", str_arg(&args, "game"))?;
                        t.add_master("X.esm", 0)?;
                        let h = t.header()?;
                        json!({"version": h.version, "header_size": t.header_size()?, "game": t.game(), "flags": h.flags, "next": h.next_object_id, "masters": h.masters})
                    }
                    "new_plugin_header_size_arg" => {
                        Plugin::new("B21_H.esp", "fo4")?
                            .set_header_size(u32_arg(&args, "header_size"))?;
                        Value::Null
                    }
                    "ensure_source_chain_with_source" | "ensure_source_chain_without_source" => {
                        q.ensure_source_chain(
                            &child,
                            args["include_source_plugin"].as_bool().unwrap(),
                        )?;
                        json!(q.masters()?)
                    }
                    "ensure_source_chain_incompatible_prefix" => {
                        q2.ensure_source_chain(&child, true)?;
                        json!(q2.masters()?)
                    }
                    "save_and_reload_header" => {
                        let out = r.path("persist.esp");
                        p.save(Some(&out))?;
                        let reloaded = Plugin::load(&out, &LoadOptions::default())?;
                        let h = reloaded.header()?;
                        json!({"masters": h.masters, "author": h.author, "flags": h.flags, "version": h.version, "next": h.next_object_id,
                               "sha": sha256_hex(&fs::read(&out).unwrap())})
                    }
                    "header_getattr_passthrough" => Value::Null,
                    other => panic!("unhandled op {other}"),
                })
            })();
            if op == "header_getattr_passthrough" {
                r.not_applicable(&op, json!({"bogus_attr": "<missing>", "form_version": "<missing>", "num_records": "<missing>", "version_control": "<missing>"}));
                continue;
            }
            let lookup = |n: &str| match n {
                "B21_Hdr.esp" => Some(&p),
                "B21_Chain.esp" => Some(&q),
                "B21_Chain2.esp" => Some(&q2),
                _ => None,
            };
            r.check(&op, result, &lookup);
        }
        r.finish();
    }

    #[test]
    fn record_edit() {
        let Some(mut r) = Replay::new("record_edit", &["Base.esm", "Child.esp"]) else {
            return;
        };
        let p = Plugin::new("B21_Edit.esp", "fo4").unwrap();
        p.add_master("Fallout4.esm", 0).unwrap();
        let data = [0x0a, 0, 0, 0, 0, 0, 0x80, 0x3f];
        let r1 = mrec(
            "MISC",
            0xFF00_0800,
            Some("B21_Item"),
            Some("Item Name"),
            vec![sub("DATA", &data, None)],
        );
        let kwda = [le4(0x800), le4(0xFF00_0800)].concat();
        let r2 = mrec(
            "WEAP",
            0xFF00_0801,
            Some("B21_Weap"),
            None,
            vec![
                sub("KWDA", &kwda, Some("formid_array")),
                sub("CNAM", &le4(0xFF00_0800), Some("formid")),
            ],
        );
        let mut doc = Value::Null;
        let q = Plugin::new("B21_Index.esp", "fo4").unwrap();
        q.add_record(mrec("MISC", 0xFF00_0800, Some("B21_Misc"), None, vec![]))
            .unwrap();
        q.add_record(mrec("STAT", 0xFF00_0801, Some("B21_Static"), None, vec![]))
            .unwrap();
        let mut big = Plugin::new("B21_ParallelIo.esp", "fo4").unwrap();
        for i in 0..64u32 {
            let payload = vec![i as u8; 20 * 1024];
            big.add_record(mrec(
                "MISC",
                0xFF00_0800 + i,
                Some(&format!("B21_Record{i:02}")),
                None,
                vec![sub("DATA", &payload, None)],
            ))
            .unwrap();
        }
        while let Some((op, args)) = r.next_step() {
            let result: StepResult = (|| {
                Ok(match op.as_str() {
                    "add_record_1" => json!(p.add_record(r1.clone())?),
                    "add_record_2" => json!(p.add_record(r2.clone())?),
                    "add_record_duplicate_form_id" => json!(p.add_record(mrec(
                        "MISC",
                        0xFF00_0800,
                        Some("B21_Dup"),
                        None,
                        vec![]
                    ))?),
                    "add_record_allocating" => {
                        let fid = p.allocate_form_id()?;
                        json!(p.add_record(NewRecord {
                            signature: "STAT".into(),
                            form_id: fid,
                            form_version: Some(0),
                            version2: Some(0),
                            ..NewRecord::default()
                        })?)
                    }
                    "record_count" => json!(p.record_count()?),
                    "get_record" => summary_json(p.record_summary(u32_arg(&args, "form_id"))?),
                    "read_authoring_record_misc"
                    | "read_authoring_record_misc_keep"
                    | "read_authoring_record_weap"
                    | "read_authoring_record_weap_keep"
                    | "read_authoring_record_local_id"
                    | "read_authoring_record_missing"
                    | "read_back_after_upsert" => {
                        let keep = args
                            .get("keep_present_fields")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let read = p
                            .read_authoring_record(u32_arg(&args, "form_id"), keep)?
                            .unwrap_or(Value::Null);
                        if doc.is_null() && op == "read_authoring_record_misc" {
                            doc = read.clone();
                            doc["signature"] = json!("MISC");
                        }
                        read
                    }
                    "authoring_doc_shape" => doc.clone(),
                    "upsert_authoring_record_existing" => {
                        let mut edited = doc.clone();
                        edited["eid"] = json!("B21_ItemEdited");
                        json!(p.upsert_authoring_record(&edited)?)
                    }
                    "upsert_authoring_record_new" => {
                        let mut fresh = doc.clone();
                        fresh["form_id"] = json!("000F10");
                        fresh["eid"] = json!("B21_Brand_New");
                        json!(p.upsert_authoring_record(&fresh)?)
                    }
                    "upsert_authoring_record_not_json_object" => {
                        json!(p.upsert_authoring_record(&json!({"bogus": 1}))?)
                    }
                    "remove_record_by_record" | "remove_record_again" => {
                        json!(p.remove_record(r2.form_id)?)
                    }
                    "remove_record_by_form_id_full"
                    | "remove_record_by_form_id_object_id"
                    | "remove_record_by_form_id_unknown" => {
                        json!(p.remove_record_by_form_id(u32_arg(&args, "form_id"))?)
                    }
                    "group_signatures" => json!(p.group_signatures()?),
                    "record_index_rows_signature_filter" => {
                        rows_json(q.record_index_rows(Some(&["stat"]), None)?)
                    }
                    "record_index_rows_form_key_order" => {
                        let keys = string_list(&args, "form_keys").unwrap();
                        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
                        rows_json(q.record_index_rows(None, Some(&keys))?)
                    }
                    "save_big" => {
                        let target = r.path("B21_ParallelIo.esp");
                        big.save(Some(&target))?;
                        let bytes = fs::read(&target).unwrap();
                        json!({"size": bytes.len(), "sha": sha256_hex(&bytes)})
                    }
                    "load_big_save_roundtrip" => {
                        let source = r.path("B21_ParallelIo.esp");
                        let mut loaded = Plugin::load(&source, &LoadOptions::default())?;
                        let copy = r.path("B21_ParallelIoRoundtrip.esp");
                        loaded.save(Some(&copy))?;
                        json!({"same": fs::read(&copy).unwrap() == fs::read(&source).unwrap(), "rc": loaded.record_count()?})
                    }
                    "save_without_path" => json!(big.save(None)?.to_string_lossy()),
                    "close_idempotent" => {
                        let mut t = Plugin::new("B21_Close.esp", "fo4")?;
                        json!([t.close(), t.close()])
                    }
                    other => panic!("unhandled op {other}"),
                })
            })();
            let lookup = |n: &str| match n {
                "B21_Edit.esp" => Some(&p),
                "B21_Index.esp" => Some(&q),
                _ => None,
            };
            r.check(&op, result, &lookup);
        }
        r.finish();
    }

    #[test]
    fn copy_record() {
        let Some(mut r) = Replay::new(
            "copy_record",
            &["Src.esp", "Tgt.esp", "Base.esm", "Child.esp", "Clean.esp"],
        ) else {
            return;
        };
        let (src, tgt, tgt2) = (r.load("Src.esp"), r.load("Tgt.esp"), r.load("Tgt.esp"));
        let (base, child, clean) = (r.load("Base.esm"), r.load("Child.esp"), r.load("Clean.esp"));
        let rec = found_by_edid(&src, "b21_copyme");
        let rec_a = {
            let mut others: Vec<u32> = src
                .records()
                .unwrap()
                .into_iter()
                .filter(|s| s.editor_id.as_deref() != Some("B21_CopyMe"))
                .map(|s| s.form_id)
                .collect();
            others.sort();
            src.record_summary(others[0]).unwrap().unwrap()
        };
        let copied_with_context = |target: &Plugin, copied: Option<RecordSummary>| -> StepResult {
            let copied = copied.unwrap();
            let f = target.normalize_form_id(copied.form_id)?;
            Ok(
                json!({"copied": summary_json(Some(copied)), "masters": target.masters()?, "ref": {"plugin": f.plugin, "oid": f.object_id}}),
            )
        };
        while let Some((op, args)) = r.next_step() {
            let result: StepResult = (|| match op.as_str() {
                "eid_index_src" => Ok(json!(src.eid_index()?)),
                "copy_override" => copied_with_context(&tgt, tgt.copy_override(&src, rec.form_id)?),
                "copy_override_again" => Ok(summary_json(tgt.copy_override(&src, rec.form_id)?)),
                "copy_record_new_id" => {
                    copied_with_context(&tgt2, tgt2.copy_record(&src, rec.form_id)?)
                }
                "copy_record_twice_gets_new_ids" => {
                    let first = tgt2.copy_record(&src, rec.form_id)?.unwrap().form_id;
                    let second = tgt2.copy_record(&src, rec.form_id)?.unwrap().form_id;
                    Ok(json!([first, second]))
                }
                "copy_dependency_a" => Ok(summary_json(tgt2.copy_record(&src, rec_a.form_id)?)),
                "copy_override_base_to_clean" => {
                    let record = found_by_edid(&base, &str_arg(&args, "edid").to_lowercase());
                    let first = tgt.copy_override(&base, record.form_id)?;
                    Ok(summary_json(if first.is_some() {
                        clean.copy_override(&base, record.form_id)?
                    } else {
                        first
                    }))
                }
                "copy_record_child_to_clean" => Ok(summary_json(
                    clean.copy_record(&child, found_by_edid(&child, "b21_childlist").form_id)?,
                )),
                "copy_override_child_to_clean" => Ok(summary_json(
                    clean.copy_override(&child, found_by_edid(&child, "b21_childitem").form_id)?,
                )),
                "copy_record_missing_source_form" => {
                    Ok(summary_json(clean.copy_record(&base, 0xFF00_0FFF)?))
                }
                "copy_record_no_native_source" => {
                    let mut detached = Plugin::new("x.esp", "fo4")?;
                    detached.close();
                    clean.copy_record(&detached, rec.form_id)?;
                    Ok(Value::Null)
                }
                other => panic!("unhandled op {other}"),
            })();
            let lookup = |n: &str| match n {
                "Tgt.esp" => Some(&tgt),
                "Tgt2" => Some(&tgt2),
                "Clean.esp" => Some(&clean),
                _ => None,
            };
            r.check(&op, result, &lookup);
        }
        r.finish();
    }

    fn files_in(dir: &Path) -> Vec<fs::DirEntry> {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .map(|d| d.flatten().collect())
            .unwrap_or_default();
        entries.sort_by_key(|e| e.file_name());
        entries
    }

    fn hex_map(dir: &Path) -> Value {
        Value::Object(
            files_in(dir)
                .into_iter()
                .map(|e| {
                    (
                        e.file_name().to_string_lossy().into_owned(),
                        json!(hex::encode(fs::read(e.path()).unwrap())),
                    )
                })
                .collect(),
        )
    }

    #[test]
    fn localized() {
        let Some(mut r) = Replay::new("localized", &["Loc.esp"]) else {
            return;
        };
        let mut p = Plugin::new("B21_Loc.esp", "fo4").unwrap();
        p.add_master("Fallout4.esm", 0).unwrap();
        p.set_header_field("is_localized", &json!(true)).unwrap();
        p.add_record(mrec(
            "MISC",
            0xFF00_0800,
            Some("B21_L1"),
            None,
            vec![sub("FULL", &le4(1), None)],
        ))
        .unwrap();
        p.add_record(mrec(
            "WEAP",
            0xFF00_0801,
            Some("B21_L2"),
            None,
            vec![sub("FULL", &le4(2), None), sub("DESC", &le4(3), None)],
        ))
        .unwrap();
        let not_localized = Plugin::new("B21_NotLoc.esp", "fo4").unwrap();
        let out_dir = r.path("out");
        let out2_dir = r.path("out2");
        fs::create_dir_all(&out_dir).unwrap();
        fs::create_dir_all(&out2_dir).unwrap();
        let out = out_dir.join("B21_Loc.esp");
        let strings = |m: &[(u32, &str)]| -> HashMap<u32, String> {
            m.iter().map(|(k, v)| (*k, v.to_string())).collect()
        };
        while let Some((op, args)) = r.next_step() {
            let result: StepResult = (|| {
                Ok(match op.as_str() {
                    "initial" => {
                        let s = p.localized_strings()?;
                        json!({"loc": p.is_localized()?, "strings": int_map_json(&s.strings), "bylang": bylang_json(&s.by_language), "tt": int_map_json(&s.table_types)})
                    }
                    "set_localized_strings_en" => {
                        p.set_localized_strings(strings(&[(1, "One"), (2, "Two")]), None, None)?;
                        let s = p.localized_strings()?;
                        json!([int_map_json(&s.strings), bylang_json(&s.by_language)])
                    }
                    "set_localized_strings_with_table_types" => {
                        p.set_localized_strings(
                            strings(&[(3, "A long description")]),
                            Some("en"),
                            Some(strings(&[(3, "dlstrings")])),
                        )?;
                        let s = p.localized_strings()?;
                        json!([int_map_json(&s.strings), int_map_json(&s.table_types)])
                    }
                    "set_localized_strings_by_language" => {
                        let tables = HashMap::from([
                            (
                                "en".to_owned(),
                                strings(&[(1, "One"), (2, "Two"), (3, "Desc")]),
                            ),
                            ("fr".to_owned(), strings(&[(1, "Un"), (2, "Deux")])),
                            ("German".to_owned(), strings(&[(1, "Eins")])),
                        ]);
                        p.set_localized_strings_by_language(
                            tables,
                            Some("en"),
                            Some(strings(&[(3, "dlstrings")])),
                        )?;
                        let s = p.localized_strings()?;
                        json!([bylang_json(&s.by_language), int_map_json(&s.table_types)])
                    }
                    "resolve_string" => {
                        json!(p.resolve_string(u32_arg(&args, "id"), args["language"].as_str())?)
                    }
                    "resolve_string_values" => {
                        json!(p.resolve_string_values(u32_arg(&args, "id"))?)
                    }
                    "set_localized_field_values" => {
                        let values = HashMap::from([
                            ("en".to_owned(), "Five".to_owned()),
                            ("French".to_owned(), "Cinq".to_owned()),
                        ]);
                        p.set_localized_field_values(5, values, Some("en"), Some("ilstrings"))?;
                        json!([
                            p.resolve_string_values(5)?,
                            int_map_json(&p.localized_strings()?.table_types)
                        ])
                    }
                    "allocate_localized_string_id_default" => {
                        json!(p.allocate_localized_string_id(1)?)
                    }
                    "allocate_localized_string_id_start_used"
                    | "allocate_localized_string_id_start_high" => {
                        json!(p.allocate_localized_string_id(u32_arg(&args, "preferred_start"))?)
                    }
                    "save_writes_string_tables" => {
                        p.save(Some(&out))?;
                        let tables: Vec<Value> = files_in(&out_dir.join("Strings"))
                            .into_iter()
                            .map(|e| {
                                let bytes = fs::read(e.path()).unwrap();
                                json!({"name": e.file_name().to_string_lossy(), "size": bytes.len(), "sha": sha256_hex(&bytes)})
                            })
                            .collect();
                        json!({"plugin_sha": sha256_hex(&fs::read(&out).unwrap()), "strings": tables})
                    }
                    "save_localized_strings_explicit_path" => {
                        let mut paths: Vec<String> = p
                            .save_localized_strings(Some(&out2_dir.join("B21_Loc.esp")))?
                            .iter()
                            .map(|path| r.relative(&path.to_string_lossy()))
                            .collect();
                        paths.sort();
                        json!(paths)
                    }
                    "save_localized_strings_default_path" => {
                        let mut paths: Vec<String> = p
                            .save_localized_strings(None)?
                            .iter()
                            .map(|path| path.to_string_lossy().replace('/', "\\"))
                            .collect();
                        paths.sort();
                        json!(paths)
                    }
                    "save_localized_strings_not_localized" => {
                        json!(not_localized.save_localized_strings(Some(&r.path("x.esp")))?)
                    }
                    "reload_with_sibling_strings" => {
                        let l = Plugin::load(&out, &LoadOptions::default())?;
                        let s = l.localized_strings()?;
                        json!({"loc": l.is_localized()?, "en": l.resolve_string(1, None)?, "fr": l.resolve_string(1, Some("fr"))?,
                               "values": l.resolve_string_values(1)?, "bylang": bylang_json(&s.by_language), "tt": int_map_json(&s.table_types)})
                    }
                    "reload_with_strings_dir_arg" => {
                        let opts = LoadOptions {
                            strings_dir: Some(out_dir.join("Strings")),
                            language: Some("fr".into()),
                            ..LoadOptions::default()
                        };
                        let l = Plugin::load(&out, &opts)?;
                        json!({"one": l.resolve_string(1, None)?, "strings": int_map_json(&l.localized_strings()?.strings)})
                    }
                    "reload_with_strings_dirs_list" => {
                        let opts = LoadOptions {
                            strings_dirs: vec![r.path("nope"), out_dir.join("Strings")],
                            ..LoadOptions::default()
                        };
                        json!({"one": Plugin::load(&out, &opts)?.resolve_string(1, None)?})
                    }
                    "load_fixture_Loc_esp" => {
                        let l = r.load("Loc.esp");
                        json!({"loc": l.is_localized()?, "strings": int_map_json(&l.localized_strings()?.strings)})
                    }
                    "replace_plugin_with_localized_sidecars" => {
                        let d = r.path("replace");
                        fs::create_dir_all(d.join("Strings")).unwrap();
                        fs::write(d.join("tmp.esp"), b"temp-plugin").unwrap();
                        fs::write(d.join("Target.esp"), b"old-plugin").unwrap();
                        for (name, data) in [
                            ("tmp_en.strings", &b"s-en"[..]),
                            ("tmp_fr.dlstrings", b"d-fr"),
                            ("TMP_de.ilstrings", b"i-de"),
                            ("other_en.strings", b"keep"),
                            ("tmp_readme.txt", b"txt"),
                        ] {
                            fs::write(d.join("Strings").join(name), data).unwrap();
                        }
                        replace_plugin_with_localized_sidecars(
                            &d.join("tmp.esp"),
                            &d.join("Target.esp"),
                        )?;
                        let files: Vec<String> = files_in(&d)
                            .iter()
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .collect();
                        json!({"files": files, "strings": hex_map(&d.join("Strings")), "target": hex::encode(fs::read(d.join("Target.esp")).unwrap())})
                    }
                    "replace_plugin_with_localized_sidecars_no_strings_dir" => {
                        let d = r.path("replace2");
                        fs::create_dir_all(&d).unwrap();
                        fs::write(d.join("tmp.esp"), b"t").unwrap();
                        replace_plugin_with_localized_sidecars(
                            &d.join("tmp.esp"),
                            &d.join("T.esp"),
                        )?;
                        json!(
                            files_in(&d)
                                .iter()
                                .map(|e| e.file_name().to_string_lossy().into_owned())
                                .collect::<Vec<_>>()
                        )
                    }
                    other => panic!("unhandled op {other}"),
                })
            })();
            let lookup = |n: &str| (n == "B21_Loc.esp").then_some(&p);
            r.check(&op, result, &lookup);
        }
        p.close();
        r.finish();
    }

    #[test]
    fn misc_api_edges() {
        let Some(mut r) = Replay::new("misc_api_edges", &["Base.esm"]) else {
            return;
        };
        let base = r.load("Base.esm");
        while let Some((op, args)) = r.next_step() {
            let result: StepResult = (|| {
                Ok(match op.as_str() {
                    "context_manager_closes" => {
                        let mut p = r.load("Base.esm");
                        p.close();
                        json!(p.close())
                    }
                    "plugin_name_after_load" => json!(base.name()),
                    "file_path_after_load" => {
                        json!(base.file_path().map(|p| p.to_string_lossy().into_owned()))
                    }
                    "walk_dependencies_default_policy_rejected" => {
                        base.walk_dependencies(&[], &["Base.esm:000803"], "{}", true)?
                    }
                    "walk_dependencies_policy" => base.walk_dependencies(
                        &[],
                        &["Base.esm:000803", "Base.esm:000804"],
                        r#"{"reverse_passes": []}"#,
                        args["strict"].as_bool().unwrap(),
                    )?,
                    "collect_worldspace_terrain_ids_none" => {
                        let mut ids = base.collect_worldspace_terrain_ids("Nope", 0, 0, 1, 1)?;
                        // wall-clock timings: only their keys are stable
                        for ms in ids["timing"].as_object_mut().unwrap().values_mut() {
                            *ms = json!(0);
                        }
                        ids
                    }
                    "root_items_len"
                    | "groups_labels"
                    | "find_top_group_present"
                    | "find_top_group_absent" => Value::Null,
                    other => panic!("unhandled op {other}"),
                })
            })();
            match op.as_str() {
                "root_items_len" => r.not_applicable(&op, json!(0)),
                "groups_labels" => r.not_applicable(&op, json!([])),
                "find_top_group_present" | "find_top_group_absent" => {
                    r.not_applicable(&op, Value::Null)
                }
                _ => r.check(&op, result, &|_| None),
            }
        }
        r.finish();
    }
}
