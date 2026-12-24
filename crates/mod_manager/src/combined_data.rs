use crate::archive_index::{
    ArchiveIndex, ArchiveReader, Archive, PluginSignature, build as build_archives, effective_ini,
    ini_settings, plugin_signature, profile_signature, source_stamp,
};
use crate::conflicts::{FileEntry, FileIndex, IndexOptions, Provider, build_index, rows_signature};
use crate::error::{Error, Result};
use crate::op::{NoProgress, Op};
use crate::plugin_inventory::{Scope, inventory};
use crate::plugin_state::domain_game;
use crate::text::{cmp_folded, fold};
use crate::trees::DataTree;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateKind {
    Loose,
    Archive,
}

impl CandidateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Loose => "loose",
            Self::Archive => "archive",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub kind: CandidateKind,
    pub provider: Provider,
    pub archive: Option<Arc<Archive>>,
}

impl Candidate {
    /// Display label: the provider and where in it the file comes from.
    pub fn name(&self) -> String {
        match &self.archive {
            Some(archive) => format!("{} | {}", self.provider.name, archive.name),
            None => format!("{} | Loose", self.provider.name),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub path: String,
    pub loose: Option<FileEntry>,
    pub archives: Vec<Arc<Archive>>,
    pub winner: Option<Candidate>,
    pub reason: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Listing {
    Candidates,
    Active,
}

impl Entry {
    fn archive_candidates(&self) -> impl Iterator<Item = &Arc<Archive>> {
        self.archives.iter().filter(|a| a.candidate())
    }

    fn listing(&self, kind: Listing) -> Vec<Candidate> {
        let mut result = Vec::new();
        if let Some(loose) = &self.loose {
            for provider in loose.active() {
                result.push(Candidate {
                    kind: CandidateKind::Loose,
                    provider: provider.clone(),
                    archive: None,
                });
            }
        }
        if kind == Listing::Active {
            for archive in self.archive_candidates() {
                result.push(Candidate {
                    kind: CandidateKind::Archive,
                    provider: archive.provider.clone(),
                    archive: Some(archive.clone()),
                });
            }
        }
        result
    }

    /// Active loose providers.
    pub fn candidates(&self) -> Vec<Candidate> {
        self.listing(Listing::Candidates)
    }

    /// Active loose providers, then the archives that attach.
    pub fn active(&self) -> Vec<Candidate> {
        self.listing(Listing::Active)
    }

    /// Every loose provider, then every archive's provider.
    pub fn providers(&self) -> Vec<&Provider> {
        let mut result = Vec::new();
        if let Some(loose) = &self.loose {
            result.extend(loose.providers.iter());
        }
        result.extend(self.archives.iter().map(|a| &a.provider));
        result
    }
}

const NONE: u32 = u32::MAX;

/// One combined path, by reference: a `loose.files` index, an `archives.members` index, the
/// winner's position among the entry's active candidates and an index into `reasons`.
#[derive(Clone, Copy)]
struct Row {
    loose: u32,
    member: u32,
    winner: u32,
    reason: u32,
}

/// Combined paths in folded-path order. Entries are materialized on demand from the loose and
/// archive indexes, so a million archive members cost a few words each.
pub struct Index {
    pub profile_id: String,
    rows: Vec<Row>,
    reasons: Vec<String>,
    pub loose: Arc<FileIndex>,
    pub archives: Arc<ArchiveIndex>,
    pub settings: BTreeMap<String, String>,
    pub issues: Vec<String>,
    pub tree: DataTree,
}

fn active_candidates<'a>(
    loose: Option<&'a FileEntry>,
    archives: &'a [Arc<Archive>],
) -> impl Iterator<Item = (CandidateKind, &'a Provider, Option<&'a Arc<Archive>>)> {
    let loose = loose
        .into_iter()
        .flat_map(|l| &l.providers)
        .filter(|p| p.active())
        .map(|p| (CandidateKind::Loose, p, None));
    let archived = archives
        .iter()
        .filter(|a| a.candidate())
        .map(|a| (CandidateKind::Archive, &a.provider, Some(a)));
    loose.chain(archived)
}

impl Index {
    pub fn empty(loose: Arc<FileIndex>) -> Self {
        Self {
            profile_id: String::new(),
            rows: Vec::new(),
            reasons: Vec::new(),
            loose,
            archives: Arc::new(ArchiveIndex {
                profile_id: String::new(),
                archives: Vec::new(),
                members: Vec::new(),
                by_fold: Vec::new(),
                issues: Vec::new(),
                signature: Default::default(),
                effective_ini: Default::default(),
                plugin_signature: Vec::new(),
            }),
            settings: BTreeMap::new(),
            issues: Vec::new(),
            tree: DataTree::new(Vec::new(), &crate::op::CancelToken::new()).expect("an empty tree"),
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    fn parts(&self, index: usize) -> (Option<&FileEntry>, &[Arc<Archive>]) {
        let row = self.rows[index];
        let loose = (row.loose != NONE).then(|| &self.loose.files[row.loose as usize]);
        let archives = match row.member {
            NONE => &[][..],
            member => &self.archives.members[member as usize].archives,
        };
        (loose, archives)
    }

    pub fn path(&self, index: usize) -> &str {
        match self.parts(index).0 {
            Some(loose) => &loose.path,
            None => &self.archives.members[self.rows[index].member as usize].path,
        }
    }

    /// `entry(index).active().len()` without building the entry.
    pub fn active_count(&self, index: usize) -> usize {
        let (loose, archives) = self.parts(index);
        active_candidates(loose, archives).count()
    }

    pub fn entry(&self, index: usize) -> Entry {
        let row = self.rows[index];
        let (loose, archives) = self.parts(index);
        let winner = match row.winner {
            NONE => None,
            position => active_candidates(loose, archives).nth(position as usize).map(
                |(kind, provider, archive)| Candidate {
                    kind,
                    provider: provider.clone(),
                    archive: archive.cloned(),
                },
            ),
        };
        Entry {
            path: self.path(index).to_owned(),
            loose: loose.cloned(),
            archives: archives.to_vec(),
            winner,
            reason: self.reasons[row.reason as usize].clone(),
        }
    }

    pub fn entries(&self) -> impl Iterator<Item = Entry> + '_ {
        (0..self.len()).map(|i| self.entry(i))
    }

    /// For each entry with archives, every active candidate's mod id and its state (`uncontested`,
    /// `unresolved`, `wins`, `loses`); returns how many contested entries have no winner.
    pub fn archive_states(&self, mut visit: impl FnMut(&str, &'static str)) -> usize {
        let mut unresolved = 0;
        let mut ids = Vec::new();
        for (index, row) in self.rows.iter().enumerate() {
            let (loose, archives) = self.parts(index);
            if archives.is_empty() {
                continue;
            }
            ids.clear();
            ids.extend(active_candidates(loose, archives).map(|c| c.1.mod_id.as_str()));
            ids.sort_unstable();
            ids.dedup();
            let contested = ids.len() > 1;
            for (position, (_, provider, _)) in active_candidates(loose, archives).enumerate() {
                let state = if !contested {
                    "uncontested"
                } else if row.winner == NONE {
                    "unresolved"
                } else if row.winner as usize == position {
                    "wins"
                } else {
                    "loses"
                };
                visit(&provider.mod_id, state);
            }
            if row.winner == NONE && contested {
                unresolved += 1;
            }
        }
        unresolved
    }
}

fn merged(loose: &FileIndex, archives: &ArchiveIndex, op: &Op) -> Result<Vec<Row>> {
    let path = |i: u32| loose.files[i as usize].path.as_str();
    // A scanned loose index is already in folded order.
    let mut files = (0..loose.files.len() as u32).collect::<Vec<_>>();
    if !files.windows(2).all(|pair| cmp_folded(path(pair[0]), path(pair[1])).is_le()) {
        files.sort_by(|&a, &b| cmp_folded(path(a), path(b)));
    }
    let (mut files, mut members) = (files.into_iter().peekable(), archives.by_fold.iter().copied().peekable());
    let mut rows = Vec::with_capacity(archives.members.len() + loose.files.len());
    let row = |loose, member| Row { loose, member, winner: NONE, reason: 0 };
    loop {
        if rows.len().is_multiple_of(65_536) {
            op.check()?;
        }
        let order = match (files.peek(), members.peek()) {
            (None, None) => break,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(&file), Some(&member)) => cmp_folded(path(file), &archives.members[member as usize].path),
        };
        let file = if order.is_le() { files.next() } else { None };
        let member = if order.is_ge() { members.next() } else { None };
        rows.push(row(file.unwrap_or(NONE), member.unwrap_or(NONE)));
    }
    if rows.len() > 8_000_000 {
        return Err(Error::invalid(
            "Combined Data exceeds its 8,000,000-path limit.",
        ));
    }
    Ok(rows)
}

/// One chunk's `(winner, reason)` per row, and the reasons its indexes point into.
type Answers = (Vec<(u32, u32)>, Vec<String>);

/// Runs the adapter on every row over half the cores and keeps its winner and reason as indexes
/// (provenance stays the inputs', which the registry already checks the adapter echoed); returns
/// the distinct reasons the rows point into.
fn resolve_rows(
    rows: &mut [Row],
    loose: &FileIndex,
    archives: &ArchiveIndex,
    op: &Op,
    settings: &BTreeMap<String, String>,
    game: &str,
    resolver: Option<&Resolver<'_>>,
) -> Result<Vec<String>> {
    let chunks = rows.chunks(16_384).collect::<Vec<_>>();
    let resolved = crate::conflicts::par_map(&chunks, |chunk| -> Result<Answers> {
        let mut reasons = std::collections::HashMap::<String, u32>::new();
        let mut answers = Vec::with_capacity(chunk.len());
        for row in *chunk {
            op.check()?;
            let entry = (row.loose != NONE).then(|| &loose.files[row.loose as usize]);
            let (path, held) = match row.member {
                NONE => (&entry.expect("a row has a loose or member side").path, &[][..]),
                member => {
                    let member = &archives.members[member as usize];
                    (entry.map_or(&member.path, |e| &e.path), &member.archives[..])
                }
            };
            let result = match resolver {
                Some(resolver) => resolver(path, entry, held, settings, game)?,
                None => resolve(path, entry, held, settings, game),
            };
            let winner = match &result.winner {
                None => NONE,
                Some(winner) => active_candidates(entry, held)
                    .position(|(kind, provider, archive)| {
                        kind == winner.kind && *provider == winner.provider && archive == winner.archive.as_ref()
                    })
                    .ok_or_else(|| Error::invalid("Archive adapter selected an inactive or unknown winner."))?
                    as u32,
            };
            let next = reasons.len() as u32;
            let reason = *reasons.entry(result.reason).or_insert(next);
            answers.push((winner, reason));
        }
        let mut distinct = vec![String::new(); reasons.len()];
        for (reason, id) in reasons {
            distinct[id as usize] = reason;
        }
        Ok((answers, distinct))
    });
    let mut reasons = Vec::new();
    let mut ids = std::collections::HashMap::<String, u32>::new();
    let mut rows = rows.iter_mut();
    for chunk in resolved {
        let (answers, distinct) = chunk?;
        let global = distinct
            .into_iter()
            .map(|reason| {
                *ids.entry(reason).or_insert_with_key(|reason| {
                    reasons.push(reason.clone());
                    reasons.len() as u32 - 1
                })
            })
            .collect::<Vec<_>>();
        for (winner, reason) in answers {
            let row = rows.next().expect("one answer per row");
            row.winner = winner;
            row.reason = global[reason as usize];
        }
    }
    Ok(reasons)
}

/// Replaces `resolve` in tests: `(path, loose entry, archives, INI settings, game)`.
pub type Resolver<'a> = dyn Fn(
        &str,
        Option<&FileEntry>,
        &[Arc<Archive>],
        &BTreeMap<String, String>,
        &str,
    ) -> Result<Entry>
    + Sync
    + 'a;

fn loose_candidate(provider: &Provider) -> Candidate {
    Candidate {
        kind: CandidateKind::Loose,
        provider: provider.clone(),
        archive: None,
    }
}

/// Predicts the winner of one path from its loose providers, archives and INI settings.
pub fn resolve(
    path: &str,
    loose: Option<&FileEntry>,
    archives: &[Arc<Archive>],
    settings: &BTreeMap<String, String>,
    game: &str,
) -> Entry {
    let active = archives.iter().filter(|a| a.candidate()).collect::<Vec<_>>();
    let loose_winner = loose.and_then(FileEntry::winner);
    let mut winner = None;
    let reason;
    if active.is_empty() {
        if let Some(provider) = loose_winner {
            winner = Some(loose_candidate(provider));
            reason = "Loose provider order; no active archive candidates";
        } else {
            reason = "No active providers";
        }
    } else if game != "fo4" {
        reason = "Combined precedence adapter is unavailable for this game";
    } else if let Some(provider) = loose_winner {
        if settings.get("binvalidateolderfiles").map(String::as_str) == Some("1")
            && settings.get("sresourcedatadirsfinal").map(String::as_str) == Some("")
        {
            winner = Some(loose_candidate(provider));
            reason = "FO4 loose override predicted from bInvalidateOlderFiles=1 and empty sResourceDataDirsFinal";
        } else {
            reason = "Loose/archive precedence is unresolved: profile does not explicitly enable unrestricted loose overrides";
        }
    } else {
        let mut nonstandard = false;
        let mut ranked = Vec::new();
        for archive in active {
            let name = fold(&archive.name);
            nonstandard |= archive.activation == "plugin candidate"
                && ![" - main.ba2", " - textures.ba2"]
                    .iter()
                    .any(|s| name.ends_with(s));
            ranked.push((archive.rank, archive));
        }
        ranked.sort_by_key(|v| v.0);
        let (last_rank, last) = ranked[ranked.len() - 1];
        if nonstandard || ranked[..ranked.len() - 1].iter().any(|v| v.0 == last_rank) {
            reason = "Archive attachment/order is unresolved: equal load ranks or nonstandard plugin archive names";
        } else {
            winner = Some(Candidate {
                kind: CandidateKind::Archive,
                provider: last.provider.clone(),
                archive: Some(last.clone()),
            });
            reason = "Archive winner predicted from INI list order, then active plugin order; engine attachment remains unverified";
        }
    }
    Entry {
        path: path.into(),
        loose: loose.cloned(),
        archives: archives.to_vec(),
        winner,
        reason: reason.into(),
    }
}

fn changed(provider: &Provider, message: &str) -> Result<()> {
    if source_stamp(Path::new(&provider.path))? != (provider.size, provider.modified) {
        return Err(Error::invalid(message));
    }
    Ok(())
}

/// Builds the combined index. `loose` reuses a finished loose index for both inventories.
pub fn build(
    scope: &Scope,
    profile_id: &str,
    op: &Op,
    reader: Option<&ArchiveReader<'_>>,
    resolver: Option<&Resolver<'_>>,
    loose: Option<Arc<FileIndex>>,
) -> Result<Index> {
    let archives = build_archives(scope, profile_id, op, reader, loose.as_deref())?;
    let loose = match loose {
        Some(loose) => loose,
        None => Arc::new(build_index(
            scope,
            profile_id,
            op,
            IndexOptions {
                build_tree: false,
                ..IndexOptions::default()
            },
        )?),
    };
    let snapshot = scope.snapshot(profile_id, false)?;
    let signature = rows_signature(&snapshot.rows);
    if archives.signature.0 != signature || loose.signature != signature {
        return Err(Error::invalid(
            "Profile changed between loose and archive inventories. Refresh combined Data.",
        ));
    }
    let effective = effective_ini(scope, &snapshot.profile, None)?;
    if effective != archives.effective_ini {
        return Err(Error::invalid(
            "Runtime INI settings changed between archive and loose inventories. Refresh combined Data.",
        ));
    }
    let settings = ini_settings(&effective)?;
    let domain = crate::nexus::game_domain(
        snapshot.profile.files["_modbox_game"].as_str().unwrap_or(""),
    );
    let game = domain_game(&domain).unwrap_or("");
    let mut rows = merged(&loose, &archives, op)?;
    let reasons = resolve_rows(&mut rows, &loose, &archives, op, &settings, game, resolver)?;
    let mut index = Index {
        profile_id: profile_id.into(),
        rows,
        reasons,
        loose,
        archives: Arc::new(archives),
        settings,
        issues: Vec::new(),
        tree: DataTree::new(Vec::new(), op.cancel)?,
    };
    index.tree = DataTree::filtered(
        (0..index.len()).map(|i| index.path(i)),
        |i| index.active_count(i) > 0,
        op.cancel,
    )?;
    let (loose, archives) = (&index.loose, &index.archives);
    let current = scope.snapshot(profile_id, false)?;
    if archives.signature != profile_signature(&current) {
        return Err(Error::invalid(
            "Profile changed during combined Data inspection. Refresh it.",
        ));
    }
    let names = effective
        .as_object()
        .map(|o| o.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    if effective != effective_ini(scope, &current.profile, Some(&names))? {
        return Err(Error::invalid(
            "Runtime INI settings changed during combined Data inspection.",
        ));
    }
    let quiet = Op {
        cancel: op.cancel,
        progress: &NoProgress,
        checkpoint: op.checkpoint,
    };
    let catalog = inventory(scope, profile_id, &quiet)?;
    let current_plugins: Vec<PluginSignature> = plugin_signature(&catalog);
    if current_plugins != archives.plugin_signature {
        return Err(Error::invalid(
            "Plugin providers or activation changed during combined Data inspection. Refresh it.",
        ));
    }
    // One metadata read per file (the walk already rejected links on these paths), in parallel.
    let loose_providers = loose.files.iter().flat_map(|l| &l.providers).collect::<Vec<_>>();
    let unchanged = crate::conflicts::par_map(&loose_providers, |provider| {
        op.check().is_err()
            || crate::package::quick_signature(Path::new(&provider.path))
                .is_ok_and(|(size, modified)| (size, modified as i64) == (provider.size, provider.modified))
    });
    op.check()?;
    if unchanged.contains(&false) {
        return Err(Error::invalid(
            "Loose source changed during combined Data inspection. Refresh it.",
        ));
    }
    for archive in &archives.archives {
        op.check()?;
        if archive.selected {
            changed(
                &archive.provider,
                "Archive source changed during combined Data inspection. Refresh it.",
            )?;
        }
    }
    op.check()?;
    let notice = "Combined winners are metadata predictions; no game has been launched.";
    let mut issues = Vec::new();
    let mut seen = BTreeSet::new();
    for issue in loose
        .issues
        .iter()
        .chain(&archives.issues)
        .map(String::as_str)
        .chain([notice])
    {
        if seen.insert(issue) {
            issues.push(issue.to_owned());
        }
    }
    index.issues = issues;
    Ok(index)
}
