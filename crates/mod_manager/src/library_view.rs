//! A library seen through the selected launch target's state folder and profile overlay.
//! Methods take the open connection like the other leaf modules, and need an active target.

use crate::encoding;
use crate::error::{Error, Result};
use crate::fs::reject_links;
use crate::op::Op;
use crate::target_settings::{self, Target};
use crate::{executables, keys, target_profiles};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const LIBRARY_MARKER: &str = ".modbox21-library.json";

/// The part of a library the target modules read.
pub trait LibraryBase {
    fn root(&self) -> &Path;
    fn id(&self) -> &str;
    fn runtime_write_guard(&self) -> Result<()>;
}

/// `ProfileFiles` stay open data: the profile `files` JSON object.
pub type ProfileFiles = Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetState {
    pub target_id: String,
    pub library_id: String,
    pub root: PathBuf,
}

impl TargetState {
    /// Validates the target, then creates or verifies its owned state folder.
    pub fn open(connection: &Connection, base: &dyn LibraryBase, target_id: &str) -> Result<Self> {
        let id = keys::transaction_key(target_id)?;
        target_profiles::target(connection, &id)?;
        let library_id = executables::identity(&format!("{}/target/{id}", base.id()));
        let root = base.root().join(".launch-targets").join(&id);
        reject_links(&root)?;
        let marker = root.join(LIBRARY_MARKER);
        reject_links(&marker)?;
        if root.exists() && !marker.is_file() && std::fs::read_dir(&root)?.next().is_some() {
            return Err(Error::invalid(
                "Launch target state folder has unowned content; it cannot be adopted.",
            ));
        }
        std::fs::create_dir_all(&root)?;
        let expected = json!({"format":1,"id":library_id});
        if marker.exists() {
            if encoding::parse_json(&std::fs::read_to_string(&marker)?)? != expected {
                return Err(Error::invalid(
                    "Launch target state ownership marker differs.",
                ));
            }
        } else {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&marker)?
                .write_all(expected.to_string().as_bytes())?;
        }
        for name in [".staging", "exports", "mods", ".transactions", ".history"] {
            let path = root.join(name);
            reject_links(&path)?;
            std::fs::create_dir_all(path)?;
        }
        Ok(Self {
            target_id: id,
            library_id,
            root,
        })
    }
}

/// `SaveLibrary` keeps the owned root and id but still reads profiles through the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveScope {
    Context,
    Owned,
}

pub struct LibraryView<'a> {
    pub base: &'a dyn LibraryBase,
    pub target: Option<TargetState>,
    pub save_scope: SaveScope,
}

impl<'a> LibraryView<'a> {
    pub fn plain(base: &'a dyn LibraryBase) -> Self {
        Self {
            base,
            target: None,
            save_scope: SaveScope::Context,
        }
    }

    pub fn targeted(
        connection: &Connection,
        base: &'a dyn LibraryBase,
        target_id: &str,
    ) -> Result<Self> {
        Ok(Self {
            base,
            target: Some(TargetState::open(connection, base, target_id)?),
            save_scope: SaveScope::Context,
        })
    }

    pub fn save_view(self) -> Self {
        Self {
            save_scope: SaveScope::Owned,
            ..self
        }
    }

    fn state(&self) -> Option<&TargetState> {
        match self.save_scope {
            SaveScope::Context => self.target.as_ref(),
            SaveScope::Owned => None,
        }
    }

    pub fn root(&self) -> &Path {
        self.state().map_or_else(|| self.base.root(), |s| &s.root)
    }

    pub fn library_id(&self) -> &str {
        self.state()
            .map_or_else(|| self.base.id(), |s| &s.library_id)
    }

    pub fn target_id(&self) -> Option<&str> {
        self.target.as_ref().map(|s| s.target_id.as_str())
    }

    fn active(&self) -> Result<&str> {
        self.target_id()
            .ok_or_else(|| Error::invalid("Choose an active launch target first."))
    }

    pub fn target(&self, connection: &Connection) -> Result<Option<Target>> {
        self.target_id()
            .map(|id| target_profiles::target(connection, id))
            .transpose()
    }

    pub fn profiles(&self, connection: &Connection) -> Result<Vec<Value>> {
        target_profiles::profiles(connection, self.active()?)
    }

    pub fn profile_snapshot(
        &self,
        connection: &Connection,
        profile: &str,
        include_signature: bool,
    ) -> Result<Vec<Value>> {
        target_profiles::snapshot(connection, self.active()?, profile, include_signature)
    }

    pub fn profile_files(
        &self,
        connection: &Connection,
        profile: &str,
        base: &ProfileFiles,
    ) -> Result<ProfileFiles> {
        target_profiles::files(connection, self.active()?, profile, base)
    }

    pub fn database_signature(&self, connection: &Connection, profile: &str) -> Result<String> {
        target_profiles::signature(connection, self.active()?, profile)
    }

    pub fn write_profile_fields(
        &self,
        connection: &Connection,
        profile: &str,
        files: &ProfileFiles,
    ) -> Result<()> {
        target_profiles::write_files(connection, self.active()?, profile, files)
    }

    pub fn owned_save_root(&self, connection: &Connection, profile: &str) -> Result<PathBuf> {
        let id = self.active()?;
        target_profiles::save_root(
            connection,
            id,
            profile,
            self.base.root(),
            self.target.as_ref().map_or(self.base.root(), |s| &s.root),
        )
    }

    pub fn save_namespace(&self, connection: &Connection, profile: &str) -> Result<String> {
        target_profiles::save_namespace(connection, self.active()?, profile)
    }

    pub fn save_ini(
        &self,
        connection: &Connection,
        profile: &str,
        name: &str,
        text: &str,
        expected: &Value,
        op: &Op,
    ) -> Result<String> {
        target_profiles::save_ini(
            connection,
            self.base,
            self.active()?,
            profile,
            name,
            text,
            expected,
            op,
        )
    }

    pub fn preferences(&self, connection: &Connection) -> Result<Value> {
        target_settings::preferences(connection, self.active()?)
    }
}
