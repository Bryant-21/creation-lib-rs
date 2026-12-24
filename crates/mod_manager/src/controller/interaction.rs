//! UI gestures that need the controller's view of the library: dragging load order, picking an
//! intake path, the preferred game folder and the executable a launch would use.

use super::{Controller, Organize, organize};
use crate::encoding;
use crate::error::{Error, Result};
use crate::executable_catalog;
use crate::executables::{Executable, local_mod_target};
use crate::fs::reject_links;
use crate::library_runtime::Library;
use crate::op::Op;
use crate::text::fold;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The list's visual order; load order can only be changed while it is ascending priority.
#[derive(Debug, Clone, Copy)]
pub struct ViewOrder<'a> {
    pub sort_by: &'a str,
    pub descending: bool,
}

pub type DragEntry = (String, i64, bool, String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drag {
    pub library_id: String,
    pub profile_id: String,
    pub mod_ids: Vec<String>,
    pub entries: Vec<DragEntry>,
    pub expected: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    Group(String),
    Priority(i64),
}

/// A validated drop, applied by `DropPlan::apply` (or by the profile actions' bulk organize).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropPlan {
    pub mod_ids: Vec<String>,
    pub expected: String,
    pub placement: Placement,
}

impl DropPlan {
    pub fn apply(&self, library: &Library, profile: &str, op: &Op) -> Result<()> {
        let change = match &self.placement {
            Placement::Group(group) => Organize { group: Some(group.clone()), ..Organize::default() },
            Placement::Priority(priority) => Organize { priority: Some(*priority), ..Organize::default() },
        };
        organize(library, profile, self.mod_ids.clone(), &change, Some(&self.expected), op)
    }
}

fn entries(rows: &[crate::library::ModRow]) -> Vec<DragEntry> {
    rows.iter()
        .map(|r| (r.id.clone(), r.priority, r.enabled, r.group.clone()))
        .collect()
}

fn digest(entries: &[DragEntry]) -> String {
    let snapshot: Vec<Value> = entries
        .iter()
        .map(|(id, priority, enabled, group)| {
            json!({"mod_id": id, "priority": priority, "enabled": i32::from(*enabled), "group_name": group})
        })
        .collect();
    encoding::digest(&json!(snapshot), true, true)
}

/// Python's `Path.resolve()`, folded for case-insensitive comparison: verbatim prefix stripped,
/// backslash separators.
pub(super) fn resolved(path: &str) -> String {
    let path = Path::new(path);
    let full = std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    let text = full.to_string_lossy();
    fold(text.strip_prefix(r"\\?\").unwrap_or(&text)).replace('/', "\\")
}

/// `inner` is `outer` or below it (both from `resolved`).
pub(super) fn within(inner: &str, outer: &str) -> bool {
    let outer = outer.trim_end_matches('\\');
    inner == outer || inner.strip_prefix(outer).is_some_and(|rest| rest.starts_with('\\'))
}

/// An ordinary existing local mod archive or unpacked folder, as an absolute path.
pub fn validate_intake(path: &Path) -> Result<PathBuf> {
    let candidate = std::path::absolute(path)?;
    reject_links(&candidate)?;
    if !local_mod_target(&candidate)? || !candidate.exists() {
        return Err(Error::invalid(
            "Choose an ordinary existing local mod archive or unpacked folder.",
        ));
    }
    let suffix = candidate
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    if !candidate.is_dir()
        && (!candidate.is_file() || ![".zip", ".7z", ".rar", ".fomod"].contains(&suffix.as_str()))
    {
        return Err(Error::invalid(
            "Choose a ZIP, 7z, RAR, FOMOD archive or unpacked mod folder.",
        ));
    }
    Ok(candidate)
}

impl Controller {
    fn drag_rows(&self, order: ViewOrder<'_>, dropping: bool) -> Result<Vec<crate::library::ModRow>> {
        if order.sort_by != "priority" || order.descending {
            return Err(Error::invalid(if dropping {
                "Choose ascending Priority before dropping load order. Visual sorting does not change priorities."
            } else {
                "Choose ascending Priority before dragging load order. Visual sorting does not change priorities."
            }));
        }
        let library = match &self.library {
            Some(library) if !self.busy() && !self.runtime_active() => library,
            _ => {
                return Err(Error::invalid(if dropping {
                    "Wait for the current worker and runtime before dropping mods."
                } else {
                    "Wait for the current worker and runtime before dragging mods."
                }));
            }
        };
        let mut rows = if self.state.target_id.is_empty() {
            self.state.rows.clone()
        } else {
            library.rows(&self.state.profile_id)?
        };
        rows.sort_by(|a, b| (a.priority, &a.id).cmp(&(b.priority, &b.id)));
        Ok(rows)
    }

    pub fn drag_begin(&self, order: ViewOrder<'_>, selected: &[String], origin: &str) -> Result<Drag> {
        let rows = self.drag_rows(order, false)?;
        let selected: BTreeSet<&str> = if selected.iter().any(|s| s == origin) {
            selected.iter().map(String::as_str).collect()
        } else {
            BTreeSet::from([origin])
        };
        let chosen: Vec<String> = rows
            .iter()
            .filter(|r| selected.contains(r.id.as_str()))
            .map(|r| r.id.clone())
            .collect();
        if !self.state.rows_by_id.contains_key(origin) || chosen.is_empty() || chosen.len() != selected.len() {
            return Err(Error::invalid(
                "Selected profile entries changed; refresh before dragging them.",
            ));
        }
        let entries = entries(&rows);
        Ok(Drag {
            library_id: self.library.as_ref().expect("checked by drag_rows").id().into(),
            profile_id: self.state.profile_id.clone(),
            mod_ids: chosen,
            expected: digest(&entries),
            entries,
        })
    }

    /// `None` when the selection is dropped on itself.
    pub fn drag_drop(
        &self,
        order: ViewOrder<'_>,
        gesture: &Drag,
        target: &str,
        group: Option<&str>,
        after: bool,
    ) -> Result<Option<DropPlan>> {
        let rows = self.drag_rows(order, true)?;
        let library = self.library.as_ref().expect("checked by drag_rows");
        if library.id() != gesture.library_id
            || self.state.profile_id != gesture.profile_id
            || entries(&rows) != gesture.entries
        {
            return Err(Error::invalid(
                "Profile entries changed during this drag. Drag the selection again.",
            ));
        }
        let selected = &gesture.mod_ids;
        let placement = if let Some(group) = group {
            Placement::Group(group.into())
        } else if !selected.iter().any(|id| id == target) {
            let mut priority = 0;
            let mut found = false;
            for (id, ..) in &gesture.entries {
                if !selected.contains(id) {
                    if id == target {
                        found = true;
                        break;
                    }
                    priority += 1;
                }
            }
            if !found {
                return Err(Error::invalid(
                    "The target profile entry changed; drag the selection again.",
                ));
            }
            Placement::Priority(priority + i64::from(after))
        } else {
            return Ok(None);
        };
        Ok(Some(DropPlan {
            mod_ids: gesture.mod_ids.clone(),
            expected: gesture.expected.clone(),
            placement,
        }))
    }

    /// The game folder to start from: the launch target's, the explicit one, the imported
    /// instance's, then the app's configured one.
    pub fn preferred_game(&self, explicit: &str, configured_root: &str) -> String {
        if !self.state.target_id.is_empty()
            && let Some(target) = self.state.targets.iter().find(|t| t.id == self.state.target_id)
        {
            return target.game_root.clone();
        }
        if !explicit.is_empty() {
            return explicit.into();
        }
        let imported = self.state.instance_configuration["game"]["gamepath"]
            .as_str()
            .unwrap_or("");
        if !imported.is_empty() {
            return imported.into();
        }
        configured_root.into()
    }

    /// The instance the selected profile was imported from, `""` when none.
    pub fn instance_id(&self) -> String {
        self.state
            .profiles
            .iter()
            .find(|p| p.id == self.state.profile_id)
            .and_then(|p| p.files["_modbox_instance_id"].as_str())
            .unwrap_or("")
            .into()
    }

    /// Which executable a launch uses: `(id, definition)`, the id `""` when none is available.
    pub fn selected_executable(&self, selected: &str) -> Result<(String, Option<Executable>)> {
        let executables = &self.state.executables;
        if !self.state.target_id.is_empty() {
            if let Some(target) = self.state.targets.iter().find(|t| t.id == self.state.target_id)
                && let Some(item) = executables.iter().find(|e| e.id == selected && !e.hidden)
            {
                let same = resolved(&item.binary) == resolved(&target.binary);
                let parent = Path::new(&item.binary)
                    .parent()
                    .map(|p| resolved(&p.to_string_lossy()));
                let root = !target.managed() && parent == Some(resolved(&target.game_root));
                if same || root {
                    return Ok((selected.into(), Some(item.clone())));
                }
            }
            return Ok((selected.into(), self.state.target_executable.clone()));
        }
        let visible: Vec<&Executable> = executables.iter().filter(|e| !e.hidden).collect();
        if let Some(item) = visible.iter().find(|e| e.id == selected) {
            return Ok((selected.into(), Some((*item).clone())));
        }
        let default = match &self.library {
            Some(library) => executable_catalog::preferences(library, &self.instance_id())?.default,
            None => String::new(),
        };
        let preferred = visible.iter().position(|e| e.id == default);
        let loader = visible.iter().position(|e| {
            Path::new(&e.binary)
                .file_name()
                .is_some_and(|n| n.to_string_lossy().to_lowercase() == "f4se_loader.exe")
        });
        Ok(match visible.get(preferred.or(loader).unwrap_or(0)) {
            Some(item) => (item.id.clone(), Some((*item).clone())),
            None => (String::new(), None),
        })
    }
}
