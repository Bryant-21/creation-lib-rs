//! Filtered and sorted views over `state.rows`, cached until their inputs change.

use super::Controller;
use crate::categories;
use crate::error::{Error, Result};
use crate::library::ModRow;
use crate::nexus_state::State as NexusState;
use crate::status::{self, AccountState, Accounts, Statuses, Updates};
use crate::text::fold;
use std::collections::BTreeMap;
use std::sync::Arc;

/// What the view shows; every field is part of the cache key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub text: String,
    pub group: String,
    pub enabled_only: bool,
    pub sort_by: String,
    pub descending: bool,
    pub origin: String,
    /// `None` shows every category; `Some("")` only uncategorized mods.
    pub category: Option<String>,
    pub statuses: BTreeMap<String, String>,
}

impl Default for Query {
    fn default() -> Self {
        Self {
            text: String::new(),
            group: String::new(),
            enabled_only: false,
            sort_by: "priority".into(),
            descending: false,
            origin: String::new(),
            category: None,
            statuses: BTreeMap::new(),
        }
    }
}

#[derive(PartialEq, Eq)]
struct FilterKey {
    rows: u64,
    query: Query,
    conflicts: u64,
    schedule: u64,
}

#[derive(Default)]
pub(super) struct Filter {
    key: Option<FilterKey>,
    indexes: Arc<Vec<usize>>,
    status_key: Option<(u64, u64, u64)>,
    statuses: Arc<Statuses>,
}

impl Filter {
    /// Drops both caches (rows, conflicts, source metadata or schedule changed under them).
    pub(super) fn reset(&mut self) {
        self.key = None;
        self.status_key = None;
    }
}

impl AccountState for &NexusState {
    fn endorsement(&self) -> &str {
        &self.endorsement
    }

    fn tracked(&self) -> Option<bool> {
        self.tracked
    }

    fn replacements(&self, file_id: i64) -> Vec<i64> {
        u64::try_from(file_id).map_or_else(
            |_| vec![],
            |id| NexusState::replacements(self, id).iter().map(|f| f.id as i64).collect(),
        )
    }
}

/// Orders by the column value, then priority, name and id.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Cell {
    Text(String),
    Number(i64),
    Ranks(Vec<usize>),
}

const COLUMNS: [&str; 14] = [
    "priority", "name", "group", "version", "enabled", "category", "nexus", "notes", "status",
    "source", "conflicts", "updates", "endorsement", "tracking",
];

fn cell(row: &ModRow, sort_by: &str, statuses: &Statuses) -> Result<Cell> {
    Ok(match sort_by {
        "status" | "conflicts" | "updates" | "endorsement" | "tracking" => {
            Cell::Ranks(status::sort_key(&row.id, statuses, sort_by)?)
        }
        "priority" => Cell::Number(row.priority),
        "name" => Cell::Text(fold(&row.name)),
        "group" => Cell::Text(fold(&row.group)),
        "version" => Cell::Text(fold(&row.version)),
        "enabled" => Cell::Number(i64::from(row.enabled)),
        "category" => Cell::Text(fold(&row.category)),
        "nexus" => Cell::Number(row.nexus_mod_id),
        "notes" => Cell::Text(fold(&row.notes)),
        "source" => Cell::Text(fold(&row.kind)),
        _ => unreachable!("sort column checked"),
    })
}

impl Controller {
    /// Per mod id: conflicts, updates, endorsement and tracking states.
    pub fn status_rows(&mut self) -> Arc<Statuses> {
        let key = (
            self.state.rows_revision,
            self.state.conflict_revision,
            self.updates.status_revision,
        );
        if self.filter.status_key != Some(key) {
            let updates: Updates = self
                .updates
                .updates
                .iter()
                .map(|((game, id), version)| ((game.clone(), *id as i64), version.clone()))
                .collect();
            let accounts: Accounts<&NexusState> = self
                .updates
                .states
                .iter()
                .map(|((game, id), state)| ((game.clone(), *id as i64), state))
                .collect();
            let statuses =
                status::inventory(&self.state.rows, self.conflict_index(), &updates, &accounts);
            self.filter.statuses = Arc::new(statuses);
            self.filter.status_key = Some(key);
        }
        self.filter.statuses.clone()
    }

    /// Indexes into `state.rows`, filtered and sorted. The same `Arc` comes back while nothing
    /// that feeds the view changed.
    pub fn filtered(&mut self, query: &Query) -> Result<Arc<Vec<usize>>> {
        let filters = status::normalized(Some(&query.statuses))?;
        let query = Query {
            text: fold(&query.text),
            category: query.category.as_deref().map(fold),
            statuses: filters,
            ..query.clone()
        };
        let key = FilterKey {
            rows: self.state.rows_revision,
            query,
            conflicts: self.state.conflict_revision,
            schedule: self.updates.status_revision,
        };
        if self.filter.key.as_ref() == Some(&key) {
            return Ok(self.filter.indexes.clone());
        }
        let query = &key.query;
        if !COLUMNS.contains(&query.sort_by.as_str()) {
            return Err(Error::invalid("Unsupported visual sort column."));
        }
        let status_sort = ["status", "conflicts", "updates", "endorsement", "tracking"]
            .contains(&query.sort_by.as_str());
        let needs_status = status_sort || query.statuses.values().any(|v| v != "all");
        let statuses = if needs_status {
            self.status_rows()
        } else {
            Arc::default()
        };
        let mut found = Vec::new();
        for (index, row) in self.state.rows.iter().enumerate() {
            let group = query.group.as_str();
            if !group.is_empty()
                && row.group != group
                && !row.group.starts_with(&format!("{group}/"))
            {
                continue;
            }
            if !query.origin.is_empty() && row.kind != query.origin {
                continue;
            }
            let chosen: Vec<String> = if !row.categories.is_empty() {
                row.categories.clone()
            } else if !row.category.is_empty() {
                vec![row.category.clone()]
            } else {
                vec![]
            };
            if !categories::matches(&chosen, query.category.as_deref())
                || (query.enabled_only && !row.enabled)
                || !status::matches(&row.id, &statuses, &query.statuses)?
            {
                continue;
            }
            if !query.text.is_empty() {
                let labels = if chosen.is_empty() {
                    String::new()
                } else {
                    row.categories.join(" ")
                };
                let labels = if labels.is_empty() { row.category.clone() } else { labels };
                let searchable = format!("{} {} {labels} {}", row.name, row.tags, row.group);
                if !fold(&searchable).contains(&query.text) {
                    continue;
                }
            }
            found.push(index);
        }
        let mut keyed = Vec::with_capacity(found.len());
        for index in found {
            let row = &self.state.rows[index];
            keyed.push((
                (cell(row, &query.sort_by, &statuses)?, row.priority, fold(&row.name), row.id.clone()),
                index,
            ));
        }
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        if query.descending {
            keyed.reverse();
        }
        self.filter.indexes = Arc::new(keyed.into_iter().map(|(_, index)| index).collect());
        self.filter.key = Some(key);
        Ok(self.filter.indexes.clone())
    }
}
