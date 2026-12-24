//! Everything the UI reads from the controller.

use super::{Controller, FieldReview, GroupReview, NameReview, Recent, prepared::PreparedInstall};
use crate::reference_sources::ReferenceReview;
use crate::archive_index::ArchiveIndex;
use crate::categories::Category;
use crate::combined_data;
use crate::conflicts::FileIndex;
use crate::download_install::DownloadReview;
use crate::download_scheduler::Identity as DownloadIdentity;
use crate::downloads::DownloadJob;
use crate::error::{Error, Result};
use crate::executables::{self, Executable};
use super::LaunchReview;
use crate::library::{DeletedProfile, DownloadRecord, MigrationRun, ModRow, Origin, Profile};
use crate::migration::MigrationReview;
use crate::mo2_inspection::ImportPreview;
use crate::nexus::{NexusClient, NxmLink};
use crate::nexus_reviews::DestinationPin;
use crate::payload::ExportPlan;
use crate::plugin_inventory::Scope;
use crate::plugin_state::Catalog;
use crate::status::StatusIndex;
use crate::transactions::{HistoryEntry, OwnedReview};
use crate::library_runtime::InstallPlan;
use crate::save_backups::Backup;
use crate::save_inspection::{Comparison, Inspection};
use crate::saves::Header;
use crate::target_settings::Target;
use crate::{
    backup_prune, f4se_root_setup, fomod, history_prune, overwrite, profile_backup,
    profile_recipes, reference_removal, save_transfer, saves, sessions, source_metadata,
    target_review, target_settings,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

/// Strings are the `job_state` values (shown in the UI and the log).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JobState {
    #[default]
    Idle,
    Running,
    Completed,
    Committed,
    Cancelled,
    Failed,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Committed => "committed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

/// Where INI files and saves are read from: the launch target's own state or the shared library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetScopes {
    pub ini: String,
    pub saves: String,
}

impl Default for TargetScopes {
    fn default() -> Self {
        Self {
            ini: "target".into(),
            saves: "target".into(),
        }
    }
}

/// An MO2 import stopped because these profiles were deleted from the destination library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedReimport {
    pub profiles: Vec<String>,
    /// Which action to repeat with the user's answer: `migrate_mo2` or `import_profiles`.
    pub migrate: bool,
}

/// One review or preview the user must confirm; `None` when none is open.
#[derive(Default)]
pub struct Reviews {
    pub import_preview: Option<ImportPreview>,
    pub migration_review: Option<MigrationReview>,
    pub instance_migration: Option<crate::mo2_migration::MigrationResult>,
    pub deleted_reimport: Option<DeletedReimport>,
    pub lifecycle_review: Option<OwnedReview>,
    pub restore_preview: Option<(crate::transactions::RestoreEntry, Option<OwnedReview>)>,
    pub prune_review: Option<history_prune::Review>,
    pub retained_review: Option<backup_prune::Review>,
    pub name_review: Option<NameReview>,
    pub field_review: Option<FieldReview>,
    pub group_review: Option<GroupReview>,
    pub relink_review: Option<ReferenceReview>,
    pub source_metadata_review: Option<source_metadata::Review>,
    pub reference_review: Option<reference_removal::Review>,
    pub profile_restore: Option<profile_backup::BackupReview>,
    pub recipe: Option<profile_recipes::Recipe>,
    pub recipe_plan: Option<profile_recipes::ImportPlan>,
    pub export_preview: Option<ExportPlan>,
    pub launch_review: Option<LaunchReview>,
    pub target_review: Option<target_review::TargetReview>,
    pub root_setup_review: Option<f4se_root_setup::Review>,
    pub overwrite_review: Option<overwrite::Review>,
    pub overwrite_restore: Option<(String, overwrite::Review)>,
    pub download_review: Option<DownloadReview>,
    pub save_transfer_plan: Option<save_transfer::Plan>,
    pub recipe_candidates: Vec<profile_recipes::Candidate>,
    pub recipe_suggestions: BTreeMap<String, String>,
    pub recipe_export: String,
    pub reference_undo: BTreeSet<String>,
    pub source_metadata_undo: BTreeSet<String>,
}

pub struct InstallState {
    pub prepared: Option<PreparedInstall>,
    pub install_plan: Option<InstallPlan>,
    pub install_repairs: BTreeMap<String, String>,
    pub install_review_state: Option<Value>,
    pub install_review_plan: Option<InstallPlan>,
    pub install_pairs: Vec<(String, String)>,
    pub install_base_pairs: Vec<(String, String)>,
    /// Destination to its replacement; `None` excludes the destination.
    pub install_mapping: BTreeMap<String, Option<String>>,
    pub install_additions: BTreeMap<String, String>,
    pub install_addition_pairs: Vec<(String, String)>,
    pub installer_image: Option<image::RgbaImage>,
    pub installer_image_source: String,
    pub install_mode: String,
    pub choices: fomod::Choices,
    pub enable_on_install: bool,
}

impl Default for InstallState {
    fn default() -> Self {
        Self {
            prepared: None,
            install_plan: None,
            install_repairs: BTreeMap::new(),
            install_review_state: None,
            install_review_plan: None,
            install_pairs: vec![],
            install_base_pairs: vec![],
            install_mapping: BTreeMap::new(),
            install_additions: BTreeMap::new(),
            install_addition_pairs: vec![],
            installer_image: None,
            installer_image_source: String::new(),
            install_mode: "replace".into(),
            choices: fomod::Choices::new(),
            enable_on_install: true,
        }
    }
}

/// Scan results. `file_index`/`archive_index`/`combined_index` come from the conflict scan; the
/// inventory actions fill the catalog and save index.
#[derive(Default)]
pub struct Indexes {
    pub file_index: Option<Arc<FileIndex>>,
    pub plugin_catalog: Option<Catalog>,
    pub archive_index: Option<Arc<ArchiveIndex>>,
    pub combined_index: Option<Arc<combined_data::Index>>,
    pub save_index: Option<saves::Index>,
    pub conflict_pairs: Vec<(String, Vec<String>)>,
    /// `idle`, `queued`, `scanning`, `partial`, `ready` or `error`.
    pub conflict_scan_state: String,
    pub conflict_scan_error: String,
    pub conflict_scan_progress: (Option<f64>, String),
}

/// What the UI keeps of explicit save reads, bounded per kind (see `Recent`).
#[derive(Default)]
pub struct SaveState {
    pub save_inspections: Recent<Inspection>,
    pub save_comparisons: Recent<Comparison>,
    pub save_images: Recent<image::RgbImage>,
    pub save_details: Recent<Header>,
    pub save_backups: Vec<Backup>,
}

#[derive(Default)]
pub struct RuntimeState {
    pub runtime_sessions: Vec<(PathBuf, Value)>,
    pub runtime_session: Option<PathBuf>,
    pub runtime_process: Option<Value>,
    pub runtime_status: Value,
}

pub struct Nexus {
    pub nexus_game: String,
    pub nexus_client: Option<NexusClient>,
    pub update_hours: f64,
    pub auto_updates: bool,
    pub auto_file_checks: bool,
    pub download_slots: usize,
    pub download_jobs: Vec<DownloadJob>,
    pub download_records: Vec<DownloadRecord>,
    pub pending_links: BTreeMap<DownloadIdentity, NxmLink>,
    pub pending_destinations: BTreeMap<DownloadIdentity, Option<DestinationPin>>,
}

impl Default for Nexus {
    fn default() -> Self {
        Self {
            nexus_game: "fallout4".into(),
            nexus_client: None,
            update_hours: 6.0,
            auto_updates: true,
            auto_file_checks: false,
            download_slots: 1,
            download_jobs: vec![],
            download_records: vec![],
            pending_links: BTreeMap::new(),
            pending_destinations: BTreeMap::new(),
        }
    }
}

pub struct ControllerState {
    pub status: String,
    /// The UI clears it too.
    pub error: String,
    /// Why the last launch failed. Kept apart from `error`, which the refresh after a failed launch clears.
    pub launch_error: String,
    pub job_state: JobState,
    pub progress: (Option<f64>, String),
    pub selected_id: String,
    pub profile_id: String,
    pub target_id: String,
    pub profiles: Vec<Profile>,
    pub rows: Vec<ModRow>,
    pub rows_by_id: HashMap<String, usize>,
    pub groups: Vec<String>,
    pub enabled_count: usize,
    pub mod_count: usize,
    pub targets: Vec<Target>,
    pub target_scopes: TargetScopes,
    pub target_executable: Option<Executable>,
    pub executables: Vec<Executable>,
    pub categories: Vec<Category>,
    pub category_token: String,
    pub origins: BTreeMap<String, Origin>,
    pub instance_configuration: Value,
    pub deleted_profiles: Vec<DeletedProfile>,
    pub migration_runs: Vec<MigrationRun>,
    pub recovery_history: Vec<HistoryEntry>,
    pub profile_backups: Vec<Value>,
    pub overwrite_history: Vec<overwrite::Receipt>,
    pub finished_sessions: Vec<sessions::FinishedSession>,
    pub reviews: Reviews,
    pub install: InstallState,
    pub indexes: Indexes,
    pub saves: SaveState,
    pub runtime: RuntimeState,
    pub nexus: Nexus,
    /// The current rows list; bumped whenever `refresh` replaces it (filter and status caches).
    pub rows_revision: u64,
    /// The current conflict result; bumped whenever it is replaced or dropped.
    pub(super) conflict_revision: u64,
    pub(super) conflict_index: Option<Arc<StatusIndex>>,
    pub(super) conflict_rows: u64,
}

const NO_LIBRARY_STATUS: &str = "Create a game instance to begin. MO2 import is optional in the Mods menu.";

impl Default for ControllerState {
    fn default() -> Self {
        Self {
            status: NO_LIBRARY_STATUS.into(),
            error: String::new(),
            launch_error: String::new(),
            job_state: JobState::Idle,
            progress: (None, String::new()),
            selected_id: String::new(),
            profile_id: String::new(),
            target_id: String::new(),
            profiles: vec![],
            rows: vec![],
            rows_by_id: HashMap::new(),
            groups: vec![String::new()],
            enabled_count: 0,
            mod_count: 0,
            targets: vec![],
            target_scopes: TargetScopes::default(),
            target_executable: None,
            executables: vec![],
            categories: vec![],
            category_token: String::new(),
            origins: BTreeMap::new(),
            instance_configuration: json!({}),
            deleted_profiles: vec![],
            migration_runs: vec![],
            recovery_history: vec![],
            profile_backups: vec![],
            overwrite_history: vec![],
            finished_sessions: vec![],
            reviews: Reviews::default(),
            install: InstallState::default(),
            indexes: Indexes {
                conflict_scan_state: "idle".into(),
                ..Indexes::default()
            },
            saves: SaveState::default(),
            runtime: RuntimeState {
                runtime_status: json!({}),
                ..RuntimeState::default()
            },
            nexus: Nexus::default(),
            rows_revision: 0,
            conflict_revision: 0,
            conflict_index: None,
            conflict_rows: 0,
        }
    }
}

const ACTIVE_STATES: [&str; 5] = [
    "starting",
    "mapping",
    "running",
    "supervision-failed",
    "identity-unverified",
];

pub(super) fn is_active_state(status: &Value) -> bool {
    status["state"]
        .as_str()
        .is_some_and(|state| ACTIVE_STATES.contains(&state))
}

fn group_closure(groups: &mut BTreeSet<String>, group: &str) {
    if group.is_empty() {
        return;
    }
    let parts: Vec<_> = group.split('/').collect();
    for i in 1..=parts.len() {
        groups.insert(parts[..i].join("/"));
    }
}

impl Controller {
    pub fn runtime_active(&self) -> bool {
        let runtime = &self.state.runtime;
        !runtime.runtime_sessions.is_empty() || is_active_state(&runtime.runtime_status)
    }

    /// The library, seen through the selected launch target when there is one.
    pub fn scope(&self) -> Option<Scope<'_>> {
        let library = self.library.as_ref()?;
        match &self.context_target {
            Some(target) if !self.state.target_id.is_empty() && target.target_id == self.state.target_id => {
                Some(Scope::targeted(library, target.clone()))
            }
            _ => Some(Scope::plain(library)),
        }
    }

    /// The target's saves view when the target shares saves with the library.
    pub fn save_scope(&self) -> Option<Scope<'_>> {
        let library = self.library.as_ref()?;
        if self.state.target_scopes.saves == "shared" && !self.state.target_id.is_empty() {
            return Some(Scope::plain(library));
        }
        self.scope()
    }

    pub fn select_profile(&mut self, profile: &str) -> Result<()> {
        if self.busy() {
            return Err(Error::invalid(
                "Wait for the current operation before switching profiles.",
            ));
        }
        self.discard_install()?;
        self.state.profile_id = profile.into();
        self.state.reviews.export_preview = None;
        self.refresh()
    }

    pub fn select_target(&mut self, identifier: &str) -> Result<()> {
        self.assert_transfer_idle()?;
        if self.busy() {
            return Err(Error::invalid(
                "Wait for the current worker before switching launch targets.",
            ));
        }
        if !identifier.is_empty() && !self.state.targets.iter().any(|t| t.id == identifier) {
            return Err(Error::invalid("Select a configured launch target."));
        }
        self.discard_install()?;
        self.state.target_id = identifier.into();
        self.context_target = None;
        self.state.reviews.target_review = None;
        self.refresh()?;
        self.state.status =
            "Launch target selected. Runtime reviews and cached provider/save views were cleared."
                .into();
        Ok(())
    }

    /// Drops the prepared installer and everything derived from it.
    /// Refused while a worker may still be using the package.
    pub fn discard_install(&mut self) -> Result<()> {
        let install = &mut self.state.install;
        install.install_repairs.clear();
        install.install_additions.clear();
        install.install_review_state = None;
        install.install_review_plan = None;
        install.installer_image = None;
        install.install_addition_pairs.clear();
        install.installer_image_source.clear();
        if self.busy() {
            return Err(Error::invalid(
                "Cancel and wait for the current operation before closing the installer.",
            ));
        }
        let install = &mut self.state.install;
        install.prepared = None;
        install.install_plan = None;
        install.install_base_pairs.clear();
        install.install_mapping.clear();
        install.choices.clear();
        install.install_mode = "replace".into();
        Ok(())
    }

    pub fn refresh(&mut self) -> Result<()> {
        let now = self.now();
        self.observer.invalidate(now);
        let state = &mut self.state;
        let reviews = &mut state.reviews;
        reviews.save_transfer_plan = None;
        reviews.overwrite_review = None;
        reviews.overwrite_restore = None;
        reviews.launch_review = None;
        reviews.profile_restore = None;
        reviews.recipe_plan = None;
        reviews.name_review = None;
        reviews.reference_review = None;
        reviews.field_review = None;
        reviews.prune_review = None;
        reviews.group_review = None;
        reviews.retained_review = None;
        reviews.relink_review = None;
        reviews.source_metadata_review = None;
        reviews.root_setup_review = None;
        let indexes = &mut state.indexes;
        indexes.plugin_catalog = None;
        indexes.archive_index = None;
        indexes.combined_index = None;
        indexes.save_index = None;
        indexes.file_index = None;
        state.saves = SaveState::default();
        state.overwrite_history = vec![];
        state.finished_sessions = vec![];

        let Some(library) = self.library.clone() else {
            return self.refresh_empty();
        };
        let sessions = sessions::active_sessions(library.root())?;
        if let Some((path, status)) = sessions.first() {
            self.state.runtime.runtime_session = Some(path.clone());
            self.state.runtime.runtime_status = status.clone();
        }
        self.state.runtime.runtime_sessions = sessions;
        self.state.origins = library.origins()?;
        self.state.migration_runs = library.migration_runs()?;
        self.state.deleted_profiles = library.deleted_profiles()?;
        let targets = library.db(|db| target_settings::targets(db.conn()))?;
        self.state.targets = targets;
        let selected_target = self
            .state
            .targets
            .iter()
            .find(|t| t.id == self.state.target_id)
            .cloned();
        if !self.state.target_id.is_empty() && selected_target.is_none() {
            self.state.target_id.clear();
            self.context_target = None;
        }
        if let Some(target) = &selected_target {
            let arguments = library
                .db(|db| target_settings::options(db.conn(), &target.id))?["arguments"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            self.state.target_executable = Some(executables::definition(Executable {
                arguments,
                ..target.executable()
            })?);
            self.state.target_scopes = library.db(|db| {
                let value = target_settings::preferences(db.conn(), &target.id)?;
                Ok(TargetScopes {
                    ini: value["ini"].as_str().unwrap_or("target").into(),
                    saves: value["saves"].as_str().unwrap_or("target").into(),
                })
            })?;
            if self.context_target.as_ref().map(|t| t.target_id.as_str()) != Some(target.id.as_str()) {
                let opened = library.db(|db| {
                    crate::library_view::TargetState::open(db.conn(), &library, &target.id)
                })?;
                self.context_target = Some(opened);
            }
        } else {
            self.state.target_executable = None;
            self.state.target_scopes = TargetScopes::default();
        }
        let scope = self.scope().expect("library is open");
        let profiles = match scope.view().target_id() {
            None => library.profiles()?,
            Some(_) => library.db(|db| {
                scope
                    .view()
                    .profiles(db.conn())?
                    .into_iter()
                    .map(|value| {
                        serde_json::from_value(value)
                            .map_err(|e| Error::invalid(format!("Invalid library metadata: {e}")))
                    })
                    .collect()
            })?,
        };
        let mut profile_id = self.state.profile_id.clone();
        let selected_profile = match profiles.iter().find(|p| p.id == profile_id) {
            Some(profile) => Some(profile.clone()),
            None => {
                let first = profiles.first().cloned();
                profile_id = first.as_ref().map_or_else(String::new, |p| p.id.clone());
                first
            }
        };
        let selected = !profile_id.is_empty();
        let targeted = !self.state.target_id.is_empty() && selected;
        let (rows, configuration) = if targeted {
            let snapshot = scope.snapshot(&profile_id, false)?;
            let rows = snapshot
                .rows
                .into_iter()
                .filter(|row| !row.id.starts_with("f4se-target-"))
                .collect();
            (rows, Some(snapshot.configuration))
        } else if selected {
            (library.rows(&profile_id)?, None)
        } else {
            (vec![], None)
        };
        drop(scope);

        let mut by_id = HashMap::with_capacity(rows.len());
        let mut groups = BTreeSet::from([String::new()]);
        let (mut enabled, mut count) = (0, 0);
        for (index, row) in rows.iter().enumerate() {
            by_id.insert(row.id.clone(), index);
            group_closure(&mut groups, &row.group);
            if !["separator", "foreign"].contains(&row.kind.as_str()) {
                count += 1;
                enabled += usize::from(row.enabled);
            }
        }
        if !by_id.contains_key(&self.state.selected_id) {
            self.state.selected_id.clear();
        }
        let instance_id = selected_profile
            .as_ref()
            .and_then(|p| p.files["_modbox_instance_id"].as_str())
            .unwrap_or("")
            .to_owned();
        let mut instance_configuration = json!({});
        if !instance_id.is_empty() {
            for record in library.configurations()? {
                if record.id == instance_id {
                    instance_configuration = record.configuration;
                    break;
                }
            }
        }
        if let Some(configuration) = configuration {
            instance_configuration = configuration;
        }
        let executables = library.executables(&instance_id)?;
        let executables = crate::executable_catalog::ordered(&library, executables, &instance_id)?;
        let profile_backups = if selected {
            let target = self.state.target_id.clone();
            library.db(|db| profile_backup::history(db.conn(), &target, &profile_id))?
        } else {
            vec![]
        };
        let (reference_undo, source_metadata_undo) = (
            library.db(|db| crate::reference_sources::undoable(db.conn(), &profile_id))?,
            crate::source_metadata::undoable(&library, &profile_id)?,
        );

        if self.state.status == NO_LIBRARY_STATUS && !profiles.is_empty() {
            self.state.status = format!("Library open with {} profile{}.", profiles.len(), if profiles.len() == 1 { "" } else { "s" });
        }
        let state = &mut self.state;
        state.profiles = profiles;
        state.profile_id = profile_id;
        state.rows = rows;
        state.rows_by_id = by_id;
        state.groups = groups.into_iter().collect();
        state.enabled_count = enabled;
        state.mod_count = count;
        state.rows_revision += 1;
        state.reviews.reference_undo = reference_undo.into_iter().collect();
        state.reviews.source_metadata_undo = source_metadata_undo;
        state.nexus.download_records = library.downloads()?;
        state.recovery_history = library.history()?;
        state.nexus.download_jobs = crate::downloads::DownloadQueue::new(&library).records()?;
        state.instance_configuration = instance_configuration;
        state.executables = executables;
        state.profile_backups = profile_backups;
        if let Some(profile) = &selected_profile {
            let domain = crate::nexus::game_domain(profile.files["_modbox_game"].as_str().unwrap_or(""));
            if !domain.is_empty() {
                state.nexus.nexus_game = domain;
            }
        }
        self.filter.reset();
        self.refresh_conflicts(0.15);
        Ok(())
    }

    fn refresh_empty(&mut self) -> Result<()> {
        let state = &mut self.state;
        state.origins.clear();
        state.migration_runs.clear();
        state.deleted_profiles.clear();
        state.targets.clear();
        if !state.target_id.is_empty() {
            state.target_id.clear();
            self.context_target = None;
        }
        state.target_executable = None;
        state.target_scopes = TargetScopes::default();
        state.profiles.clear();
        state.profile_id.clear();
        state.rows.clear();
        state.rows_by_id.clear();
        state.groups = vec![String::new()];
        state.enabled_count = 0;
        state.mod_count = 0;
        state.selected_id.clear();
        state.rows_revision += 1;
        state.reviews.reference_undo.clear();
        state.reviews.source_metadata_undo.clear();
        state.nexus.download_records.clear();
        state.recovery_history.clear();
        state.nexus.download_jobs.clear();
        state.instance_configuration = json!({});
        state.executables.clear();
        state.profile_backups.clear();
        self.filter.reset();
        self.refresh_conflicts(0.15);
        Ok(())
    }
}
