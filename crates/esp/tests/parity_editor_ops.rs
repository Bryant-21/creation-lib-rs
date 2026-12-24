//! Replays the recorded `g3/session` goldens for the override, patch, reachable and reference-info ops
//! (`creation_lib.esp.editor.{override,patch,reachable,reference_info}`). Skips when `MK_PARITY_DIR` is unset.
//! Also replays the goldens (formid_ops, masters_ops, cleanup, header_flags) through the shared harness.

mod common;

use std::path::Path;

use esp_authoring_core::editor::override_ops::{copy_as_new, copy_as_override};
use esp_authoring_core::editor::patch::{
    add_winner_to_patch, add_winners_to_patch, automerge_to_patch, clear_patch_target, create_patch_plugin,
    ensure_patch_masters,
};
use esp_authoring_core::editor::reachable::{build_reachable_set, find_orphan_records};
use esp_authoring_core::editor::reference_info::build_reference_index;
use esp_authoring_core::editor::{ConflictReport, EditorSession, SessionOptions};
use esp_authoring_core::error::EspError;
use serde_json::{Value, json};

use common::replay::{Replay, handle, handle_arg, sess_view};

fn new_session(search: &[&Path], default_game: &str) -> EditorSession {
    EditorSession::new(SessionOptions {
        master_search_paths: search.iter().map(|p| p.to_path_buf()).collect(),
        auto_scan_conflicts: false,
        default_game: default_game.to_owned(),
        ..SessionOptions::default()
    })
}

macro_rules! rep {
    ($case:expr) => {
        match Replay::new("parity_editor_ops", $case, None) {
            Some(r) => r,
            None => return,
        }
    };
}

fn run_override_case(case: &str) {
    let mut r = rep!(case);
    let dir = r.dir.clone();
    let mut s = new_session(&[&dir], "fo4");
    while r.next < r.steps.len() {
        let (op, args) = (r.op(), r.args());
        if op == "load" {
            r.load(&mut s);
            continue;
        }
        if op == "set_active_clean" {
            let clean = handle(&s, "Clean.esp");
            s.set_active(clean);
            r.step_session(Ok(Value::Null), &mut s);
            continue;
        }
        let source = args["source"].as_u64().unwrap() as u32;
        let deep = args["deep"].as_bool().unwrap_or(false);
        let target = args.get("target").and_then(|t| handle_arg(&s, t));
        let source_handle = args.get("source_handle").and_then(|h| handle_arg(&s, h));
        let result = if op == "copy_no_active_plugin" {
            let mut empty = new_session(&[&dir], "fo4");
            let result = copy_as_override(&mut empty, source, deep, target, source_handle);
            r.step_next(result.map(|ids| json!(ids)), empty.take_log(), &s);
            continue;
        } else if op.starts_with("copy_as_new") {
            copy_as_new(&mut s, source, deep, target, source_handle)
        } else {
            copy_as_override(&mut s, source, deep, target, source_handle)
        };
        r.step_session(result.map(|ids| json!(ids)), &mut s);
    }
    r.finish();
}

#[test]
fn override_case() {
    run_override_case("override");
}

#[test]
fn override_master_order() {
    run_override_case("override_master_order");
}

#[test]
fn patch() {
    let mut r = rep!("patch");
    let dir = r.dir.clone();
    let mut s = new_session(&[&dir], "fo4");
    let mut patch = 0_u64;
    let sorted_reports = |s: &EditorSession| -> Vec<ConflictReport> {
        let mut reports: Vec<ConflictReport> =
            s.last_conflict_scan.as_ref().unwrap().reports().into_iter().cloned().collect();
        reports.sort_by_key(|rep| (rep.signature.clone(), rep.form_id));
        reports
    };
    while r.next < r.steps.len() {
        let (op, args) = (r.op(), r.args());
        match op.as_str() {
            "load" => r.load(&mut s),
            "create_patch_empty_name" | "create_patch_plugin" | "create_patch2" | "create_patch_explicit_game"
            | "create_patch_game_from_active" => {
                let name = args["plugin_name"].as_str().unwrap();
                let set_as_target = args["set_as_target"].as_bool().unwrap_or(true);
                let result = create_patch_plugin(&mut s, name, args["game"].as_str(), set_as_target);
                if let (Ok(h), "create_patch_plugin" | "create_patch2") = (&result, op.as_str()) {
                    patch = *h;
                }
                let result = result.map(|_| json!("<handle>"));
                r.step_session(result, &mut s);
            }
            "session_view_after_patch" | "session_view_patch2" | "session_final_view" => {
                let mut view = sess_view(&s);
                let fields = view.as_object_mut().unwrap();
                match op.as_str() {
                    "session_view_after_patch" => {
                        fields.insert("patch".into(), json!(s.patch_handle() == Some(patch)));
                    }
                    "session_view_patch2" => {
                        fields.insert("patch_is_first".into(), json!(s.patch_handle() != Some(patch)));
                    }
                    _ => {}
                }
                r.step_session(Ok(view), &mut s);
            }
            "ensure_patch_masters" => {
                let names: Vec<String> =
                    args["names"].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_owned()).collect();
                ensure_patch_masters(&mut s, patch, names.iter().map(String::as_str));
                r.step_session(Ok(Value::Null), &mut s);
            }
            "scan" => {
                let result = s.run_conflict_scan().map(|_| ());
                for p in s.plugins() {
                    r.names.insert(p.handle, p.plugin_name.clone());
                }
                let result = result.map(|()| r.scan_json(s.last_conflict_scan.as_ref()));
                r.step_session(result, &mut s);
            }
            "add_winner_to_patch_weap" | "add_winner_to_patch_again" | "add_winner_to_patch_not_found" => {
                let result = add_winner_to_patch(&mut s, patch, args["form_id"].as_u64().unwrap() as u32);
                r.step_session(result.map(|b| json!(b)), &mut s);
            }
            "add_winners_to_patch_all_reports" => {
                let reports = sorted_reports(&s);
                let count = add_winners_to_patch(&mut s, patch, &reports);
                r.step_session(Ok(json!(count)), &mut s);
            }
            "automerge_to_patch" => {
                let signature = args["signature"].as_str().unwrap();
                let reports: Vec<ConflictReport> =
                    sorted_reports(&s).into_iter().filter(|rep| rep.signature == signature).collect();
                let result: Result<Vec<bool>, EspError> =
                    reports.iter().map(|rep| automerge_to_patch(&mut s, patch, rep)).collect();
                r.step_session(result.map(|v| json!(v)), &mut s);
            }
            "clear_patch_target" => {
                clear_patch_target(&mut s);
                r.step_session(Ok(Value::Null), &mut s);
            }
            "session_after_clear" => {
                r.step_session(Ok(json!({"patch_handle_none": s.patch_handle().is_none()})), &mut s);
            }
            "create_patch_empty_session_defaults_fo4" => {
                let mut empty = new_session(&[], "starfield");
                create_patch_plugin(&mut empty, args["plugin_name"].as_str().unwrap(), None, true).unwrap();
                let game = empty.plugins()[0].game.clone();
                r.step_next(Ok(json!(game)), empty.take_log(), &s);
            }
            other => panic!("unhandled patch op {other}"),
        }
    }
    r.finish();
}

fn run_reachable_case(case: &str, with_reference_info: bool) {
    let mut r = rep!(case);
    let dir = r.dir.clone();
    let mut s = new_session(&[&dir], "fo4");
    let mut progress: Vec<Value> = Vec::new();
    while r.next < r.steps.len() {
        let (op, args) = (r.op(), r.args());
        let target = args.get("handle").and_then(|h| handle_arg(&s, h));
        match op.as_str() {
            "load" => r.load(&mut s),
            "build_reachable_set_all" | "build_reachable_set_child" | "build_reachable_set_unknown" => {
                let mut ids: Vec<u32> = build_reachable_set(&mut s, target).into_iter().collect();
                ids.sort_unstable();
                r.step_session(Ok(json!(ids)), &mut s);
            }
            "find_orphans_active" | "find_orphans_base" | "find_orphans_clean" | "find_orphans_unknown" => {
                let ids = find_orphan_records(&mut s, target);
                r.step_session(Ok(json!(ids)), &mut s);
            }
            "build_reference_index" => {
                let mut callback = |name: &str, done: usize, total: usize| progress.push(json!([name, done, total]));
                let total = build_reference_index(&mut s, Some(&mut callback));
                r.step_session(Ok(json!(total)), &mut s);
            }
            "build_reference_index_progress_calls" => r.step_session(Ok(json!(progress)), &mut s),
            "build_reference_index_no_progress" => {
                let total = build_reference_index(&mut s, None);
                r.step_session(Ok(json!(total)), &mut s);
            }
            "build_reference_index_empty_session" => {
                let mut empty = new_session(&[], "fo4");
                let total = build_reference_index(&mut empty, None);
                r.step_next(Ok(json!(total)), empty.take_log(), &s);
            }
            "reachable_no_active" => {
                let mut empty = new_session(&[], "fo4");
                let ids = find_orphan_records(&mut empty, None);
                r.step_next(Ok(json!(ids)), empty.take_log(), &s);
            }
            other => panic!("unhandled reachable op {other}"),
        }
    }
    assert_eq!(with_reference_info, !progress.is_empty());
    r.finish();
}

#[test]
fn reachable_fo4() {
    run_reachable_case("reachable_fo4", true);
}

#[test]
fn reachable_skyrimse() {
    run_reachable_case("reachable_skyrimse", false);
}

#[test]
fn reachable_starfield() {
    run_reachable_case("reachable_starfield", false);
}

fn number(value: &Value) -> u32 {
    match value {
        Value::String(text) => match text.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).unwrap(),
            None => text.parse().unwrap(),
        },
        other => other.as_u64().unwrap() as u32,
    }
}

#[test]
fn golden_formid_ops() {
    use esp_authoring_core::editor::formid_ops::{
        apply_object_id_mapping, change_form_id, compact_for_esl, inject_into_master, renumber_form_ids_from,
    };
    use std::collections::BTreeMap;

    Replay::run_exec("parity_editor_ops", "formid_ops", |r, s, op, args| {
        let handle = |key: &str| r.handle_value(s, &args[key]);
        let count = match op {
            _ if op.starts_with("change_form_id") => change_form_id(s, number(&args["old"]), number(&args["new"])),
            "apply_object_id_mapping_empty" => {
                let owner = handle("handle");
                apply_object_id_mapping(s, owner, &BTreeMap::new(), None)
            }
            "apply_object_id_mapping_unknown_target" => {
                let owner = handle("handle");
                let map = BTreeMap::from([(0x800, 0x950)]);
                apply_object_id_mapping(s, owner, &map, Some(u64::from(number(&args["new_owning"]))))
            }
            _ if op.starts_with("apply_object_id_mapping") => {
                let owner = handle("handle");
                let map = args["map"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(k, v)| (number(&json!(k)), number(v)))
                    .collect();
                apply_object_id_mapping(s, owner, &map, None)
            }
            _ if op.starts_with("renumber") => {
                let owner = handle("handle");
                renumber_form_ids_from(s, owner, number(&args["base"]))
            }
            _ if op.starts_with("compact_for_esl") => {
                let owner = handle("handle");
                compact_for_esl(s, owner)
            }
            _ if op.starts_with("inject") => {
                let (source, target) = (handle("source"), handle("target"));
                inject_into_master(s, source, target)
            }
            _ => panic!("unhandled op {op}"),
        };
        count.map(|c| json!(c))
    });
}

#[test]
fn golden_masters_ops() {
    use esp_authoring_core::editor::masters_ops::{add_masters, clean_masters, sort_masters};

    Replay::run_exec("parity_editor_ops", "masters_ops", |r, s, op, args| {
        let handle = match args.get("handle") {
            Some(arg) => r.handle_value(s, arg),
            None if op == "add_game_master" => r.handle_value(s, &json!("Bad.esp")),
            None => r.handle_value(s, &json!("Clean.esp")),
        };
        let names = |args: &Value| -> Vec<String> {
            let listed = args["names"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            listed.iter().map(|n| n.as_str().unwrap().to_owned()).collect()
        };
        if op.starts_with("add_") {
            let names = names(args);
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            add_masters(s, handle, &refs).map(|added| json!(added))
        } else if op == "set_masters_scrambled_setup" {
            let pairs: Vec<(String, u64)> = args["masters"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (p[0].as_str().unwrap().to_owned(), p[1].as_u64().unwrap()))
                .collect();
            s.get_by_handle(handle).unwrap().plugin().set_masters(&pairs).map(|()| Value::Null)
        } else if op.starts_with("sort_masters") {
            sort_masters(s, handle).map(|()| Value::Null)
        } else if op.starts_with("clean_masters") {
            clean_masters(s, handle).map(|dropped| json!(dropped))
        } else {
            panic!("unhandled op {op}")
        }
    });
}

#[test]
fn golden_cleanup() {
    use esp_authoring_core::editor::cleanup::{remove_itm_records, undelete_and_disable_refs};

    Replay::run_exec("parity_editor_ops", "cleanup", |r, s, op, args| {
        let handles = args.get("handles").map(|h| r.handles(s, h));
        if let Some(name) = args.get("set_active") {
            let handle = r.handle_value(s, name);
            s.set_active(handle);
        }
        match op {
            "active_unchanged" => Ok(sess_view(s)),
            _ if op.starts_with("remove_itm") => remove_itm_records(s, handles.as_deref()).map(|ids| json!(ids)),
            _ if op.starts_with("undelete") => undelete_and_disable_refs(s, handles.as_deref()).map(|ids| json!(ids)),
            _ => panic!("unhandled op {op}"),
        }
    });
}

#[test]
fn golden_header_flags() {
    use esp_authoring_core::editor::header_flags::{
        FLAG_LIGHT, FLAG_LOCALIZED, FLAG_MASTER, FLAG_MEDIUM, FLAG_UPDATE, get_flags, is_light, is_localized, is_master,
        is_medium, set_esl, set_light, set_localized, set_master, set_medium, set_update,
    };
    use esp_authoring_core::error::EspResult;
    use esp_authoring_core::plugin_api::Plugin;

    Replay::run_exec("parity_editor_ops", "header_flags", |r, s, op, args| {
        let handle = r.handle_value(s, &json!("Clean.esp"));
        let plugin = s.get_by_handle(handle).unwrap().plugin();
        let on = args["on"].as_bool();
        let setter = match op {
            "set_light" => Some(set_light as fn(&Plugin, bool) -> EspResult<()>),
            "set_esl" => Some(set_esl as _),
            "set_master" => Some(set_master as _),
            "set_medium" => Some(set_medium as _),
            "set_update" => Some(set_update as _),
            "set_localized" => Some(set_localized as _),
            _ => None,
        };
        if let Some(setter) = setter {
            return setter(plugin, on.unwrap()).map(|()| Value::Null);
        }
        match op {
            "flags_queries" => Ok(json!({"flags": get_flags(plugin)?, "is_light": is_light(plugin)?,
                "is_medium": is_medium(plugin)?, "is_master": is_master(plugin)?,
                "is_localized": is_localized(plugin)?})),
            "constants" => Ok(json!({"FLAG_MASTER": FLAG_MASTER, "FLAG_LOCALIZED": FLAG_LOCALIZED,
                "FLAG_LIGHT": FLAG_LIGHT, "FLAG_MEDIUM": FLAG_MEDIUM, "FLAG_UPDATE": FLAG_UPDATE})),
            _ => panic!("unhandled op {op}"),
        }
    });
}
