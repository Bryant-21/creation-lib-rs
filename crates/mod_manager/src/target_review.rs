use crate::encoding;
use crate::error::{Error, Result};
use crate::executables::{Executable, definition, launch_local_path, resolve};
use crate::f4se_root_setup;
use crate::f4se_setup;
use crate::fs::reject_links;
use crate::instances::validate_root;
use crate::library_runtime::{Library, RecoveryEntry};
use crate::library_view::TargetState;
use crate::op::Op;
use crate::pe_metadata::pe_machine;
use crate::profile_state::{read_text, validate_ini};
use crate::reference_sources::{DirectoryIdentity, directory_identity, within};
use crate::target_settings::{Signature, Target, targets};
use crate::text::fold;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// What a review remembers about an input: a file's fingerprint or a directory's identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Stamp {
    File(Signature),
    Directory(DirectoryIdentity),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetReview {
    pub library_id: String,
    pub target: Target,
    pub expected: String,
    pub inputs: Vec<(String, Stamp)>,
}

#[derive(Debug, Clone, Default)]
pub struct TargetRequest {
    pub name: String,
    pub game_root: String,
    pub binary: String,
    pub working_directory: String,
    pub arguments: String,
    /// The id of the target being edited; empty for a new one.
    pub identifier: String,
}

/// `Path ==` on Windows: case-insensitive.
pub(crate) fn same_path(first: &Path, second: &Path) -> bool {
    within(first, second) && within(second, first)
}

fn file_stamp(path: &Path) -> Result<Stamp> {
    Ok(Stamp::File(crate::executables::file_signature(path)?))
}

fn unchanged(plan: &TargetReview) -> Result<()> {
    for (path, expected) in &plan.inputs {
        let path = Path::new(path);
        reject_links(path)?;
        let actual = match expected {
            Stamp::Directory(_) => Stamp::Directory(directory_identity(path)?),
            Stamp::File(_) => file_stamp(path)?,
        };
        if actual != *expected {
            return Err(Error::invalid(
                "Target executable/default INI or working directory changed after review.",
            ));
        }
    }
    Ok(())
}

pub fn review(library: &Library, request: &TargetRequest, op: &Op) -> Result<TargetReview> {
    let id = request.identifier.as_str();
    let automatic = request.binary.is_empty();
    let (_, game) = validate_root("fo4", Path::new(&request.game_root), library.root())?;
    let binary = if automatic {
        game.join(if game.join("f4se_loader.exe").is_file() {
            "f4se_loader.exe"
        } else {
            "Fallout4.exe"
        })
        .to_string_lossy()
        .into_owned()
    } else {
        request.binary.clone()
    };
    let working_directory = if request.working_directory.is_empty() {
        game.to_string_lossy().into_owned()
    } else {
        request.working_directory.clone()
    };
    let executable = definition(Executable {
        id: id.into(),
        title: request.name.clone(),
        binary,
        arguments: request.arguments.clone(),
        working_directory,
        steam_app_id: "377160".into(),
        ..Default::default()
    })?;
    let mut chosen = launch_local_path(&executable.binary, "Target executable", false)?;
    let parent = resolve(chosen.parent().unwrap_or(Path::new("")))?;
    if !same_path(&parent, &game)
        || !matches!(
            fold(&chosen.file_name().unwrap_or_default().to_string_lossy()).as_str(),
            "fallout4.exe" | "f4se_loader.exe"
        )
    {
        return Err(Error::invalid(
            "Each target must use its own Fallout4.exe or f4se_loader.exe.",
        ));
    }
    let cwd = launch_local_path(
        &executable.working_directory,
        "Target working directory",
        true,
    )?;
    let directory = (
        cwd.to_string_lossy().into_owned(),
        Stamp::Directory(directory_identity(&cwd)?),
    );
    for path in [&chosen, &game.join("Fallout4.exe")] {
        if pe_machine(path)? != 0x8664 {
            return Err(Error::invalid(
                "FO4 launch targets require x64 game/loader executables.",
            ));
        }
    }
    let mut defaults = json!({"Fallout4.ini":"[General]\n","Fallout4Prefs.ini":"[General]\n","Fallout4Custom.ini":"[Archive]\nbInvalidateOlderFiles=1\nsResourceDataDirsFinal=\n"});
    let mut minimal = vec!["Fallout4.ini", "Fallout4Prefs.ini"];
    let mut inputs: Vec<(String, Stamp)> = Vec::new();
    let default = game.join("Fallout4_default.ini");
    reject_links(&default)?;
    if default.is_file() {
        let before = file_stamp(&default)?;
        let text = read_text(&default, 2 * 1024 * 1024)?;
        if file_stamp(&default)? != before {
            return Err(Error::invalid(
                "Target default INI changed while reading it.",
            ));
        }
        validate_ini("Fallout4.ini", &text)?;
        defaults["Fallout4.ini"] = text.into();
        minimal.remove(0);
        inputs.push((default.to_string_lossy().into_owned(), before));
    }
    defaults["_modbox_minimal_inis"] = encoding::encode(&json!(minimal), true, true).into();
    for path in BTreeSet::from([chosen.clone(), game.join("Fallout4.exe")]) {
        inputs.push((path.to_string_lossy().into_owned(), file_stamp(&path)?));
    }
    inputs.push(directory);
    let mut runtime = f4se_setup::inspect_folder(&game, op)?;
    op.check()?;
    let existing = library.db(|db| targets(db.conn()))?;
    let duplicate = existing
        .iter()
        .find(|v| fold(&v.name) == fold(&executable.title));
    let finish = |target: Target| TargetReview {
        library_id: library.id().into(),
        target,
        expected: encoding::digest(&json!(existing), false, false),
        inputs: inputs.clone(),
    };
    if id.is_empty()
        && let Some(duplicate) = duplicate
    {
        let same_binary = fold(&duplicate.binary) == fold(&chosen.to_string_lossy())
            || automatic && duplicate.managed();
        if !same_binary
            || fold(&duplicate.game_root) != fold(&game.to_string_lossy())
            || fold(&duplicate.working_directory) != fold(&cwd.to_string_lossy())
            || duplicate.arguments != request.arguments
        {
            return Err(Error::invalid(
                "This target name already refers to a different configuration. Edit it or use another name.",
            ));
        }
        if duplicate.f4se["game_signature"] != runtime["game_signature"] {
            return Err(Error::invalid(
                "This target game executable changed. Edit the selected folder and prepare its matching F4SE again.",
            ));
        }
        return Ok(finish(duplicate.clone()));
    }
    if !id.is_empty() && !existing.iter().any(|v| v.id == id) {
        return Err(Error::invalid("This launch target no longer exists."));
    }
    if duplicate.is_some_and(|v| v.id != id) {
        return Err(Error::invalid("Choose a unique launch target name."));
    }
    if id.is_empty() && existing.len() >= 32 {
        return Err(Error::invalid(
            "This library already has 32 launch targets.",
        ));
    }
    if let Some(previous) = existing.iter().find(|v| v.id == id) {
        if previous.root_setup() {
            return Err(Error::invalid(
                "Restore this target's game-root setup before editing its folder/runtime definition.",
            ));
        }
        if fold(&previous.game_root) == fold(&game.to_string_lossy())
            && previous.managed()
            && previous.f4se["game_signature"] == runtime["game_signature"]
        {
            runtime = previous.f4se.clone();
            chosen = PathBuf::from(&previous.binary);
        }
    }
    Ok(finish(Target {
        id: executable.id,
        name: executable.title,
        game_root: game.to_string_lossy().into_owned(),
        binary: chosen.to_string_lossy().into_owned(),
        working_directory: cwd.to_string_lossy().into_owned(),
        arguments: executable.arguments,
        defaults,
        f4se: runtime,
    }))
}

/// Stores the reviewed target; returns its id.
pub fn apply(library: &Library, plan: &TargetReview, op: &Op) -> Result<String> {
    if plan.library_id != library.id() {
        return Err(Error::invalid("Library changed after target review."));
    }
    library.runtime_write_guard()?;
    unchanged(plan)?;
    library.db(|db| {
        db.immediate(|tx| {
            if encoding::digest(&json!(targets(tx)?), false, false) != plan.expected {
                return Err(Error::invalid(
                    "Launch target configurations changed after review.",
                ));
            }
            op.check()?;
            tx.execute_batch("CREATE TABLE IF NOT EXISTS launch_targets(id TEXT PRIMARY KEY,name TEXT NOT NULL,record TEXT NOT NULL); CREATE TABLE IF NOT EXISTS launch_target_profiles(target_id TEXT NOT NULL,profile_id TEXT NOT NULL,files TEXT NOT NULL,PRIMARY KEY(target_id,profile_id))")?;
            tx.execute(
                "INSERT INTO launch_targets VALUES (?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name,record=excluded.record",
                params![plan.target.id, plan.target.name, json!(plan.target).to_string()],
            )?;
            op.hit("launch_targets")?;
            op.check()?;
            unchanged(plan)?;
            library.runtime_write_guard()?;
            Ok(plan.target.id.clone())
        })
    })
}

/// Reports target state an interruption left behind. Nothing under a game folder is changed.
pub fn recover(library: &Library) -> Result<Vec<RecoveryEntry>> {
    let all = library.db(|db| targets(db.conn()))?;
    let mut report = Vec::new();
    for target in all {
        let path = library.root().join(".launch-targets").join(&target.id);
        reject_links(&path)?;
        if !path.is_dir() {
            continue;
        }
        let state = library.db(|db| TargetState::open(db.conn(), library, &target.id))?;
        let scope = library.target_scope(&state);
        let none = Op::none();
        report.extend(crate::save_transfer::recover(&scope, &none)?);
        report.extend(crate::overwrite::recover(&scope)?);
        report.extend(crate::backup_prune::recover(&scope, &none)?);
        for receipt in f4se_root_setup::history(library, &target.id)? {
            let unfinished = matches!(receipt.state.as_str(), "pending" | "restoring");
            let locked = receipt.state == "complete"
                && Path::new(&receipt.game)
                    .join(f4se_root_setup::LOCK)
                    .exists();
            if unfinished || locked {
                report.push(RecoveryEntry::Message(format!(
                    "{}: game-root F4SE setup needs explicit reviewed restore/recovery ({}). Reopening did not change game files.",
                    target.name, receipt.id
                )));
            }
        }
        let stages = path.join("f4se");
        reject_links(&stages)?;
        if stages.is_dir() {
            for (index, entry) in std::fs::read_dir(stages)?.enumerate() {
                if index >= 256 {
                    return Err(Error::invalid(
                        "Target F4SE retention exceeds 256 folders; review retained stages before retrying.",
                    ));
                }
                let entry = entry?;
                reject_links(&entry.path())?;
                if entry.file_name().to_string_lossy().starts_with("pending-") {
                    report.push(RecoveryEntry::Message(format!(
                        "{}: interrupted F4SE preparation retained at {}. It is ignored by Run; retry prepares a new stage.",
                        target.name,
                        entry.path().display()
                    )));
                }
            }
        }
    }
    Ok(report)
}
