//! Cross-plugin conflict view over `conflicts::scan_conflicts_native` (port of `editor/conflicts.py`).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::conflicts::scan_conflicts_native;
use crate::editor::session::{ConflictStatus, EditorSession, partial_form_hit};
use crate::error::EspResult;

/// One plugin's view of a record: `form_id` is the raw on-disk id in that plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverrideEntry {
    pub plugin_handle: u64,
    pub plugin_name: String,
    pub load_order_index: i32,
    pub form_id: u32,
    pub payload_hash: u64,
    pub is_partial: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictReport {
    pub form_id: u32,
    pub signature: String,
    pub editor_id: Option<String>,
    pub chain: Vec<OverrideEntry>,
    pub status: ConflictStatus,
    pub mergeable: bool,
}

impl ConflictReport {
    /// Last non-partial entry, else the first.
    pub fn winner(&self) -> &OverrideEntry {
        self.chain.iter().rev().find(|e| !e.is_partial).unwrap_or(&self.chain[0])
    }

    pub fn master_entry(&self) -> &OverrideEntry {
        &self.chain[0]
    }
}

/// Reports are stored once; the index maps point into `all`. Winner raw ids can collide between unrelated origin
/// plugins, so `by_record_key` (winner handle, winner raw id) is authoritative and `by_form_id` a compatibility view.
#[derive(Debug, Clone, Default)]
pub struct ConflictScan {
    all: Vec<ConflictReport>,
    by_form_id: BTreeMap<u32, usize>,
    by_record_key: BTreeMap<(u64, u32), usize>,
    by_handle_form_id: HashMap<(u64, u32), usize>,
    by_signature: BTreeMap<String, Vec<u32>>,
}

impl ConflictScan {
    pub fn reports(&self) -> Vec<&ConflictReport> {
        let indices: Vec<usize> = if self.by_record_key.is_empty() {
            self.by_form_id.values().copied().collect()
        } else {
            self.by_record_key.values().copied().collect()
        };
        indices.into_iter().map(|i| &self.all[i]).collect()
    }

    pub fn len(&self) -> usize {
        if self.by_record_key.is_empty() { self.by_form_id.len() } else { self.by_record_key.len() }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn reports_for(&self, signature: &str) -> Vec<&ConflictReport> {
        self.reports().into_iter().filter(|r| r.signature == signature).collect()
    }

    /// The report for a plugin's own raw form id (each plugin encodes the same record with different master bytes).
    pub fn report_for(&self, plugin_handle: u64, form_id: u32) -> Option<&ConflictReport> {
        self.by_handle_form_id.get(&(plugin_handle, form_id)).map(|i| &self.all[*i])
    }

    pub fn by_form_id(&self) -> impl Iterator<Item = (u32, &ConflictReport)> {
        self.by_form_id.iter().map(|(k, i)| (*k, &self.all[*i]))
    }

    pub fn by_record_key(&self) -> impl Iterator<Item = ((u64, u32), &ConflictReport)> {
        self.by_record_key.iter().map(|(k, i)| (*k, &self.all[*i]))
    }

    pub fn by_handle_form_id(&self) -> impl Iterator<Item = ((u64, u32), &ConflictReport)> {
        self.by_handle_form_id.iter().map(|(k, i)| (*k, &self.all[*i]))
    }

    /// Winner form ids per signature, sorted ascending.
    pub fn by_signature(&self) -> &BTreeMap<String, Vec<u32>> {
        &self.by_signature
    }
}

pub struct ConflictScanner;

impl ConflictScanner {
    /// `signatures` of `None` or empty scans everything; a set `cancel` flag returns an empty scan.
    pub fn scan(
        &self,
        session: &EditorSession,
        signatures: Option<&[String]>,
        cancel: Option<&AtomicBool>,
    ) -> EspResult<ConflictScan> {
        if session.plugins().is_empty() || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(ConflictScan::default());
        }
        let handles = session
            .plugins()
            .iter()
            .map(|p| (p.handle, p.plugin_name.clone(), p.load_order_index as i32))
            .collect();
        let signatures = signatures.filter(|s| !s.is_empty()).map(<[String]>::to_vec);
        let games: HashMap<u64, &str> = session.plugins().iter().map(|p| (p.handle, p.game.as_str())).collect();

        let mut scan = ConflictScan::default();
        for (form_id, signature, editor_id, status, mergeable, chain) in scan_conflicts_native(handles, signatures)? {
            let mut chain: Vec<OverrideEntry> = chain
                .into_iter()
                .map(|(plugin_handle, plugin_name, load_order_index, form_id, payload_hash)| OverrideEntry {
                    plugin_handle,
                    plugin_name,
                    load_order_index,
                    form_id,
                    payload_hash,
                    is_partial: false,
                })
                .collect();
            for entry in &mut chain {
                if let Some(game) = games.get(&entry.plugin_handle) {
                    entry.is_partial = partial_form_hit(game, entry.plugin_handle, &signature, entry.form_id)?;
                }
            }
            let status = match status.as_str() {
                "override" => ConflictStatus::Override,
                _ => ConflictStatus::Conflict,
            };
            scan.push(ConflictReport { form_id, signature, editor_id, chain, status, mergeable });
        }
        for ids in scan.by_signature.values_mut() {
            ids.sort_unstable();
        }
        Ok(scan)
    }
}

impl ConflictScan {
    fn push(&mut self, report: ConflictReport) {
        let index = self.all.len();
        self.by_form_id.insert(report.form_id, index);
        if !report.chain.is_empty() {
            let winner = report.winner();
            self.by_record_key.insert((winner.plugin_handle, winner.form_id), index);
        }
        self.by_signature.entry(report.signature.clone()).or_default().push(report.form_id);
        for entry in &report.chain {
            self.by_handle_form_id.insert((entry.plugin_handle, entry.form_id), index);
        }
        self.all.push(report);
    }

    /// Adds another scan's reports (the editor's batched analysis); a later report wins on equal keys.
    pub fn merge(&mut self, other: ConflictScan) {
        for report in other.all {
            self.push(report);
        }
        for ids in self.by_signature.values_mut() {
            ids.sort_unstable();
            ids.dedup();
        }
    }
}
