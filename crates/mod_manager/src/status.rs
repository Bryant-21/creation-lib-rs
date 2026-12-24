use crate::archive_index::ArchiveReader;
use crate::combined_data::{self, Resolver};
use crate::conflicts::{FileIndex, IndexOptions, RowSignature, build_index, rows_signature};
use crate::error::{Error, Result};
use crate::library::ModRow;
use crate::op::Op;
use crate::plugin_inventory::Scope;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const UNMANAGED: &str = "Unmanaged game content is not indexed:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Badge {
    pub text: String,
    pub icon: String,
    pub description: String,
    pub role: String,
}

impl Badge {
    /// A badge with the default `muted` role.
    pub fn new(text: &str, icon: &str, description: impl Into<String>) -> Self {
        Self::with_role(text, icon, description, "muted")
    }

    pub fn with_role(text: &str, icon: &str, description: impl Into<String>, role: &str) -> Self {
        Self {
            text: text.into(),
            icon: icon.into(),
            description: description.into(),
            role: role.into(),
        }
    }
}

/// Filter fields with their `(value, label)` choices.
pub const OPTIONS: [(&str, &[(&str, &str)]); 4] = [
    (
        "conflicts",
        &[
            ("all", "All file states"),
            ("conflicting", "Any file conflict"),
            ("wins", "Wins files"),
            ("loses", "Loses files"),
            ("mixed", "Wins and loses"),
            ("uncontested", "Uncontested"),
            ("inactive", "Disabled / hidden providers"),
            ("empty", "No indexed files"),
            ("unavailable", "Source unavailable"),
            ("unknown", "Unknown / partial inventory"),
        ],
    ),
    (
        "updates",
        &[
            ("all", "All update states"),
            ("published", "Published file replacement"),
            ("different", "Mod version differs"),
            ("matching", "Mod version matches"),
            ("unknown", "Update unknown"),
        ],
    ),
    (
        "endorsement",
        &[
            ("all", "All endorsement states"),
            ("endorsed", "Endorsed"),
            ("unendorsed", "Unendorsed"),
            ("unknown", "Endorsement unknown"),
        ],
    ),
    (
        "tracking",
        &[
            ("all", "All tracking states"),
            ("tracked", "Tracked"),
            ("untracked", "Untracked"),
            ("unknown", "Tracking unknown"),
        ],
    ),
];

/// What the loose-file scan (and, when it succeeded, the archive scan) says about each provider.
#[derive(Clone)]
pub struct StatusIndex {
    pub loose: Arc<FileIndex>,
    pub states: BTreeMap<String, BTreeSet<String>>,
    pub signature: Vec<RowSignature>,
    pub unavailable_mod_ids: Vec<String>,
    pub issues: Vec<String>,
    pub scope: String,
    pub partial: bool,
    pub measured: bool,
}

/// An inspected file index: the raw loose index, or the summarized one.
#[derive(Clone, Copy)]
pub enum Inspected<'a> {
    Loose(&'a FileIndex),
    Status(&'a StatusIndex),
}

impl<'a> From<&'a FileIndex> for Inspected<'a> {
    fn from(index: &'a FileIndex) -> Self {
        Self::Loose(index)
    }
}

impl<'a> From<&'a StatusIndex> for Inspected<'a> {
    fn from(index: &'a StatusIndex) -> Self {
        Self::Status(index)
    }
}

impl Inspected<'_> {
    fn signature(&self) -> &[RowSignature] {
        match self {
            Self::Loose(index) => &index.signature,
            Self::Status(index) => &index.signature,
        }
    }

    fn issues(&self) -> &[String] {
        match self {
            Self::Loose(index) => &index.issues,
            Self::Status(index) => &index.issues,
        }
    }

    fn unavailable_mod_ids(&self) -> &[String] {
        match self {
            Self::Loose(index) => &index.unavailable_mod_ids,
            Self::Status(index) => &index.unavailable_mod_ids,
        }
    }

    fn measured(&self) -> bool {
        matches!(self, Self::Status(index) if index.measured)
    }
}

/// The Nexus account's fetched state for one mod.
pub trait AccountState {
    fn endorsement(&self) -> &str;
    fn tracked(&self) -> Option<bool>;
    /// Ids of author-published files that replace the installed file.
    fn replacements(&self, file_id: i64) -> Vec<i64>;
}

/// Installed mod identity on Nexus: `(game, mod id)`.
pub type NexusKey = (String, i64);

pub type Updates = BTreeMap<NexusKey, String>;
pub type Accounts<A> = BTreeMap<NexusKey, A>;
pub type States = BTreeMap<String, BTreeSet<String>>;
pub type Statuses = BTreeMap<String, BTreeMap<String, String>>;

/// Per mod id, the file states of its providers: hidden, disabled, uncontested, wins, loses.
pub fn file_states(index: Option<Inspected<'_>>) -> States {
    match index {
        None => States::new(),
        Some(Inspected::Status(index)) => index.states.clone(),
        Some(Inspected::Loose(index)) => {
            let mut result = States::new();
            for entry in &index.files {
                let count = entry.active().len();
                let winner = entry.winner();
                for provider in &entry.providers {
                    let state = if provider.hidden {
                        "hidden"
                    } else if !provider.enabled {
                        "disabled"
                    } else if count == 1 {
                        "uncontested"
                    } else if winner == Some(provider) {
                        "wins"
                    } else {
                        "loses"
                    };
                    result
                        .entry(provider.mod_id.clone())
                        .or_default()
                        .insert(state.into());
                }
            }
            result
        }
    }
}

/// A raw loose index with issues beyond "game content is not indexed" is only a partial view;
/// a summarized one carries its own partial/issue description instead.
fn incomplete(index: Option<Inspected<'_>>) -> bool {
    index.is_some_and(|index| {
        !index.measured() && index.issues().iter().any(|i| !i.starts_with(UNMANAGED))
    })
}

fn unavailable(row: &ModRow, index: Option<Inspected<'_>>) -> bool {
    (row.source.is_empty() && !matches!(row.kind.as_str(), "separator" | "foreign"))
        || index.is_some_and(|index| index.unavailable_mod_ids().contains(&row.id))
}

pub fn conflict_state(row: &ModRow, index: Option<Inspected<'_>>, states: &States) -> String {
    if unavailable(row, index) {
        return "unavailable".into();
    }
    if index.is_none() || incomplete(index) {
        return "unknown".into();
    }
    let empty = BTreeSet::new();
    let values = states.get(&row.id).unwrap_or(&empty);
    if values.contains("wins") && values.contains("loses") {
        "mixed"
    } else if values.contains("loses") {
        "loses"
    } else if values.contains("wins") {
        "wins"
    } else if values.contains("unresolved") {
        "unknown"
    } else if values.contains("uncontested") {
        "uncontested"
    } else if !values.is_empty() {
        "inactive"
    } else {
        "empty"
    }
    .into()
}

/// The `(files, update, endorsement)` badges of one mod row.
pub fn badges<A: AccountState>(
    row: &ModRow,
    index: Option<Inspected<'_>>,
    states: &States,
    updates: &Updates,
    accounts: Option<&Accounts<A>>,
    scan_state: &str,
) -> (Badge, Badge, Badge) {
    let empty = BTreeSet::new();
    let values = states.get(&row.id).unwrap_or(&empty);
    let scanning = ["queued", "scanning"].contains(&scan_state);
    let (mut text, mut icon, description, mut role) = if unavailable(row, index) {
        (
            "!",
            "ICON_FA_TRIANGLE_EXCLAMATION",
            "Source folder unavailable; file conflicts unknown.",
            "warning",
        )
    } else if index.is_none() {
        (
            if scanning { "…" } else { "?" },
            "ICON_FA_CIRCLE_QUESTION",
            if scanning {
                "Scanning local file providers in the background."
            } else {
                "Local provider scan is unavailable. Use Refresh files to retry; see the scan state in the footer."
            },
            "muted",
        )
    } else if values.contains("wins") && values.contains("loses") {
        (
            "W/L",
            "ICON_FA_BOLT",
            "Wins and loses files among indexed active providers.",
            "warning",
        )
    } else if values.contains("loses") {
        (
            "L",
            "ICON_FA_ARROW_DOWN",
            "Loses files to other indexed active providers.",
            "warning",
        )
    } else if values.contains("wins") {
        (
            "W",
            "ICON_FA_ARROW_UP",
            "Overrides other indexed active providers.",
            "success",
        )
    } else if values.contains("unresolved") {
        (
            "?",
            "ICON_FA_TRIANGLE_EXCLAMATION",
            "Archive attachment or loose/archive precedence is unresolved for this profile.",
            "warning",
        )
    } else if values.contains("uncontested") {
        (
            "=",
            "ICON_FA_CHECK",
            "Indexed active providers are uncontested.",
            "muted",
        )
    } else if !values.is_empty() {
        (
            "off",
            "ICON_FA_EYE_SLASH",
            "Only disabled/hidden indexed providers; none can win.",
            "muted",
        )
    } else {
        (
            "—",
            "ICON_FA_MINUS",
            "No indexed loose files for this mod; an incomplete scan may omit unavailable sources.",
            "muted",
        )
    };
    let mut description = description.to_string();
    if let Some(Inspected::Status(status)) = index.filter(Inspected::measured) {
        description.push_str(&format!("\n{}", status.scope));
        if status.partial {
            description.push_str("\nPartial inventory; observed statuses may change when unavailable providers or archive precedence are resolved.");
        }
        if values.contains("unresolved") {
            description.push_str("\nSome member paths have unresolved precedence.");
        }
        for issue in status.issues.iter().take(4) {
            description.push('\n');
            description.push_str(issue);
        }
    }
    if incomplete(index) && !["!", "?"].contains(&text) {
        text = "?";
        icon = "ICON_FA_TRIANGLE_EXCLAMATION";
        role = "warning";
        description = format!(
            "Partial file inventory. Observed status: {description} Refresh unavailable sources before relying on precedence."
        );
    }
    let files = Badge::with_role(text, icon, description, role);
    let identity = (row.nexus_game.clone(), row.nexus_mod_id);
    let version = updates.get(&identity).map_or("", String::as_str);
    let installed = row.version.as_str();
    let mut update = if row.nexus_mod_id == 0 {
        Badge::new(
            "?",
            "ICON_FA_CIRCLE_QUESTION",
            "No Nexus mod mapping; update availability unknown.",
        )
    } else if version.is_empty() || installed.is_empty() {
        Badge::new(
            "?",
            "ICON_FA_CIRCLE_QUESTION",
            "Update availability unknown/offline; no verified current version comparison.",
        )
    } else if version != installed {
        Badge::with_role("≠", "ICON_FA_NOT_EQUAL", format!("Nexus mod version differs: {version}; installed metadata: {installed}. This does not establish a newer version or verify a replacement file."), "accent")
    } else {
        Badge::new(
            "=",
            "ICON_FA_CHECK",
            "Session Nexus mod version matches installed metadata; file-specific updates are not verified.",
        )
    };
    let account = accounts.and_then(|accounts| accounts.get(&identity));
    if let Some(account) = account {
        let replacements = account.replacements(row.nexus_file_id);
        if !replacements.is_empty() {
            let names = replacements
                .iter()
                .take(10)
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            update = Badge::with_role("update", "ICON_FA_ARROW_UP", format!("Author-published replacement file(s) for this installed Nexus file: {names}. Review Nexus files in Information before downloading."), "accent");
        }
    }
    let endorsement = account.map_or("", |a| a.endorsement());
    let endorse = if endorsement == "Endorsed" {
        Badge::with_role(
            "endorsed",
            "ICON_FA_CHECK",
            "The connected account's fetched state is Endorsed.",
            "success",
        )
    } else if ["Undecided", "Abstained"].contains(&endorsement) {
        Badge::new("unendorsed", "ICON_FA_EYE_SLASH", format!("The connected account's fetched endorsement state is {endorsement}. Use Information for the explicit account action."))
    } else {
        Badge::new(
            "?",
            "ICON_FA_CIRCLE_QUESTION",
            "Connected-account endorsement state is unknown. Refresh Nexus files and account in Information.",
        )
    };
    (files, update, endorse)
}

const FIELDS: [&str; 4] = ["conflicts", "updates", "endorsement", "tracking"];

fn ranks(field: &str) -> &'static [&'static str] {
    match field {
        "conflicts" => &[
            "unavailable",
            "unknown",
            "mixed",
            "loses",
            "wins",
            "uncontested",
            "inactive",
            "empty",
        ],
        "updates" => &["published", "different", "unknown", "matching"],
        "endorsement" => &["unendorsed", "unknown", "endorsed"],
        "tracking" => &["untracked", "unknown", "tracked"],
        _ => &[],
    }
}

/// Every field defaulting to `all`; unsupported fields or values are rejected.
pub fn normalized(filters: Option<&BTreeMap<String, String>>) -> Result<BTreeMap<String, String>> {
    let mut result = FIELDS
        .iter()
        .map(|k| (k.to_string(), "all".into()))
        .collect::<BTreeMap<_, _>>();
    for (name, value) in filters.into_iter().flatten() {
        if !FIELDS.contains(&name.as_str())
            || !(value == "all"
                || ranks(name).contains(&value.as_str())
                || (name == "conflicts" && value == "conflicting"))
        {
            return Err(Error::invalid("Unsupported mod status filter."));
        }
        result.insert(name.clone(), value.clone());
    }
    Ok(result)
}

/// The four filterable states of every ordinary mod row.
pub fn inventory<A: AccountState>(
    rows: &[ModRow],
    index: Option<Inspected<'_>>,
    updates: &Updates,
    accounts: &Accounts<A>,
) -> Statuses {
    let index = index.filter(|index| index.signature() == rows_signature(rows));
    let states = file_states(index);
    let mut result = Statuses::new();
    for row in rows {
        if ["separator", "foreign"].contains(&row.kind.as_str()) {
            continue;
        }
        let identity = (row.nexus_game.clone(), row.nexus_mod_id);
        let version = updates.get(&identity).map_or("", String::as_str);
        let account = accounts.get(&identity);
        let update = if account.is_some_and(|a| !a.replacements(row.nexus_file_id).is_empty()) {
            "published"
        } else if !version.is_empty() && !row.version.is_empty() {
            if version == row.version {
                "matching"
            } else {
                "different"
            }
        } else {
            "unknown"
        };
        let endorsement = account.map_or("", |a| a.endorsement());
        let endorse = if endorsement == "Endorsed" {
            "endorsed"
        } else if ["Undecided", "Abstained"].contains(&endorsement) {
            "unendorsed"
        } else {
            "unknown"
        };
        let tracking = match account.and_then(|a| a.tracked()) {
            Some(true) => "tracked",
            Some(false) => "untracked",
            None => "unknown",
        };
        result.insert(
            row.id.clone(),
            BTreeMap::from([
                ("conflicts".into(), conflict_state(row, index, &states)),
                ("updates".into(), update.into()),
                ("endorsement".into(), endorse.into()),
                ("tracking".into(), tracking.into()),
            ]),
        );
    }
    result
}

pub fn matches(id: &str, states: &Statuses, filters: &BTreeMap<String, String>) -> Result<bool> {
    for (name, expected) in filters {
        if expected == "all" {
            continue;
        }
        let Some(status) = states.get(id) else {
            return Ok(false);
        };
        let actual = status
            .get(name)
            .ok_or_else(|| Error::invalid("Unknown status field"))?;
        let matched = if name == "conflicts" {
            match expected.as_str() {
                "conflicting" => ["mixed", "wins", "loses"].contains(&actual.as_str()),
                "wins" => ["mixed", "wins"].contains(&actual.as_str()),
                "loses" => ["mixed", "loses"].contains(&actual.as_str()),
                _ => actual == expected,
            }
        } else {
            actual == expected
        };
        if !matched {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Rank per status field (all four for `status`) for sorting; lower sorts first.
pub fn sort_key(id: &str, states: &Statuses, field: &str) -> Result<Vec<usize>> {
    let keys = if field == "status" {
        FIELDS.to_vec()
    } else {
        vec![field]
    };
    keys.into_iter()
        .map(|field| {
            let actual = states
                .get(id)
                .and_then(|v| v.get(field))
                .map_or("unknown", String::as_str);
            ranks(field)
                .iter()
                .position(|v| *v == actual)
                .ok_or_else(|| Error::invalid("Unknown status rank"))
        })
        .collect()
}

/// Folds archive precedence into the loose states and describes what was observed.
pub fn summarize(
    loose: &Arc<FileIndex>,
    combined: Option<&combined_data::Index>,
    archive_error: &str,
) -> StatusIndex {
    let mut states = file_states(Some(Inspected::Loose(loose)));
    let unresolved = combined.map_or(0, |c| {
        c.archive_states(|id, state| {
            if !states.get(id).is_some_and(|known| known.contains(state)) {
                states.entry(id.to_owned()).or_default().insert(state.into());
            }
        })
    });
    let visible = loose
        .signature
        .iter()
        .filter(|row| !row.0.starts_with("f4se-target-"))
        .cloned()
        .collect();
    let mut scope = "Observed loose-file providers".to_string();
    if combined.is_some() {
        scope.push_str(
            " and applicable archive members (local FO4 INI/plugin load-plan predictions)",
        );
    }
    let skipped: Vec<&String> = combined
        .into_iter()
        .flat_map(|c| &c.archives.issues)
        .filter(|i| i.contains(crate::archive_index::OVERSIZED))
        .collect();
    let partial = !loose.unavailable_mod_ids.is_empty()
        || !archive_error.is_empty()
        || unresolved > 0
        || !skipped.is_empty();
    let mut issues = loose.issues.clone();
    issues.extend(skipped.into_iter().cloned());
    if !archive_error.is_empty() {
        issues.push(archive_error.into());
    }
    if unresolved > 0 {
        issues.push(format!(
            "{} member paths have unresolved loose/archive precedence or archive attachment.",
            thousands(unresolved)
        ));
    }
    StatusIndex {
        loose: loose.clone(),
        states,
        signature: visible,
        unavailable_mod_ids: loose.unavailable_mod_ids.clone(),
        issues,
        scope,
        partial,
        measured: true,
    }
}

pub(crate) fn thousands(value: usize) -> String {
    let digits = value.to_string();
    let mut result = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(c);
    }
    result
}

/// Scans loose files, publishes that result, then adds archive precedence when it can be read.
/// The combined index is returned beside the summary so the caller can keep it.
pub fn scan(
    scope: &Scope,
    profile_id: &str,
    op: &Op,
    publish: &dyn Fn(&StatusIndex),
    reader: Option<&ArchiveReader<'_>>,
    resolver: Option<&Resolver<'_>>,
) -> Result<(StatusIndex, Option<combined_data::Index>)> {
    let loose = Arc::new(build_index(scope, profile_id, op, IndexOptions::default())?);
    publish(&summarize(&loose, None, ""));
    op.check()?;
    match combined_data::build(scope, profile_id, op, reader, resolver, Some(loose.clone())) {
        Ok(combined) => Ok((summarize(&loose, Some(&combined), ""), Some(combined))),
        Err(error) if error.is_cancelled() => Err(error),
        Err(error @ (Error::Invalid(_) | Error::Io(_))) => Ok((
            summarize(
                &loose,
                None,
                &format!("Archive member status unavailable: {error}"),
            ),
            None,
        )),
        Err(error) => Err(error),
    }
}

/// True when `index` was built from exactly these rows.
pub fn local_matches(index: &StatusIndex, rows: &[ModRow]) -> bool {
    index.signature == rows_signature(rows)
}
