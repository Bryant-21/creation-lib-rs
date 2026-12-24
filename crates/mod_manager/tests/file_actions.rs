mod library_support;

use mod_manager::conflicts::{IndexOptions, Provider, build_index};
use mod_manager::error::Error;
use mod_manager::file_actions::{parent_folder, toggle_hidden, toggle_parent_hidden};
use mod_manager::library::Library;
use mod_manager::op::{CancelToken, Checkpoint, NoCheckpoint};
use mod_manager::plugin_inventory::Scope;
use std::path::PathBuf;
use library_support::*;

fn provider(library: &Library, profile: &str, path: &str) -> Provider {
    let index = build_index(&Scope::plain(library), profile, &none(), IndexOptions::default()).unwrap();
    index.files.into_iter().find(|e| e.path == path).unwrap().providers.remove(0)
}

fn winner_is_none(library: &Library, profile: &str, prefix: &str) -> bool {
    let index = build_index(&Scope::plain(library), profile, &none(), IndexOptions::default()).unwrap();
    index.files.iter().filter(|e| e.path.starts_with(prefix)).all(|e| e.winner().is_none())
}

fn owned_root(o: &Owned) -> PathBuf {
    o.library.root().join("mods").join(&o.mod_id)
}

#[test]
fn owned_hide_unhide_changes_logical_winner_and_retains_full_backup() {
    let o = setup_owned();
    let source = owned_root(&o);
    let original = std::fs::read(source.join("file.txt")).unwrap();
    std::fs::create_dir_all(source.join("empty/nested")).unwrap();
    toggle_hidden(&o.library, &provider(&o.library, &o.profile, "file.txt"), &none()).unwrap();
    assert!(winner_is_none(&o.library, &o.profile, "file.txt"));
    assert_eq!(std::fs::read(source.join("file.txt.mohidden")).unwrap(), original);
    assert!(source.join("empty/nested").is_dir());
    assert_eq!(o.library.history().unwrap().len(), 1);
    let hidden = provider(&o.library, &o.profile, "file.txt");
    toggle_hidden(&o.library, &hidden, &none()).unwrap();
    assert_eq!(std::fs::read(source.join("file.txt")).unwrap(), original);
    assert!(!source.join("file.txt.mohidden").exists() && source.join("empty/nested").is_dir());
    assert!(!winner_is_none(&o.library, &o.profile, "file.txt"));
    assert_eq!(o.library.history().unwrap().len(), 2);
}

#[test]
fn hide_rejects_cancel_failure_staleness_collisions_and_foreign_paths() {
    for mode in ["cancelled", "failed", "stale", "collision", "foreign"] {
        let o = setup_owned();
        let mut selected = provider(&o.library, &o.profile, "file.txt");
        let source = owned_root(&o);
        let cancel = CancelToken::new();
        match mode {
            "cancelled" => cancel.cancel(),
            "stale" => std::fs::write(source.join("file.txt"), "later user change").unwrap(),
            "collision" => std::fs::write(source.join("file.txt.mohidden"), "different hidden content").unwrap(),
            "foreign" => {
                let external = o.dir.path().join("elsewhere");
                std::fs::create_dir(&external).unwrap();
                std::fs::write(external.join("file.txt"), "x").unwrap();
                selected.path = external.join("file.txt").to_string_lossy().into_owned();
            }
            _ => {}
        }
        let before = std::fs::read(source.join("file.txt")).unwrap();
        let failing = FailAt("transactions.placed");
        let checkpoint: &dyn Checkpoint = if mode == "failed" { &failing } else { &NoCheckpoint };
        let error = toggle_hidden(&o.library, &selected, &op(&cancel, checkpoint))
            .err()
            .unwrap_or_else(|| panic!("{mode}: hidden"));
        match mode {
            "cancelled" => assert!(error.is_cancelled(), "{error}"),
            "failed" => assert!(matches!(error, Error::Io(_)), "{error}"),
            _ => assert!(matches!(error, Error::Invalid(_)), "{mode}: {error}"),
        }
        assert_eq!(std::fs::read(source.join("file.txt")).unwrap(), before, "{mode}");
        assert!(o.library.history().unwrap().is_empty(), "{mode}");
    }
}

#[test]
fn parent_hide_unhide_keeps_nested_empty_and_individually_hidden_content() {
    let o = setup_owned();
    let root = owned_root(&o);
    std::fs::create_dir_all(root.join("textures/empty/nested")).unwrap();
    std::fs::write(root.join("textures/fixture.txt"), "generated parent content").unwrap();
    std::fs::write(root.join("textures/already.txt.mohidden"), "individually hidden").unwrap();
    let chosen = provider(&o.library, &o.profile, "textures/fixture.txt");
    assert_eq!(parent_folder(&o.library, &chosen).unwrap(), "textures");
    assert_eq!(toggle_parent_hidden(&o.library, &chosen, &none()).unwrap(), "textures.mohidden");
    assert!(root.join("textures.mohidden/empty/nested").is_dir());
    assert!(winner_is_none(&o.library, &o.profile, "textures/"));
    let chosen = provider(&o.library, &o.profile, "textures/fixture.txt");
    let error = toggle_hidden(&o.library, &chosen, &none()).err().unwrap();
    assert!(error.to_string().contains("parent folder"), "{error}");
    assert_eq!(toggle_parent_hidden(&o.library, &chosen, &none()).unwrap(), "textures");
    assert_eq!(std::fs::read(root.join("textures/already.txt.mohidden")).unwrap(), b"individually hidden");
    assert!(root.join("textures/empty/nested").is_dir());
    assert!(!provider(&o.library, &o.profile, "textures/fixture.txt").hidden);
    assert_eq!(o.library.history().unwrap().len(), 2);
}
