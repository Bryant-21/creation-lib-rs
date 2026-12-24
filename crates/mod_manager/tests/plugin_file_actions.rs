//! Catalog and plugin records are built by hand (the inventory belongs to plugin_state).

mod common;
mod library_support;

use mod_manager::error::{Error, Result};
use mod_manager::fs::fingerprint;
use mod_manager::library::{Library, ModChange};
use mod_manager::library_runtime::RecoveryEntry;
use mod_manager::op::{CancelToken, Checkpoint, Op};
use mod_manager::plugin_files::{self as actions, Review};
use mod_manager::plugin_state::{Catalog, Plugin};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use library_support::*;

fn plugin_bytes() -> Vec<u8> {
    let mut hedr = Vec::new();
    hedr.extend_from_slice(b"HEDR");
    hedr.extend_from_slice(&12u16.to_le_bytes());
    hedr.extend_from_slice(&1.0f32.to_le_bytes());
    hedr.extend_from_slice(&0u32.to_le_bytes());
    hedr.extend_from_slice(&0x800u32.to_le_bytes());
    let mut data = Vec::new();
    data.extend_from_slice(b"TES4");
    data.extend_from_slice(&(hedr.len() as u32).to_le_bytes());
    data.extend_from_slice(&[0; 8]);
    data.extend_from_slice(&131u16.to_le_bytes());
    data.extend_from_slice(&0u16.to_le_bytes());
    data.extend_from_slice(&hedr);
    data
}

struct Fixture {
    dir: tempfile::TempDir,
    library: Library,
    profile: String,
    mod_id: String,
    source: PathBuf,
}

impl Fixture {
    fn root(&self) -> PathBuf {
        self.library.root().join("mods").join(&self.mod_id)
    }

    fn plugin_path(&self) -> PathBuf {
        self.root().join("A.esp")
    }

    /// The `{catalog, plugin}` pair an inventory would give for the current file.
    fn catalog(&self) -> (Catalog, Plugin) {
        catalog_for(&self.library, &self.profile, &self.mod_id)
    }

    fn files(&self) -> Value {
        self.library.profiles().unwrap().remove(0).files
    }
}

fn catalog_for(library: &Library, profile: &str, mod_id: &str) -> (Catalog, Plugin) {
    let folder = library.root().join("mods").join(mod_id);
    let path = ["A.esp", "A.esp.ghost"]
        .iter()
        .map(|name| folder.join(name))
        .find(|p| p.exists())
        .unwrap();
    let name = "A.esp";
    let print = fingerprint(&path).unwrap();
    let plugin = Plugin {
        name: name.into(),
        path: path.to_string_lossy().into_owned(),
        mod_id: mod_id.into(),
        header: Some(json!({"flags": {}})),
        masters: Some(Vec::new()),
        fingerprint: Some((print.size, print.mtime_ns as i64)),
        ..Plugin::default()
    };
    (
        Catalog {
            game: "fo4".into(),
            profile_id: profile.into(),
            plugins: vec![plugin.clone()],
            ..Catalog::default()
        },
        plugin,
    )
}

fn owned() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let profile = library.create_profile("Local", "", "", &none()).unwrap().id;
    let files = json!({"_modbox_game": "Fallout4", "plugins.txt": "A.esp\n", "loadorder.txt": "A.esp\n", "lockedorder.txt": "A.esp|0\n"});
    execute(
        &library,
        &format!(
            "UPDATE profiles SET files='{}' WHERE id='{profile}'",
            files.to_string().replace('\'', "''")
        ),
    );
    let source = dir.path().join("package");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("A.esp"), plugin_bytes()).unwrap();
    std::fs::write(source.join("unrelated.txt"), b"unchanged unrelated asset").unwrap();
    let mod_id = install_folder(&library, &source, "Owned fixture", &profile);
    Fixture {
        dir,
        library,
        profile,
        mod_id,
        source,
    }
}

fn review(f: &Fixture, action: &str, new_name: &str) -> Result<Review> {
    let (catalog, plugin) = f.catalog();
    actions::review(&f.library, &catalog, Some(&plugin), action, new_name, &none())
}

fn flag_writer(source: &Path, stage: &Path, _: &str, _: &Op) -> Result<()> {
    let mut data = std::fs::read(source)?;
    data[8..12].copy_from_slice(&1u32.to_le_bytes());
    std::fs::write(stage, data)?;
    Ok(())
}

fn apply_with(
    f: &Fixture,
    plan: &Review,
    checkpoint: &dyn Checkpoint,
    cancel: &CancelToken,
) -> Result<String> {
    actions::apply(&f.library, plan, Some(&flag_writer), None, &op(cancel, checkpoint))
}

#[test]
fn single_file_apply_reopen_guarded_undo_preserves_assets() {
    for (action, new_name) in [("rename", "Renamed.esp"), ("ghost", ""), ("esm", "")] {
        let f = owned();
        let root = f.root();
        let original = std::fs::read(root.join("A.esp")).unwrap();
        let asset = std::fs::metadata(root.join("unrelated.txt")).unwrap().modified().unwrap();
        let plan = review(&f, action, new_name).unwrap();
        let identifier =
            actions::apply(&f.library, &plan, Some(&flag_writer), None, &none()).unwrap();
        assert_eq!(std::fs::read(f.source.join("A.esp")).unwrap(), original);
        assert_eq!(
            std::fs::metadata(root.join("unrelated.txt")).unwrap().modified().unwrap(),
            asset
        );
        // Just the original plugin: no whole-mod copy.
        let kept = root.parent().unwrap().parent().unwrap().join(".plugin-actions").join(&identifier);
        assert_eq!(std::fs::read_dir(kept).unwrap().count(), 1, "{action}");
        if action == "rename" {
            assert_eq!(f.files()["loadorder.txt"], "Renamed.esp\n");
        }
        if action == "ghost" {
            assert!(root.join("A.esp.ghost").exists() && !root.join("A.esp").exists());
        }
        let (reopened, _) = Library::open(f.library.root(), false).unwrap();
        actions::undo(&reopened, &identifier, &none()).unwrap();
        assert_eq!(std::fs::read(root.join("A.esp")).unwrap(), original, "{action}");
        assert_eq!(reopened.profiles().unwrap()[0].files["loadorder.txt"], "A.esp\n");
        assert!(message(actions::undo(&reopened, &identifier, &none())).contains("changed"));
    }
}

#[test]
fn fail_cancel_journal_restores_original_and_metadata() {
    for phase in ["journal", "prepared", "old-moved", "placed", "before-commit"] {
        for outcome in ["failed", "cancelled"] {
            let f = owned();
            let plan = review(&f, "ghost", "").unwrap();
            let seam: &'static str = match phase {
                "journal" => "plugin_files.journal",
                "prepared" => "plugin_files.prepared",
                "old-moved" => "plugin_files.old-moved",
                "placed" => "plugin_files.placed",
                _ => "plugin_files.before-commit",
            };
            let cancel = CancelToken::new();
            let fail = FailAt(seam);
            let stop = CancelAt(seam, &cancel);
            let checkpoint: &dyn Checkpoint = if outcome == "failed" { &fail } else { &stop };
            let error = apply_with(&f, &plan, checkpoint, &cancel).unwrap_err();
            assert_eq!(error.is_cancelled(), outcome == "cancelled", "{phase}/{outcome}: {error}");
            assert_eq!(
                actions::file(&f.root().join("A.esp"), &none()).unwrap(),
                plan.original
            );
            let state = f.library.db(|db| actions::state(db.conn())).unwrap();
            assert_eq!(state, plan.state, "{phase}/{outcome}");
            assert!(actions::recover(&f.library).unwrap().is_empty());
        }
    }
}

#[test]
fn stale_or_unsupported_actions_preserve_files() {
    for change in ["metadata", "payload", "new-sidecar"] {
        let f = owned();
        let plan = review(&f, "rename", "B.esp").unwrap();
        match change {
            "metadata" => f
                .library
                .customize(
                    &f.profile,
                    &f.mod_id,
                    &ModChange {
                        notes: Some("later".into()),
                        ..Default::default()
                    },
                )
                .unwrap(),
            "payload" => std::fs::write(f.plugin_path(), b"changed after review").unwrap(),
            _ => std::fs::write(f.root().join("A - Main.ba2"), b"generated later sidecar").unwrap(),
        }
        let error = message(actions::apply(&f.library, &plan, None, None, &none()));
        let wanted = if change == "new-sidecar" { "sidecars" } else { "changed" };
        assert!(error.contains(wanted), "{change}: {error}");
        assert!(!f.root().join("B.esp").exists());
    }
    for change in ["sidecar", "dependency", "active", "reference", "light", "other-profile"] {
        let f = owned();
        let (mut catalog, mut plugin) = f.catalog();
        let mut action = "rename";
        match change {
            "sidecar" => std::fs::write(f.root().join("A - Main.ba2"), b"archive placeholder").unwrap(),
            "dependency" => {
                let other = Plugin {
                    name: "Dependent.esp".into(),
                    masters: Some(vec!["A.esp".into()]),
                    ..Plugin::default()
                };
                catalog.plugins = vec![plugin.clone(), other];
            }
            "active" => {
                let mut files = f.files();
                files["plugins.txt"] = "*A.esp\n".into();
                execute(
                    &f.library,
                    &format!(
                        "UPDATE profiles SET files='{}' WHERE id='{}'",
                        files.to_string().replace('\'', "''"),
                        f.profile
                    ),
                );
            }
            "reference" => execute(
                &f.library,
                &format!(
                    "UPDATE mods SET kind='external',source='{}' WHERE id='{}'",
                    f.source.display().to_string().replace('\'', "''"),
                    f.mod_id
                ),
            ),
            "light" => {
                action = "esm";
                plugin.header = Some(json!({"flags": {"esl": true}}));
            }
            _ => {
                f.library.create_profile("Other", &f.profile, "", &none()).unwrap();
            }
        }
        let error = actions::review(&f.library, &catalog, Some(&plugin), action, "B.esp", &none());
        assert!(error.is_err(), "{change}");
        assert!(!f.root().join("B.esp").exists());
    }
}

#[test]
fn unghost_review_apply_and_undo_restores_ghosted_inventory() {
    let f = owned();
    let original = std::fs::read(f.plugin_path()).unwrap();
    let ghost = review(&f, "ghost", "").unwrap();
    actions::apply(&f.library, &ghost, None, None, &none()).unwrap();
    assert!(f.root().join("A.esp.ghost").exists());
    let operation = {
        let plan = review(&f, "unghost", "").unwrap();
        actions::apply(&f.library, &plan, None, None, &none()).unwrap()
    };
    assert_eq!(std::fs::read(f.plugin_path()).unwrap(), original);
    actions::undo(&f.library, &operation, &none()).unwrap();
    assert!(f.root().join("A.esp.ghost").exists() && !f.plugin_path().exists());
    assert_eq!(std::fs::read(f.source.join("A.esp")).unwrap(), original);
}

#[cfg(windows)]
#[test]
fn committed_journal_cleanup_error_identifies_commit_and_reopens_safely() {
    use std::os::windows::fs::OpenOptionsExt;
    let f = owned();
    let plan = review(&f, "ghost", "").unwrap();
    let journals = f.library.root().join(".plugin-actions");
    // Without FILE_SHARE_DELETE the journal cannot be removed while this handle is open.
    let held = std::sync::Mutex::new(None);
    let hold_journal = At("plugin_files.committed", || {
        let journal = std::fs::read_dir(&journals)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
            .join("journal.json");
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(journal)
            .unwrap();
        *held.lock().unwrap() = Some(handle);
    });
    let cancel = CancelToken::new();
    let error = message(apply_with(&f, &plan, &hold_journal, &cancel));
    assert!(error.contains("committed, but journal finalization failed"), "{error}");
    assert!(f.root().join("A.esp.ghost").exists());
    drop(held.lock().unwrap().take());
    let (reopened, report) = Library::open(f.library.root(), false).unwrap();
    let record = report
        .iter()
        .find_map(|entry| match entry {
            RecoveryEntry::Record(value) if value["kind"] == "plugin-file" => Some(value.clone()),
            _ => None,
        })
        .expect("a plugin-file recovery record");
    assert_eq!(record["committed"], true);
    actions::undo(&reopened, record["id"].as_str().unwrap(), &none()).unwrap();
    assert_eq!(std::fs::read(f.plugin_path()).unwrap(), plugin_bytes());
}

/// Writes a conflicting file at the destination, then fails.
struct ExternalEdit(PathBuf);

impl Checkpoint for ExternalEdit {
    fn hit(&self, name: &str) -> Result<()> {
        if name == "plugin_files.placed" {
            std::fs::write(&self.0, b"generated later external edit")?;
            return Err(Error::Io(std::io::Error::other("generated publish failure")));
        }
        Ok(())
    }
}

#[test]
fn external_destination_change_blocks_rollback_without_overwriting_it() {
    let f = owned();
    let plan = review(&f, "ghost", "").unwrap();
    let target = f.root().join("A.esp.ghost");
    let cancel = CancelToken::new();
    let error = message(apply_with(&f, &plan, &ExternalEdit(target.clone()), &cancel));
    assert!(error.contains("destination changed"), "{error}");
    assert_eq!(std::fs::read(&target).unwrap(), b"generated later external edit");
    let backups: Vec<_> = std::fs::read_dir(f.library.root().join(".plugin-actions"))
        .unwrap()
        .map(|e| e.unwrap().path().join("original"))
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(std::fs::read(&backups[0]).unwrap(), plugin_bytes());
    assert!(message(Library::open(f.library.root(), false)).contains("destination changed"));
    let _ = &f.dir;
}

struct ExitAt(String);

impl Checkpoint for ExitAt {
    fn hit(&self, name: &str) -> Result<()> {
        if name == self.0 {
            std::process::exit(37);
        }
        Ok(())
    }
}

#[test]
#[ignore = "worker for the process-crash test"]
fn plugin_file_crash_worker() {
    let Ok(request) = std::env::var("PLUGIN_FILE_CRASH") else {
        return;
    };
    let args: Value = serde_json::from_str(&request).unwrap();
    let text = |key: &str| args[key].as_str().unwrap().to_string();
    let (library, _) = Library::open(text("library"), false).unwrap();
    let (catalog, plugin) = catalog_for(&library, &text("profile"), &text("mod_id"));
    let plan = actions::review(&library, &catalog, Some(&plugin), "ghost", "", &none()).unwrap();
    let cancel = CancelToken::new();
    let exit = ExitAt(format!("plugin_files.{}", text("phase")));
    actions::apply(&library, &plan, None, None, &op(&cancel, &exit)).unwrap();
}

#[test]
#[ignore = "spawns the test binary and terminates it; run with --ignored"]
fn process_crash_reopens_with_durable_commit_or_complete_rollback() {
    for phase in ["prepared", "old-moved", "placed", "before-commit", "committed"] {
        let f = owned();
        let request = json!({"library": f.library.root(), "profile": f.profile,
            "mod_id": f.mod_id, "phase": phase});
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "plugin_file_crash_worker", "--test-threads=1"])
            .env("PLUGIN_FILE_CRASH", request.to_string())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(37), "{phase}: {}", String::from_utf8_lossy(&output.stdout));
        let (reopened, report) = Library::open(f.library.root(), false).unwrap();
        let root = f.root();
        let record = match &report[0] {
            RecoveryEntry::Record(value) => value.clone(),
            other => panic!("{other:?}"),
        };
        let committed = phase == "committed";
        assert_eq!(record["committed"], committed, "{phase}");
        assert_eq!(root.join("A.esp.ghost").exists(), committed, "{phase}");
        assert_eq!(root.join("A.esp").exists(), !committed, "{phase}");
        if committed {
            actions::undo(&reopened, record["id"].as_str().unwrap(), &none()).unwrap();
            assert_eq!(std::fs::read(root.join("A.esp")).unwrap(), plugin_bytes());
        }
    }
}
