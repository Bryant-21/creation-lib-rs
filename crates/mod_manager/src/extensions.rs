//! Versioned, explicitly registered metadata adapters.
//!
//! No discovery, dynamic loading, scripts from packages or MO2 binary loading. Callbacks run on
//! the calling worker and must be trusted application code; their results are checked against
//! the request before anything is published.

use crate::archive_index::Archive;
use crate::combined_data::{self, Entry};
use crate::conflicts::FileEntry;
use crate::error::{Error, Result};
use crate::op::Op;
use crate::plugin_state::plugin_name;
use crate::save_inspection::{self, Inspection};
use crate::saves::Save;
use crate::text::fold;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const API_VERSION: u32 = 1;
const MAX_ADAPTERS: usize = 64;

pub type SaveCallback = Arc<dyn Fn(&Save, &Op) -> Result<Inspection> + Send + Sync>;
pub type ArchiveCallback = Arc<
    dyn Fn(&str, Option<&FileEntry>, &[Arc<Archive>], &BTreeMap<String, String>, &str) -> Entry
        + Send
        + Sync,
>;

#[derive(Clone)]
pub enum Callback {
    Save(SaveCallback),
    Archive(ArchiveCallback),
}

#[derive(Clone)]
pub struct Adapter {
    pub id: String,
    pub name: String,
    /// `"save"` or `"archive"`; must match the callback.
    pub kind: String,
    pub game: String,
    pub callback: Callback,
    pub summary: String,
    pub api_version: u32,
}

impl Adapter {
    pub fn new(
        id: &str,
        name: &str,
        kind: &str,
        game: &str,
        callback: Callback,
        summary: &str,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            kind: kind.into(),
            game: game.into(),
            callback,
            summary: summary.into(),
            api_version: API_VERSION,
        }
    }
}

fn valid_id(value: &str, limit: usize, punctuation: bool) -> bool {
    !value.is_empty()
        && value.len() <= limit
        && value.as_bytes()[0].is_ascii_lowercase()
        && value.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || (punctuation && b"_.-".contains(&c))
        })
}

#[derive(Default)]
pub struct Registry {
    adapters: Vec<Adapter>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn adapters(&self) -> &[Adapter] {
        &self.adapters
    }

    pub fn register(&mut self, adapter: Adapter) -> Result<()> {
        if adapter.api_version != API_VERSION {
            return Err(Error::invalid(
                "Metadata adapter API version is unsupported.",
            ));
        }
        let callback_kind = match adapter.callback {
            Callback::Save(_) => "save",
            Callback::Archive(_) => "archive",
        };
        if !valid_id(&adapter.id, 64, true)
            || !matches!(adapter.kind.as_str(), "save" | "archive")
            || adapter.kind != callback_kind
        {
            return Err(Error::invalid(
                "Metadata adapter identity or kind is invalid.",
            ));
        }
        if !valid_id(&adapter.game, 32, false) {
            return Err(Error::invalid(
                "Metadata adapter needs a canonical game identity and callable.",
            ));
        }
        if adapter.name.is_empty()
            || adapter.name.chars().count() > 128
            || adapter.summary.chars().count() > 1024
        {
            return Err(Error::invalid(
                "Metadata adapter display text exceeds its bounds.",
            ));
        }
        if self
            .adapters
            .iter()
            .any(|a| a.id == adapter.id || (a.kind == adapter.kind && a.game == adapter.game))
        {
            return Err(Error::invalid(
                "An adapter for this game/kind or identity is already registered.",
            ));
        }
        if self.adapters.len() >= MAX_ADAPTERS {
            return Err(Error::invalid(
                "Metadata adapter registry exceeds its 64-adapter limit.",
            ));
        }
        self.adapters.push(adapter);
        Ok(())
    }

    pub fn adapter(&self, kind: &str, game: &str) -> Result<&Adapter> {
        let canonical = if game == "fallout4" { "fo4" } else { game };
        self.adapters
            .iter()
            .find(|a| a.kind == kind && a.game == canonical)
            .ok_or_else(|| {
                Error::invalid(format!(
                    "No registered {kind} metadata adapter for {canonical}."
                ))
            })
    }

    /// Runs the save adapter and publishes its result only if it describes `save` and is bounded,
    /// unambiguous and still current.
    pub fn inspect_save(&self, game: &str, save: &Save, op: &Op) -> Result<Inspection> {
        op.check()?;
        let Callback::Save(callback) = &self.adapter("save", game)?.callback else {
            unreachable!("register keeps kind and callback in step");
        };
        let result = callback(save, op)?;
        op.check()?;
        if result.path != save.path {
            return Err(Error::invalid(
                "Save adapter returned an invalid result or a different source.",
            ));
        }
        if result.regular.len() > 255 || result.light.len() > 4096 || result.notices.len() > 64 {
            return Err(Error::invalid(
                "Save adapter result exceeds metadata bounds.",
            ));
        }
        let mut names = BTreeSet::new();
        for name in result.regular.iter().chain(&result.light) {
            plugin_name(name)?;
            if !names.insert(fold(name)) {
                return Err(Error::invalid(
                    "Save adapter returned ambiguous plugin names.",
                ));
            }
        }
        save_inspection::validate(&result, op.cancel)?;
        let identity = (result.stamp.0, result.stamp.1);
        let snapshot = (result.stamp.2, result.stamp.3);
        if snapshot != (save.size, save.modified)
            || save.identity.is_some_and(|expected| expected != identity)
        {
            return Err(Error::invalid(
                "Save adapter result does not match the inventory snapshot.",
            ));
        }
        Ok(result)
    }

    pub fn resolve_archive(
        &self,
        path: &str,
        loose: Option<&FileEntry>,
        archives: &[Arc<Archive>],
        settings: &BTreeMap<String, String>,
        game: &str,
    ) -> Result<Entry> {
        let Callback::Archive(callback) = &self.adapter("archive", game)?.callback else {
            unreachable!("register keeps kind and callback in step");
        };
        let result = callback(path, loose, archives, settings, game);
        if result.path != path
            || result.loose.as_ref() != loose
            || result.archives.as_slice() != archives
        {
            return Err(Error::invalid(
                "Archive adapter returned mismatched provenance.",
            ));
        }
        if result
            .winner
            .as_ref()
            .is_some_and(|winner| !result.active().contains(winner))
        {
            return Err(Error::invalid(
                "Archive adapter selected an inactive or unknown winner.",
            ));
        }
        if result.reason.chars().count() > 4096 {
            return Err(Error::invalid(
                "Archive adapter explanation exceeds its bound.",
            ));
        }
        Ok(result)
    }
}

/// The two adapters the manager ships: FO4 save plugin tables and FO4 combined Data.
pub fn builtin_registry() -> Registry {
    let mut registry = Registry::new();
    registry
        .register(Adapter::new(
            "fo4.save-plugins",
            "Fallout 4 save plugin tables",
            "save",
            "fo4",
            Callback::Save(Arc::new(|save, op| save_inspection::inspect(save, op.cancel))),
            "Read-only header versions 11/12/13/15; version 15 form 68+ regular/light tables. No save-body decoding.",
        ))
        .expect("built-in save adapter is valid");
    registry
        .register(Adapter::new(
            "fo4.archive-provenance",
            "Fallout 4 combined Data",
            "archive",
            "fo4",
            Callback::Archive(Arc::new(combined_data::resolve)),
            "INI/plugin load-plan predictions with explicit unresolved attachment and loose override cases.",
        ))
        .expect("built-in archive adapter is valid");
    registry
}
