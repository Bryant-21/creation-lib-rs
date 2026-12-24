use super::{Controller, ControllerState};
use crate::library_runtime::Library;
use crate::error::{Error, Result};
use crate::library::ModRow;
use crate::nexus::{NexusClient, nexus_error};
use crate::nexus_batch::{self, Identity};
use crate::nexus_state;
use crate::update_schedule::{Completed, Inventory};
use std::collections::BTreeMap;

type BatchOutcome = (
    BTreeMap<Identity, Option<String>>,
    Option<BTreeMap<Identity, Option<nexus_state::State>>>,
    usize,
    i64,
);

const UNKNOWN_VERSION: &str = "Nexus mod version is unknown; no update is inferred.";
const BLOCKED: &str = "Connect an account and wait for any rate-limit backoff before checking.";
const INSTALLED_FILES: usize = 64;

/// What a Nexus read or request was made against. Two equal values mean the session, the
/// library and the installed mod metadata did not move in between.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NexusContext {
    client: u64,
    user: Option<i64>,
    library: String,
    profile: String,
    target: String,
    rows: Vec<(String, String, String, String, i64, i64)>,
}

fn inventory<'a>(library: Option<&'a Library>, state: &'a ControllerState) -> Inventory<'a> {
    Inventory {
        library,
        profile_id: &state.profile_id,
        target_id: &state.target_id,
        account: state
            .nexus
            .nexus_client
            .as_ref()
            .and_then(|client| client.user.as_ref())
            .map_or(0, |user| user.user_id as u64),
        rows: &state.rows,
        rows_revision: state.rows_revision,
        update_hours: state.nexus.update_hours,
    }
}

fn identity(row: &ModRow) -> Identity {
    (row.nexus_game.clone(), row.nexus_mod_id as u64)
}

fn mapped(row: &ModRow) -> bool {
    !row.nexus_game.is_empty() && row.nexus_mod_id != 0
}

fn version_known(version: &str) -> bool {
    version.chars().count() <= 256 && !version.chars().any(|c| c < ' ')
}

impl Controller {
    pub fn nexus_context(&self) -> NexusContext {
        let client = self.state.nexus.nexus_client.as_ref();
        NexusContext {
            client: client.map_or(0, |_| self.client_epoch),
            user: client.and_then(|c| c.user.as_ref()).map(|user| user.user_id),
            library: self.library.as_ref().map_or_else(String::new, |l| l.id().to_owned()),
            profile: self.state.profile_id.clone(),
            target: self.state.target_id.clone(),
            rows: self
                .state
                .rows
                .iter()
                .map(|row| {
                    (
                        row.id.clone(),
                        row.source.clone(),
                        row.version.clone(),
                        row.nexus_game.clone(),
                        row.nexus_mod_id,
                        row.nexus_file_id,
                    )
                })
                .collect(),
        }
    }

    /// Re-reads the schedule for the current profile when it moved; returns the checkable mods.
    pub fn prepare_updates(&mut self, files: bool) -> Result<Vec<Identity>> {
        let times = self.times();
        self.updates
            .prepare(&inventory(self.library.as_ref(), &self.state), files, times)
    }

    /// Once per UI frame: connects a saved account at startup and starts a due automatic check.
    pub fn tick_updates(&mut self, now: Option<f64>) -> Result<()> {
        if !self.startup_auth_checked && self.library.is_some() && !self.busy() {
            self.startup_auth_checked = true;
            if self.state.nexus.nexus_client.is_none() && !self.credentials.read()?.is_empty() {
                return self.connect_nexus("", false);
            }
        }
        let connected = self.state.nexus.nexus_client.is_some();
        if connected && !self.busy() {
            self.prepare_updates(self.state.nexus.auto_file_checks)?;
        }
        let now = now.unwrap_or_else(|| self.now());
        let nexus = &self.state.nexus;
        if nexus.auto_updates
            && connected
            && !self.state.rows.is_empty()
            && !self.busy()
            && !self.downloads_active()
            && now >= self.updates.next_update
            && self.state.rows.iter().any(mapped)
        {
            if nexus.auto_file_checks {
                self.check_nexus_batch(false)?;
            } else {
                self.check_updates(false)?;
            }
        }
        Ok(())
    }

    fn mapped_row(&self, mod_id: &str) -> Result<(NexusClient, ModRow)> {
        let row = self.state.rows_by_id.get(mod_id).map(|&index| &self.state.rows[index]);
        match (self.state.nexus.nexus_client.as_ref(), row) {
            (Some(client), Some(row)) if mapped(row) => Ok((client.for_transfer(), row.clone())),
            _ => Err(nexus_error(
                "Connect a Nexus account and select a mod with a verified Nexus identity.",
            )),
        }
    }

    fn nexus_read_discarded(&mut self, context: &NexusContext, status: &str) -> bool {
        if *context == self.nexus_context() {
            return false;
        }
        self.state.status = status.into();
        true
    }

    pub fn inspect_nexus_mod(&mut self, mod_id: &str) -> Result<()> {
        let (client, row) = self.mapped_row(mod_id)?;
        let key = identity(&row);
        let mut installed: Vec<u64> = vec![];
        for item in &self.state.rows {
            let file = item.nexus_file_id as u64;
            if identity(item) == key && file != 0 && !installed.contains(&file) && installed.len() < INSTALLED_FILES {
                installed.push(file);
            }
        }
        let selected = row.nexus_file_id as u64;
        let context = self.nexus_context();
        let worker_key = key.clone();
        self.submit(
            "Reading Nexus files and account state",
            false,
            move |op| {
                let state = nexus_state::inspect(&client, &worker_key.0, worker_key.1, op.cancel)?;
                state.has_replacement(selected);
                for file in installed {
                    op.check()?;
                    state.replacements(file);
                }
                Ok(state)
            },
            move |controller, state| {
                if controller.nexus_read_discarded(
                    &context,
                    "Nexus read discarded because the session or local context changed.",
                ) {
                    return Ok(());
                }
                controller.updates.states.insert(key, state);
                controller.updates.status_revision += 1;
                controller.state.status =
                    "Refreshed published file replacements and connected-account state.".into();
                Ok(())
            },
        )
    }

    /// Sends an endorse, unendorse, track or untrack request for a mapped mod.
    pub fn nexus_account_action(&mut self, mod_id: &str, action: &str) -> Result<()> {
        let (client, row) = self.mapped_row(mod_id)?;
        if !["endorse", "unendorse", "track", "untrack"].contains(&action) {
            return Err(nexus_error("Unsupported Nexus account action."));
        }
        let key = identity(&row);
        self.updates.states.remove(&key);
        self.updates.status_revision += 1;
        let (action, version) = (action.to_owned(), row.version);
        self.submit(
            "Sending Nexus account request",
            false,
            move |op| {
                op.check()?;
                let (game, id) = (key.0.as_str(), key.1);
                let sent = match action.as_str() {
                    "endorse" => client.endorse(game, id, &version),
                    "unendorse" => client.unendorse(game, id, &version),
                    _ => client.track(game, id, action == "track"),
                };
                match sent {
                    Ok(_) => Ok("Nexus accepted the account request. Refresh account state to verify the result.".to_owned()),
                    Err(error @ Error::Nexus { .. }) => Ok(format!(
                        "Nexus account request outcome is unconfirmed. Refresh account state before retrying. {error}"
                    )),
                    Err(error) => Err(error),
                }
            },
            |controller, message| {
                controller.state.status = message;
                Ok(())
            },
        )?;
        self.cancel_status = "Cancellation requested. A Nexus account write already sent cannot be undone; refresh account state afterward.".into();
        Ok(())
    }

    /// Reads versions and file relationships for the least recently checked mapped mods.
    pub fn check_nexus_batch(&mut self, manual: bool) -> Result<()> {
        self.check(true, manual)
    }

    /// Reads the latest published version of the least recently checked mapped mods.
    pub fn check_updates(&mut self, manual: bool) -> Result<()> {
        self.check(false, manual)
    }

    fn check(&mut self, batch_read: bool, manual: bool) -> Result<()> {
        let Some(client) = self.state.nexus.nexus_client.as_ref().map(NexusClient::for_transfer) else {
            return Err(nexus_error(if batch_read {
                BLOCKED
            } else {
                "Connect a Nexus account for this session first."
            }));
        };
        let identities = self.prepare_updates(batch_read)?;
        let now = self.now();
        if now < self.updates.rate_blocked_until || (!manual && now < self.updates.next_update) {
            return Err(nexus_error(if batch_read {
                BLOCKED
            } else {
                "Update checks are waiting for the configured interval or rate-limit backoff."
            }));
        }
        if identities.is_empty() {
            return Err(nexus_error(if batch_read {
                "This profile has no mapped Nexus identities."
            } else {
                "This profile has no verified Nexus mod identities to check."
            }));
        }
        let batch = self
            .updates
            .select(&identities, manual, self.state.nexus.update_hours, self.times());
        if batch.is_empty() {
            return Ok(());
        }
        let mut installed: BTreeMap<Identity, Vec<u64>> = batch.iter().map(|id| (id.clone(), vec![])).collect();
        if batch_read {
            for row in &self.state.rows {
                let file = row.nexus_file_id as u64;
                if let Some(files) = installed.get_mut(&identity(row))
                    && file != 0
                    && files.len() < INSTALLED_FILES
                    && !files.contains(&file)
                {
                    files.push(file);
                }
            }
        }
        let context = self.nexus_context();
        let (work_batch, done_batch) = (batch.clone(), batch.clone());
        let label = if batch_read {
            "Reading bounded Nexus metadata batch"
        } else {
            "Checking Nexus mod versions"
        };
        self.submit(
            label,
            false,
            move |op| -> Result<BatchOutcome> {
                if batch_read {
                    let read = nexus_batch::read(&client, &work_batch, op.cancel, op.progress, Some(&installed))?;
                    return Ok((read.versions, Some(read.states), read.issues.len(), read.retry_after));
                }
                let mut versions = BTreeMap::new();
                for (index, (game, id)) in work_batch.iter().enumerate() {
                    op.check()?;
                    let info = client.mod_info(game, *id)?;
                    let version = info["version"]
                        .as_str()
                        .filter(|version| version_known(version))
                        .ok_or_else(|| nexus_error(UNKNOWN_VERSION))?;
                    versions.insert((game.clone(), *id), Some(version.to_owned()));
                    op.report(
                        Some((index + 1) as f64 / work_batch.len() as f64),
                        &format!("Checked {} of {} mapped mods", index + 1, work_batch.len()),
                    );
                }
                Ok((versions, None, 0, 0))
            },
            move |controller, (versions, states, issues, retry_after)| {
                let discarded = if batch_read {
                    "Batch discarded because the session, target or installed metadata changed."
                } else {
                    "Version check discarded because the session or installed metadata changed."
                };
                if controller.nexus_read_discarded(&context, discarded) {
                    return Ok(());
                }
                controller.update_failures = 0;
                let times = controller.times();
                let completed = Completed {
                    versions: &versions,
                    states: states.as_ref(),
                    retry_after: retry_after as f64,
                };
                let inventory = inventory(controller.library.as_ref(), &controller.state);
                controller.updates.complete(&inventory, &done_batch, &completed, times)?;
                controller.state.status = if batch_read {
                    format!(
                        "Checked {} mapped identities; {issues} unavailable reads remain unknown. No account writes or downloads were requested.",
                        done_batch.len()
                    )
                } else {
                    format!(
                        "Checked {} Nexus mod versions. Unmapped mods and individual file-update relationships remain unverified.",
                        done_batch.len()
                    )
                };
                Ok(())
            },
        )?;
        self.updates.begin(&batch, batch_read);
        self.update_pending = true;
        Ok(())
    }
}
