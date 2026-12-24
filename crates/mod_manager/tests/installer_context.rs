//! Installer freshness over generated local games and mods; no real sources.

mod library_support;
mod profile_support;
mod pe_package_support;
mod fomod_support;

use mod_manager::error::{Error, Result};
use mod_manager::fomod::{Environment, Fomod, matches};
use mod_manager::installer_context::{self, Winner, capture, known_game_files, validate, verify_winners};
use mod_manager::library::{Library, ModChange};
use mod_manager::op::{CancelToken, NoCheckpoint, NoProgress, Op};
use mod_manager::pe_metadata::pe_packed_runtime;
use mod_manager::plugin_inventory::Scope;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use library_support::{install_folder, none, write_folder};
use profile_support::{Standalone, ba2_fixture, standalone};
use pe_package_support::image;

fn script(names: &[&str]) -> Fomod {
    let dependencies: String = names
        .iter()
        .map(|name| format!(r#"<fileDependency file="{name}" state="Missing"/>"#))
        .collect();
    fomod_support::fomod(format!(
        "<config><moduleName>Generated context fixture</moduleName><moduleDependencies>{dependencies}</moduleDependencies></config>"
    ))
}

struct Ctx {
    s: Standalone,
    mod_id: String,
    mod_dir: PathBuf,
    overwrite: PathBuf,
}

impl Ctx {
    fn scope(&self) -> Scope<'_> {
        self.s.scope()
    }

    fn data(&self) -> PathBuf {
        self.s.game.join("Data")
    }

    fn capture(&self, fomod: &Fomod) -> Result<(installer_context::Context, installer_context::States)> {
        capture(&self.scope(), &self.s.profile, fomod, &none())
    }

    fn validate(&self, context: &installer_context::Context) -> Result<()> {
        validate(&self.scope(), context, &none())
    }

    fn files(&self, changes: &[(&str, &str)]) {
        self.s.set_files(|files| {
            for (name, text) in changes {
                files[*name] = json!(text);
            }
        });
    }
}

fn context_fixture() -> Ctx {
    let s = standalone();
    let data = s.game.join("Data");
    for name in ["Fallout4.esm", "DLCRobot.esm", "Addon.esp", "Inactive.esp", "CCFixture.esl"] {
        std::fs::write(data.join(name), "generated game plugin placeholder").unwrap();
    }
    std::fs::create_dir_all(data.join("textures")).unwrap();
    std::fs::write(data.join("textures/shared.txt"), "generated game loser").unwrap();
    std::fs::write(s.game.join("Fallout4.ccc"), "CCFixture.esl\n").unwrap();
    s.set_files(|files| {
        files["plugins.txt"] = json!("*Addon.esp\nInactive.esp\n");
        files["loadorder.txt"] = json!("Addon.esp\nInactive.esp\n");
    });
    let package = write_folder(
        &s.dir.path().join("generated package"),
        &[
            ("textures/shared.txt", "generated mod winner"),
            ("Addon.esp", "generated plugin placeholder; no header parsing"),
            ("Hidden.esp.mohidden", "generated hidden"),
            ("Ghost.esp.ghost", "generated ghost"),
        ],
    );
    let mod_id = install_folder(&s.library, &package, "Generated Mod", &s.profile);
    let mod_dir = PathBuf::from(
        s.library
            .rows(&s.profile)
            .unwrap()
            .into_iter()
            .find(|r| r.id == mod_id)
            .unwrap()
            .source,
    );
    std::fs::write(mod_dir.join("Hidden.esp.mohidden"), "generated hidden provider actually on disk").unwrap();
    std::fs::create_dir_all(data.join("secret.mohidden")).unwrap();
    std::fs::write(data.join("secret.mohidden/asset.txt"), "generated hidden directory payload").unwrap();
    let overwrite = s.overwrite_dir();
    std::fs::create_dir_all(overwrite.join("textures")).unwrap();
    std::fs::write(overwrite.join("textures/shared.txt"), "generated highest overwrite").unwrap();
    Ctx {
        s,
        mod_id,
        mod_dir,
        overwrite,
    }
}

fn all_files(roots: &[&Path]) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(path: &Path, into: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, into);
            } else {
                into.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    let mut result = BTreeMap::new();
    for root in roots {
        walk(root, &mut result);
    }
    result
}

fn message<T>(result: Result<T>) -> String {
    result.err().expect("expected an error").to_string()
}

fn manager_error<T>(result: Result<T>) -> bool {
    matches!(result, Err(Error::Invalid(_)))
}

fn with_progress<T>(
    cancel: &CancelToken,
    progress: &(dyn Fn(Option<f64>, &str) + Sync),
    body: impl FnOnce(&Op) -> T,
) -> T {
    body(&Op {
        cancel,
        progress: &progress,
        checkpoint: &NoCheckpoint,
    })
}

#[test]
fn cached_fingerprint_pass_rechecks_parent_identity_after_directory_swap() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("provider");
    std::fs::create_dir(&folder).unwrap();
    let path = folder.join("fixture.txt");
    std::fs::write(&path, "original generated bytes").unwrap();
    let info = std::fs::metadata(&path).unwrap();
    let modified = info.modified().unwrap();
    let nanos = modified.duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i64;
    let winners = BTreeMap::from([(
        "fixture.txt".to_string(),
        Winner {
            path: path.to_string_lossy().into_owned(),
            size: info.len(),
            modified: nanos,
        },
    )]);
    let swapped = AtomicBool::new(false);
    let swap = |_: Option<f64>, _: &str| {
        if !swapped.swap(true, Ordering::SeqCst) {
            std::fs::rename(&folder, dir.path().join("retained-original")).unwrap();
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(&path, "different generated data").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }
    };
    let cancel = CancelToken::new();
    let result = with_progress(&cancel, &swap, |op| verify_winners(&winners, op));
    assert!(message(result).contains("directory changed"));
    assert_eq!(
        std::fs::read(dir.path().join("retained-original/fixture.txt")).unwrap(),
        b"original generated bytes"
    );
}

#[test]
fn capture_truthful_states_forced_plugins_winners_and_read_only() {
    let c = context_fixture();
    let watched = all_files(&[&c.s.game, &c.mod_dir, &c.overwrite]);
    let profile = c.scope().snapshot(&c.s.profile, false).unwrap();
    let (context, states) = c.capture(&script(&["Absent.esp", "textures/missing.dds"])).unwrap();
    for name in ["fallout4.esm", "dlcrobot.esm", "ccfixture.esl", "addon.esp"] {
        assert_eq!(states[name], "Active", "{name}");
    }
    assert_eq!(states["inactive.esp"], "Inactive");
    assert_eq!(states["absent.esp"], "Missing");
    // A complete FO4 archive inventory establishes the absence.
    assert_eq!(states["textures/missing.dds"], "Missing");
    assert!(!states.contains_key("hidden.esp") && !states.contains_key("ghost.esp.ghost"));
    assert!(!states.contains_key("secret/asset.txt"));
    assert_eq!(context.file_count, 6);
    assert!(context.plugins.iter().any(|p| p.forced));
    c.validate(&context).unwrap();
    assert_eq!(all_files(&[&c.s.game, &c.mod_dir, &c.overwrite]), watched);
    assert_eq!(c.scope().snapshot(&c.s.profile, false).unwrap(), profile);
}

fn mutate_instance_game(c: &Ctx, game: &Path) {
    c.s.library
        .db(|db| {
            let (id, text): (String, String) = db
                .conn()
                .query_row("SELECT id,configuration FROM instances", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
            let mut configuration: serde_json::Value = serde_json::from_str(&text).unwrap();
            configuration["game"]["gamepath"] = json!(game.to_string_lossy());
            db.conn().execute(
                "UPDATE instances SET configuration=? WHERE id=?",
                rusqlite::params![configuration.to_string(), id],
            )?;
            Ok(())
        })
        .unwrap();
}

#[test]
fn validate_rejects_stale_selected_context() {
    let mutations = [
        "enable", "group", "tags", "notes", "plugin_activation", "profile_name", "profile_delete",
        "game_config", "source_config", "game_add", "game_remove", "game_change", "source_add",
        "source_remove", "source_change", "overwrite_add", "overwrite_remove", "overwrite_change",
        "source_unavailable", "ccc_change", "ccc_remove",
    ];
    for mutation in mutations {
        let c = context_fixture();
        let (context, _) = c.capture(&script(&["Absent.esp"])).unwrap();
        match mutation {
            "enable" | "group" | "tags" | "notes" => {
                let change = match mutation {
                    "enable" => ModChange { enabled: Some(false), ..ModChange::default() },
                    "group" => ModChange { group: Some("changed".into()), ..ModChange::default() },
                    "tags" => ModChange { tags: Some("changed".into()), ..ModChange::default() },
                    _ => ModChange { notes: Some("changed".into()), ..ModChange::default() },
                };
                c.s.library.customize(&c.s.profile, &c.mod_id, &change).unwrap();
            }
            "plugin_activation" => c.files(&[("plugins.txt", "Inactive.esp\n")]),
            "profile_name" => c
                .s
                .library
                .db(|db| {
                    mod_manager::profile_state::rename(db.conn(), &c.s.profile, "Changed generated profile", &none())?;
                    Ok(db.conn().execute_batch("COMMIT")?)
                })
                .unwrap(),
            "profile_delete" => {
                c.s.library.delete_profile(&c.s.profile, &none()).unwrap();
            }
            "game_config" => {
                let other = profile_support::game_fixture(&c.s.dir.path().join("other"));
                mutate_instance_game(&c, &other);
            }
            "source_config" => {
                let other = c.s.dir.path().join("another generated provider");
                std::fs::create_dir(&other).unwrap();
                profile_support::execute(
                    &c.s.library,
                    "UPDATE mods SET source=? WHERE id=?",
                    &[&other.to_string_lossy().as_ref(), &c.mod_id.as_str()],
                );
            }
            "source_unavailable" => {
                let name = format!("{}-unavailable", c.mod_dir.file_name().unwrap().to_string_lossy());
                std::fs::rename(&c.mod_dir, c.mod_dir.with_file_name(name)).unwrap();
            }
            "ccc_remove" => std::fs::remove_file(c.s.game.join("Fallout4.ccc")).unwrap(),
            "ccc_change" => std::fs::write(c.s.game.join("Fallout4.ccc"), "CCFixture.esl\nAddon.esp\n").unwrap(),
            _ => {
                let (scope, operation) = mutation.split_once('_').unwrap();
                let root = match scope {
                    "game" => c.data(),
                    "source" => c.mod_dir.clone(),
                    _ => c.overwrite.clone(),
                };
                if operation == "add" {
                    std::fs::write(root.join("new-condition-asset.txt"), "generated newly added").unwrap();
                } else {
                    let target = root.join(match scope {
                        "game" => "Inactive.esp",
                        "source" => "Addon.esp",
                        _ => "textures/shared.txt",
                    });
                    if operation == "remove" {
                        std::fs::remove_file(target).unwrap();
                    } else {
                        std::fs::write(target, "changed generated file with distinct size").unwrap();
                    }
                }
            }
        }
        assert!(manager_error(c.validate(&context)), "{mutation}");
    }
}

#[test]
fn missing_enabled_source_fails_but_disabled_source_is_allowed() {
    let c = context_fixture();
    let name = format!("{}-unavailable", c.mod_dir.file_name().unwrap().to_string_lossy());
    std::fs::rename(&c.mod_dir, c.mod_dir.with_file_name(name)).unwrap();
    assert!(message(c.capture(&script(&[]))).contains("unavailable enabled"));
    let change = ModChange { enabled: Some(false), ..ModChange::default() };
    c.s.library.customize(&c.s.profile, &c.mod_id, &change).unwrap();
    let (context, _) = c.capture(&script(&[])).unwrap();
    c.validate(&context).unwrap();
}

#[test]
fn unavailable_game_context_is_pinned_but_absent_plugins_stay_unknown() {
    for unavailable in ["data", "game"] {
        let c = context_fixture();
        let (context, _) = c.capture(&script(&["Absent.esp"])).unwrap();
        let source = if unavailable == "data" { c.data() } else { c.s.game.clone() };
        let name = format!("{}-temporarily-unavailable", source.file_name().unwrap().to_string_lossy());
        std::fs::rename(&source, source.with_file_name(name)).unwrap();
        assert!(manager_error(c.validate(&context)), "{unavailable}");
        let (incomplete, states) = c.capture(&script(&["Absent.esp"])).unwrap();
        assert_eq!(states["addon.esp"], "Active");
        assert!(!states.contains_key("absent.esp"));
        c.validate(&incomplete).unwrap();
    }
}

#[test]
fn blank_unknown_game_uses_explicit_stars_without_guessing_classic_activation() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path().join("library"), true).unwrap().0;
    let profile = library.create_profile("Generated blank", "", "", &none()).unwrap().id;
    let package = write_folder(
        &dir.path().join("generated package"),
        &[
            ("textures/shared.txt", "generated mod winner"),
            ("Addon.esp", "generated plugin placeholder"),
        ],
    );
    install_folder(&library, &package, "Generated Mod", &profile);
    let scope = Scope::plain(&library);
    let (context, states) = capture(&scope, &profile, &script(&["Absent.esp"]), &none()).unwrap();
    assert!(!states.contains_key("addon.esp") && !states.contains_key("absent.esp"));
    assert_eq!(states["textures/shared.txt"], "Active");
    profile_support::execute(
        &library,
        "UPDATE profiles SET files=? WHERE id=?",
        &[&json!({"plugins.txt": "*Addon.esp\n"}).to_string().as_str(), &profile.as_str()],
    );
    assert!(manager_error(validate(&scope, &context, &none())));
    let (_, states) = capture(&scope, &profile, &script(&[]), &none()).unwrap();
    assert_eq!(states["addon.esp"], "Active");
}

#[test]
fn capture_rejects_mutation_during_scan() {
    for mutation in ["organization", "asset_change", "asset_add", "ccc"] {
        let c = context_fixture();
        let fired = AtomicBool::new(false);
        // The first plugin-inventory report comes after the loose index is built and before the
        // winners are verified: the point where a test can intercept `build_index`.
        let change = |_: Option<f64>, detail: &str| {
            if !detail.starts_with("Plugins:") || fired.swap(true, Ordering::SeqCst) {
                return;
            }
            match mutation {
                "organization" => c
                    .s
                    .library
                    .customize(
                        &c.s.profile,
                        &c.mod_id,
                        &ModChange { group: Some("Changed during scan".into()), ..ModChange::default() },
                    )
                    .unwrap(),
                "asset_change" => std::fs::write(c.data().join("Inactive.esp"), "changed after first inventory").unwrap(),
                "asset_add" => std::fs::write(c.data().join("new-condition-asset.txt"), "generated during scan").unwrap(),
                _ => std::fs::write(c.s.game.join("Fallout4.ccc"), "CCFixture.esl\nAddon.esp\n").unwrap(),
            }
        };
        let cancel = CancelToken::new();
        let result = with_progress(&cancel, &change, |op| capture(&c.scope(), &c.s.profile, &script(&[]), op));
        assert!(fired.load(Ordering::SeqCst), "{mutation}: hook never ran");
        assert!(message(result).contains("changed"), "{mutation}");
    }
}

#[test]
fn library_identity_and_ownership_are_pinned() {
    let c = context_fixture();
    let (context, _) = c.capture(&script(&[])).unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let another = Library::open(other_dir.path().join("different library"), true).unwrap().0;
    assert!(message(validate(&Scope::plain(&another), &context, &none())).contains("different library"));
    let marker = c.s.library.root().join(".modbox21-library.json");
    std::fs::write(marker, json!({"format": 1, "id": "a".repeat(32)}).to_string()).unwrap();
    assert!(message(c.validate(&context)).contains("identity changed"));
}

#[test]
fn oversized_ccc_is_rejected_before_inventory() {
    let c = context_fixture();
    std::fs::write(c.s.game.join("Fallout4.ccc"), vec![b'x'; 1024 * 1024 + 1]).unwrap();
    assert!(manager_error(c.capture(&script(&[]))));
}

#[test]
fn requested_archive_dependency_uses_selected_fo4_policy_without_mutation() {
    let cases = [("listed", Some("Active")), ("attached", Some("Active")), ("unlisted", Some("Missing")), ("nonstandard", None)];
    for (activation, expected) in cases {
        let c = context_fixture();
        let name = match activation {
            "listed" => "Base.ba2",
            "attached" => "Addon - Main.ba2",
            "unlisted" => "Other.ba2",
            _ => "Addon - Odd.ba2",
        };
        let archive = c.mod_dir.join(name);
        ba2_fixture(&archive, &["textures/generated.txt", "Packed.esp"]);
        if activation == "listed" {
            c.files(&[("Fallout4.ini", "[Archive]\nsResourceArchiveList=Base.ba2\n")]);
        }
        let original = std::fs::read(&archive).unwrap();
        let (context, states) = c
            .capture(&script(&["textures/generated.txt", "Packed.esp", "textures/absent.txt"]))
            .unwrap();
        assert_eq!(
            states.get("textures/generated.txt").map(String::as_str),
            expected,
            "{activation}: {:?} {:?}",
            context.archives.issues,
            context.archives.archives
        );
        // Plugins inside a BA2 are not loadable loose plugins.
        assert_eq!(states["packed.esp"], "Missing");
        assert_eq!(states["textures/absent.txt"], "Missing");
        assert!(!context.archives.archives.is_empty());
        assert_eq!(std::fs::read(&archive).unwrap(), original);
        c.validate(&context).unwrap();
    }
}

#[test]
fn archive_dependency_changes_invalidate_review() {
    for change in ["delete", "replace-members", "deactivate", "ini", "game-folder"] {
        let c = context_fixture();
        let archive = c.mod_dir.join("Base.ba2");
        ba2_fixture(&archive, &["textures/generated.txt"]);
        c.files(&[("Fallout4.ini", "[Archive]\nsResourceArchiveList=Base.ba2\n")]);
        let (context, _) = c.capture(&script(&["textures/generated.txt"])).unwrap();
        match change {
            "delete" => std::fs::remove_file(&archive).unwrap(),
            "replace-members" => ba2_fixture(&archive, &["textures/replacement.txt"]),
            "deactivate" => c
                .s
                .library
                .customize(&c.s.profile, &c.mod_id, &ModChange { enabled: Some(false), ..ModChange::default() })
                .unwrap(),
            "ini" => c.files(&[("Fallout4.ini", "[Archive]\nsResourceArchiveList=\n")]),
            _ => {
                let replacement = c.s.dir.path().join("different generated game");
                std::fs::create_dir_all(replacement.join("Data")).unwrap();
                mutate_instance_game(&c, &replacement);
            }
        }
        let error = message(c.validate(&context));
        assert!(["changed", "unavailable", "Prepare"].iter().any(|m| error.contains(m)), "{change}: {error}");
    }
}

fn generated_f4se(game: &Path) {
    image(&game.join("Fallout4.exe"), "", b"", Some([1, 10, 163, 0]));
    image(&game.join("f4se_loader.exe"), "", b"", Some([0, 6, 23, 0]));
    image(&game.join("f4se_steam_loader.dll"), "", b"", None);
    let packed = pe_packed_runtime(&[1, 10, 163]).unwrap();
    let mut data = 1u32.to_le_bytes().to_vec();
    data.extend(packed.to_le_bytes());
    image(&game.join("f4se_1_10_163.dll"), "F4SECore_Version", &data, None);
    write_folder(&game.join("Data/Scripts"), &[("F4SE.pex", "generated inert script fixture")]);
}

fn version_script() -> Fomod {
    fomod_support::fomod(br#"<config><moduleName>Versions</moduleName><moduleDependencies><gameDependency version="1.10.163"/><f4seDependency version="0.6.23"/></moduleDependencies></config>"#)
}

#[test]
fn matching_f4se_discovery_and_mismatches_are_truthful() {
    for change in ["none", "loader-version", "core-runtime", "missing-dll", "missing-script"] {
        let c = context_fixture();
        let game = c.s.game.clone();
        generated_f4se(&game);
        match change {
            "loader-version" => {
                image(&game.join("f4se_loader.exe"), "", b"", Some([9, 9, 9, 0]));
            }
            "core-runtime" => {
                let mut data = 1u32.to_le_bytes().to_vec();
                data.extend(pe_packed_runtime(&[1, 10, 984]).unwrap().to_le_bytes());
                image(&game.join("f4se_1_10_163.dll"), "F4SECore_Version", &data, None);
            }
            "missing-dll" => std::fs::remove_file(game.join("f4se_1_10_163.dll")).unwrap(),
            "missing-script" => std::fs::remove_file(game.join("Data/Scripts/F4SE.pex")).unwrap(),
            _ => {}
        }
        let before = all_files(&[&game]);
        let (context, _) = c.capture(&version_script()).unwrap();
        assert_eq!(context.versions.versions["game"], "1.10.163.0", "{change}");
        assert_eq!(
            context.versions.versions.get("f4se").map(String::as_str),
            (change == "none").then_some("0.6.23"),
            "{change}"
        );
        assert_eq!(all_files(&[&game]), before);
        if change == "none" {
            c.validate(&context).unwrap();
            image(&game.join("f4se_loader.exe"), "", b"", Some([9, 9, 9, 0]));
            assert!(message(c.validate(&context)).contains("changed"));
        } else {
            assert!(!context.versions.issues.is_empty(), "{change}");
        }
    }
}

#[test]
fn fomod_base_dlc_inactive_missing_and_requested_assets_are_read_only() {
    let c = context_fixture();
    let data = c.data();
    std::fs::remove_file(c.mod_dir.join("Addon.esp")).ok();
    for name in ["Fallout4.esm", "DLCRobot.esm", "Inactive.esp"] {
        std::fs::write(data.join(name), "generated plugin placeholder").unwrap();
    }
    std::fs::write(data.join("textures/physical.txt"), "generated asset").unwrap();
    let fomod = fomod_support::fomod(
        br#"<config><moduleName>Game context</moduleName><moduleDependencies><dependencies>
        <fileDependency file="Fallout4.esm" state="Active"/><fileDependency file="DLCRobot.esm" state="Active"/>
        <fileDependency file="Inactive.esp" state="Inactive"/><fileDependency file="Missing.esp" state="Missing"/>
        <fileDependency file="textures/physical.txt" state="Active"/>
        </dependencies></moduleDependencies></config>"#,
    );
    let original = all_files(&[&c.s.game]);
    let known = known_game_files(&c.scope(), &c.s.profile, &fomod, &none()).unwrap();
    let environment = Environment {
        complete: false,
        ..Environment::new(known).unwrap()
    };
    assert!(fomod.module_dependencies_hold(&environment, &BTreeMap::new()).unwrap());
    assert_eq!(all_files(&[&c.s.game]), original);
    let cancel = CancelToken::new();
    cancel.cancel();
    let op = Op { cancel: &cancel, progress: &NoProgress, checkpoint: &NoCheckpoint };
    let cancelled = known_game_files(&c.scope(), &c.s.profile, &fomod, &op);
    assert!(cancelled.err().unwrap().is_cancelled());
    let _ = matches::<>;
}
