mod common;
mod controller_support;
mod library_support;

use mod_manager::controller::{Controller, JobState};
use mod_manager::library::ModChange;
use mod_manager::op::Op;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use controller_support::*;
use library_support::At;

fn finish(controller: &mut Controller) {
    settle(controller);
    assert!(controller.state.error.is_empty(), "{}", controller.state.error);
}

fn failed(controller: &mut Controller) {
    settle(controller);
    assert_eq!(controller.state.job_state, JobState::Failed, "{}", controller.state.error);
}

fn open_with_profile(directory: &Path) -> Controller {
    let mut c = controller(directory);
    c.open_library(directory.join("library").to_str().unwrap(), true).unwrap();
    finish(&mut c);
    let id = c.library.as_ref().unwrap().create_profile("Main", "", "", &Op::none()).unwrap().id;
    c.select_profile(&id).unwrap();
    c
}

fn prepare(c: &mut Controller, package: &Path, replace: &str) {
    c.prepare_install(package, replace, false, None, "").unwrap();
    finish(c);
}

fn mark_missing(c: &mut Controller) {
    let files = &mut c.state.install.prepared.as_mut().unwrap().environment.files;
    files.set("absent.esp", "Missing").unwrap();
    files.set("fixture.esp", "Missing").unwrap();
}

#[test]
fn manual_layout_bypasses_rules_excludes_scripts_and_keeps_review_guards() {
    for kind in ["malformed", "executable", "duplicate-config"] {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("manual package");
        std::fs::create_dir_all(package.join("wrapper/fomod")).unwrap();
        std::fs::create_dir_all(package.join("wrapper/Data")).unwrap();
        let config = package.join("wrapper/fomod/ModuleConfig.xml");
        let xml = if kind == "malformed" {
            "<not-valid"
        } else {
            "<config><moduleName>Fixture</moduleName></config>"
        };
        std::fs::write(&config, xml).unwrap();
        if kind == "executable" {
            std::fs::write(config.with_file_name("script.py"), "raise RuntimeError('Must never run')").unwrap();
        }
        if kind == "duplicate-config" {
            std::fs::create_dir(package.join("fomod")).unwrap();
            std::fs::write(package.join("fomod/ModuleConfig.xml"), xml).unwrap();
        }
        std::fs::write(package.join("wrapper/Data/fixture.txt"), b"generated manual payload").unwrap();
        let before = common_files(&package);
        let mut c = open_with_profile(dir.path());
        c.prepare_install(&package, "", false, None, "").unwrap();
        failed(&mut c);
        assert!(c.state.install.prepared.is_none(), "{kind}");
        c.prepare_install(&package, "", true, None, "").unwrap();
        finish(&mut c);
        let prepared = c.state.install.prepared.as_mut().unwrap();
        assert!(prepared.manual && prepared.fomod.is_none(), "{kind}");
        let tree = prepared.source_tree.as_mut().unwrap();
        assert!(tree.visible(&[], "").iter().all(|row| !row.path.to_lowercase().contains("fomod")), "{kind}");
        c.review_install("wrapper/Data").unwrap();
        finish(&mut c);
        let plan = c.state.install.install_plan.clone().unwrap();
        assert_eq!(plan, BTreeMap::from([("fixture.txt".to_string(), "wrapper/Data/fixture.txt".to_string())]));
        c.install("Manual fixture", "").unwrap();
        finish(&mut c);
        assert_eq!(
            std::fs::read(Path::new(&c.state.rows[0].source).join("fixture.txt")).unwrap(),
            b"generated manual payload"
        );
        assert_eq!(common_files(&package), before, "{kind}");
    }
}

fn common_files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(directory: &Path, into: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, into);
            } else {
                into.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(root, &mut files);
    files
}

#[test]
fn reviewed_reinstall_replaces_the_owned_mod_with_a_recoverable_backup() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = open_with_profile(dir.path());
    let package = common::make_package(dir.path(), true);
    prepare(&mut c, &package, "");
    mark_missing(&mut c);
    c.review_install("").unwrap();
    finish(&mut c);
    c.install("Owned Fixture", "").unwrap();
    finish(&mut c);
    let owned = c.state.rows[0].id.clone();

    prepare(&mut c, &package, &owned);
    assert_eq!(c.state.install.prepared.as_ref().unwrap().replacement_review.as_ref().unwrap().mod_id, owned);
    mark_missing(&mut c);
    c.review_install("").unwrap();
    finish(&mut c);
    c.install("Owned Fixture", "").unwrap();
    finish(&mut c);
    assert_eq!(c.state.rows[0].id, owned);
    assert_eq!(c.state.recovery_history.len(), 1);
}

fn policy_package(directory: &Path) -> PathBuf {
    let root = directory.join("policy package");
    std::fs::create_dir_all(root.join("fomod")).unwrap();
    for name in ["base", "first", "second"] {
        std::fs::write(root.join(format!("{name}.txt")), name).unwrap();
    }
    let options: String = [("A", "first"), ("B", "second")]
        .iter()
        .map(|(name, value)| {
            format!(r#"<plugin name="{name}"><conditionFlags><flag name="choice">{value}</flag></conditionFlags><typeDescriptor><type name="Required"/></typeDescriptor></plugin>"#)
        })
        .collect();
    let patterns: String = ["first", "second"]
        .iter()
        .map(|value| {
            format!(r#"<pattern><dependencies><flagDependency flag="choice" value="{value}"/></dependencies><files><file source="{value}.txt" destination="chosen.txt"/></files></pattern>"#)
        })
        .collect();
    let xml = format!(
        r#"<config><moduleName>Policy fixture</moduleName><requiredInstallFiles><file source="base.txt"/></requiredInstallFiles><installSteps><installStep name="Flags"><optionalFileGroups><group name="Both" type="SelectAny"><plugins order="Explicit">{options}</plugins></group></optionalFileGroups></installStep></installSteps><conditionalFileInstalls><patterns>{patterns}</patterns></conditionalFileInstalls></config>"#
    );
    std::fs::write(root.join("fomod/ModuleConfig.xml"), xml).unwrap();
    root
}

fn policy_controller(directory: &Path) -> Controller {
    let mut c = open_with_profile(directory);
    prepare(&mut c, &policy_package(directory), "");
    c
}

fn plan(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

#[test]
fn new_install_defaults_to_mo2_and_a_policy_change_requires_a_new_review() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = policy_controller(dir.path());
    assert_eq!(c.state.install.prepared.as_ref().unwrap().fomod.as_ref().unwrap().compatibility, "mo2");
    c.review_install("").unwrap();
    finish(&mut c);
    assert_eq!(c.state.install.install_plan, Some(plan(&[("base.txt", "base.txt"), ("chosen.txt", "first.txt")])));
    c.state.install.install_mapping.insert("base.txt".into(), Some("relocated.txt".into()));
    c.state.install.install_additions.insert("extra.txt".into(), "first.txt".into());
    c.change_fomod_policy("schema").unwrap();
    finish(&mut c);
    let prepared = c.state.install.prepared.as_ref().unwrap();
    assert_eq!(prepared.fomod.as_ref().unwrap().compatibility, "schema");
    let install = &c.state.install;
    assert!(install.install_plan.is_none() && install.install_mapping.is_empty());
    assert!(install.install_additions.is_empty() && install.choices.is_empty());
    c.review_install("").unwrap();
    finish(&mut c);
    assert_eq!(c.state.install.install_plan, Some(plan(&[("base.txt", "base.txt"), ("chosen.txt", "second.txt")])));
    c.install("Policy result", "").unwrap();
    finish(&mut c);
    let root = c.library.as_ref().unwrap().root().join("mods").join(&c.state.selected_id);
    assert_eq!(std::fs::read(root.join("chosen.txt")).unwrap(), b"second");
}

fn dependency_package(directory: &Path) -> PathBuf {
    let package = directory.join("dependency package");
    std::fs::create_dir_all(package.join("fomod")).unwrap();
    std::fs::write(package.join("base.txt"), b"new payload must not be placed when stale").unwrap();
    std::fs::write(
        package.join("fomod/ModuleConfig.xml"),
        r#"<config><moduleName>Dependency fixture</moduleName><moduleDependencies><fileDependency file="Fixture.esp" state="Active"/></moduleDependencies><requiredInstallFiles><file source="base.txt"/></requiredInstallFiles></config>"#,
    )
    .unwrap();
    package
}

fn context_controller(directory: &Path) -> (Controller, PathBuf, PathBuf) {
    let source = common::make_mo2(directory);
    let mut c = imported(directory, source.clone()).controller;
    let package = dependency_package(directory);
    prepare(&mut c, &package, "");
    (c, package, source)
}

fn no_mods(c: &Controller) -> bool {
    std::fs::read_dir(c.library.as_ref().unwrap().root().join("mods")).unwrap().next().is_none()
}

#[test]
fn a_prepared_dependency_context_cannot_survive_profile_or_source_changes() {
    for fault in ["disabled", "added-asset", "changed-asset", "profile", "plugins"] {
        let dir = tempfile::tempdir().unwrap();
        let (mut c, _, source) = context_controller(dir.path());
        let library = c.library.clone().unwrap();
        let profile = c.state.profile_id.clone();
        match fault {
            "disabled" => {
                for row in c.state.rows.clone().iter().filter(|row| row.kind != "separator") {
                    let change = ModChange { enabled: Some(false), ..ModChange::default() };
                    library.customize(&profile, &row.id, &change).unwrap();
                }
            }
            "added-asset" => std::fs::write(source.join("mods/Override/new.txt"), b"generated new winner").unwrap(),
            "changed-asset" => {
                std::fs::write(source.join("mods/Override/textures/shared.txt"), b"changed captured winner").unwrap()
            }
            "profile" => {
                c.state.profile_id = library.create_profile("Other", &profile, "", &Op::none()).unwrap().id;
            }
            _ => library
                .db(|db| {
                    let text: String =
                        db.conn().query_row("SELECT files FROM profiles WHERE id=?", [&profile], |r| r.get(0))?;
                    let mut files: serde_json::Value = serde_json::from_str(&text).unwrap();
                    files["plugins.txt"] = "Fixture.esp\n".into();
                    db.conn().execute(
                        "UPDATE profiles SET files=? WHERE id=?",
                        rusqlite::params![files.to_string(), profile],
                    )?;
                    Ok(())
                })
                .unwrap(),
        }
        let before = library.rows(&profile).unwrap();
        c.review_install("").unwrap();
        failed(&mut c);
        assert!(c.state.install.install_plan.is_none(), "{fault}");
        assert_eq!(library.rows(&profile).unwrap(), before, "{fault}");
        assert!(no_mods(&c), "{fault}");
    }
}

#[test]
fn context_changes_during_staging_abort_before_placement_and_keep_the_existing_mod() {
    for mode in ["install", "replace", "merge"] {
        let dir = tempfile::tempdir().unwrap();
        let (mut c, package, source) = context_controller(dir.path());
        let mut old = None;
        if mode != "install" {
            c.review_install("").unwrap();
            finish(&mut c);
            c.install("Context fixture", "").unwrap();
            finish(&mut c);
            let row = c.state.rows_by_id[&c.state.selected_id];
            old = Some(c.state.rows[row].clone());
            prepare(&mut c, &package, &old.as_ref().unwrap().id);
            c.state.install.install_mode = if mode == "merge" { "merge" } else { "replace" }.into();
        }
        c.review_install("").unwrap();
        finish(&mut c);
        let library = c.library.clone().unwrap();
        let before = library.rows(&c.state.profile_id).unwrap();
        let payload = old.as_ref().map(|row| std::fs::read(Path::new(&row.source).join("base.txt")).unwrap());
        let late = source.join("mods/Override/late-condition.txt");
        c.checkpoint = Arc::new(At("transactions.prepared", move || {
            std::fs::write(&late, b"condition changed after copying").unwrap();
        }));
        c.install("Context fixture", "").unwrap();
        failed(&mut c);
        assert_eq!(library.rows(&c.state.profile_id).unwrap(), before, "{mode}");
        assert_eq!(std::fs::read_dir(library.root().join(".staging")).unwrap().count(), 0, "{mode}");
        match &old {
            Some(row) => {
                assert_eq!(std::fs::read(Path::new(&row.source).join("base.txt")).unwrap(), payload.unwrap(), "{mode}");
                assert!(library.history().unwrap().is_empty(), "{mode}");
            }
            None => assert!(no_mods(&c), "{mode}"),
        }
    }
}
