//! Shared `g3/session` golden replay: golden loader, handle resolution, return/error/log/state/plugin_after
//! comparison and the `EspError` -> Python exception-name mapping. Used by `parity_session` and `parity_editor_ops`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use esp_authoring_core::editor::{
    ConflictReport, ConflictScan, EditorSession, LoadedPlugin, OverrideEntry, SessionOptions,
};
use esp_authoring_core::error::EspError;
use esp_authoring_core::plugin_runtime::plugin_handle_export_plugin_text_native;
use serde_json::{Map, Value, json};

use super::{parity_dir, json_mismatch};

pub type StepResult = Result<Value, EspError>;

pub struct Replay {
    pub label: &'static str,
    pub case: String,
    pub steps: Vec<Value>,
    pub next: usize,
    pub dir: PathBuf,
    pub dir_text: String,
    pub fixtures: PathBuf,
    _guard: tempfile::TempDir,
    pub names: HashMap<u64, String>,
    pub failures: Vec<String>,
    pub skipped: Vec<String>,
}

fn scratch_root() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap().join("tmp").join("parity_replay");
    fs::create_dir_all(&root).unwrap();
    root
}

pub fn error_parts(err: &EspError) -> (&'static str, String) {
    match err {
        EspError::Value(m) => ("ValueError", m.clone()),
        EspError::Io(m) => ("OSError", m.clone()),
        EspError::Key(m) => ("KeyError", format!("'{m}'")),
        // Python's PatchError is a RuntimeError subclass.
        EspError::Runtime(m) if m == "plugin_name is required" => ("PatchError", m.clone()),
        EspError::Runtime(m) => ("RuntimeError", m.clone()),
    }
}

pub fn lp_json(p: &LoadedPlugin) -> Value {
    json!({"plugin_name": p.plugin_name, "path_name": p.path.file_name().unwrap_or_default().to_string_lossy(),
           "game": p.game, "is_master": p.is_master, "load_order_index": p.load_order_index})
}

pub fn sess_view(s: &EditorSession) -> Value {
    json!({"plugins": s.plugins().iter().map(lp_json).collect::<Vec<_>>(),
           "active": s.active().map(|p| p.plugin_name.clone())})
}

pub fn state_json(s: &EditorSession) -> Value {
    let mut out = Map::new();
    for p in s.plugins() {
        let header = p.plugin().header().unwrap();
        out.insert(
            p.plugin_name.clone(),
            json!({"masters": header.masters, "master_sizes": header.master_sizes, "header_flags": header.flags,
                   "next_object_id": header.next_object_id, "record_count": p.plugin().record_count().unwrap(),
                   "game": p.game}),
        );
    }
    Value::Object(out)
}

pub fn handle(s: &EditorSession, name: &str) -> u64 {
    s.get_by_name(name).unwrap_or_else(|| panic!("{name} not loaded")).handle
}

/// A golden handle argument: a plugin name, or a raw (bogus) handle number; `"... (active)"` means none.
pub fn handle_arg(s: &EditorSession, arg: &Value) -> Option<u64> {
    match arg {
        Value::String(name) if name.ends_with("(active)") => None,
        Value::String(name) => Some(handle(s, name)),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

impl Replay {
    /// Loads `g3/session/<case>.json` and copies fixtures into a fresh temp dir: `copy` if given, else the
    /// golden's own `fixtures` list. `None` when `MK_PARITY_DIR` is unset.
    pub fn new(label: &'static str, case: &str, copy: Option<&[&str]>) -> Option<Replay> {
        let parity = parity_dir()?;
        let golden: Value =
            serde_json::from_str(&fs::read_to_string(parity.join("g3/session").join(format!("{case}.json"))).unwrap())
                .unwrap();
        let guard = tempfile::Builder::new().prefix(case).tempdir_in(scratch_root()).unwrap();
        let dir = guard.path().canonicalize().unwrap();
        let dir = PathBuf::from(dir.to_string_lossy().trim_start_matches(r"\\?\"));
        let fixtures = parity.join("g3/fixtures");
        let listed: Vec<String>;
        let copy: Vec<&str> = match copy {
            Some(copy) => copy.to_vec(),
            None => {
                listed = golden["fixtures"].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_owned()).collect();
                listed.iter().map(String::as_str).collect()
            }
        };
        for name in copy {
            fs::copy(fixtures.join(name), dir.join(name)).unwrap();
        }
        Some(Replay {
            label,
            case: case.to_owned(),
            steps: golden["steps"].as_array().unwrap().clone(),
            next: 0,
            dir_text: dir.to_string_lossy().into_owned(),
            dir,
            fixtures,
            _guard: guard,
            names: HashMap::new(),
            failures: Vec::new(),
            skipped: Vec::new(),
        })
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub fn args(&self) -> Value {
        self.steps[self.next]["args"].clone()
    }

    pub fn op(&self) -> String {
        self.steps[self.next]["op"].as_str().unwrap().to_owned()
    }

    pub fn normalize(&self, value: Value) -> Value {
        match value {
            Value::String(text) => Value::String(text.replace(&self.dir_text, "<TMP>")),
            Value::Array(items) => Value::Array(items.into_iter().map(|v| self.normalize(v)).collect()),
            Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, self.normalize(v))).collect()),
            other => other,
        }
    }

    pub fn name(&self, handle: u64) -> String {
        self.names.get(&handle).cloned().unwrap_or_else(|| format!("<handle?{handle}>"))
    }

    pub fn sync(&mut self, s: &EditorSession) {
        for p in s.plugins() {
            self.names.insert(p.handle, p.plugin_name.clone());
        }
    }

    pub fn entry_json(&self, e: &OverrideEntry) -> Value {
        json!({"plugin": self.name(e.plugin_handle), "plugin_name": e.plugin_name, "load_order_index": e.load_order_index,
               "form_id": e.form_id, "payload_hash": e.payload_hash, "is_partial": e.is_partial})
    }

    pub fn report_json(&self, r: &ConflictReport) -> Value {
        json!({"form_id": r.form_id, "signature": r.signature, "editor_id": r.editor_id, "status": r.status.as_str(),
               "mergeable": r.mergeable, "chain": r.chain.iter().map(|e| self.entry_json(e)).collect::<Vec<_>>(),
               "winner": self.entry_json(r.winner()), "master_entry": self.entry_json(r.master_entry())})
    }

    pub fn scan_json(&self, scan: Option<&ConflictScan>) -> Value {
        let Some(scan) = scan else { return Value::Null };
        let mut reports = scan.reports();
        reports.sort_by_key(|r| (r.signature.clone(), r.form_id, r.chain.first().map_or(0, |e| e.form_id)));
        let mut by_handle: Vec<(String, u32, String, u32)> = scan
            .by_handle_form_id()
            .map(|((h, f), r)| (self.name(h), f, r.signature.clone(), r.form_id))
            .collect();
        by_handle.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        let mut by_key: Vec<(String, u32)> = scan.by_record_key().map(|((h, f), _)| (self.name(h), f)).collect();
        by_key.sort();
        let mut keys: Vec<u32> = scan.by_form_id().map(|(k, _)| k).collect();
        keys.sort_unstable();
        json!({"len": scan.len(), "reports": reports.iter().map(|r| self.report_json(r)).collect::<Vec<_>>(),
               "by_form_id_keys": keys, "by_signature": scan.by_signature(),
               "by_handle_form_id": by_handle.iter().map(|(n, f, s, r)| json!([n, f, s, r])).collect::<Vec<_>>(),
               "by_record_key": by_key.iter().map(|(n, f)| json!([n, f])).collect::<Vec<_>>()})
    }

    /// Like [`Replay::step_next`], but first checks the golden step is the expected `op`.
    pub fn step(&mut self, op: &str, result: StepResult, log: Vec<String>, main: &EditorSession) {
        if self.steps[self.next]["op"] != op {
            let tag = format!("[{} #{} {op}]", self.case, self.next);
            self.failures.push(format!("{tag} op mismatch, golden {}", self.steps[self.next]["op"]));
            self.next += 1;
            return;
        }
        self.step_next(result, log, main);
    }

    /// Checks the next golden step: return value or error, log, the main session's state and `plugin_after`.
    pub fn step_next(&mut self, result: StepResult, log: Vec<String>, main: &EditorSession) {
        let expected = self.steps[self.next].clone();
        let tag = format!("[{} #{} {}]", self.case, self.next, expected["op"].as_str().unwrap());
        self.next += 1;
        self.sync(main);
        match (expected.get("return_value"), expected.get("error"), result) {
            (Some(want), _, Ok(got)) => {
                if let Some(diff) = json_mismatch(want, &self.normalize(got)) {
                    self.failures.push(format!("{tag} return_value {diff}"));
                }
            }
            (Some(want), _, Err(err)) => self.failures.push(format!("{tag} expected {want}, got error {err}")),
            (None, Some(want), Err(err)) => {
                let (mut kind, message) = error_parts(&err);
                // Python raises FileNotFoundError for a missing folder; EspError has no such kind.
                if kind == "OSError" && want["type"] == "FileNotFoundError" {
                    kind = "FileNotFoundError";
                }
                let got = json!({"type": kind, "message": self.normalize(Value::String(message))});
                if let Some(diff) = json_mismatch(want, &got) {
                    self.failures.push(format!("{tag} error {diff}"));
                }
            }
            (None, Some(want), Ok(got)) => self.failures.push(format!("{tag} expected error {want}, got {got}")),
            (None, None, _) => self.failures.push(format!("{tag} golden has neither value nor error")),
        }
        if let Some(diff) = json_mismatch(&expected["log"], &self.normalize(json!(log))) {
            self.failures.push(format!("{tag} log {diff}"));
        }
        if let Some(diff) = json_mismatch(&expected["state"], &state_json(main)) {
            self.failures.push(format!("{tag} state {diff}"));
        }
        if let Some(after) = expected.get("plugin_after").and_then(Value::as_object) {
            for (name, want) in after {
                let got = match main.get_by_name(name) {
                    Some(lp) => {
                        let text = plugin_handle_export_plugin_text_native(lp.handle, "lossless", "json").unwrap();
                        self.normalize(serde_json::from_str(&text).unwrap())
                    }
                    None => Value::Null,
                };
                if let Some(diff) = json_mismatch(want, &got) {
                    self.failures.push(format!("{tag} plugin_after {name}: {diff}"));
                }
            }
        }
    }

    pub fn step_session(&mut self, result: StepResult, s: &mut EditorSession) {
        let log = s.take_log();
        self.step_next(result, log, s);
    }

    /// Replays the next golden `load` step (`args.path`, `args.game`).
    pub fn load(&mut self, s: &mut EditorSession) {
        let args = self.args();
        let path = self.dir.join(args["path"].as_str().unwrap());
        let result = s.load(&path, args["game"].as_str(), None).map(lp_json);
        self.step_session(result, s);
    }

    pub fn skip(&mut self, op: &str) {
        assert_eq!(self.steps[self.next]["op"], op);
        self.next += 1;
        self.skipped.push(format!("{}#{}", self.case, op));
    }

    pub fn finish(self) {
        assert_eq!(self.next, self.steps.len(), "{}: golden steps left unreplayed", self.case);
        let total = self.steps.len();
        eprintln!(
            "{} {}: {} / {total} steps passed, {} skipped ({:?})",
            self.label,
            self.case,
            total - self.skipped.len() - self.failures.len().min(total),
            self.skipped.len(),
            self.skipped
        );
        assert!(self.failures.is_empty(), "{} failures:\n{}", self.failures.len(), self.failures.join("\n"));
    }

    /// Replays every golden step of `case` against a default-options session whose search path is the fixture dir.
    /// `exec` runs one non-`load` op and returns its JSON return value.
    pub fn run_exec(
        label: &'static str,
        case: &str,
        mut exec: impl FnMut(&Replay, &mut EditorSession, &str, &Value) -> StepResult,
    ) {
        let Some(mut r) = Replay::new(label, case, None) else { return };
        let mut s = EditorSession::new(SessionOptions {
            master_search_paths: vec![r.dir.clone()],
            auto_scan_conflicts: false,
            ..SessionOptions::default()
        });
        while r.next < r.steps.len() {
            let (op, args) = (r.op(), r.args());
            if op == "load" || op == "load_many" {
                r.load(&mut s);
                continue;
            }
            let result = exec(&r, &mut s, &op, &args);
            r.step_session(result, &mut s);
        }
        r.finish();
    }

    /// Resolves a golden handle argument: a plugin name, or a raw integer (an unknown handle).
    pub fn handle_value(&self, s: &EditorSession, arg: &Value) -> u64 {
        match arg {
            Value::String(name) => handle(s, name),
            other => other.as_u64().unwrap_or_else(|| panic!("bad handle arg {other}")),
        }
    }

    pub fn handles(&self, s: &EditorSession, arg: &Value) -> Vec<u64> {
        arg.as_array().unwrap().iter().map(|h| self.handle_value(s, h)).collect()
    }
}
