mod common;
mod library_support;
mod retention_support;

use mod_manager::library::{Library, ModChange};
use mod_manager::mo2_inspection::inspect;
use mod_manager::op::{CancelToken, NoCheckpoint};
use mod_manager::profile_recipes::{self as recipes, ImportPlan, Limits, Recipe};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use library_support::*;
use retention_support::*;

struct Side {
    library: Library,
    profile: String,
    source: PathBuf,
}

struct Pair {
    dir: tempfile::TempDir,
    sides: [Side; 2],
}

fn pair() -> Pair {
    let dir = tempfile::tempdir().unwrap();
    let make = |name: &str| {
        let directory = dir.path().join(name);
        std::fs::create_dir(&directory).unwrap();
        let source = common::make_mo2(&directory);
        let (library, _) = Library::open(directory.join("library"), true).unwrap();
        let preview = inspect(&source, &CancelToken::new(), &BTreeMap::new()).unwrap();
        library.import_mo2(&preview, None, false, &none()).unwrap();
        let profile = library.profiles().unwrap()[0].id.clone();
        Side {
            library,
            profile,
            source,
        }
    };
    let sides = [make("origin"), make("destination")];
    Pair { dir, sides }
}

struct Prepared<'a> {
    target: &'a Library,
    template: String,
    recipe: Recipe,
    mapping: BTreeMap<String, String>,
}

fn prepared(pair: &Pair, cross: bool) -> Prepared<'_> {
    let source = &pair.sides[0];
    let path = recipes::export(&source.library, &source.profile, &none()).unwrap();
    let recipe = recipes::read(&path, &CancelToken::new()).unwrap();
    let target = &pair.sides[usize::from(cross)];
    let mut mapping = recipes::suggestions(&target.library, &target.profile, &recipe).unwrap();
    if cross {
        assert!(mapping.is_empty(), "equal names across libraries never prove identity");
        let names: BTreeMap<String, String> = target
            .library
            .rows(&target.profile)
            .unwrap()
            .into_iter()
            .filter(|r| r.kind != "separator")
            .map(|r| (r.name, r.id))
            .collect();
        mapping = recipe
            .entries
            .iter()
            .filter(|e| e.kind != "separator")
            .map(|e| (e.id.clone(), names[&e.name].clone()))
            .collect();
    }
    Prepared {
        target: &target.library,
        template: target.profile.clone(),
        recipe,
        mapping,
    }
}

fn review(p: &Prepared<'_>, name: &str) -> mod_manager::error::Result<ImportPlan> {
    recipes::review(p.target, &p.template, &p.recipe, &p.mapping, name, &CancelToken::new())
}

#[test]
fn round_trip_preserves_order_activation_groups_and_own_game_context() {
    for cross in [false, true] {
        let pair = pair();
        let p = prepared(&pair, cross);
        let source = &pair.sides[0];
        let folder_before = files(&source.source);
        let plan = review(&p, "Transferred").unwrap();
        assert_eq!(plan.mapping, p.mapping.clone().into_iter().collect::<Vec<_>>());
        let (identifier, created) = recipes::apply(p.target, &plan, &none()).unwrap();
        assert!(created && identifier != p.template && p.target.profiles().unwrap().len() == 3);
        let snapshot = p.target.profile_snapshot(&identifier, false).unwrap();
        let rows: Vec<_> = snapshot
            .rows
            .iter()
            .map(|r| (r.name.clone(), r.kind == "separator", r.enabled, r.group.clone()))
            .collect();
        let expected: Vec<_> = p
            .recipe
            .entries
            .iter()
            .map(|e| (e.name.clone(), e.kind == "separator", e.enabled, e.group.clone()))
            .collect();
        assert_eq!(rows, expected);
        assert_eq!(
            snapshot.rows.iter().map(|r| r.priority).collect::<Vec<_>>(),
            (0..snapshot.rows.len() as i64).collect::<Vec<_>>()
        );
        let template = p.target.profile_snapshot(&p.template, false).unwrap();
        assert!(snapshot.profile.source.is_empty());
        assert_eq!(
            snapshot.profile.files["_modbox_instance_id"],
            template.profile.files["_modbox_instance_id"]
        );
        let plugins = &p.recipe.files.iter().find(|(n, _)| n == "plugins.txt").unwrap().1;
        assert_eq!(snapshot.profile.files["plugins.txt"], json!(plugins));
        assert_eq!(
            source.library.profile_snapshot(&source.profile, false).unwrap().profile.name,
            p.recipe.name
        );
        assert_eq!(files(&source.source), folder_before);
        let encoded = String::from_utf8(std::fs::read(&p.recipe.path).unwrap()).unwrap();
        assert!(!encoded.contains(&source.source.to_string_lossy().to_string()));
        assert!(!encoded.contains("credentials") && !encoded.contains("_modbox_instance_id"));
    }
}

#[test]
fn repeated_transfer_preserves_local_edits_and_removed_profiles() {
    let pair = pair();
    let p = prepared(&pair, false);
    let library = p.target;
    let (target, _) = recipes::apply(library, &review(&p, "Transferred").unwrap(), &none()).unwrap();
    let rows = library.rows(&target).unwrap();
    let row = rows.iter().find(|r| r.kind != "separator").unwrap();
    library
        .customize(
            &target,
            &row.id,
            &ModChange {
                enabled: Some(false),
                group: Some("My overrides".into()),
                ..Default::default()
            },
        )
        .unwrap();
    execute(library, &format!("UPDATE profiles SET name='My local title' WHERE id='{target}'"));
    let before = library.profile_snapshot(&target, false).unwrap();
    let plan = review(&p, "Another requested title").unwrap();
    assert!(plan.existing);
    assert_eq!(recipes::apply(library, &plan, &none()).unwrap(), (target.clone(), false));
    assert_eq!(library.profile_snapshot(&target, false).unwrap(), before);
    assert_eq!(recipes::suggestions(library, &target, &p.recipe).unwrap(), p.mapping);
    library.delete_profile(&target, &none()).unwrap();
    let error = review(&p, "Removed must stay removed").unwrap_err();
    assert!(error.to_string().contains("removed"), "{error}");
    assert!(library.profiles().unwrap().iter().all(|v| v.id != target));
}

#[test]
fn review_invalidated_by_file_template_mapping_instance_or_destination_changes() {
    for change in ["recipe", "template", "entry", "mod", "instance", "destination"] {
        let pair = pair();
        let p = prepared(&pair, false);
        let library = p.target;
        let plan = review(&p, "Transferred").unwrap();
        match change {
            "recipe" => {
                use std::io::Write;
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&p.recipe.path)
                    .unwrap()
                    .write_all(b" ")
                    .unwrap();
            }
            "template" => execute(library, &format!("UPDATE profiles SET name='Changed template' WHERE id='{}'", p.template)),
            "entry" => execute(library, &format!("UPDATE entries SET enabled=0 WHERE profile_id='{}'", p.template)),
            "mod" => execute(
                library,
                &format!("UPDATE mods SET source='different source' WHERE id='{}'", p.mapping.values().next().unwrap()),
            ),
            "instance" => execute(library, "UPDATE instances SET configuration='{}'"),
            _ => execute(
                library,
                &format!("INSERT INTO profiles(id,name) VALUES ('{}','Occupied')", plan.target),
            ),
        }
        let before = library.profiles().unwrap();
        let error = recipes::apply(library, &plan, &none()).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("changed") || text.contains("occupied"), "{change}: {text}");
        assert_eq!(library.profiles().unwrap(), before);
    }
}

#[test]
fn mapping_requires_explicit_distinct_available_same_game_mods() {
    for change in ["missing", "duplicate", "unknown", "foreign-game", "wrong-game-template"] {
        let pair = pair();
        let mut p = prepared(&pair, true);
        let library = p.target;
        let source = p.mapping.keys().next().unwrap().clone();
        match change {
            "missing" => {
                p.mapping.remove(&source);
            }
            "duplicate" => {
                let first = p.mapping.values().next().unwrap().clone();
                p.mapping.values_mut().for_each(|v| *v = first.clone());
            }
            "unknown" => {
                p.mapping.insert(source, "missing".into());
            }
            "foreign-game" => execute(
                library,
                &format!("UPDATE mods SET nexus_game='skyrimspecialedition' WHERE id='{}'", p.mapping[&source]),
            ),
            _ => {
                let mut files = library.profile_snapshot(&p.template, false).unwrap().profile.files;
                files["_modbox_game"] = json!("Skyrim");
                execute(
                    library,
                    &format!("UPDATE profiles SET files='{}' WHERE id='{}'", files.to_string().replace('\'', "''"), p.template),
                );
            }
        }
        let before = library.profiles().unwrap();
        assert!(review(&p, "Transferred").is_err(), "{change}");
        assert_eq!(library.profiles().unwrap(), before);
    }
}

fn rewrite(recipe: &Recipe, change: impl FnOnce(&mut Value)) {
    let mut data: Value = serde_json::from_slice(&std::fs::read(&recipe.path).unwrap()).unwrap();
    change(&mut data);
    std::fs::write(&recipe.path, data.to_string()).unwrap();
}

#[test]
fn strict_recipe_format_rejects_unsafe_or_unknown_metadata() {
    let cases: Vec<(&str, Value)> = vec![
        ("version", json!(true)),
        ("game", json!("Unknown Game")),
        ("library", json!("../unsafe")),
        ("entries", json!([{"id": "bad"}])),
        ("files", json!({"../outside.ini": "[General]"})),
        ("files", json!({"_modbox_instance_id": "foreign"})),
        ("files", json!({"plugins.txt": null})),
        ("files", json!({"Fallout4.ini": "malformed INI"})),
        ("minimal_inis", json!(["unexpected.ini"])),
    ];
    for (field, value) in cases {
        let pair = pair();
        let p = prepared(&pair, false);
        rewrite(&p.recipe, |d| d[field] = value.clone());
        assert!(recipes::read(Path::new(&p.recipe.path), &CancelToken::new()).is_err(), "{field}");
    }
}

#[test]
fn cancelled_or_failed_export_and_import_leave_no_partial_metadata() {
    for cancelled in [true, false] {
        let pair = pair();
        let p = prepared(&pair, false);
        let library = p.target;
        let plan = review(&p, "Transferred").unwrap();
        let (before, rows) = (library.profiles().unwrap(), library.rows(&p.template).unwrap());
        for (seam, import) in [("profile_recipes.import-inserted", true), ("profile_recipes.export-staged", false)] {
            let cancel = CancelToken::new();
            let stop = CancelAt(seam, &cancel);
            let fail = FailAt(seam);
            let checkpoint: &dyn mod_manager::op::Checkpoint = if cancelled { &stop } else { &fail };
            let exports = entries(&library.root().join("exports"));
            let error = if import {
                recipes::apply(library, &plan, &op(&cancel, checkpoint)).unwrap_err()
            } else {
                recipes::export(library, &p.template, &op(&cancel, checkpoint)).unwrap_err()
            };
            assert_eq!(error.is_cancelled(), cancelled, "{seam}: {error}");
            assert_eq!(library.profiles().unwrap(), before);
            assert_eq!(library.rows(&p.template).unwrap(), rows);
            assert_eq!(entries(&library.root().join("exports")), exports);
            assert!(entries(&library.root().join(".staging"))
                .iter()
                .all(|path| !path.file_name().unwrap().to_string_lossy().starts_with("recipe-")));
        }
        assert_eq!(Library::open(library.root(), false).unwrap().0.profiles().unwrap(), before);
    }
}

#[test]
fn bounds_duplicate_json_keys_and_cancelled_read() {
    let pair = pair();
    let p = prepared(&pair, false);
    let path = Path::new(&p.recipe.path);
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(recipes::read(path, &cancel).unwrap_err().is_cancelled());
    let small = Limits { max_bytes: 32, max_entries: 100_000 };
    let error = recipes::read_with(path, &small, &CancelToken::new()).unwrap_err();
    assert!(error.to_string().contains("64 MiB"), "{error}");
    let few = Limits { max_bytes: 64 * 1024 * 1024, max_entries: 2 };
    let error = recipes::read_with(path, &few, &CancelToken::new()).unwrap_err();
    assert!(error.to_string().contains("ordered entries"), "{error}");
    std::fs::write(path, r#"{"format":"first","format":"second"}"#).unwrap();
    let error = recipes::read(path, &CancelToken::new()).unwrap_err();
    assert!(error.to_string().contains("duplicate keys"), "{error}");
    let _ = (&pair.dir, NoCheckpoint);
}

#[test]
fn export_never_replaces_an_existing_owned_export() {
    let pair = pair();
    let source = &pair.sides[0];
    let path = recipes::export(&source.library, &source.profile, &none()).unwrap();
    let before = std::fs::read(&path).unwrap();
    let token = path.file_name().unwrap().to_string_lossy().split('.').next().unwrap().to_string();
    let error = recipes::export_with_token(&source.library, &source.profile, &token, &none()).unwrap_err();
    assert!(matches!(error, mod_manager::error::Error::Io(_)), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(entries(&source.library.root().join(".staging"))
        .iter()
        .all(|p| !p.file_name().unwrap().to_string_lossy().starts_with("recipe-")));
}
