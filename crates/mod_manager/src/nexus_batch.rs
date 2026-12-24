use crate::error::{Error, Result};
use crate::nexus::{NexusClient, mod_identity, nexus_error};
use crate::nexus_state::{self, State};
use crate::op::{CancelToken, Progress};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

pub type Identity = (String, u64);

/// What a batch read could learn. Anything unreadable stays `None`: unknown is never a negative fact.
#[derive(Debug, Clone)]
pub struct Batch {
    pub states: BTreeMap<Identity, Option<State>>,
    pub versions: BTreeMap<Identity, Option<String>>,
    pub issues: Vec<String>,
    pub retry_after: i64,
}

struct Reads<'a> {
    cancel: &'a CancelToken,
    blocked: bool,
    retry: i64,
    issues: Vec<String>,
}

impl Reads<'_> {
    fn attempt<T>(&mut self, label: &str, operation: impl FnOnce() -> Result<T>) -> Result<Option<T>> {
        self.cancel.check()?;
        if self.blocked {
            return Ok(None);
        }
        let result = operation().and_then(|value| {
            self.cancel.check()?;
            Ok(value)
        });
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error @ (Error::Invalid(_) | Error::Nexus { .. })) => {
                self.issues
                    .push(format!("{label}: unavailable; state remains unknown."));
                if let Error::Nexus {
                    retry_after,
                    http_status: Some(401 | 403 | 429),
                    ..
                } = error
                {
                    self.retry = (retry_after as i64).max(60);
                    self.blocked = true;
                }
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

fn distinct<T: Ord + Clone>(values: &[T]) -> Vec<T> {
    let mut seen = BTreeSet::new();
    values
        .iter()
        .filter(|value| seen.insert((*value).clone()))
        .cloned()
        .collect()
}

/// Reads versions and file/account state for at most 20 distinct identities. `installed` lists
/// the installed file ids per identity whose replacement lists should be warmed.
pub fn read(
    client: &NexusClient,
    identities: &[Identity],
    cancel: &CancelToken,
    progress: &dyn Progress,
    installed: Option<&BTreeMap<Identity, Vec<u64>>>,
) -> Result<Batch> {
    let identities = distinct(identities);
    if identities.is_empty() || identities.len() > 20 {
        return Err(nexus_error(
            "Choose between one and 20 distinct Nexus mod identities.",
        ));
    }
    for (game, id) in &identities {
        mod_identity(game, &json!(id))?;
    }
    let mut reads = Reads {
        cancel,
        blocked: false,
        retry: 60,
        issues: Vec::new(),
    };
    let endorsements = reads.attempt("Endorsements", || {
        nexus_state::endorsement_snapshot(&client.endorsements()?, cancel)
    })?;
    let tracked = reads.attempt("Tracking", || {
        nexus_state::tracking_snapshot(&client.tracked_mods()?, cancel)
    })?;
    let mut states = BTreeMap::new();
    let mut versions = BTreeMap::new();
    for (index, identity) in identities.iter().enumerate() {
        let (game, id) = identity;
        let version = reads.attempt(&format!("Mod {id} version"), || {
            let info = client.mod_info(game, *id)?;
            info["version"]
                .as_str()
                .filter(|v| {
                    !v.is_empty() && v.chars().count() <= 256 && !v.chars().any(|c| c < ' ')
                })
                .map(str::to_owned)
                .ok_or_else(|| nexus_error("Nexus mod version is unknown."))
        })?;
        versions.insert(identity.clone(), version);
        let state = reads
            .attempt(&format!("Mod {id} files"), || {
                nexus_state::file_state(client, game, *id, cancel)
            })?
            .map(|state| state.with_account(endorsements.as_ref(), tracked.as_ref()));
        if let (Some(state), Some(files)) = (&state, installed.and_then(|map| map.get(identity))) {
            for file in distinct(files).into_iter().take(64) {
                cancel.check()?;
                state.replacements(file);
            }
        }
        states.insert(identity.clone(), state);
        progress.report(
            Some((index + 1) as f64 / identities.len() as f64),
            &format!(
                "Read {} of {} Nexus mod identities",
                index + 1,
                identities.len()
            ),
        );
    }
    Ok(Batch {
        states,
        versions,
        issues: reads.issues,
        retry_after: reads.retry,
    })
}
