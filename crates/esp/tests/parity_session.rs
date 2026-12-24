//! Replays the recorded `g3/session` goldens for the session-level cases (`creation_lib.esp.editor.session` /
//! `conflicts`) through `editor::EditorSession`. Skips when `MK_PARITY_DIR` is unset.
//!
//! Editing-op cases (formid_ops, masters_ops, cleanup, header_flags, override*, patch, reachable_*, validate*) belong to
//! `parity_editor_ops`. The single `validate` step inside `load_missing_master` is counted as skipped.

mod common;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use esp_authoring_core::editor::{
    ConflictReport, ConflictScanner, EditorSession, GamePathSource, GamePaths, SessionOptions,
    detect_game,
};
use esp_authoring_core::plugin_api::RecordSummary;
use serde_json::{Value, json};

use common::parity_dir;
use common::replay::{Replay, StepResult, handle, lp_json, sess_view};

fn lp_list(s: &EditorSession, handles: &[u64]) -> Value {
    Value::Array(handles.iter().map(|h| lp_json(s.get_by_handle(*h).unwrap())).collect())
}

fn new_session(search: &[&Path], auto_scan: bool, lazy: bool) -> EditorSession {
    EditorSession::new(SessionOptions {
        master_search_paths: search.iter().map(|p| p.to_path_buf()).collect(),
        auto_scan_conflicts: auto_scan,
        lazy_masters: lazy,
        ..SessionOptions::default()
    })
}

impl Replay {
    fn located(&self, found: Option<(u64, RecordSummary)>) -> Value {
        match found {
            None => Value::Null,
            Some((h, r)) => json!({"plugin": self.name(h), "summary": {"editor_id": r.editor_id, "form_id": r.form_id,
                                                                          "signature": r.signature}}),
        }
    }

    fn pairs(&self, items: Vec<(u64, u32)>) -> Value {
        Value::Array(items.into_iter().map(|(h, f)| json!([self.name(h), f])).collect())
    }
}

struct FakeSettings(HashMap<&'static str, GamePaths>);

impl GamePathSource for FakeSettings {
    fn game_paths(&self, game: &str) -> GamePaths {
        self.0.get(game).cloned().unwrap_or_default()
    }
}

macro_rules! rep {
    ($case:expr, $copy:expr) => {
        match Replay::new("parity_session", $case, Some($copy)) {
            Some(r) => r,
            None => return,
        }
    };
}

fn run_load(r: &mut Replay, s: &mut EditorSession, op: &str, name: &str, game: Option<&str>, as_master: Option<bool>) {
    let result = s.load(&r.path(name), game, as_master).map(lp_json);
    let log = s.take_log();
    r.step(op, result, log, s);
}

fn run_view(r: &mut Replay, s: &mut EditorSession, op: &str) {
    let log = s.take_log();
    r.step(op, Ok(sess_view(s)), log, s);
}

#[test]
fn load_basic() {
    let mut r = rep!("load_basic", &Replay::main_fixtures_static());
    let dir = r.dir.clone();
    let mut s = new_session(&[&dir], false, false);
    run_load(&mut r, &mut s, "load", "Child.esp", None, None);
    run_view(&mut r, &mut s, "session_view");
    run_load(&mut r, &mut s, "load_again_same_path", "Child.esp", None, None);
    run_load(&mut r, &mut s, "load_explicit_game", "Clean.esp", Some("fo4"), None);
    run_load(&mut r, &mut s, "load_as_master_flag", "Child2.esp", None, Some(true));
    run_load(&mut r, &mut s, "load_missing_file", "Nope.esp", None, None);
    let corrupt = r.fixtures.join("Corrupt.esp");
    run_load(&mut r, &mut s, "load_corrupt", corrupt.to_str().unwrap(), None, None);
    run_view(&mut r, &mut s, "session_view");
    let base = handle(&s, "Base.esm");
    s.set_active(base);
    r.step("set_active", Ok(Value::Null), s.take_log(), &s);
    run_view(&mut r, &mut s, "active_after_set_active");
    s.set_active(999_999);
    r.step("set_active_unknown", Ok(Value::Null), s.take_log(), &s);
    run_view(&mut r, &mut s, "active_after_unknown");
    let child = handle(&s, "Child.esp");
    r.step("get_by_handle", Ok(lp_json(s.get_by_handle(child).unwrap())), vec![], &s);
    r.step("get_by_handle_unknown", Ok(s.get_by_handle(424_242).map_or(Value::Null, lp_json)), vec![], &s);
    let upper = PathBuf::from(r.path("Child.esp").to_string_lossy().to_uppercase());
    r.step("get_by_path_relative_case", Ok(s.get_by_path(&upper).map_or(Value::Null, lp_json)), vec![], &s);
    r.step("get_by_name_casefold", Ok(s.get_by_name("CHILD.esp").map_or(Value::Null, lp_json)), vec![], &s);
    r.step("get_by_name_unknown", Ok(s.get_by_name("Zzz.esp").map_or(Value::Null, lp_json)), vec![], &s);
    let result = s.close(base, false).map(|()| Value::Null);
    r.step("close_required_master", result, vec![], &s);
    let clean = handle(&s, "Clean.esp");
    let result = s.close(clean, false).map(|()| Value::Null);
    r.step("close_leaf", result, vec![], &s);
    run_view(&mut r, &mut s, "session_view");
    let result = s.close(base, true).map(|()| Value::Null);
    r.step("close_with_dependents", result, vec![], &s);
    run_view(&mut r, &mut s, "session_view");
    let result = s.close(777_777, false).map(|()| Value::Null);
    r.step("close_unknown", result, vec![], &s);
    s.close_all();
    r.step("close_all", Ok(Value::Null), vec![], &s);
    run_view(&mut r, &mut s, "session_view");
    r.finish();
}

impl Replay {
    fn main_fixtures_static() -> Vec<&'static str> {
        vec!["Base.esm", "Child.esp", "Child2.esp", "Bad.esp", "Clean.esp", "MissingMaster.esp"]
    }
}

#[test]
fn load_lazy_masters() {
    let mut r = rep!("load_lazy_masters", &Replay::main_fixtures_static());
    let dir = r.dir.clone();
    let mut s = new_session(&[&dir], false, true);
    run_load(&mut r, &mut s, "load_child_lazy", "Child.esp", None, None);
    run_load(&mut r, &mut s, "load_bad_lazy", "Bad.esp", None, None);
    run_view(&mut r, &mut s, "session_view");
    let found = s.resolve_form_id(0x802, None).unwrap();
    r.step("resolve_in_lazy_master", Ok(r.located(found)), vec![], &s);
    let base = handle(&s, "Base.esm");
    r.step("referencing_lazy_master", Ok(r.pairs(s.referencing(0x800, Some(base)))), vec![], &s);
    r.finish();
}

#[test]
fn load_missing_master() {
    let mut r = rep!("load_missing_master", &Replay::main_fixtures_static());
    let dir = r.dir.clone();
    let mut s = new_session(&[&dir], false, false);
    run_load(&mut r, &mut s, "load", "MissingMaster.esp", None, None);
    run_view(&mut r, &mut s, "session_view");
    let h = handle(&s, "MissingMaster.esp");
    let key = s.form_key(h, 0x0200_0800).map_or(Value::Null, |(n, f)| json!([n, f]));
    r.step("form_key_missing_master_index", Ok(key), vec![], &s);
    r.skip("validate");
    r.finish();
}

#[test]
fn load_search_paths() {
    let mut r = rep!("load_search_paths", &["Child.esp"]);
    let dir = r.dir.clone();
    fs::create_dir(dir.join("sub")).unwrap();
    fs::copy(r.fixtures.join("Base.esm"), dir.join("sub/Base.esm")).unwrap();
    let mut s = new_session(&[], false, false);
    run_load(&mut r, &mut s, "load_no_search_path_master_missing", "Child.esp", None, None);
    run_view(&mut r, &mut s, "session_view");

    let sub = dir.join("sub");
    let mut s2 = new_session(&[&sub], false, false);
    let result = s2.load(&r.path("Child.esp"), None, None).map(lp_json).map(|lp| {
        json!([lp, s2.plugins().iter().map(|p| p.plugin_name.clone()).collect::<Vec<_>>()])
    });
    let log = s2.take_log();
    r.step("load_with_search_path_sub", result, log, &s);
    s2.close_all();

    fs::create_dir(dir.join("Data")).unwrap();
    fs::copy(r.fixtures.join("Base.esm"), dir.join("Data/Base.esm")).unwrap();
    let mut s3 = new_session(&[&dir], false, false);
    fs::rename(r.path("Child.esp"), sub.join("Child.esp")).unwrap();
    let result = s3.load(&sub.join("Child.esp"), None, None).map(lp_json).map(|lp| {
        json!([lp, s3.plugins().iter().map(|p| p.plugin_name.clone()).collect::<Vec<_>>()])
    });
    let log = s3.take_log();
    r.step("load_with_search_path_data_subdir", result, log, &s);
    r.finish();
}

#[test]
fn load_folder() {
    let mut copy = Replay::main_fixtures_static();
    copy.extend(["Corrupt.esp", "plugins.txt", "hdr_v10_ambiguous.esp"]);
    let mut r = rep!("load_folder", &copy);
    let dir = r.dir.clone();
    let all = [".esp", ".esm", ".esl"];
    let mut s = new_session(&[&dir], false, false);
    let result = s.load_folder(&dir, None, None, &all).map(|hs| lp_list(&s, &hs));
    let log = s.take_log();
    r.step("load_folder_default", result, log, &s);
    run_view(&mut r, &mut s, "session_view");
    s.close_all();

    let mut s2 = new_session(&[&dir], false, false);
    let plugins_txt = r.path("plugins.txt");
    let result = s2.load_folder(&dir, Some(&plugins_txt), None, &all).map(|hs| lp_list(&s2, &hs));
    let log = s2.take_log();
    r.step("load_folder_with_order_file", result, log, &s);
    let order = json!({"plugins": s2.plugins().iter().map(|p| p.plugin_name.clone()).collect::<Vec<_>>()});
    r.step("session_view_order_file", Ok(order), vec![], &s);
    s2.close_all();

    let mut s3 = new_session(&[&dir], false, false);
    let result = s3.load_folder(&dir, None, None, &[".esm"]).map(|hs| lp_list(&s3, &hs));
    let log = s3.take_log();
    r.step("load_folder_extensions_esm_only", result, log, &s);
    s3.close_all();

    let mut s4 = new_session(&[&dir], false, false);
    let result = s4.load_folder(&dir.join("nope"), None, None, &all).map(|_| Value::Null);
    r.step("load_folder_not_a_dir", result, vec![], &s);
    let absent = dir.join("absent.txt");
    let result = s4.load_folder(&dir, Some(&absent), None, &all).map(|hs| lp_list(&s4, &hs));
    let log = s4.take_log();
    r.step("load_folder_missing_order_file", result, log, &s);
    s4.close_all();
    r.finish();
}

#[test]
fn import_load_order() {
    let mut copy = Replay::main_fixtures_static();
    copy.push("plugins.txt");
    let mut r = rep!("import_load_order", &copy);
    let dir = r.dir.clone();
    let mut s = new_session(&[&dir], false, false);
    for name in ["Child.esp", "Child2.esp", "Clean.esp"] {
        run_load(&mut r, &mut s, "load", name, None, None);
    }
    let order = |s: &EditorSession| -> StepResult {
        Ok(Value::Array(s.plugins().iter().map(|p| json!([p.plugin_name, p.load_order_index])).collect()))
    };
    r.step("order_before", order(&s), vec![], &s);
    s.import_load_order(&r.path("plugins.txt"));
    r.step("import_load_order", Ok(Value::Null), s.take_log(), &s);
    r.step("order_after", order(&s), vec![], &s);
    fs::write(r.path("empty.txt"), "# only comment\n\n").unwrap();
    s.import_load_order(&r.path("empty.txt"));
    r.step("import_empty_file_noop", Ok(Value::Null), s.take_log(), &s);
    r.step("order_after_empty", order(&s), vec![], &s);
    s.import_load_order(&r.path("absent.txt"));
    r.step("import_missing_file_noop", Ok(Value::Null), s.take_log(), &s);
    fs::write(r.path("rev.txt"), "*Clean.esp\n*child2.ESP\n").unwrap();
    s.import_load_order(&r.path("rev.txt"));
    r.step("import_partial_file_case_insensitive", Ok(Value::Null), s.take_log(), &s);
    r.step("order_after_partial", order(&s), vec![], &s);
    r.finish();
}

#[test]
fn detect_game_cases() {
    let Some(parity) = parity_dir() else { return };
    let golden: Value =
        serde_json::from_str(&fs::read_to_string(parity.join("g3/session/detect_game.json")).unwrap()).unwrap();
    let names: Vec<String> = golden["fixtures"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()).collect();
    let copy: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut r = rep!("detect_game", &copy);
    let dir = r.dir.clone();
    let empty = new_session(&[], false, false);
    let child = r.path("Child.esp");
    let fake = |entries: Vec<(&'static str, GamePaths)>| FakeSettings(entries.into_iter().collect());
    let own = |root: bool, extracted: bool, additional: bool| GamePaths {
        root_dir: root.then(|| dir.clone()),
        extracted_dir: extracted.then(|| dir.clone()),
        additional_paths: if additional { vec![dir.clone()] } else { vec![] },
    };
    for i in 0..r.steps.len() {
        let op = r.steps[i]["op"].as_str().unwrap().to_owned();
        let args = r.steps[i]["args"].clone();
        let arg_path = args["path"].as_str().map(|p| r.path(p));
        let fallback = args["fallback"].as_str().unwrap_or("fo4").to_owned();
        let found = match op.as_str() {
            "detect_game_dir_sidecar" => {
                fs::write(dir.join(".game"), "  StarField \n").unwrap();
                detect_game(&child, None, "fo4")
            }
            "detect_game_empty_dir_sidecar" => {
                fs::write(dir.join(".game"), "\n").unwrap();
                let found = detect_game(&child, None, "fo4");
                fs::remove_file(dir.join(".game")).unwrap();
                found
            }
            "detect_game_path_heuristic_root_dir" => {
                detect_game(&child, Some(&fake(vec![("skyrimse", own(true, false, false))])), "fo4")
            }
            "detect_game_path_heuristic_extracted_dir_first_game_wins" => detect_game(
                &child,
                Some(&fake(vec![("fo76", own(false, true, false)), ("fo4", own(true, false, false))])),
                "fo4",
            ),
            "detect_game_path_heuristic_additional_paths" => {
                detect_game(&child, Some(&fake(vec![("fnv", own(false, false, true))])), "fo4")
            }
            "detect_game_path_heuristic_no_match_falls_through" => {
                detect_game(&r.path("hdr_v096.esp"), Some(&fake(vec![])), "fo4")
            }
            _ => detect_game(&arg_path.unwrap(), None, &fallback),
        };
        r.step(&op, Ok(json!(found)), vec![], &empty);
    }
    r.finish();
}

#[test]
fn resolve_and_refs() {
    let mut r = rep!("resolve_and_refs", &Replay::main_fixtures_static());
    let dir = r.dir.clone();
    let mut s = new_session(&[&dir], false, false);
    for name in ["Child.esp", "Child2.esp", "Clean.esp"] {
        run_load(&mut r, &mut s, "load", name, None, None);
    }
    let h: HashMap<&str, u64> =
        ["Base.esm", "Child.esp", "Child2.esp", "Clean.esp"].into_iter().map(|n| (n, handle(&s, n))).collect();

    macro_rules! located {
        ($op:expr, $fid:expr, $src:expr) => {{
            let found = s.resolve_form_id($fid, $src).unwrap();
            r.step($op, Ok(r.located(found)), vec![], &s);
        }};
    }
    located!("resolve_nosrc_base_misc", 0x802, None);
    located!("resolve_nosrc_child_own", 0x0100_0800, None);
    located!("resolve_nosrc_missing", 0xFFF, None);
    located!("resolve_nosrc_cached_second_call", 0x802, None);
    for n in ["Child.esp", "Child2.esp", "Clean.esp", "Base.esm"] {
        located!("resolve_with_source", 0x802, Some(h[n]));
    }
    located!("resolve_with_source_partial_skipped", 0x806, Some(h["Child.esp"]));
    located!("resolve_with_source_formid_zero", 0, Some(h["Child.esp"]));
    located!("resolve_with_source_index_out_of_range", 0x0700_0800, Some(h["Child.esp"]));
    located!("resolve_with_source_unknown_handle", 0x802, Some(31_337));
    located!("resolve_with_source_child_own_record", 0x0100_0800, Some(h["Child.esp"]));
    for (fid, src) in
        [(0x800, "Base.esm"), (0x802, "Base.esm"), (0x802, "Child.esp"), (0x0100_0800, "Child.esp"), (0x805, "Base.esm"), (0xFFF, "Base.esm")]
    {
        r.step("referencing_with_source", Ok(r.pairs(s.referencing(fid, Some(h[src])))), vec![], &s);
    }
    r.step("referencing_no_source", Ok(r.pairs(s.referencing(0x802, None))), vec![], &s);
    r.step("referencing_unknown_source", Ok(r.pairs(s.referencing(0x802, Some(5150)))), vec![], &s);
    for fid in [0x803, 0x804, 0x808, 0x0100_0801, 0xFFF] {
        let ids = s.referenced(fid);
        r.step("referenced", Ok(json!(ids)), vec![], &s);
    }
    let key_json = |k: Option<(String, u32)>| k.map_or(Value::Null, |(n, f)| json!([n, f]));
    for (n, fid) in [
        ("Base.esm", 0x802),
        ("Child.esp", 0x802),
        ("Child.esp", 0x0100_0800),
        ("Child.esp", 0xFF00_0800),
        ("Child.esp", 0x0200_0800),
        ("Base.esm", 0xFF00_0800),
        ("Base.esm", 0x0100_0800),
        ("Clean.esp", 0x0100_0801),
    ] {
        r.step("form_key", Ok(key_json(s.form_key(h[n], fid))), vec![], &s);
    }
    r.step("form_key_unknown_handle", Ok(key_json(s.form_key(1234, 0x802))), vec![], &s);
    for (n, key, fid) in [
        ("Child.esp", "base.esm", 0x802),
        ("Child.esp", "child.esp", 0x800),
        ("Base.esm", "base.esm", 0x802),
        ("Base.esm", "child.esp", 0x800),
        ("Clean.esp", "clean.esp", 0x801),
    ] {
        r.step("local_form_id", Ok(json!(s.local_form_id(h[n], &(key.to_owned(), fid)))), vec![], &s);
    }
    r.step("local_form_id_unknown_handle", Ok(json!(s.local_form_id(1234, &("base.esm".into(), 1)))), vec![], &s);
    s.invalidate_form_id(0x802);
    r.step("invalidate_form_id", Ok(Value::Null), vec![], &s);
    for fid in [0x802, 0x803, 0x806, 0x0100_0800, 0xFFF] {
        let status = s.conflict_status(fid);
        r.step("conflict_status", Ok(json!(status.as_str())), vec![], &s);
    }
    for (n, fid) in [
        ("Base.esm", 0x802),
        ("Child.esp", 0x802),
        ("Child2.esp", 0x803),
        ("Child.esp", 0x803),
        ("Clean.esp", 0x802),
        ("Child.esp", 0x0100_0800),
    ] {
        r.step("conflict_role", Ok(json!(s.conflict_role(h[n], fid))), vec![], &s);
    }
    r.finish();
}

#[test]
fn auto_scan() {
    let mut r = rep!("auto_scan", &Replay::main_fixtures_static());
    let dir = r.dir.clone();
    let mut s = new_session(&[&dir], true, false);
    run_load(&mut r, &mut s, "load_base", "Base.esm", None, None);
    r.step("last_scan_after_base", Ok(r.scan_json(s.last_conflict_scan.as_ref())), vec![], &s);
    run_load(&mut r, &mut s, "load_child", "Child.esp", None, None);
    r.step("last_scan_after_child", Ok(r.scan_json(s.last_conflict_scan.as_ref())), vec![], &s);
    run_load(&mut r, &mut s, "load_child2", "Child2.esp", None, None);
    r.step("last_scan_after_child2", Ok(r.scan_json(s.last_conflict_scan.as_ref())), vec![], &s);
    let child2 = handle(&s, "Child2.esp");
    let result = s.close(child2, false).map(|()| Value::Null);
    r.step("close_child2", result, vec![], &s);
    s.close_all();
    r.step("close_all_clears_scan_not", Ok(Value::Null), vec![], &s);
    r.step("last_scan_after_close_all", Ok(r.scan_json(s.last_conflict_scan.as_ref())), vec![], &s);
    r.finish();
}

#[test]
fn conflict_scan() {
    let mut r = rep!("conflict_scan", &Replay::main_fixtures_static());
    let dir = r.dir.clone();
    let mut s = new_session(&[&dir], false, false);
    let scan = |s: &EditorSession, sigs: Option<&[String]>, cancel: Option<&AtomicBool>| {
        ConflictScanner.scan(s, sigs, cancel)
    };
    let sigs = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let result = scan(&s, None, None).map(|sc| r.scan_json(Some(&sc)));
    r.step("scan_empty_session", result, vec![], &s);
    for name in ["Child.esp", "Child2.esp", "Bad.esp"] {
        run_load(&mut r, &mut s, "load", name, None, None);
    }
    let result = scan(&s, None, None).map(|sc| r.scan_json(Some(&sc)));
    r.step("scan_all", result, vec![], &s);
    for (op, list) in [
        ("scan_signatures_WEAP", vec!["WEAP"]),
        ("scan_signatures_QUST_MISC", vec!["QUST", "MISC"]),
        ("scan_signatures_none_match", vec!["NPC_"]),
    ] {
        let list = sigs(&list);
        let result = scan(&s, Some(&list), None).map(|sc| r.scan_json(Some(&sc)));
        r.step(op, result, vec![], &s);
    }
    let cancelled = AtomicBool::new(true);
    let result = scan(&s, None, Some(&cancelled)).map(|sc| r.scan_json(Some(&sc)));
    r.step("scan_cancelled", result, vec![], &s);

    let sc = scan(&s, None, None).unwrap();
    let child = handle(&s, "Child.esp");
    let opt = |rep: Option<&ConflictReport>| rep.map_or(Value::Null, |x| r.report_json(x));
    let lookups = json!({
        "reports_for_MISC": sc.reports_for("MISC").iter().map(|x| x.form_id).collect::<Vec<_>>(),
        "reports_for_none": sc.reports_for("NPC_").iter().map(|x| x.form_id).collect::<Vec<_>>(),
        "report_for_child_misc": opt(sc.report_for(child, 0x802)),
        "report_for_child_own": opt(sc.report_for(child, 0x0100_0800)),
        "iter_len": sc.reports().len(),
    });
    // reports_for order follows the winner-key index; insertion order is not part of the contract.
    let mut lookups = lookups;
    if let Some(ids) = lookups["reports_for_MISC"].as_array_mut() {
        let mut v: Vec<u64> = ids.iter().filter_map(Value::as_u64).collect();
        v.sort_unstable();
        *ids = v.into_iter().map(Value::from).collect();
    }
    r.step("scan_lookup_helpers", Ok(lookups), vec![], &s);
    let result = s.run_conflict_scan().map(|sc| r.scan_json(Some(sc)));
    r.step("run_conflict_scan_sets_last", result, vec![], &s);
    r.finish();
}
