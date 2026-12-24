//! Which archive-supplied assets an installer's conditions can see as present.

use crate::archive_index::build as build_archives;
use crate::conflicts::FileIndex;
use crate::error::{Error, Result};
use crate::op::Op;
use crate::plugin_inventory::Scope;
use crate::text::fold;
use std::collections::{BTreeMap, BTreeSet};

/// `(name, provider path, size, modified, selected, activation, rank)` of one container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveRecord {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub modified: i64,
    pub selected: bool,
    pub activation: String,
    pub rank: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// `(folded path, "Active" | "Missing")` per requested asset that could be decided.
    pub states: Vec<(String, &'static str)>,
    pub archives: Vec<ArchiveRecord>,
    pub issues: Vec<String>,
}

const STANDARD: [&str; 2] = [" - main.ba2", " - textures.ba2"];

/// Decides each requested non-plugin asset from the profile's archives. Anything that cannot be
/// decided becomes an issue instead of a state.
pub fn capture(
    scope: &Scope,
    profile: &str,
    requested: &[String],
    loose: &FileIndex,
    game: &str,
    game_available: bool,
    op: &Op,
) -> Result<Snapshot> {
    let present = loose
        .files
        .iter()
        .filter(|entry| entry.winner().is_some())
        .map(|entry| fold(&entry.path))
        .collect::<BTreeSet<_>>();
    let assets = requested
        .iter()
        .filter(|n| {
            ![".esp", ".esm", ".esl"].iter().any(|s| n.ends_with(s)) && !present.contains(*n)
        })
        .collect::<Vec<_>>();
    if assets.is_empty() || !game_available {
        return Ok(Snapshot::default());
    }
    op.check()?;
    let index = match build_archives(scope, profile, op, None, Some(loose)) {
        Ok(index) => index,
        Err(error) if error.is_cancelled() => return Err(error),
        Err(error @ (Error::Invalid(_) | Error::Io(_))) => {
            return Ok(Snapshot {
                issues: vec![format!(
                    "Archive dependency inventory is unavailable: {error}"
                )],
                ..Snapshot::default()
            });
        }
        Err(error) => return Err(error),
    };
    let archives = index
        .archives
        .iter()
        .map(|a| ArchiveRecord {
            name: a.name.clone(),
            path: a.provider.path.clone(),
            size: a.provider.size,
            modified: a.provider.modified,
            selected: a.selected,
            activation: a.activation.clone(),
            rank: a.rank,
        })
        .collect();
    let members = index
        .members
        .iter()
        .map(|m| (fold(&m.path), &m.archives))
        .collect::<BTreeMap<_, _>>();
    let mut states = Vec::new();
    let mut issues = Vec::new();
    for name in assets {
        op.check()?;
        let mut active = false;
        let mut unresolved = game != "fo4";
        for archive in members.get(name).into_iter().flat_map(|a| a.iter()) {
            if !archive.selected {
                continue;
            }
            let standard = STANDARD.iter().any(|s| fold(&archive.name).ends_with(s));
            let accepted = archive.activation == "listed"
                || (archive.activation == "plugin candidate" && standard);
            active |= accepted;
            unresolved |= archive.activation == "unknown"
                || (archive.activation == "plugin candidate" && !accepted);
        }
        if active {
            states.push((name.clone(), "Active"));
        } else if unresolved {
            issues.push(format!(
                "{name}: archive attachment is unresolved; confirm its dependency state explicitly."
            ));
        } else {
            states.push((name.clone(), "Missing"));
        }
    }
    Ok(Snapshot {
        states,
        archives,
        issues,
    })
}
