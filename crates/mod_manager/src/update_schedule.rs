use crate::error::{Error, Result};
use crate::library::ModRow;
use crate::library_runtime::Library;
use crate::nexus_batch::Identity;
use crate::nexus_state::{NexusFile, State};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const BATCH: usize = 20;
const DAY: f64 = 86400.0;

/// Wall clock and monotonic clock, in seconds.
#[derive(Debug, Clone, Copy)]
pub struct Times {
    pub wall: f64,
    pub mono: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct StoredFile {
    id: u64,
    name: String,
    version: String,
    category: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct StoredState {
    game: String,
    mod_id: u64,
    files: Vec<StoredFile>,
    updates: Vec<(u64, u64)>,
    #[serde(default)]
    endorsement: String,
    #[serde(default)]
    tracked: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Record {
    #[serde(default)]
    checked: f64,
    #[serde(default)]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<StoredState>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    records: BTreeMap<String, Record>,
    #[serde(default)]
    blocked: f64,
}

fn key((game, id): &Identity) -> String {
    format!("{game}:{id}")
}

fn identity(key: &str) -> Option<Identity> {
    let (game, id) = key.split_once(':')?;
    Some((game.to_owned(), id.parse().ok()?))
}

impl From<&State> for StoredState {
    fn from(state: &State) -> Self {
        Self {
            game: state.game.clone(),
            mod_id: state.mod_id,
            files: state
                .files
                .iter()
                .map(|f| StoredFile {
                    id: f.id,
                    name: f.name.clone(),
                    version: f.version.clone(),
                    category: f.category.clone(),
                })
                .collect(),
            updates: state.updates.clone(),
            endorsement: state.endorsement.clone(),
            tracked: state.tracked,
        }
    }
}

impl From<&StoredState> for State {
    fn from(stored: &StoredState) -> Self {
        let files = stored
            .files
            .iter()
            .map(|f| NexusFile {
                id: f.id,
                name: f.name.clone(),
                version: f.version.clone(),
                category: f.category.clone(),
            })
            .collect();
        let mut state = State::new(&stored.game, stored.mod_id, files, stored.updates.clone());
        if !stored.endorsement.is_empty() {
            state.endorsement = stored.endorsement.clone();
        }
        state.tracked = stored.tracked;
        state
    }
}

/// What the controller knows when it asks for the inventory to be (re)read.
pub struct Inventory<'a> {
    pub library: Option<&'a Library>,
    pub profile_id: &'a str,
    pub target_id: &'a str,
    /// Connected Nexus account, 0 when none.
    pub account: u64,
    pub rows: &'a [ModRow],
    /// Changes whenever `rows` is replaced; unchanged rows are not re-scanned.
    pub rows_revision: u64,
    pub update_hours: f64,
}

/// A read batch: versions always, file states when the check read files.
pub struct Completed<'a> {
    pub versions: &'a BTreeMap<Identity, Option<String>>,
    pub states: Option<&'a BTreeMap<Identity, Option<State>>>,
    /// Seconds the account must wait; at least 60 when `states` is given.
    pub retry_after: f64,
}

#[derive(Default)]
pub struct UpdateSchedule {
    stored: Stored,
    scope: String,
    account: u64,
    context: Option<(String, u64, u64)>,
    ids: Vec<Identity>,
    /// Latest published version per mod.
    pub updates: BTreeMap<Identity, String>,
    /// Remembered file states per mod (read-files mode only).
    pub states: BTreeMap<Identity, State>,
    /// Bumped whenever `updates` is rebuilt so cached status columns refresh.
    pub status_revision: u64,
    /// Monotonic seconds before which no automatic check runs.
    pub next_update: f64,
    /// Monotonic seconds until which the account is rate limited.
    pub rate_blocked_until: f64,
}

impl UpdateSchedule {
    pub fn ids(&self) -> &[Identity] {
        &self.ids
    }

    /// The persisted schedule record: remembered checks and the rate-limit block.
    pub fn record(&self) -> serde_json::Value {
        serde_json::to_value(&self.stored).unwrap_or_default()
    }

    /// Wall-clock seconds until which the account is rate limited.
    pub fn blocked(&self) -> f64 {
        self.stored.blocked
    }

    fn persist(&mut self, library: Option<&Library>, stored: Stored) -> Result<()> {
        if let Some(library) = library {
            let encoded = serde_json::to_string(&stored)
                .map_err(|e| Error::invalid(format!("Invalid update schedule: {e}")))?;
            library.db(|db| {
                let conn = db.conn();
                conn.execute(
                    "INSERT INTO nexus_update_schedule VALUES (?,?) ON CONFLICT(scope) DO UPDATE SET state=excluded.state",
                    params![self.scope, encoded],
                )?;
                conn.execute(
                    "INSERT INTO nexus_update_limits VALUES (?,?) ON CONFLICT(account) DO UPDATE SET blocked=excluded.blocked",
                    params![self.account as i64, stored.blocked],
                )?;
                Ok(())
            })?;
        }
        self.stored = stored;
        Ok(())
    }

    fn due(&mut self, update_hours: f64, times: Times) {
        let interval = update_hours.clamp(1.0, 24.0) * 3600.0;
        let mut next = times.wall + interval;
        for id in &self.ids {
            let checked = self.stored.records.get(&key(id)).map_or(0.0, |r| r.checked);
            next = next.min(checked + interval);
        }
        let blocked = self.stored.blocked.min(times.wall + DAY);
        self.next_update = times.mono + (next.max(blocked) - times.wall).max(0.0);
        self.rate_blocked_until = times.mono + (blocked - times.wall).max(0.0);
    }

    /// Rebuilds the mod identities, `updates` and (with `files`) `states` when the profile,
    /// target, account, rows or interval changed; otherwise returns the remembered identities.
    pub fn prepare(
        &mut self,
        inventory: &Inventory<'_>,
        files: bool,
        times: Times,
    ) -> Result<Vec<Identity>> {
        let library_id = inventory.library.map_or("", |l| l.id());
        let scope = serde_json::json!([
            library_id,
            inventory.profile_id,
            inventory.target_id,
            inventory.account,
            files
        ])
        .to_string();
        let context = (
            scope.clone(),
            inventory.rows_revision,
            inventory.update_hours.to_bits(),
        );
        if self.context.as_ref() == Some(&context) {
            return Ok(self.ids.clone());
        }
        let mut seen = BTreeSet::new();
        let ids: Vec<Identity> = inventory
            .rows
            .iter()
            .filter(|row| !row.nexus_game.is_empty() && row.nexus_mod_id != 0)
            .map(|row| (row.nexus_game.clone(), row.nexus_mod_id as u64))
            .filter(|identity| seen.insert(identity.clone()))
            .collect();
        let loaded = match inventory.library {
            Some(library) => library.db(|db| {
                Ok(db
                    .conn()
                    .query_row(
                        "SELECT state FROM nexus_update_schedule WHERE scope=?",
                        [&scope],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?)
            })?,
            None if self.scope == scope => serde_json::to_string(&self.stored).ok(),
            None => None,
        };
        let mut stored: Stored = loaded
            .map(|text| {
                serde_json::from_str(&text)
                    .map_err(|e| Error::invalid(format!("Invalid update schedule: {e}")))
            })
            .transpose()?
            .unwrap_or_default();
        if let Some(library) = inventory.library {
            let blocked = library.db(|db| {
                Ok(db
                    .conn()
                    .query_row(
                        "SELECT blocked FROM nexus_update_limits WHERE account=?",
                        [inventory.account as i64],
                        |r| r.get::<_, f64>(0),
                    )
                    .optional()?)
            })?;
            stored.blocked = stored.blocked.max(blocked.unwrap_or(0.0));
        }
        self.account = inventory.account;
        self.scope = scope;
        self.context = Some(context);
        self.ids = ids.clone();
        self.updates.clear();
        self.states.clear();
        let mut states = BTreeMap::new();
        for (name, record) in &stored.records {
            let Some(id) = identity(name) else { continue };
            if let Some(version) = &record.version {
                self.updates.insert(id.clone(), version.clone());
            }
            if let Some(saved) = &record.state {
                states.insert(id, State::from(saved));
            }
        }
        if files {
            self.states = states;
        }
        self.stored = stored;
        self.status_revision += 1;
        self.due(inventory.update_hours, times);
        Ok(ids)
    }

    /// The least recently checked identities; `manual` ignores the update interval.
    pub fn select(
        &self,
        ids: &[Identity],
        manual: bool,
        update_hours: f64,
        times: Times,
    ) -> Vec<Identity> {
        let cutoff = times.wall - update_hours.clamp(1.0, 24.0) * 3600.0;
        let mut ordered: Vec<(f64, &Identity)> = ids
            .iter()
            .map(|id| {
                (
                    self.stored.records.get(&key(id)).map_or(0.0, |r| r.checked),
                    id,
                )
            })
            .collect();
        ordered.sort_by(|a, b| a.0.total_cmp(&b.0));
        ordered
            .into_iter()
            .filter(|(checked, _)| manual || *checked <= cutoff)
            .take(BATCH)
            .map(|(_, id)| id.clone())
            .collect()
    }

    /// Forgets the batch's remembered results while its read is in flight.
    pub fn begin(&mut self, batch: &[Identity], files: bool) {
        for id in batch {
            self.updates.remove(id);
            if files {
                self.states.remove(id);
            }
        }
        self.status_revision += 1;
    }

    /// Applies a finished batch to `updates`/`states`, saves it, and re-derives the next due time.
    pub fn complete(
        &mut self,
        inventory: &Inventory<'_>,
        batch: &[Identity],
        result: &Completed<'_>,
        times: Times,
    ) -> Result<()> {
        let files = result.states.is_some();
        for id in batch {
            self.updates.remove(id);
            if let Some(Some(version)) = result.versions.get(id) {
                self.updates.insert(id.clone(), version.clone());
            }
            if let Some(states) = result.states {
                self.states.remove(id);
                if let Some(Some(state)) = states.get(id) {
                    self.states.insert(id.clone(), state.clone());
                }
            }
        }
        self.status_revision += 1;
        let retry = if files {
            result.retry_after.max(60.0)
        } else {
            60.0
        };
        let mut saved = self.stored.clone();
        for id in batch {
            let version = result.versions.get(id).cloned().flatten();
            if retry > 60.0 && version.is_none() {
                continue;
            }
            let mut record = Record {
                checked: times.wall,
                version,
                state: None,
            };
            if let Some(states) = result.states {
                match states.get(id).and_then(Option::as_ref) {
                    Some(state) => record.state = Some(StoredState::from(state)),
                    None if retry > 60.0 => continue,
                    None => {}
                }
            }
            saved.records.insert(key(id), record);
        }
        saved.blocked = times.wall + retry;
        self.persist(inventory.library, saved)?;
        self.due(inventory.update_hours, times);
        Ok(())
    }

    /// A failed check blocks further checks for `delay` seconds.
    pub fn failed(&mut self, library: Option<&Library>, delay: f64, times: Times) -> Result<()> {
        let mut saved = self.stored.clone();
        saved.blocked = times.wall + delay;
        self.persist(library, saved)
    }
}
