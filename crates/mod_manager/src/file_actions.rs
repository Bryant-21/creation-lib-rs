//! Hiding and unhiding files (or a whole mod subfolder) of manager-owned mods by renaming them to
//! or from `.mohidden`, as one recoverable reinstall that keeps empty folders and Nexus origin.

use crate::conflicts::Provider;
use crate::error::{Error, Result};
use crate::fs::{reject_links, relative_path};
use crate::keys::transaction_key;
use crate::library_runtime::{InstallOptions, Library};
use crate::op::Op;
use crate::package::{OWNED_LIMITS, Package, signature, validate_destinations};
use crate::text::fold;
use crate::transactions::NexusOrigin;
use rusqlite::OptionalExtension;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// `source` below `root`, compared case-insensitively like Windows, as a `/` path.
fn below(source: &Path, root: &Path) -> Option<String> {
    let name = |c: std::path::Component<'_>| fold(&c.as_os_str().to_string_lossy());
    let mut parts = source.components();
    for expected in root.components() {
        if name(parts.next()?) != name(expected) {
            return None;
        }
    }
    Some(
        parts
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

fn owned_path(
    library: &Library,
    provider: &Provider,
    parent: bool,
) -> Result<(PathBuf, PathBuf, String)> {
    let root = library
        .root()
        .join("mods")
        .join(transaction_key(&provider.mod_id)?);
    let source = std::path::absolute(&provider.path)?;
    if !parent {
        reject_links(&source)?;
    }
    let Some(relative) = below(&source, &root) else {
        return Err(Error::invalid(if parent {
            "Only canonical manager-owned content has a hideable parent."
        } else {
            "Only files in this library's owned mod folders can be hidden or unhidden."
        }));
    };
    let name = relative_path(&relative, false)?;
    Ok((root, source, name))
}

fn hidden(part: &str) -> bool {
    fold(part).ends_with(".mohidden")
}

/// The folder a parent toggle acts on: the file's directory, or its outermost hidden one.
fn folder(name: &str) -> String {
    let mut parts = name.split('/').collect::<Vec<_>>();
    parts.pop();
    if let Some(index) = parts.iter().rposition(|p| hidden(p)) {
        parts.truncate(index + 1);
    }
    parts.join("/")
}

pub fn parent_folder(library: &Library, provider: &Provider) -> Result<String> {
    Ok(folder(&owned_path(library, provider, true)?.2))
}

fn unchanged(source: &Path, provider: &Provider, message: &str) -> Result<()> {
    if signature(source)? != (provider.size, i128::from(provider.modified)) {
        return Err(Error::invalid(message));
    }
    Ok(())
}

pub fn toggle_hidden(library: &Library, provider: &Provider, op: &Op) -> Result<String> {
    toggle(library, provider, op, false)
}

pub fn toggle_parent_hidden(library: &Library, provider: &Provider, op: &Op) -> Result<String> {
    toggle(library, provider, op, true)
}

/// Returns the new name of the renamed file or folder.
fn toggle(library: &Library, provider: &Provider, op: &Op, parent: bool) -> Result<String> {
    library.runtime_write_guard()?;
    let (root, source, name) = owned_path(library, provider, parent)?;
    let name = if parent {
        let folder = folder(&name);
        if folder.is_empty() {
            return Err(Error::invalid(
                "A root-level file has no mod subfolder to hide.",
            ));
        }
        folder
    } else {
        if name.split('/').rev().skip(1).any(hidden) {
            return Err(Error::invalid(
                "Unhide the parent folder before changing a file beneath it.",
            ));
        }
        name
    };
    reject_links(&source)?;
    unchanged(
        &source,
        provider,
        if parent {
            "File changed after inspection. Refresh Files before changing its parent."
        } else {
            "File changed after inspection. Refresh Files before hiding it."
        },
    )?;
    let destination = if hidden(&name) {
        name[..name.len() - ".mohidden".len()].to_owned()
    } else {
        format!("{name}.mohidden")
    };
    relative_path(&destination, false)?;
    if parent {
        let target = destination.split('/').fold(root.clone(), |p, c| p.join(c));
        reject_links(&target)?;
        if target.exists() {
            return Err(Error::invalid(
                "Parent-folder hide/unhide destination already exists; no folders were merged or replaced.",
            ));
        }
    }
    let review = library.review_owned(&provider.mod_id, op)?;
    let nexus = library
        .db(|db| {
            Ok(db
                .conn()
                .query_row(
                    "SELECT version,nexus_game,nexus_mod_id,nexus_file_id FROM mods WHERE id=?",
                    [&provider.mod_id],
                    |row| {
                        Ok(NexusOrigin {
                            version: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                            game: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                            mod_id: row.get::<_, Option<i64>>(2)?.unwrap_or_default(),
                            file_id: row.get::<_, Option<i64>>(3)?.unwrap_or_default(),
                        })
                    },
                )
                .optional()?)
        })?
        .ok_or_else(|| Error::invalid("This mod is no longer in the library."))?;
    let package = Package::open(&root, op.cancel, &OWNED_LIMITS, false)?;
    unchanged(
        &source,
        provider,
        if parent {
            "File changed while preparing parent-folder replacement. Refresh Files first."
        } else {
            "File changed while preparing hidden-content replacement. Refresh Files first."
        },
    )?;
    let folded_name = fold(&name);
    let rename = |value: &str| -> String {
        if fold(value) == folded_name
            || (parent && fold(value).starts_with(&format!("{folded_name}/")))
        {
            let rest: String = value.chars().skip(name.chars().count()).collect();
            format!("{destination}{rest}")
        } else {
            value.to_owned()
        }
    };
    let files = package.files();
    let plan = files
        .values()
        .map(|value| (rename(value), value.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let output = package
        .directories
        .iter()
        .map(|value| rename(value))
        .collect::<BTreeSet<_>>();
    let folded = |values: &BTreeSet<String>| values.iter().map(|p| fold(p)).collect::<BTreeSet<_>>();
    if plan.len() != files.len()
        || (parent
            && (output.len() != package.directories.len() || folded(&output).len() != output.len()))
    {
        return Err(Error::invalid(if parent {
            "Parent-folder rename creates a Windows destination collision."
        } else {
            "Hide/unhide destination already exists; no file was replaced."
        }));
    }
    validate_destinations(&plan.keys().cloned().collect::<Vec<_>>())?;
    if parent
        && plan
            .keys()
            .any(|p| folded(&output).contains(&fold(p)))
    {
        return Err(Error::invalid(
            "Parent-folder rename creates a file/directory collision.",
        ));
    }
    op.check()?;
    let restore_directories = if parent {
        output.into_iter().collect()
    } else {
        package.directories.iter().cloned().collect()
    };
    library.reinstall(
        &review,
        &package,
        &plan,
        &InstallOptions {
            nexus: Some(nexus),
            restore_directories,
            ..InstallOptions::default()
        },
        op,
    )?;
    Ok(destination)
}
