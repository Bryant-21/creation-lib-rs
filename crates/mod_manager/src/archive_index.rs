use crate::conflicts::{FileIndex, IndexOptions, Provider, RowSignature, build_index, rows_signature};
use crate::encoding;
use crate::error::{Error, Result};
use crate::fs::{fingerprint, reject_links, relative_path};
use crate::installer_preview::{self, Preview, PreviewKind};
use crate::ini::{Ini, IniOptions};
use crate::library::{Profile, ProfileSnapshot};
use crate::library_runtime::Library;
use crate::op::{NoProgress, Op};
use crate::plugin_inventory::{Scope, inventory};
use crate::plugin_state::{Catalog, snapshot};
use crate::profile_state::effective_ini as profile_effective_ini;
use crate::text::{cmp_folded, fold};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const LISTED: [&str; 2] = ["listed", "plugin candidate"];
const MEMBER_LIMIT: usize = 4_000_000;
/// Error text of an archive too large to inventory; `build` skips such an archive instead of failing.
pub(crate) const OVERSIZED: &str = "Archive has too many members to inspect";
const COMBINED_LIMIT: usize = 8_000_000;
const CACHE_LIMIT: usize = 256 * 1024 * 1024;
const PREVIEW_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Archive {
    pub name: String,
    pub provider: Provider,
    pub selected: bool,
    pub activation: String,
    pub reason: String,
    pub rank: i64,
    pub members: Vec<String>,
    pub format: String,
}

impl Archive {
    /// `(mod id, path, priority)` of the provider.
    pub fn identity(&self) -> (&str, &str, i64) {
        (
            &self.provider.mod_id,
            &self.provider.path,
            self.provider.priority,
        )
    }

    /// Selected by the profile and attached by the INI list or a matching plugin.
    pub fn candidate(&self) -> bool {
        self.selected && LISTED.contains(&self.activation.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub path: String,
    pub archives: Vec<Arc<Archive>>,
}

impl Member {
    pub fn candidates(&self) -> Vec<&Arc<Archive>> {
        self.archives.iter().filter(|a| a.candidate()).collect()
    }
}

/// `(row signature, profile files JSON, instance configuration JSON)` of a profile snapshot.
pub type ProfileSignature = (Vec<RowSignature>, String, String);
/// `(folded name, path, enabled, priority, forced, fingerprint)` per plugin.
pub type PluginSignature = (String, String, bool, i64, bool, Option<(u64, i64)>);

#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveIndex {
    pub profile_id: String,
    pub archives: Vec<Arc<Archive>>,
    pub members: Vec<Member>,
    /// `members` indexes in folded-path order.
    pub(crate) by_fold: Vec<u32>,
    pub issues: Vec<String>,
    pub signature: ProfileSignature,
    pub effective_ini: Value,
    pub plugin_signature: Vec<PluginSignature>,
}

/// The next member of one archive in a k-way merge: ordered by folded name, then archive order.
struct Head<'a> {
    archives: &'a [Arc<Archive>],
    archive: usize,
    at: usize,
}

impl<'a> Head<'a> {
    fn name(&self) -> &'a str {
        &self.archives[self.archive].members[self.at]
    }
}

impl Ord for Head<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_folded(self.name(), other.name()).then(self.archive.cmp(&other.archive))
    }
}

impl PartialOrd for Head<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Head<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Head<'_> {}

pub fn plugin_signature(catalog: &Catalog) -> Vec<PluginSignature> {
    catalog
        .plugins
        .iter()
        .map(|p| {
            (
                fold(&p.name),
                p.path.clone(),
                p.enabled,
                p.priority,
                p.forced,
                p.fingerprint,
            )
        })
        .collect()
}

/// `(size, mtime_ns)` of an ordinary archive file.
pub fn source_stamp(path: &Path) -> Result<(u64, i64)> {
    reject_links(path)?;
    if !path.is_file() {
        return Err(Error::invalid(
            "Archive provider is missing or is not an ordinary file.",
        ));
    }
    let print = fingerprint(path)?;
    Ok((print.size, print.mtime_ns as i64))
}

/// An archive's format and its validated member names, sorted by folded name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Listing {
    pub format: String,
    pub files: Vec<String>,
}

impl Listing {
    fn to_json(&self) -> Value {
        json!({"format": self.format, "file_count": self.files.len(), "files": self.files})
    }

    /// The JSON-quoted format, then one line per name: validated names never hold a newline.
    fn encode(&self) -> String {
        let mut text = serde_json::to_string(&self.format).expect("a string serializes");
        for name in &self.files {
            text.push('\n');
            text.push_str(name);
        }
        text
    }

    fn decode(text: &str) -> Option<Self> {
        let mut lines = text.split('\n');
        let format = serde_json::from_str(lines.next()?).ok()?;
        Some(Self { format, files: lines.map(str::to_owned).collect() })
    }
}

fn normalized(format: String, files: Vec<String>) -> Result<Listing> {
    let mut keyed = files
        .iter()
        .map(|name| relative_path(name, false).map(|safe| (fold(&safe), safe)))
        .collect::<Result<Vec<_>>>()?;
    keyed.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    if keyed.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(Error::invalid(
            "Archive has ambiguous duplicate Windows member paths.",
        ));
    }
    Ok(Listing { format, files: keyed.into_iter().map(|(_, safe)| safe).collect() })
}

fn listing_of(data: &Value) -> Result<Listing> {
    let files = data["files"]
        .as_array()
        .filter(|v| v.len() <= MEMBER_LIMIT && data["file_count"].as_u64() == Some(v.len() as u64))
        .ok_or_else(|| {
            Error::invalid(
                "Unsupported or oversized archive metadata; expected at most 4,000,000 named members.",
            )
        })?;
    let names = files
        .iter()
        .map(|name| {
            name.as_str()
                .map(str::to_owned)
                .ok_or_else(|| Error::invalid("Archive member names must be strings."))
        })
        .collect::<Result<Vec<_>>>()?;
    let format = match data.get("format") {
        Some(Value::String(v)) => v.clone(),
        Some(v) => v.to_string(),
        None => "Unknown".into(),
    };
    normalized(format, names)
}

/// Checks an `archive list` report and normalizes it to `{format, file_count, files}`.
pub fn validate(data: &Value) -> Result<Value> {
    Ok(listing_of(data)?.to_json())
}

/// Replaces the modkit CLI archive lister: `(archive path, op)`.
pub type ArchiveReader<'a> = dyn Fn(&Path, &Op) -> Result<Value> + Sync + 'a;

/// One parse of the header and name table; the member count is checked from the header first.
fn list_archive(path: &Path, op: &Op) -> Result<Listing> {
    op.check()?;
    let unreadable = |e: String| Error::invalid(format!("Archive could not be inspected: {e}"));
    let count = bsarchive_native::archive_api::archive_entry_count(path).map_err(unreadable)?;
    if count > MEMBER_LIMIT {
        return Err(Error::invalid(format!("{OVERSIZED} ({count} members)")));
    }
    let archive = bsarchive_native::archive_api::ArchiveReader::open(path).map_err(unreadable)?;
    op.check()?;
    normalized(archive.format().into(), archive.list_files())
}

pub struct CachedArchives<'a> {
    pub library: &'a Library,
    pub reader: Option<&'a ArchiveReader<'a>>,
}

impl CachedArchives<'_> {
    /// The inventory as `{format, file_count, files}`.
    pub fn read(&self, path: &Path, op: &Op) -> Result<Value> {
        Ok(self.listing(path, op)?.to_json())
    }

    pub fn listing(&self, path: &Path, op: &Op) -> Result<Listing> {
        let before = source_stamp(path)?;
        let canonical = fold(&std::path::absolute(path)?.to_string_lossy());
        let record = self.library.db(|db| {
            Ok(db
                .conn()
                .query_row(
                    "SELECT metadata FROM archive_metadata WHERE path=? AND size=? AND modified=?",
                    params![canonical, before.0 as i64, before.1],
                    |r| r.get::<_, String>(0),
                )
                .optional()?)
        })?;
        op.check()?;
        if let Some(listing) = record.as_deref().and_then(Listing::decode) {
            if source_stamp(path)? != before {
                return Err(Error::invalid(
                    "Archive changed while reading its cached inventory.",
                ));
            }
            return Ok(listing);
        }
        let listing = match self.reader {
            Some(reader) => listing_of(&reader(path, op)?)?,
            None => list_archive(path, op)?,
        };
        op.check()?;
        if source_stamp(path)? != before {
            return Err(Error::invalid(
                "Archive changed during inspection; no inventory was cached.",
            ));
        }
        let encoded = listing.encode();
        if encoded.len() > CACHE_LIMIT {
            return Err(Error::invalid(
                "Archive metadata exceeds its 256 MiB cache limit.",
            ));
        }
        self.library.db(|db| {
            db.transaction(|tx| {
                op.check()?;
                tx.execute(
                    "INSERT INTO archive_metadata VALUES (?,?,?,?) ON CONFLICT(path) DO UPDATE SET size=excluded.size,modified=excluded.modified,metadata=excluded.metadata",
                    params![canonical, before.0 as i64, before.1, encoded],
                )?;
                op.check()
            })
        })?;
        Ok(listing)
    }
}

/// The `[Archive]` settings of the profile's Fallout4.ini / Fallout4Custom.ini, keys folded.
pub fn ini_settings(files: &Value) -> Result<BTreeMap<String, String>> {
    let mut settings = BTreeMap::new();
    for filename in ["fallout4.ini", "fallout4custom.ini"] {
        let ini = Ini::parse(&snapshot(files, filename), IniOptions::read_file(false)).map_err(
            |e| {
                Error::invalid(format!(
                    "Cannot inspect archive activation from {filename}: {e}"
                ))
            },
        )?;
        if let Some(section) = ini.sections().find(|s| fold(s) == "archive") {
            for (key, value) in ini.items(section).unwrap_or_default() {
                settings.insert(fold(&key), value.trim().into());
            }
        }
    }
    Ok(settings)
}

pub fn ini_archives(files: &Value) -> Result<Vec<String>> {
    archive_names(&ini_settings(files)?)
}

fn archive_names(settings: &BTreeMap<String, String>) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for key in ["sresourcearchivelist", "sresourcearchivelist2"] {
        for name in settings.get(key).map(String::as_str).unwrap_or("").split(',') {
            if !name.trim().is_empty() {
                names.push(relative_path(name.trim(), false)?);
            }
        }
    }
    Ok(names)
}

pub fn profile_signature(snapshot: &ProfileSnapshot) -> ProfileSignature {
    (
        rows_signature(&snapshot.rows),
        encoding::encode(&snapshot.profile.files, true, true),
        encoding::encode(&snapshot.configuration, true, true),
    )
}

/// The INIs the runtime will read, by file name; `names` defaults to the Fallout 4 pair.
pub fn effective_ini(
    scope: &Scope,
    profile: &Profile,
    names: Option<&[String]>,
) -> Result<Value> {
    let keys = match names {
        Some(names) => names.to_vec(),
        None => profile
            .files
            .as_object()
            .into_iter()
            .flat_map(|files| files.keys())
            .filter(|n| ["fallout4.ini", "fallout4custom.ini"].contains(&fold(n).as_str()))
            .cloned()
            .collect(),
    };
    let root = scope.root();
    let target = scope.target_id();
    let mut files = json!({});
    for name in keys {
        files[&name] = json!(profile_effective_ini(
            &root,
            &profile.id,
            &target,
            &name,
            &profile.files
        )?);
    }
    Ok(files)
}

fn container(name: &str) -> bool {
    let name = fold(name);
    name.ends_with(".ba2") || name.ends_with(".bsa")
}

fn shallow(
    root: &Path,
    id: &str,
    label: &str,
    priority: i64,
    op: &Op,
    message: &str,
) -> Result<Vec<(String, Provider)>> {
    let mut result = Vec::new();
    for (count, entry) in std::fs::read_dir(root)?.enumerate() {
        op.check()?;
        if count >= 100_000 {
            return Err(Error::invalid(message));
        }
        let path = entry?.path();
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if container(&name) {
            let (size, modified) = source_stamp(&path)?;
            result.push((
                name,
                Provider {
                    mod_id: id.into(),
                    name: label.into(),
                    priority,
                    enabled: true,
                    hidden: false,
                    path: path.to_string_lossy().into_owned(),
                    size,
                    modified,
                },
            ));
        }
    }
    Ok(result)
}

fn unchanged(provider: &Provider) -> Result<bool> {
    Ok(source_stamp(Path::new(&provider.path))? == (provider.size, provider.modified))
}

/// Inventories every container the profile can see. `loose` reuses a finished loose index.
pub fn build(
    scope: &Scope,
    profile_id: &str,
    op: &Op,
    reader: Option<&ArchiveReader<'_>>,
    loose: Option<&FileIndex>,
) -> Result<ArchiveIndex> {
    let snapshot = scope.snapshot(profile_id, false)?;
    let profile = &snapshot.profile;
    let signature = profile_signature(&snapshot);
    let root = crate::executables::launch_local_path(
        snapshot.configuration["game"]["gamepath"]
            .as_str()
            .unwrap_or(""),
        "Game installation",
        true,
    )?;
    let data = root.join("Data");
    reject_links(&data)?;
    if !data.is_dir() {
        return Err(Error::invalid(
            "The configured game installation has no Data directory.",
        ));
    }
    let quiet = Op {
        cancel: op.cancel,
        progress: &NoProgress,
        checkpoint: op.checkpoint,
    };
    let catalog = inventory(scope, profile_id, &quiet)?;
    let mut containers = shallow(
        &data,
        "game",
        "Game Data",
        -1,
        op,
        "Game Data root exceeds the shallow inventory limit.",
    )?;
    let built;
    let loose = match loose {
        Some(loose) => loose,
        None => {
            built = build_index(
                scope,
                profile_id,
                op,
                IndexOptions {
                    include_context: false,
                    build_tree: false,
                    ..IndexOptions::default()
                },
            )?;
            &built
        }
    };
    for entry in &loose.files {
        if !entry.path.contains('/') && container(&entry.path) {
            for provider in &entry.providers {
                if !["game", "overwrite"].contains(&provider.mod_id.as_str()) {
                    containers.push((entry.path.clone(), provider.clone()));
                }
            }
        }
    }
    let overwrite = scope
        .root()
        .join("runtime")
        .join("profiles")
        .join(profile_id)
        .join("overwrite");
    reject_links(&overwrite)?;
    if overwrite.is_dir() {
        containers.extend(shallow(
            &overwrite,
            "overwrite",
            "Owned overwrite",
            snapshot.rows.len() as i64 + 1,
            op,
            "Owned overwrite root exceeds its inventory limit.",
        )?);
    }
    let mut ordered = containers;
    ordered.sort_by(|a, b| {
        (a.1.priority, &a.1.mod_id).cmp(&(b.1.priority, &b.1.mod_id))
    });
    let mut identities = BTreeSet::new();
    let mut selected = BTreeMap::new();
    for (name, provider) in &ordered {
        if !identities.insert((provider.mod_id.clone(), fold(name))) {
            return Err(Error::invalid(
                "Archive container names are ambiguous ignoring case within a provider.",
            ));
        }
        if provider.enabled && !provider.hidden {
            selected.insert(fold(name), provider.clone());
        }
    }
    let effective = effective_ini(scope, profile, None)?;
    let game = catalog.game.as_str();
    let listed = if game == "fo4" {
        ini_archives(&effective)?
    } else {
        Vec::new()
    };
    let ranks = listed
        .iter()
        .enumerate()
        .map(|(i, n)| (fold(n), i as i64))
        .collect::<BTreeMap<_, _>>();
    let active = catalog
        .plugins
        .iter()
        .filter(|p| p.enabled)
        .map(|p| {
            (
                fold(&Path::new(&p.name).file_stem().unwrap_or_default().to_string_lossy()),
                p.priority,
            )
        })
        .collect::<Vec<_>>();
    let cache = CachedArchives {
        library: scope.library,
        reader,
    };
    let mut issues = loose.issues.clone();
    issues.push("Member order is a profile load-plan preview. Actual engine attachment/precedence and non-FO4 adapters remain unverified.".into());
    ordered.sort_by(|a, b| {
        (fold(&a.0), a.1.priority, &a.1.mod_id).cmp(&(fold(&b.0), b.1.priority, &b.1.mod_id))
    });
    let read = std::sync::atomic::AtomicUsize::new(0);
    // Largest first, so the slowest name tables start before the small ones fill the workers.
    let mut by_size = (0..ordered.len()).collect::<Vec<_>>();
    by_size.sort_by_key(|&i| Reverse(ordered[i].1.size));
    let mut listings = (0..ordered.len()).map(|_| None).collect::<Vec<_>>();
    let read_listings = crate::conflicts::par_map(&by_size, |&i| {
        let (name, provider) = &ordered[i];
        if selected.get(&fold(name)) != Some(provider) || op.check().is_err() {
            return None;
        }
        let index = read.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        op.report(
            Some(index as f64 / ordered.len().max(1) as f64),
            &format!("Inspecting archive {name}"),
        );
        Some(cache.listing(Path::new(&provider.path), op))
    });
    for (i, listing) in by_size.into_iter().zip(read_listings) {
        listings[i] = listing;
    }
    let mut archives = Vec::<Arc<Archive>>::new();
    for ((name, provider), listing) in ordered.iter().zip(listings) {
        op.check()?;
        let chosen = selected.get(&fold(name)) == Some(provider);
        let (mut activation, mut reason, mut rank) = (
            "inactive",
            "Mod disabled, hidden, or container overridden",
            -1i64,
        );
        if chosen {
            if game != "fo4" {
                activation = "unknown";
                reason = "This game's archive activation adapter has not been validated";
            } else if let Some(position) = ranks.get(&fold(name)) {
                activation = "listed";
                reason = "Listed by local profile Archive INI settings";
                rank = *position;
            } else {
                let stem = fold(&Path::new(name).file_stem().unwrap_or_default().to_string_lossy());
                if let Some((_, order)) = active
                    .iter()
                    .rev()
                    .find(|(plugin, _)| stem == *plugin || stem.starts_with(&format!("{plugin} - ")))
                {
                    activation = "plugin candidate";
                    reason = "Name matches active plugin; engine attachment needs validation";
                    rank = listed.len() as i64 + order;
                } else {
                    activation = "unlisted";
                    reason = "Not listed by this profile and no matching active plugin";
                }
            }
        }
        let listing = match listing {
            None if chosen => return Err(Error::cancelled()),
            None => Listing::default(),
            Some(Err(Error::Invalid(message))) if message.starts_with(OVERSIZED) => {
                issues.push(format!("{name}: {message}; its members are not in the Data inventory."));
                Listing::default()
            }
            Some(other) => other?,
        };
        if chosen && !unchanged(provider)? {
            return Err(Error::invalid(
                "Archive source changed after its container inventory. Refresh archives.",
            ));
        }
        archives.push(Arc::new(Archive {
            name: name.clone(),
            provider: provider.clone(),
            selected: chosen,
            activation: activation.into(),
            reason: reason.into(),
            rank,
            members: listing.files,
            format: listing.format,
        }));
    }
    // Every listing is in folded order, so one k-way merge yields member paths in folded order with
    // each path's archives in archive order; the first archive names the path.
    let mut heads = archives
        .iter()
        .enumerate()
        .filter(|(_, a)| !a.members.is_empty())
        .map(|(position, _)| Reverse(Head { archives: &archives, archive: position, at: 0 }))
        .collect::<BinaryHeap<_>>();
    let mut paths = Vec::<&str>::new();
    let mut starts = Vec::<u32>::new();
    let mut grouped = Vec::<u32>::new();
    while let Some(Reverse(mut head)) = heads.pop() {
        let name = head.name();
        if paths.last().is_none_or(|last| cmp_folded(last, name).is_ne()) {
            if paths.len() >= COMBINED_LIMIT {
                return Err(Error::invalid(
                    "Combined archive inventory exceeds 8,000,000 member paths.",
                ));
            }
            if paths.len().is_multiple_of(65_536) {
                op.check()?;
            }
            starts.push(grouped.len() as u32);
            paths.push(name);
        }
        grouped.push(head.archive as u32);
        head.at += 1;
        if head.at < archives[head.archive].members.len() {
            heads.push(Reverse(head));
        }
    }
    starts.push(grouped.len() as u32);
    op.check()?;
    let current = scope.snapshot(profile_id, false)?;
    if signature != profile_signature(&current) {
        return Err(Error::invalid(
            "Profile changed while inspecting archives; refresh its inventory.",
        ));
    }
    for archive in &archives {
        op.check()?;
        if archive.selected && !unchanged(&archive.provider)? {
            return Err(Error::invalid(
                "Archive source changed during member inspection. Refresh archives.",
            ));
        }
    }
    let names = effective
        .as_object()
        .map(|o| o.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    if effective != effective_ini(scope, &current.profile, Some(&names))? {
        return Err(Error::invalid(
            "Runtime INI settings changed during archive inspection. Refresh archives.",
        ));
    }
    let keys = archives.iter().map(|a| (a.rank, fold(&a.name))).collect::<Vec<_>>();
    let mut order = (0..paths.len() as u32).collect::<Vec<_>>();
    order.sort_unstable_by(|&a, &b| paths[a as usize].cmp(paths[b as usize]));
    let mut by_fold = vec![0u32; paths.len()];
    let members = order
        .into_iter()
        .enumerate()
        .map(|(position, slot)| {
            let slot = slot as usize;
            by_fold[slot] = position as u32;
            let held = &mut grouped[starts[slot] as usize..starts[slot + 1] as usize];
            held.sort_by(|&a, &b| keys[a as usize].cmp(&keys[b as usize]));
            Member {
                path: paths[slot].to_owned(),
                archives: held.iter().map(|&a| archives[a as usize].clone()).collect(),
            }
        })
        .collect();
    drop(paths);
    Ok(ArchiveIndex {
        profile_id: profile_id.into(),
        archives,
        members,
        by_fold,
        issues,
        signature,
        effective_ini: effective,
        plugin_signature: plugin_signature(&catalog),
    })
}

/// A bounded preview of one archive member (at most 8 MiB read).
pub fn preview(archive: &Archive, member: &str, op: &Op) -> Result<Preview> {
    let member = relative_path(member, false)?;
    let path = PathBuf::from(&archive.provider.path);
    let expected = (archive.provider.size, archive.provider.modified);
    if source_stamp(&path)? != expected {
        return Err(Error::invalid(
            "Archive provider changed; refresh its inventory before previewing.",
        ));
    }
    op.check()?;
    let data = bsarchive_native::archive_api::extract_one_bounded(&path, &member, PREVIEW_LIMIT)
        .map_err(|e| Error::invalid(format!("Cannot preview archive member: {e}")))?;
    op.check()?;
    if source_stamp(&path)? != expected {
        return Err(Error::invalid(
            "Archive changed during preview; refresh its inventory.",
        ));
    }
    let extension = Path::new(&member)
        .extension()
        .and_then(|v| v.to_str())
        .map(fold)
        .unwrap_or_default();
    if ["png", "jpg", "jpeg", "bmp", "gif", "webp", "dds"].contains(&extension.as_str()) {
        Ok(Preview {
            source: member,
            bytes: data.len(),
            kind: PreviewKind::Image,
            text: String::new(),
            pixels: Some(installer_preview::decode_image(&data)?),
            truncated: false,
        })
    } else {
        Ok(installer_preview::preview_text(
            &member,
            data.len(),
            &data[..data.len().min(65536)],
        ))
    }
}
