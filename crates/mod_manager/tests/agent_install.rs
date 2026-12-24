mod common;
mod runtime_support;
mod controller_support;
mod agent_support;

use mod_manager::agent::InstallOptions;
use mod_manager::library::Library;
use serde_json::json;
use std::collections::BTreeSet;
use std::path::Path;
use controller_support::message;
use agent_support::{count, library_fixture};

fn options(configure: impl FnOnce(&mut InstallOptions)) -> InstallOptions {
    let mut options = InstallOptions::default();
    configure(&mut options);
    options
}

fn files_under(root: &Path) -> BTreeSet<String> {
    fn walk(base: &Path, path: &Path, into: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(base, &path, into);
            } else {
                into.insert(path.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut files = BTreeSet::new();
    walk(root, root, &mut files);
    files
}

fn plan_keys(result: &serde_json::Value) -> BTreeSet<String> {
    result["plan"].as_object().unwrap().keys().cloned().collect()
}

#[test]
fn install_preview_choices_commit_and_stale_source_token() {
    let dir = tempfile::tempdir().unwrap();
    let (agent, root) = library_fixture(dir.path());
    let package = common::make_package(dir.path(), true);

    let review = agent.install(&root, "Default", &package, &InstallOptions::default()).unwrap();
    assert!(review["errors"].as_array().unwrap().is_empty());
    assert!(!review["steps"].as_array().unwrap().is_empty());
    assert!(!review["plan"].as_object().unwrap().is_empty());
    assert_eq!(review["applied"], false);
    assert_eq!(count(&root.join("mods")), 0);

    let token = review["review_token"].as_str().unwrap().to_owned();
    let result = agent
        .install(&root, "Default", &package, &options(|o| {
            o.apply = true;
            o.name = "CLI fixture".into();
            o.expect = token;
        }))
        .unwrap();
    let destination = root.join("mods").join(result["mod_id"].as_str().unwrap());
    assert_eq!(result["applied"], true);
    assert_eq!(files_under(&destination), plan_keys(&result));

    let stale = message(agent.install(&root, "Default", &package, &options(|o| {
        o.apply = true;
        o.name = "Stale".into();
        o.expect = "invalid-token".into();
    })));
    assert!(stale.contains("plan changed"), "{stale}");
    assert_eq!(count(&root.join("mods")), 1);
}

#[test]
fn plain_install_and_reinstall_use_the_same_owned_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let (agent, root) = library_fixture(dir.path());
    let source = dir.path().join("plain");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("fixture.txt"), "first").unwrap();

    let installed = agent
        .install(&root, "Default", &source, &options(|o| {
            o.name = "Plain".into();
            o.apply = true;
        }))
        .unwrap();
    let id = installed["mod_id"].as_str().unwrap().to_owned();
    std::fs::write(source.join("fixture.txt"), "replacement").unwrap();
    let replacement = agent
        .install(&root, "Default", &source, &options(|o| {
            o.replace = id.clone();
            o.apply = true;
        }))
        .unwrap();
    assert_eq!(replacement["mod_id"], json!(id));
    let owned = root.join("mods").join(&id).join("fixture.txt");
    assert_eq!(std::fs::read_to_string(&owned).unwrap(), "replacement");

    let preview = agent
        .install(&root, "Default", &source, &options(|o| o.replace = id.clone()))
        .unwrap();
    std::fs::write(&owned, "user changes after review").unwrap();
    let stale = message(agent.install(&root, "Default", &source, &options(|o| {
        o.replace = id.clone();
        o.apply = true;
        o.expect = preview["review_token"].as_str().unwrap().into();
    })));
    assert!(stale.contains("plan changed"), "{stale}");
    assert_eq!(std::fs::read_to_string(&owned).unwrap(), "user changes after review");
}

#[test]
fn manual_mapping_uses_the_shared_review_and_disabled_install() {
    let dir = tempfile::tempdir().unwrap();
    let (agent, root) = library_fixture(dir.path());
    let source = dir.path().join("plain");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("fixture.txt"), "payload").unwrap();

    let result = agent
        .install(&root, "Default", &source, &options(|o| {
            o.manual = true;
            o.disabled = true;
            o.apply = true;
            o.adjustments.mapping.insert("fixture.txt".into(), Some("config/renamed.txt".into()));
        }))
        .unwrap();
    let renamed = root.join("mods").join(result["mod_id"].as_str().unwrap()).join("config/renamed.txt");
    assert_eq!(std::fs::read_to_string(renamed).unwrap(), "payload");
    let library = Library::open(&root, false).unwrap().0;
    let profile = library.profiles().unwrap().remove(0).id;
    assert!(!library.rows(&profile).unwrap()[0].enabled);
}

#[test]
fn additive_update_preserves_the_reference() {
    let dir = tempfile::tempdir().unwrap();
    let agent = agent_support::agent(dir.path());
    let root = dir.path().join("library");
    let library = Library::open(&root, true).unwrap().0;
    let preview = mod_manager::mo2_inspection::inspect(
        &common::make_mo2(dir.path()),
        &mod_manager::op::CancelToken::new(),
        &Default::default(),
    )
    .unwrap();
    library.import_mo2(&preview, None, false, &mod_manager::op::Op::none()).unwrap();
    let profile = library.profiles().unwrap().into_iter().find(|p| p.name == "Default").unwrap().id;
    let base = library.rows(&profile).unwrap().into_iter().find(|r| r.kind == "external" && r.enabled).unwrap();
    std::fs::write(Path::new(&base.source).join("shared.txt"), "original shared").unwrap();
    let incoming = dir.path().join("incoming");
    std::fs::create_dir(&incoming).unwrap();
    std::fs::write(incoming.join("shared.txt"), "reviewed update").unwrap();

    let preview = agent
        .install(&root, &profile, &incoming, &options(|o| o.overlay = base.id.clone()))
        .unwrap();
    let result = agent
        .install(&root, &profile, &incoming, &options(|o| {
            o.overlay = base.id.clone();
            o.name = "CLI update".into();
            o.expect = preview["review_token"].as_str().unwrap().into();
            o.apply = true;
        }))
        .unwrap();
    let rows = library.rows(&profile).unwrap();
    let created = rows.iter().find(|r| r.id == result["mod_id"].as_str().unwrap()).unwrap();
    let reference = rows.iter().find(|r| r.id == base.id).unwrap();
    assert_eq!(created.priority, reference.priority + 1);
    assert_eq!(
        std::fs::read(root.join("mods").join(&created.id).join("shared.txt")).unwrap(),
        b"reviewed update"
    );
}
