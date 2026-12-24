mod library_support;
mod profile_support;

use mod_manager::error::Result;
use mod_manager::library::Library;
use mod_manager::op::{CancelToken, NoCheckpoint, NoProgress, Op};
use mod_manager::plugin_inventory::{apply, inspect, inventory, validate_runtime};
use mod_manager::plugin_state::{self, Catalog, CachedMetadata, Plugin, indices, locked_order, review};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use profile_support::*;

fn reader(path: &Path, _: &str, _: &Op) -> Result<(Value, Vec<String>)> {
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    let esm = name.to_lowercase().ends_with(".esm");
    let masters = if name == "Fallout4.esm" {
        Vec::new()
    } else {
        vec!["Fallout4.esm".to_string()]
    };
    Ok((json!({"author": "Fixture", "version": 1.0, "flags": {"esm": esm}}), masters))
}

struct Fixture {
    s: Standalone,
    catalog: Arc<Catalog>,
}

fn none() -> Op<'static> {
    Op::none()
}

fn fixture() -> Fixture {
    let s = standalone();
    std::fs::write(s.game.join("Data/Fallout4.esm"), b"generated base header placeholder").unwrap();
    std::fs::write(s.game.join("Data/DLCRobot.esm"), b"generated DLC header placeholder").unwrap();
    std::fs::write(s.game.join("Data/Addon.esp"), b"generated add-on header placeholder").unwrap();
    let catalog = inspect(
        &inventory(&s.scope(), &s.profile, &none()).unwrap(),
        Some(&reader),
        &none(),
    )
    .unwrap();
    Fixture {
        s,
        catalog: Arc::new(catalog),
    }
}

fn names(catalog: &Catalog) -> Vec<String> {
    catalog.plugins.iter().map(|p| p.name.clone()).collect()
}

fn folded(catalog: &Catalog) -> Vec<String> {
    catalog.plugins.iter().map(|p| p.name.to_lowercase()).collect()
}

fn with_plugin(catalog: &Catalog, name: &str, change: impl Fn(&mut Plugin)) -> Arc<Catalog> {
    let mut catalog = catalog.clone();
    for plugin in catalog.plugins.iter_mut().filter(|p| p.name == name) {
        change(plugin);
    }
    Arc::new(catalog)
}

fn validate(f: &Fixture, files: &Value) -> Result<()> {
    validate_runtime(files, &BTreeMap::new(), &f.s.game, &f.s.overwrite_dir()).map(|_| ())
}

#[test]
fn local_activation_core_order_dependencies_reopen_and_runtime_guard() {
    let f = fixture();
    let forced: Vec<_> = f.catalog.plugins.iter().filter(|p| p.forced).map(|p| p.name.as_str()).collect();
    assert_eq!(forced, ["Fallout4.esm", "DLCRobot.esm"]);
    let all = names(&f.catalog);
    let plan = review(&f.catalog, None, Some(&all), None).unwrap();
    apply(&f.s.scope(), &plan, &none()).unwrap();
    let files = Library::open(f.s.library.root(), false).unwrap().0.profiles().unwrap().remove(0).files;
    assert_eq!(files["plugins.txt"], "*Fallout4.esm\n*DLCRobot.esm\n*Addon.esp\n");
    validate(&f, &files).unwrap();
    std::fs::write(f.s.game.join("Data/Fallout4.esm"), b"changed generated placeholder").unwrap();
    assert!(message(validate(&f, &files)).contains("Fallout4.esm has no readable TES4 header"));
}

#[test]
fn review_rejects_invalid_activation_and_orders() {
    for mode in ["disable-core", "move-core", "cycle", "extension-master"] {
        let f = fixture();
        let mut catalog = (*f.catalog).clone();
        let mut order = names(&catalog);
        let mut active = folded(&catalog);
        match mode {
            "disable-core" => active.retain(|n| n != "fallout4.esm"),
            "move-core" => order.reverse(),
            "cycle" => {
                catalog = (*with_plugin(&catalog, "Fallout4.esm", |p| p.masters = Some(vec!["Addon.esp".into()]))).clone()
            }
            _ => {
                let late = Plugin {
                    name: "Late.esm".into(),
                    header: Some(json!({"flags": {}})),
                    forced: false,
                    ..catalog.plugins.last().unwrap().clone()
                };
                let regular = Plugin {
                    name: "Early.esp".into(),
                    ..late.clone()
                };
                let mut plugins = catalog.plugins[..2].to_vec();
                plugins.extend([regular, late]);
                catalog.plugins = plugins;
                order = names(&catalog);
                active = folded(&catalog);
            }
        }
        let result = review(&Arc::new(catalog), Some(&order), Some(&active), None);
        assert!(invalid(result), "{mode}");
    }
}

#[test]
fn a_disabled_mods_active_plugin_is_kept_and_its_dependents_are_skipped() {
    let f = fixture();
    let mut catalog = (*f.catalog).clone();
    catalog.plugins.push(Plugin { name: "Gone.esp".into(), provider: "Missing".into(), enabled: true, ..Plugin::default() });
    let order = names(&catalog);
    let active = folded(&catalog);
    let plan = review(&Arc::new(catalog.clone()), Some(&order), Some(&active), None).unwrap();
    assert!(plan.enabled.contains("gone.esp"), "re-enabling the mod restores the plugin's activation");
    assert!(plan.skipped.is_empty());
    let dependent = with_plugin(&catalog, "Addon.esp", |p| p.masters = Some(vec!["Fallout4.esm".into(), "Gone.esp".into()]));
    let plan = review(&dependent, Some(&order), Some(&active), None).unwrap();
    assert_eq!(plan.skipped.keys().collect::<Vec<_>>(), ["addon.esp"]);
    assert!(plan.enabled.contains("addon.esp"), "a skipped plugin stays active in the profile");
    assert_eq!(indices(&catalog, &order, &active).unwrap()["gone.esp"], "Missing");
}

#[test]
fn a_launch_leaves_out_plugins_whose_master_file_is_gone() {
    let f = fixture();
    std::fs::write(f.s.game.join("Data/Patch.esp"), b"generated patch placeholder").unwrap();
    let catalog = inspect(&inventory(&f.s.scope(), &f.s.profile, &none()).unwrap(), Some(&reader), &none()).unwrap();
    let catalog = with_plugin(&catalog, "Patch.esp", |p| p.masters = Some(vec!["Fallout4.esm".into(), "Addon.esp".into()]));
    let mut order = names(&catalog);
    order.retain(|n| n != "Patch.esp");
    order.push("Patch.esp".into());
    apply(&f.s.scope(), &review(&catalog, Some(&order), Some(&order), None).unwrap(), &none()).unwrap();
    let files = f.s.files();
    let skipped = || validate_runtime(&files, &BTreeMap::new(), &f.s.game, &f.s.overwrite_dir()).unwrap();
    assert!(skipped().is_empty());
    std::fs::remove_file(f.s.game.join("Data/Addon.esp")).unwrap();
    assert_eq!(skipped().keys().collect::<Vec<_>>(), ["patch.esp"]);
}

#[test]
fn a_launch_reads_plugins_that_changed_since_the_review() {
    let f = fixture();
    let all = names(&f.catalog);
    apply(&f.s.scope(), &review(&f.catalog, None, Some(&all), None).unwrap(), &none()).unwrap();
    let files = f.s.files();
    let mods = f.s.dir.path().join("another mod");
    std::fs::create_dir_all(&mods).unwrap();
    let moved = BTreeMap::from([("addon.esp".to_string(), mods.join("Addon.esp"))]);
    // Rebuilt in place, then provided by another mod.
    for (path, winners) in [(f.s.game.join("Data/Addon.esp"), BTreeMap::new()), (mods.join("Addon.esp"), moved)] {
        let skipped = |master: &[u8]| {
            std::fs::write(&path, tes4(0, &[(b"MAST", b"Fallout4.esm\0"), (b"MAST", master)])).unwrap();
            validate_runtime(&files, &winners, &f.s.game, &f.s.overwrite_dir()).unwrap()
        };
        assert!(skipped(b"DLCRobot.esm\0").is_empty());
        assert_eq!(skipped(b"Absent.esm\0").keys().collect::<Vec<_>>(), ["addon.esp"]);
    }
    // Missing at the review and back since: its dependents load again.
    std::fs::write(f.s.game.join("Data/DLCRobot.esm"), tes4(1, &[(b"MAST", b"Fallout4.esm\0")])).unwrap();
    std::fs::write(f.s.game.join("Data/Addon.esp"), tes4(0, &[(b"MAST", b"DLCRobot.esm\0")])).unwrap();
    let mut saved: Value = serde_json::from_str(files["_modbox_plugin_validation"].as_str().unwrap()).unwrap();
    let record = saved["plugins"].as_array_mut().unwrap().iter_mut().find(|p| p["name"] == "DLCRobot.esm").unwrap();
    (record["path"], record["fingerprint"]) = (json!(""), Value::Null);
    let mut files = files.clone();
    files["_modbox_plugin_validation"] = json!(saved.to_string());
    assert!(validate_runtime(&files, &BTreeMap::new(), &f.s.game, &f.s.overwrite_dir()).unwrap().is_empty());
}

fn tes4(flags: u32, subrecords: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    for (kind, data) in subrecords {
        body.extend_from_slice(*kind);
        body.extend_from_slice(&(data.len() as u16).to_le_bytes());
        body.extend_from_slice(data);
    }
    let mut record = b"TES4".to_vec();
    record.extend_from_slice(&(body.len() as u32).to_le_bytes());
    record.extend_from_slice(&flags.to_le_bytes());
    record.extend_from_slice(&[0; 8]);
    record.extend_from_slice(&131u16.to_le_bytes());
    record.extend_from_slice(&[0; 2]);
    record.extend(body);
    record
}

#[test]
fn header_reader_reads_only_the_first_record_of_a_large_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Big.esm");
    let mut hedr = 1.0f32.to_le_bytes().to_vec();
    hedr.extend_from_slice(&7i32.to_le_bytes());
    hedr.extend_from_slice(&0x0012_3456u32.to_le_bytes());
    let mut bytes = tes4(
        0x1 | 0x200,
        &[
            (b"HEDR", &hedr),
            (b"CNAM", b"Fixture Author\0"),
            (b"SNAM", b"Synthetic description\0"),
            (b"MAST", b"Fallout4.esm\0"),
            (b"DATA", &[0; 8]),
            (b"MAST", b"DLCRobot.esm\0"),
            (b"DATA", &[0; 8]),
        ],
    );
    bytes.extend_from_slice(b"GRUP");
    std::fs::write(&path, &bytes).unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(256 * 1024 * 1024).unwrap();
    drop(file);
    let started = std::time::Instant::now();
    let (header, masters) = mod_manager::plugin_inventory::metadata(&path, "fo4", &none()).unwrap();
    assert!(started.elapsed() < std::time::Duration::from_millis(500), "{:?}", started.elapsed());
    assert_eq!(masters, ["Fallout4.esm", "DLCRobot.esm"]);
    assert_eq!(header["author"], "Fixture Author");
    assert_eq!(header["description"], "Synthetic description");
    assert_eq!(header["version"], 1.0);
    assert_eq!(header["form_version"], 131);
    assert_eq!(header["next_object_id"], "123456");
    assert_eq!(header["flags"]["esm"], true);
    assert_eq!(header["flags"]["esl"], true);
    assert_eq!(header["flags"]["localized"], false);
    assert_eq!(header["masters"], 2);
    std::fs::write(&path, b"not a plugin").unwrap();
    assert!(invalid(mod_manager::plugin_inventory::metadata(&path, "fo4", &none())));
}

#[test]
fn apply_rejects_cancel_and_an_added_provider() {
    let f = fixture();
    let plan = review(&f.catalog, None, None, None).unwrap();
    let before = f.s.files();
    let cancel = CancelToken::new();
    cancel.cancel();
    let op = Op {
        cancel: &cancel,
        progress: &NoProgress,
        checkpoint: &NoCheckpoint,
    };
    assert!(is_cancelled(&apply(&f.s.scope(), &plan, &op)));
    assert_eq!(f.s.files(), before);
    std::fs::write(f.s.game.join("Data/New.esp"), b"generated after review").unwrap();
    assert!(message(apply(&f.s.scope(), &plan, &none())).contains("inventory/provider changed"));
    assert_eq!(f.s.files(), before);
}

#[test]
fn header_cache_reopens_and_invalidates_changed_sources() {
    let f = fixture();
    let path = std::path::PathBuf::from(&f.catalog.plugins[0].path);
    let calls = AtomicUsize::new(0);
    let counting = |_: &Path, _: &str, _: &Op| -> Result<(Value, Vec<String>)> {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok((json!({"flags": {"esm": true}}), Vec::new()))
    };
    let cache = CachedMetadata {
        library: &f.s.library,
        reader: Some(&counting),
    };
    cache.read(&path, "fo4", &none()).unwrap();
    let reopened = Library::open(f.s.library.root(), false).unwrap().0;
    CachedMetadata {
        library: &reopened,
        reader: Some(&counting),
    }
    .read(&path, "fo4", &none())
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    std::fs::write(&path, b"changed generated header").unwrap();
    cache.read(&path, "fo4", &none()).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn locks_persist_unknown_names_guard_moves_and_runtime_edits() {
    let f = fixture();
    let locks = vec![("Addon.esp".to_string(), 2usize), ("Absent.esp".to_string(), 8)];
    let all = names(&f.catalog);
    apply(&f.s.scope(), &review(&f.catalog, None, Some(&all), Some(&locks)).unwrap(), &none()).unwrap();
    let reopened = inventory(&f.s.scope(), &f.s.profile, &none()).unwrap();
    assert_eq!(reopened.locked, locks);
    let mut files = f.s.files();
    validate(&f, &files).unwrap();
    files["lockedorder.txt"] = json!("Addon.esp|1\nAbsent.esp|8\n");
    assert!(message(validate(&f, &files)).contains("locks changed"));
    let moved = review(&f.catalog, None, None, Some(&[("Addon.esp".to_string(), 1)]));
    assert!(message(moved).to_lowercase().contains("locked"));
    let core = review(&f.catalog, None, None, Some(&[("Fallout4.esm".to_string(), 0)]));
    assert!(message(core).contains("cannot be locked"));
    let backup: Value = serde_json::from_str(f.s.files()["_modbox_plugin_backup"].as_str().unwrap()).unwrap();
    assert_eq!(backup["lockedorder.txt"], "");
}

#[test]
fn malformed_locked_order_fails_explicitly() {
    for text in [
        "Addon.esp|-1",
        "Addon.esp|1|2",
        "Addon.esp|10000",
        "Addon.esp|1\naddon.ESP|2",
        "../Addon.esp|1",
        "Addon.esp|\u{ff11}",
    ] {
        assert!(invalid(locked_order(text)), "{text:?}");
    }
    assert_eq!(locked_order("# note\nAddon.esp|3\n").unwrap(), [("Addon.esp".to_string(), 3)]);
}

#[test]
fn moves_repair_dependency_order_instead_of_refusing() {
    // Core.esm (game master), Big.esm, then Patch.esp needing Big.esm, then Other.esp.
    let plugin = |name: &str, esm: bool, masters: &[&str]| Plugin {
        name: name.into(),
        path: format!("fixture/{name}"),
        forced: name == "Core.esm",
        header: Some(json!({"flags": {"esm": esm}})),
        masters: Some(masters.iter().map(|m| m.to_string()).collect()),
        ..Plugin::default()
    };
    let catalog = Catalog {
        game: "fo4".into(),
        plugins: vec![
            plugin("Core.esm", true, &[]),
            plugin("Big.esm", true, &["Core.esm"]),
            plugin("Patch.esp", false, &["Core.esm", "Big.esm"]),
            plugin("Other.esp", false, &["Core.esm"]),
        ],
        ..Catalog::default()
    };
    let names = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let mv = |order: &[String], name: &str, slot: i64| plugin_state::move_plugins(&catalog, order, &[name.into()], slot, &[]).unwrap();

    // Dragging the patch above its master puts it straight back below the master.
    let order = names(&["Core.esm", "Big.esm", "Patch.esp", "Other.esp"]);
    assert_eq!(mv(&order, "Patch.esp", 1), order);
    // Dragging a regular plugin to the top keeps it below every master.
    assert_eq!(mv(&order, "Other.esp", 1), names(&["Core.esm", "Big.esm", "Other.esp", "Patch.esp"]));
    // An imported order with a master below regular plugins does not block moves: any move
    // fixes it, and the user's order of the rest is kept.
    let imported = names(&["Core.esm", "Other.esp", "Patch.esp", "Big.esm"]);
    assert_eq!(mv(&imported, "Patch.esp", 1), names(&["Core.esm", "Big.esm", "Patch.esp", "Other.esp"]));
    assert_eq!(
        plugin_state::repair_order(&catalog.plugins, &imported).unwrap(),
        names(&["Core.esm", "Big.esm", "Other.esp", "Patch.esp"])
    );
}

#[test]
fn starfield_orders_full_medium_small_update_and_blueprint_plugins() {
    let s = standalone_for("starfield");
    let data = s.game.join("Data");
    // Starfield header bits: master 0x1, small 0x100, update 0x200, medium 0x400, blueprint 0x800.
    for (name, flags, master) in [
        ("Starfield.esm", 0x1, ""),
        ("Constellation.esm", 0x1, "Starfield.esm"),
        ("Full.esm", 0x1, "Starfield.esm"),
        ("Medium.esm", 0x1 | 0x400, "Starfield.esm"),
        ("Small.esm", 0x1 | 0x100, "Starfield.esm"),
        ("Patch.esl", 0x1 | 0x200, "Starfield.esm"),
        ("Addon.esp", 0x0, "Full.esm"),
        ("BlueprintShips-Starfield.esm", 0x1 | 0x800, "Starfield.esm"),
    ] {
        let mast = format!("{master}\0").into_bytes();
        let subrecords: &[(&[u8; 4], &[u8])] = if master.is_empty() { &[] } else { &[(b"MAST", &mast)] };
        std::fs::write(data.join(name), tes4(flags, subrecords)).unwrap();
    }
    let catalog = Arc::new(inspect(&inventory(&s.scope(), &s.profile, &none()).unwrap(), None, &none()).unwrap());
    let forced: Vec<_> = catalog.plugins.iter().filter(|p| p.forced).map(|p| p.name.as_str()).collect();
    assert_eq!(forced, ["Starfield.esm", "Constellation.esm"]);
    let order = names(&catalog);
    assert_eq!(
        order,
        ["Starfield.esm", "Constellation.esm", "Full.esm", "Medium.esm", "Patch.esl", "Small.esm", "Addon.esp", "BlueprintShips-Starfield.esm"]
    );
    let labels = indices(&catalog, &order, &order).unwrap();
    let labels: Vec<_> = order.iter().map(|n| labels[&n.to_lowercase()].as_str()).collect();
    assert_eq!(labels, ["00", "01", "02", "FD:00", "03", "FE:000", "04", "05"]);

    let plan = review(&catalog, None, Some(&order), None).unwrap();
    apply(&s.scope(), &plan, &none()).unwrap();
    let files = s.files();
    assert_eq!(files["plugins.txt"], order.iter().map(|n| format!("*{n}\n")).collect::<String>());
    validate_runtime(&files, &BTreeMap::new(), &s.game, &s.overwrite_dir()).unwrap();

    // 00-FC hold full plugins while FD (medium) and FE (small) are in use; FD and FE free up otherwise.
    let mut big = (*catalog).clone();
    let template = big.plugins.iter().find(|p| p.name == "Addon.esp").unwrap().clone();
    for i in 0..248 {
        big.plugins.push(Plugin { name: format!("Extra{i:03}.esp"), masters: Some(Vec::new()), ..template.clone() });
    }
    let big = Arc::new(big);
    let all = names(&big);
    assert!(message(review(&big, None, Some(&all), None).map(|_| ())).contains("index limits"));
    let full_only: Vec<_> = all.iter().filter(|n| !["Small.esm", "Medium.esm"].contains(&n.as_str())).cloned().collect();
    review(&big, None, Some(&full_only), None).unwrap();
}
