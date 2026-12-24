use crate::error::{Error, Result};
use crate::executables::file_signature;
use crate::f4se_setup;
use crate::fs::reject_links;
use crate::op::Op;
use crate::pe_metadata::pe_file_version;
use crate::plugin_inventory::Scope;
use crate::text::fold;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `(device, file index, size, mtime ns)` of a file the discovery read.
pub type Signature = (u64, u64, u64, i64);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Sorted version-condition tags this snapshot was asked about.
    pub requested: Vec<String>,
    /// `game` and `f4se` version strings that could be established.
    pub versions: BTreeMap<String, String>,
    /// `(folded path, signature)` of every file the versions came from.
    pub inputs: Vec<(String, Signature)>,
    pub issues: Vec<String>,
}

fn executable(game: &str) -> &'static str {
    match game {
        "fo4" => "Fallout4.exe",
        "fo3" => "Fallout3.exe",
        "fnv" => "FalloutNV.exe",
        "skyrim" => "TESV.exe",
        "skyrimse" => "SkyrimSE.exe",
        _ => "",
    }
}

fn discover(
    scope: &Scope,
    root: &str,
    path: &Path,
    game: &str,
    requested: &[String],
    snapshot: &mut Snapshot,
    op: &Op,
) -> Result<()> {
    reject_links(path)?;
    if !path.is_file() {
        snapshot.issues.push(
            "The configured game executable is unavailable for version discovery.".into(),
        );
        return Ok(());
    }
    let wants = |tag: &str| requested.iter().any(|v| v == tag);
    let before = file_signature(path)?;
    let version = pe_file_version(path)?;
    if file_signature(path)? != before {
        return Err(Error::invalid(
            "Game executable changed during installer version discovery.",
        ));
    }
    snapshot.inputs.push((fold(&path.to_string_lossy()), before));
    if let Some((a, b, c, d)) = version {
        snapshot.versions.insert("game".into(), format!("{a}.{b}.{c}.{d}"));
    } else if wants("gameDependency") {
        snapshot.issues.push(
            "Game fixed version metadata is unavailable; supply an explicit version.".into(),
        );
    }
    if wants("f4seDependency") && game == "fo4" {
        let target = match scope.view().target_id() {
            Some(_) => scope.library.db(|db| scope.view().target(db.conn()))?,
            None => None,
        };
        let state = match target.as_ref().filter(|t| t.f4se["state"] == "ready") {
            Some(target) => target.f4se.clone(),
            None => f4se_setup::inspect_folder(Path::new(root), op)?,
        };
        if state["state"] == "ready" {
            if let Some(target) = &target {
                f4se_setup::validate_ready(target, op, Some(&scope.root()))?;
            }
            snapshot.versions.insert(
                "f4se".into(),
                state["version"].as_str().unwrap_or("").to_owned(),
            );
            for entry in state["root_files"].as_array().into_iter().flatten() {
                op.check()?;
                let source = PathBuf::from(entry[1].as_str().unwrap_or(""));
                let actual = file_signature(&source)?;
                let expected = (
                    entry[2][0].as_u64(),
                    entry[2][1].as_u64(),
                    entry[2][2].as_u64(),
                    entry[2][3].as_i64(),
                );
                if (Some(actual.0), Some(actual.1), Some(actual.2), Some(actual.3)) != expected {
                    return Err(Error::invalid(
                        "F4SE component changed during installer dependency discovery.",
                    ));
                }
                snapshot
                    .inputs
                    .push((fold(&source.to_string_lossy()), actual));
            }
        } else {
            let reason = state["reason"]
                .as_str()
                .or(state["state"].as_str())
                .unwrap_or("unknown");
            snapshot
                .issues
                .push(format!("Matching F4SE was not discovered: {reason}"));
        }
    }
    for tag in requested {
        if !matches!(tag.as_str(), "gameDependency" | "f4seDependency") {
            snapshot.issues.push(format!(
                "{tag}: automatic version discovery is not implemented; supply an explicit version."
            ));
        }
    }
    if wants("f4seDependency") && game != "fo4" {
        snapshot
            .issues
            .push("F4SE dependency does not match this game's adapter.".into());
    }
    Ok(())
}

/// Reads the configured game executable (and F4SE for FO4) once, verifying nothing moved while
/// it did. Problems other than cancellation become issues, so a script can still be reviewed.
pub fn capture(
    scope: &Scope,
    configuration: &serde_json::Value,
    game: &str,
    requested: &[String],
    op: &Op,
) -> Result<Snapshot> {
    let mut requested = requested.to_vec();
    requested.sort();
    let mut snapshot = Snapshot {
        requested: requested.clone(),
        ..Snapshot::default()
    };
    if requested.is_empty() {
        return Ok(Snapshot::default());
    }
    let root = configuration["game"]["gamepath"].as_str().unwrap_or("");
    let name = executable(game);
    if root.is_empty() || name.is_empty() {
        snapshot
            .issues
            .push("Version discovery needs a supported configured game folder.".into());
        return Ok(snapshot);
    }
    op.check()?;
    let path = Path::new(root).join(name);
    match discover(scope, root, &path, game, &requested, &mut snapshot, op) {
        Ok(()) => {}
        Err(error) if error.is_cancelled() => return Err(error),
        Err(error @ (Error::Invalid(_) | Error::Io(_))) => {
            snapshot.versions.clear();
            snapshot
                .issues
                .push(format!("Version discovery is unavailable: {error}"));
        }
        Err(error) => return Err(error),
    }
    op.check()?;
    Ok(snapshot)
}
