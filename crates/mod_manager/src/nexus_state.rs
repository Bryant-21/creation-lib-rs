use crate::error::Result;
use crate::fs::relative_path;
use crate::nexus::{NexusClient, nexus_error};
use crate::op::CancelToken;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;
use unicode_casefold::UnicodeCaseFold;

const REPLACEMENT_CACHE: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NexusFile {
    pub id: u64,
    pub name: String,
    pub version: String,
    pub category: String,
}

impl NexusFile {
    fn active(&self) -> bool {
        let category: String = self.category.case_fold().collect();
        !matches!(category.as_str(), "deleted" | "archived")
    }
}

/// Bounded view of one mod's published files and which of them replace which. `endorsement` and
/// `tracked` are filled by `inspect` from the account snapshots.
#[derive(Debug)]
pub struct State {
    pub game: String,
    pub mod_id: u64,
    pub files: Vec<NexusFile>,
    pub updates: Vec<(u64, u64)>,
    pub endorsement: String,
    pub tracked: Option<bool>,
    graph: BTreeMap<u64, BTreeSet<u64>>,
    updatable: BTreeSet<u64>,
    cache: Mutex<VecDeque<(u64, Vec<NexusFile>)>>,
}

impl Clone for State {
    fn clone(&self) -> Self {
        Self {
            game: self.game.clone(),
            mod_id: self.mod_id,
            files: self.files.clone(),
            updates: self.updates.clone(),
            endorsement: self.endorsement.clone(),
            tracked: self.tracked,
            graph: self.graph.clone(),
            updatable: self.updatable.clone(),
            cache: Mutex::new(self.cache.lock().expect("replacement cache").clone()),
        }
    }
}

impl State {
    pub fn new(game: &str, mod_id: u64, files: Vec<NexusFile>, updates: Vec<(u64, u64)>) -> Self {
        let mut graph: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
        let mut reverse: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
        for &(old, new) in &updates {
            graph.entry(old).or_default().insert(new);
            reverse.entry(new).or_default().insert(old);
        }
        let mut stack: Vec<_> = files
            .iter()
            .filter(|file| file.active() && !graph.contains_key(&file.id))
            .map(|file| file.id)
            .collect();
        let mut visited = BTreeSet::new();
        let mut updatable = BTreeSet::new();
        while let Some(current) = stack.pop() {
            if !visited.insert(current) {
                continue;
            }
            if let Some(parents) = reverse.get(&current) {
                updatable.extend(parents);
                stack.extend(parents);
            }
        }
        Self {
            game: game.into(),
            mod_id,
            files,
            updates,
            endorsement: "Unknown".into(),
            tracked: None,
            graph,
            updatable,
            cache: Mutex::new(VecDeque::new()),
        }
    }

    pub fn updatable_files(&self) -> &BTreeSet<u64> {
        &self.updatable
    }

    /// Ids with a cached replacement list, least recently used first.
    pub fn cached(&self) -> Vec<u64> {
        let cache = self.cache.lock().expect("replacement cache");
        cache.iter().map(|(id, _)| *id).collect()
    }

    pub fn has_replacement(&self, installed_file_id: u64) -> bool {
        installed_file_id != 0 && self.updatable.contains(&installed_file_id)
    }

    pub fn replacements(&self, installed_file_id: u64) -> Vec<NexusFile> {
        let id = installed_file_id;
        if id == 0 || !self.graph.contains_key(&id) {
            return Vec::new();
        }
        let mut cache = self.cache.lock().expect("replacement cache");
        if let Some(index) = cache.iter().position(|(key, _)| *key == id) {
            let cached = cache.remove(index).expect("cached replacement");
            let result = cached.1.clone();
            cache.push_back(cached);
            return result;
        }
        let mut found = BTreeSet::new();
        let mut visited = BTreeSet::new();
        let mut stack = vec![id];
        while let Some(current) = stack.pop() {
            if !visited.insert(current) {
                continue;
            }
            if let Some(following) = self.graph.get(&current) {
                stack.extend(following);
            } else if current != id {
                found.insert(current);
            }
        }
        let result: Vec<_> = self
            .files
            .iter()
            .filter(|file| file.active() && found.contains(&file.id))
            .cloned()
            .collect();
        cache.push_back((id, result.clone()));
        if cache.len() > REPLACEMENT_CACHE {
            cache.pop_front();
        }
        result
    }

    /// The account facts of `inspect`: `None` snapshots leave the answer unknown.
    pub fn with_account(
        mut self,
        endorsements: Option<&BTreeMap<(String, u64), String>>,
        tracked: Option<&BTreeSet<(String, u64)>>,
    ) -> Self {
        let identity = (self.game.clone(), self.mod_id);
        self.endorsement = endorsements.map_or("Unknown".into(), |known| {
            known
                .get(&identity)
                .cloned()
                .unwrap_or_else(|| "Undecided".into())
        });
        self.tracked = tracked.map(|known| known.contains(&identity));
        self
    }
}

pub fn identifier(value: &Value) -> Result<u64> {
    value
        .as_u64()
        .filter(|v| *v > 0 && *v < 1_000_000_000_000)
        .ok_or_else(|| nexus_error("Nexus file update identity is invalid."))
}

fn inventory_error() -> crate::error::Error {
    nexus_error("Nexus file update inventory is invalid or exceeds its safety limit.")
}

fn limit_error() -> crate::error::Error {
    nexus_error("Nexus version/category metadata exceeds its safety limit.")
}

/// Validates a `files.json` payload and builds the state; rejects cycles and unsafe names.
pub fn parse_files(
    game: &str,
    mod_id: u64,
    data: &Value,
    cancel: &CancelToken,
) -> Result<State> {
    let records = data["files"]
        .as_array()
        .filter(|v| v.len() <= 10_000)
        .ok_or_else(inventory_error)?;
    let empty = Value::Array(Vec::new());
    let updates = data
        .get("file_updates")
        .unwrap_or(&empty)
        .as_array()
        .filter(|v| v.len() <= 20_000)
        .ok_or_else(inventory_error)?;
    let mut files = Vec::new();
    let mut seen = BTreeSet::new();
    for record in records {
        cancel.check()?;
        if !record.is_object() {
            return Err(nexus_error("Nexus file metadata is invalid."));
        }
        let id = identifier(&record["file_id"])?;
        let raw = record["file_name"]
            .as_str()
            .ok_or_else(|| nexus_error("Nexus file metadata has no usable filename."))?;
        let name = relative_path(raw, false)?;
        if !seen.insert(id) || name.contains('/') {
            return Err(nexus_error(
                "Nexus file metadata has duplicate identities or unsafe filenames.",
            ));
        }
        let version = record
            .get("version")
            .map_or(Some(""), |v| v.as_str())
            .ok_or_else(limit_error)?;
        let category = record
            .get("category_name")
            .map_or(Some("Unknown"), |v| v.as_str())
            .ok_or_else(limit_error)?;
        if version.chars().count() > 256 || category.chars().count() > 100 {
            return Err(limit_error());
        }
        files.push(NexusFile {
            id,
            name,
            version: version.into(),
            category: category.into(),
        });
    }
    let mut edges = BTreeSet::new();
    for record in updates {
        cancel.check()?;
        if !record.is_object() {
            return Err(nexus_error("Nexus file update metadata is invalid."));
        }
        edges.insert((
            identifier(&record["old_file_id"])?,
            identifier(&record["new_file_id"])?,
        ));
    }
    let mut graph: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    let mut indegree: BTreeMap<u64, usize> = BTreeMap::new();
    for (old, new) in &edges {
        graph.entry(*old).or_default().push(*new);
        indegree.entry(*old).or_default();
        *indegree.entry(*new).or_default() += 1;
    }
    let mut ready: Vec<_> = indegree
        .iter()
        .filter(|(_, degree)| **degree == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut count = 0;
    while let Some(node) = ready.pop() {
        cancel.check()?;
        count += 1;
        for child in graph.get(&node).into_iter().flatten() {
            let degree = indegree.get_mut(child).expect("every edge end has a degree");
            *degree -= 1;
            if *degree == 0 {
                ready.push(*child);
            }
        }
    }
    if count != indegree.len() {
        return Err(nexus_error(
            "Nexus file update history contains a cycle; replacement mapping is unknown.",
        ));
    }
    cancel.check()?;
    Ok(State::new(game, mod_id, files, edges.into_iter().collect()))
}

pub fn file_state(
    client: &NexusClient,
    game: &str,
    mod_id: u64,
    cancel: &CancelToken,
) -> Result<State> {
    cancel.check()?;
    parse_files(game, mod_id, &client.files(game, mod_id)?, cancel)
}

fn snapshot<'a>(
    data: &'a Value,
    endorsement: bool,
    cancel: &CancelToken,
) -> Result<Vec<(&'a str, u64, &'a str)>> {
    let records = data
        .as_array()
        .filter(|v| v.len() <= 20000)
        .ok_or_else(|| {
            nexus_error(if endorsement {
                "Nexus endorsement inventory is invalid."
            } else {
                "Nexus tracking inventory is invalid."
            })
        })?;
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    for record in records {
        cancel.check()?;
        if !record.is_object() {
            return Err(nexus_error(if endorsement {
                "Nexus endorsement identity is invalid."
            } else {
                "Nexus account tracking metadata is invalid."
            }));
        }
        let domain = if endorsement {
            record["domain_name"].as_str()
        } else {
            record
                .get("domain_name")
                .or_else(|| record.get("game_domain_name"))
                .map_or(Some(""), |v| v.as_str())
        };
        let domain = domain.ok_or_else(|| {
            nexus_error(if endorsement {
                "Nexus endorsement identity is invalid."
            } else {
                "Nexus tracked-mod game identity is invalid."
            })
        })?;
        let id = identifier(&record["mod_id"])?;
        if !seen.insert((domain, id)) {
            return Err(nexus_error(if endorsement {
                "Nexus returned duplicate endorsement identities."
            } else {
                "Nexus returned duplicate tracking identities."
            }));
        }
        let status = record["status"]
            .as_str()
            .filter(|v| matches!(*v, "Endorsed" | "Abstained" | "Undecided"))
            .unwrap_or("Unknown");
        result.push((domain, id, status));
    }
    cancel.check()?;
    Ok(result)
}

pub fn endorsement_snapshot(
    data: &Value,
    cancel: &CancelToken,
) -> Result<BTreeMap<(String, u64), String>> {
    Ok(snapshot(data, true, cancel)?
        .into_iter()
        .map(|(game, id, status)| ((game.into(), id), status.into()))
        .collect())
}

pub fn tracking_snapshot(
    data: &Value,
    cancel: &CancelToken,
) -> Result<BTreeSet<(String, u64)>> {
    Ok(snapshot(data, false, cancel)?
        .into_iter()
        .map(|(game, id, _)| (game.into(), id))
        .collect())
}

/// Files plus the connected account's endorsement and tracking state for one mod.
pub fn inspect(
    client: &NexusClient,
    game: &str,
    mod_id: u64,
    cancel: &CancelToken,
) -> Result<State> {
    let state = file_state(client, game, mod_id, cancel)?;
    let endorsements = endorsement_snapshot(&client.endorsements()?, cancel)?;
    let tracked = tracking_snapshot(&client.tracked_mods()?, cancel)?;
    cancel.check()?;
    Ok(state.with_account(Some(&endorsements), Some(&tracked)))
}
