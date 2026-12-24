//! Matching F4SE for a launch target: the bounded release catalog, folder inspection, private
//! staging of the official package, readiness checks and static plugin compatibility findings.

use crate::encoding::digest;
use crate::error::{Error, Result};
use crate::executables::file_signature;
use crate::f4se_root_setup;
use crate::fs::{FileTree, reject_links};
use crate::keys::transaction_key;
use crate::library_runtime::Library;
use crate::library_view::TargetState;
use crate::nexus::{NxmLink, parse_nxm};
use crate::op::Op;
use crate::package::{Limits, Package};
use crate::payload::NexusSource;
use crate::pe_metadata::{pe_exported_data, pe_file_version, pe_machine, pe_packed_runtime};
use crate::target_review::same_path;
use crate::target_settings::{Target, targets};
use crate::text::{field as text, fold};
use md5::Md5;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const SITE: &str = "https://f4se.silverlock.org/";
const MIB: u64 = 1024 * 1024;
const TRANSFER_LIMIT: u64 = 64 * MIB;
pub const LIMITS: Limits = Limits {
    files: 4000,
    total_bytes: 64 * MIB,
    file_bytes: 16 * MIB,
    ratio: 2000,
};
const NEXUS_MOD: u64 = 42147;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Release {
    pub version: &'static str,
    pub url: Option<&'static str>,
    pub file_id: Option<u64>,
    pub steam_loader: bool,
}

impl Release {
    fn json(&self) -> Value {
        let mut value = json!({"version": self.version, "steam_loader": self.steam_loader});
        if let Some(url) = self.url {
            value["url"] = url.into();
        }
        if let Some(file_id) = self.file_id {
            value["file_id"] = file_id.into();
        }
        value
    }

    fn parts(&self) -> Vec<u32> {
        self.version
            .split('.')
            .filter_map(|part| part.parse().ok())
            .collect()
    }
}

/// The release for a game build; no nearest-version fallback.
pub fn release(build: &[u32]) -> Option<Release> {
    let (url, file_id, version, steam_loader) = match build.get(..3)? {
        [1, 10, 163] => (
            Some("https://f4se.silverlock.org/beta/f4se_0_06_23.7z"),
            None,
            "0.6.23",
            true,
        ),
        [1, 10, 984] => (None, Some(316287), "0.7.2", false),
        [1, 11, 240] => (None, Some(407709), "0.7.9", false),
        _ => return None,
    };
    Some(Release {
        version,
        url,
        file_id,
        steam_loader,
    })
}

pub fn runtime_name(build: &[u32]) -> String {
    let parts: Vec<String> = build.iter().take(3).map(u32::to_string).collect();
    format!("f4se_{}.dll", parts.join("_"))
}

/// `build` as stored in a target record (`[major, minor, build, revision]`).
fn build_of(value: &Value) -> Result<Vec<u32>> {
    value
        .as_array()
        .ok_or_else(|| Error::invalid("Invalid F4SE build."))?
        .iter()
        .map(|part| {
            part.as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| Error::invalid("Invalid F4SE build."))
        })
        .collect()
}

fn required(build: &[u32], release: &Release) -> BTreeSet<String> {
    let mut names = BTreeSet::from(["f4se_loader.exe".to_owned(), runtime_name(build)]);
    if release.steam_loader {
        names.insert("f4se_steam_loader.dll".into());
    }
    names
}

fn machine(path: &Path) -> Result<u16> {
    pe_machine(path)
}

fn version(path: &Path) -> Result<Option<Vec<u32>>> {
    Ok(pe_file_version(path)?.map(|(a, b, c, d)| vec![a, b, c, d]))
}

pub(crate) fn stamp(path: &Path) -> Result<Value> {
    let (device, index, size, mtime) = file_signature(path)?;
    Ok(json!([device, index, size, mtime]))
}

fn packed(build: &[u32]) -> Result<u32> {
    pe_packed_runtime(&build.iter().map(|v| i64::from(*v)).collect::<Vec<_>>())
}

fn core_matches(path: &Path, build: &[u32]) -> Result<bool> {
    let Some(raw) = pe_exported_data(path, "F4SECore_Version", 8)?.filter(|v| !v.is_empty())
    else {
        return Ok(true);
    };
    Ok(raw.len() == 8
        && u32::from_le_bytes(raw[..4].try_into().unwrap()) == 1
        && u32::from_le_bytes(raw[4..8].try_into().unwrap()) == packed(build)?)
}

fn release_matches_loader(path: &Path, release: &Release) -> Result<bool> {
    Ok(version(path)?.is_some_and(|v| v.get(..3) == Some(release.parts().as_slice())))
}

fn check_installed(
    game: &Path,
    build: &[u32],
    release: &Release,
    names: &BTreeSet<String>,
    scripts: &Path,
) -> Result<()> {
    for name in names {
        if machine(&game.join(name))? != 0x8664 {
            return Err(Error::invalid("Existing F4SE contains a non-x64 component."));
        }
    }
    if !release_matches_loader(&game.join("f4se_loader.exe"), release)? {
        return Err(Error::invalid(
            "Existing F4SE loader version is unknown or does not match the selected build; it is preserved.",
        ));
    }
    if !core_matches(&game.join(runtime_name(build)), build)? {
        return Err(Error::invalid(
            "Existing F4SE core metadata does not match this runtime.",
        ));
    }
    if !scripts.is_dir() || !scripts.join("F4SE.pex").is_file() {
        return Err(Error::invalid(
            "Existing F4SE script coverage is unavailable; prepare the official package privately.",
        ));
    }
    reject_links(&scripts.join("F4SE.pex"))
}

/// What the game folder holds: `unknown`, `unsupported`, `missing`, `mismatch` or `ready`.
pub fn inspect_folder(game: &Path, op: &Op) -> Result<Value> {
    op.check()?;
    let exe = game.join("Fallout4.exe");
    let game_version = version(&exe)?;
    let mut result = json!({"build":game_version.clone().unwrap_or_default(),"state":"missing","managed":false,"reason":"Matching F4SE has not been prepared.","game_signature":stamp(&exe)?});
    let Some(build) = game_version else {
        result["state"] = json!("unknown");
        result["reason"] = json!(
            "Fallout4.exe has no readable fixed version resource; automatic matching is blocked."
        );
        return Ok(result);
    };
    let Some(release) = release(&build) else {
        result["state"] = json!("unsupported");
        result["reason"] = json!(
            "This build has no verified F4SE entry in our bounded catalog. Check the official site; no nearest-version fallback is used."
        );
        return Ok(result);
    };
    result
        .as_object_mut()
        .unwrap()
        .extend(release.json().as_object().unwrap().clone());
    let mut storefront = false;
    for (index, entry) in std::fs::read_dir(game)?.enumerate() {
        if index >= 10000 {
            return Err(Error::invalid(
                "Game-root inventory exceeds its 10,000-entry limit.",
            ));
        }
        let name = fold(&entry?.file_name().to_string_lossy());
        if (name.starts_with("goggame-") && name.ends_with(".info"))
            || matches!(name.as_str(), "microsoftgame.config" | ".egstore")
        {
            storefront = true;
        }
    }
    if storefront {
        result["state"] = json!("unsupported");
        result["reason"] = json!(
            "The native launch adapter currently supports Steam FO4 only; detected GOG/Store/Epic metadata needs another runtime adapter."
        );
        return Ok(result);
    }
    let names = required(&build, &release);
    let scripts = game.join("Data").join("Scripts");
    for name in &names {
        reject_links(&game.join(name))?;
    }
    reject_links(&scripts)?;
    if names.iter().any(|name| !game.join(name).is_file()) {
        return Ok(result);
    }
    match check_installed(game, &build, &release, &names, &scripts) {
        Ok(()) => {}
        Err(Error::Invalid(reason)) => {
            result["state"] = json!("mismatch");
            result["reason"] = json!(reason);
            return Ok(result);
        }
        Err(other) => return Err(other),
    }
    let mut order = vec!["f4se_loader.exe".to_owned(), runtime_name(&build)];
    if release.steam_loader {
        order.push("f4se_steam_loader.dll".into());
    }
    let mut root_files = Vec::new();
    for name in order {
        let path = game.join(&name);
        root_files.push(json!([name, path.to_string_lossy(), stamp(&path)?]));
    }
    result["state"] = json!("ready");
    result["reason"] =
        json!("Existing matching F4SE metadata found; custom files are retained in place.");
    result["root_files"] = json!(root_files);
    result["data"] = json!("");
    Ok(result)
}

/// Accepts only https URLs on the official F4SE host.
pub fn official(raw: &str) -> Result<()> {
    let refusal = || Error::invalid("F4SE download left the official HTTPS host.");
    let url = url::Url::parse(raw).map_err(|_| refusal())?;
    if url.scheme() != "https"
        || url.host_str() != Some("f4se.silverlock.org")
        || !matches!(url.port(), None | Some(443))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(refusal());
    }
    Ok(())
}

pub struct Response {
    pub final_url: String,
    pub content_length: String,
    pub body: Box<dyn Read>,
}

/// Opens a download URL; injectable so tests never open a browser.
pub trait Opener {
    fn open(&self, url: &str) -> std::io::Result<Response>;
}

/// The default transport: HTTPS with every redirect hop restricted to the official host.
pub struct HttpOpener;

impl Opener for HttpOpener {
    fn open(&self, url: &str) -> std::io::Result<Response> {
        let other = |error: reqwest::Error| std::io::Error::other(error.to_string());
        let policy = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("too many redirects");
            }
            match official(attempt.url().as_str()) {
                Ok(()) => attempt.follow(),
                Err(error) => attempt.error(error.to_string()),
            }
        });
        let response = reqwest::blocking::Client::builder()
            .redirect(policy)
            .user_agent("ModBox21/1.0")
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(600))
            .build()
            .map_err(other)?
            .get(url)
            .send()
            .and_then(|response| response.error_for_status())
            .map_err(other)?;
        Ok(Response {
            final_url: response.url().to_string(),
            content_length: response
                .headers()
                .get("Content-Length")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned(),
            body: Box::new(response),
        })
    }
}

pub type Validator<'a> = &'a dyn Fn(&str) -> Result<()>;

const ACQUISITION_FAILED: &str = "F4SE acquisition failed; check connectivity or choose a cached official archive. Existing files are preserved.";

/// Bounded transfer into a new file, checked against the content length and optional MD5.
pub fn download(
    url: &str,
    destination: &Path,
    op: &Op,
    opener: &dyn Opener,
    validator: Validator<'_>,
    md5: &str,
) -> Result<()> {
    validator(url)?;
    let transfer = |_: std::io::Error| Error::invalid(ACQUISITION_FAILED);
    let mut response = opener.open(url).map_err(transfer)?;
    let mut stream = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(transfer)?;
    validator(&response.final_url)?;
    let length = response.content_length.as_str();
    let total = if !length.is_empty() && length.bytes().all(|c| c.is_ascii_digit()) {
        length
            .parse::<u64>()
            .map_err(|_| Error::invalid("F4SE archive exceeds the 64 MiB transfer limit."))?
    } else {
        0
    };
    if total > TRANSFER_LIMIT {
        return Err(Error::invalid(
            "F4SE archive exceeds the 64 MiB transfer limit.",
        ));
    }
    let mut size = 0u64;
    let mut checksum = Md5::new();
    let mut chunk = vec![0u8; MIB as usize];
    loop {
        op.check()?;
        let read = response.body.read(&mut chunk).map_err(transfer)?;
        if read == 0 {
            break;
        }
        size += read as u64;
        if size > TRANSFER_LIMIT || (total != 0 && size > total) {
            return Err(Error::invalid("F4SE archive exceeded its transfer limit."));
        }
        stream.write_all(&chunk[..read]).map_err(transfer)?;
        checksum.update(&chunk[..read]);
        op.report(
            (total != 0).then(|| size as f64 / total as f64),
            "Preparing matching F4SE",
        );
    }
    if size == 0 || (total != 0 && size != total) {
        return Err(Error::invalid("F4SE transfer was incomplete."));
    }
    if !md5.is_empty()
        && (md5.len() != 32
            || !md5.bytes().all(|c| c.is_ascii_hexdigit())
            || format!("{:x}", checksum.finalize()) != md5.to_ascii_lowercase())
    {
        return Err(Error::invalid(
            "F4SE archive failed the publisher's Nexus checksum.",
        ));
    }
    Ok(())
}

/// Where the official package comes from. With nothing set, the catalog URL is downloaded.
#[derive(Default)]
pub struct Acquire<'a> {
    /// A cached official archive.
    pub archive: Option<&'a Path>,
    /// A transfer-scoped Nexus client; the caller forgets it afterwards.
    pub client: Option<&'a dyn NexusSource>,
    /// A browser link for free-account Nexus downloads.
    pub nxm: &'a str,
    pub opener: Option<&'a dyn Opener>,
}

fn acquire_archive(
    release: &Release,
    acquire: &Acquire<'_>,
    temporary: &Path,
    op: &Op,
) -> Result<PathBuf> {
    if let Some(archive) = acquire.archive {
        return Ok(archive.to_path_buf());
    }
    if let Some(url) = release.url {
        let archive = temporary.join("official.7z");
        let opener = acquire.opener.unwrap_or(&HttpOpener);
        download(url, &archive, op, opener, &official, "")?;
        return Ok(archive);
    }
    let Some(client) = acquire.client else {
        return Err(Error::invalid(
            "This official release is hosted on Nexus. Connect the session account or choose a cached official archive; free accounts need its browser download link.",
        ));
    };
    let id = release.file_id.unwrap_or(0);
    let link = if acquire.nxm.is_empty() {
        NxmLink {
            game: "fallout4".into(),
            mod_id: NEXUS_MOD,
            file_id: id,
            key: String::new(),
            expires: 0,
            user_id: 0,
        }
    } else {
        parse_nxm(acquire.nxm)?
    };
    if link.identity() != ("fallout4", NEXUS_MOD, id) {
        return Err(Error::invalid(
            "The browser link is not the exact official F4SE file for this build.",
        ));
    }
    let (metadata, url) = client.resolve(&link)?;
    let suffix = Path::new(&metadata.file_name)
        .extension()
        .map(|v| format!(".{}", v.to_string_lossy()))
        .unwrap_or_default();
    let archive = temporary.join(format!("official{suffix}"));
    let checksum = client.download(&url, &archive, &metadata.md5, op)?;
    let expected = metadata.md5.as_str();
    if archive.metadata()?.len() > TRANSFER_LIMIT {
        return Err(Error::invalid(
            "F4SE archive exceeds the 64 MiB transfer limit.",
        ));
    }
    if !expected.is_empty()
        && (expected.len() != 32
            || !expected.bytes().all(|c| c.is_ascii_hexdigit())
            || !checksum.eq_ignore_ascii_case(expected))
    {
        return Err(Error::invalid(
            "F4SE archive failed the publisher's Nexus checksum.",
        ));
    }
    Ok(archive)
}

fn extract_payload(
    archive: &Path,
    payload: &Path,
    build: &[u32],
    release: &Release,
    op: &Op,
) -> Result<()> {
    reject_links(archive)?;
    std::fs::create_dir(payload)?;
    let required = required(build, release);
    let package = Package::open(archive, op.cancel, &LIMITS, false)?;
    let names: Vec<String> = package.files().into_values().collect();
    let loaders: Vec<_> = names
        .iter()
        .filter(|name| {
            Path::new(name)
                .file_name()
                .is_some_and(|v| fold(&v.to_string_lossy()) == "f4se_loader.exe")
        })
        .collect();
    if loaders.len() != 1 {
        return Err(Error::invalid(
            "Official F4SE package must contain exactly one loader.",
        ));
    }
    let prefix = &loaders[0][..loaders[0].len() - "f4se_loader.exe".len()];
    let skipped = prefix.chars().count();
    let mut selected = BTreeMap::new();
    for name in &names {
        if !fold(name).starts_with(&fold(prefix)) {
            continue;
        }
        let relative: String = name.chars().skip(skipped).collect();
        let folded = fold(&relative);
        if required.contains(&folded)
            || (folded.starts_with("data/scripts/") && folded.ends_with(".pex"))
        {
            selected.insert(relative, name);
        }
    }
    let folded: BTreeSet<_> = selected.keys().map(|name| fold(name)).collect();
    if !required.is_subset(&folded) || !folded.contains("data/scripts/f4se.pex") {
        return Err(Error::invalid(
            "F4SE package lacks required matching runtime files or scripts.",
        ));
    }
    for (name, source) in selected {
        op.check()?;
        let destination = payload.join(name);
        std::fs::create_dir_all(destination.parent().unwrap())?;
        package.read(source, |reader| {
            let mut writer = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&destination)?;
            std::io::copy(reader, &mut writer)?;
            Ok(())
        })?;
    }
    for name in &required {
        if machine(&payload.join(name))? != 0x8664 {
            return Err(Error::invalid("F4SE package contains a non-x64 component."));
        }
    }
    if !release_matches_loader(&payload.join("f4se_loader.exe"), release)? {
        return Err(Error::invalid(
            "F4SE package loader version does not match this game's catalog entry.",
        ));
    }
    if !core_matches(&payload.join(runtime_name(build)), build)? {
        return Err(Error::invalid(
            "F4SE package core export selects a different game runtime.",
        ));
    }
    Ok(())
}

fn manifest(root: &Path, op: &Op) -> Result<BTreeMap<String, String>> {
    let mut result = BTreeMap::new();
    for item in FileTree::new(root)?.with_cancel(op.cancel) {
        let (name, path) = item?;
        result.insert(name, format!("{:x}", Sha256::digest(std::fs::read(path)?)));
    }
    Ok(result)
}

struct Staged {
    final_root: PathBuf,
    target: Target,
}

#[allow(clippy::too_many_arguments)]
fn stage(
    library: &Library,
    target: &Target,
    before_digest: &str,
    inspected: &Value,
    build: &[u32],
    release: &Release,
    acquire: &Acquire<'_>,
    staging: &Path,
    temporary: &Path,
    final_path: &mut Option<PathBuf>,
    op: &Op,
) -> Result<Staged> {
    let archive = acquire_archive(release, acquire, temporary, op)?;
    let payload = temporary.join("payload");
    extract_payload(&archive, &payload, build, release, op)?;
    let manifest = manifest(&payload, op)?;
    let final_root = staging.join(uuid::Uuid::new_v4().simple().to_string());
    *final_path = Some(final_root.clone());
    std::fs::rename(&payload, &final_root)?;
    let mut root_files = Vec::new();
    for name in required(build, release) {
        let path = final_root.join(&name);
        root_files.push(json!([name, path.to_string_lossy(), stamp(&path)?]));
    }
    let f4se = json!({"build":inspected["build"],"version":release.version,"state":"ready","managed":true,"game_signature":inspected["game_signature"],"data":final_root.join("Data").to_string_lossy(),"root_files":root_files,"manifest":manifest,"stage":final_root.to_string_lossy(),"reason":"Matching F4SE privately staged. Game-root files are virtual mappings; real boot and script/runtime behavior remain unverified."});
    let mut updated = target.clone();
    updated.binary = final_root
        .join("f4se_loader.exe")
        .to_string_lossy()
        .into_owned();
    updated.f4se = f4se;
    let game = PathBuf::from(&target.game_root);
    library.db(|db| {
        db.immediate(|tx| {
            let current = targets(tx)?.into_iter().find(|v| v.id == target.id);
            if current.map(|v| digest(&json!(v), false, false)).as_deref() != Some(before_digest) {
                return Err(Error::invalid("Launch target changed during F4SE preparation."));
            }
            op.hit("f4se_setup")?;
            op.check()?;
            reject_links(&game.join("Fallout4.exe"))?;
            if stamp(&game.join("Fallout4.exe"))? != inspected["game_signature"] {
                return Err(Error::invalid("Game executable changed during F4SE preparation."));
            }
            library.runtime_write_guard()?;
            tx.execute(
                "UPDATE launch_targets SET record=? WHERE id=?",
                rusqlite::params![json!(updated).to_string(), target.id],
            )?;
            Ok(())
        })
    })?;
    Ok(Staged {
        final_root,
        target: updated,
    })
}

/// Stages the official matching F4SE privately for the target and records it; the game folder
/// is not touched.
pub fn prepare(
    library: &Library,
    target_id: &str,
    acquire: &Acquire<'_>,
    op: &Op,
) -> Result<Target> {
    library.runtime_write_guard()?;
    let target = library
        .db(|db| targets(db.conn()))?
        .into_iter()
        .find(|v| v.id == target_id)
        .ok_or_else(|| Error::invalid("Select a configured launch target first."))?;
    if target.f4se["root_setup"]
        .as_str()
        .is_some_and(|s| !s.is_empty())
    {
        return Err(Error::invalid(
            "Restore this target's game-root setup before replacing its private runtime package.",
        ));
    }
    let before_digest = digest(&json!(target), false, false);
    let state = library.db(|db| TargetState::open(db.conn(), library, target_id))?;
    let game = PathBuf::from(&target.game_root);
    let lock = game.join(f4se_root_setup::LOCK);
    reject_links(&lock)?;
    if lock.exists() {
        return Err(Error::invalid(
            "Review retained game-root recovery before preparing another runtime.",
        ));
    }
    let inspected = inspect_folder(&game, op)?;
    let build = build_of(&inspected["build"])?;
    let release = release(&build);
    let Some(release) = release.filter(|_| {
        !matches!(text(&inspected, "state"), "unknown" | "unsupported")
    }) else {
        return Err(Error::invalid(text(&inspected, "reason")));
    };
    op.check()?;
    let staging = state.root.join("f4se");
    reject_links(&staging)?;
    if !staging.exists() {
        std::fs::create_dir(&staging)?;
    }
    for (index, entry) in std::fs::read_dir(&staging)?.enumerate() {
        reject_links(&entry?.path())?;
        if index >= 256 {
            return Err(Error::invalid(
                "Target F4SE retention exceeds 256 folders. Review retained stages before retrying; nothing was removed.",
            ));
        }
    }
    let temporary = staging.join(format!("pending-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&temporary)?;
    let mut final_path = None;
    let result = stage(
        library,
        &target,
        &before_digest,
        &inspected,
        &build,
        &release,
        acquire,
        &staging,
        &temporary,
        &mut final_path,
        op,
    );
    let published = result.as_ref().ok().map(|staged| staged.final_root.clone());
    for path in [Some(temporary), final_path.filter(|path| Some(path) != published.as_ref())]
        .into_iter()
        .flatten()
    {
        reject_links(&path)?;
        if path.starts_with(&staging) && path != staging && path.exists() {
            std::fs::remove_dir_all(&path)?;
        }
    }
    result.map(|staged| staged.target)
}

/// Readiness for a launch that does not need the target's own F4SE: an existing loader.
pub fn validate_launch(target: &Target, op: &Op, owner_root: Option<&Path>) -> Result<Value> {
    if target.managed() {
        return validate_ready(target, op, owner_root);
    }
    op.check()?;
    let game = PathBuf::from(&target.game_root);
    let binary = PathBuf::from(&target.binary);
    if text(&target.f4se, "state") == "missing"
        && fold(&binary.file_name().unwrap_or_default().to_string_lossy()) != "f4se_loader.exe"
    {
        return Err(Error::invalid(
            "This F4SE target has no loader. Select an existing F4SE loader or prepare F4SE first.",
        ));
    }
    if !same_path(
        &crate::executables::resolve(binary.parent().unwrap_or(Path::new("")))?,
        &crate::executables::resolve(&game)?,
    ) {
        return Err(Error::invalid(
            "The existing loader must belong to its selected game directory.",
        ));
    }
    reject_links(&game.join("Data"))?;
    if !game.join("Data").is_dir() {
        return Err(Error::invalid(
            "The selected game directory has no Data folder.",
        ));
    }
    for path in [&binary, &game.join("Fallout4.exe")] {
        reject_links(path)?;
        if machine(path)? != 0x8664 {
            return Err(Error::invalid(
                "The selected installation requires x64 game/loader executables.",
            ));
        }
    }
    let build = version(&game.join("Fallout4.exe"))?.unwrap_or_default();
    let loader_version = version(&binary)?.unwrap_or_default();
    Ok(json!({"managed":false,"state":"ready","build":build,
        "version":loader_version.iter().take(3).map(u32::to_string).collect::<Vec<_>>().join("."),
        "reason":"Using the selected existing executable; package catalog matching is not required."}))
}

/// Verifies a prepared (or detected) F4SE against the files on disk; returns its receipt.
pub fn validate_ready(target: &Target, op: &Op, owner_root: Option<&Path>) -> Result<Value> {
    let data = &target.f4se;
    let game = PathBuf::from(&target.game_root);
    if text(data, "state") != "ready" {
        return Err(Error::invalid(
            data.get("reason")
                .and_then(Value::as_str)
                .unwrap_or("Prepare matching F4SE before Run."),
        ));
    }
    if stamp(&game.join("Fallout4.exe"))? != data["game_signature"] {
        return Err(Error::invalid(
            "Target game build changed. Review the folder and prepare matching F4SE again.",
        ));
    }
    let build = build_of(&data["build"])?;
    let Some(release) = release(&build).filter(|r| data["version"] == r.version) else {
        return Err(Error::invalid(
            "Target F4SE receipt has no matching catalog identity.",
        ));
    };
    let names = required(&build, &release);
    let components = data["root_files"]
        .as_array()
        .ok_or_else(|| Error::invalid("Target F4SE receipt lacks its exact required components."))?;
    let present: BTreeSet<_> = components
        .iter()
        .map(|v| v[0].as_str().unwrap_or("").to_owned())
        .collect();
    if present != names || components.len() != names.len() {
        return Err(Error::invalid(
            "Target F4SE receipt lacks its exact required components.",
        ));
    }
    let managed = target.managed();
    let root_route = text(data, "route") == "game-root";
    let stage = if managed {
        PathBuf::from(text(data, "stage"))
    } else {
        game.clone()
    };
    let mut stage_components = stage.clone();
    if managed {
        transaction_key(stage.file_name().and_then(|v| v.to_str()).unwrap_or(""))?;
        if let Some(owner) = owner_root
            && !stage
                .parent()
                .is_some_and(|parent| same_path(parent, &owner.join("f4se")))
        {
            return Err(Error::invalid(
                "F4SE stage is outside this target's private storage.",
            ));
        }
        let loader = if root_route {
            game.join("f4se_loader.exe")
        } else {
            stage.join("f4se_loader.exe")
        };
        if text(data, "data") != stage.join("Data").to_string_lossy()
            || target.binary != loader.to_string_lossy()
        {
            return Err(Error::invalid(
                "F4SE script/launcher storage differs from its staged receipt.",
            ));
        }
        if root_route {
            let lock = game.join(f4se_root_setup::LOCK);
            reject_links(&lock)?;
            if lock.exists() {
                return Err(Error::invalid(
                    "Game-root setup/recovery is unfinished. Review root restore before Run.",
                ));
            }
            let Some(owner) = owner_root else {
                return Err(Error::invalid(
                    "Managed game-root validation requires its owned target context.",
                ));
            };
            let receipt = f4se_root_setup::read_owned(owner, &target.id, text(data, "root_setup"))?;
            if receipt.state != "complete"
                || digest(&json!(target), false, false)
                    != digest(
                        &receipt.after.as_ref().map_or(json!({}), |after| json!(after)),
                        false,
                        false,
                    )
            {
                return Err(Error::invalid(
                    "Managed root setup receipt differs; review recovery before Run.",
                ));
            }
            stage_components = game.clone();
        }
    }
    for item in components {
        op.check()?;
        let name = item[0].as_str().unwrap_or("");
        let source = PathBuf::from(item[1].as_str().unwrap_or(""));
        reject_links(&source)?;
        if !source
            .parent()
            .is_some_and(|parent| same_path(parent, &stage_components))
            || fold(&source.file_name().unwrap_or_default().to_string_lossy()) != fold(name)
            || stamp(&source)? != item[2]
            || machine(&source)? != 0x8664
        {
            return Err(Error::invalid(
                "Target F4SE components changed; prepare/review them again.",
            ));
        }
        if root_route {
            let checksum = format!("{:x}", Sha256::digest(std::fs::read(&source)?));
            let expected = data["manifest"]
                .as_object()
                .and_then(|v| v.iter().find(|(path, _)| fold(path) == fold(name)))
                .map(|(_, v)| v.as_str().unwrap_or(""));
            if expected != Some(&checksum) {
                return Err(Error::invalid(
                    "Managed game-root component bytes differ from their private package receipt.",
                ));
            }
        }
    }
    if managed {
        let mut actual = BTreeMap::new();
        for item in FileTree::new(&stage)?
            .with_cancel(op.cancel)
            .collect_directories(4000)
        {
            let (name, path) = item?;
            if actual.len() >= 4000 || std::fs::metadata(&path)?.len() > 16 * MIB {
                return Err(Error::invalid(
                    "Managed F4SE payload exceeds its bounded receipt limits.",
                ));
            }
            actual.insert(name, format!("{:x}", Sha256::digest(std::fs::read(path)?)));
        }
        if json!(actual) != data["manifest"] {
            return Err(Error::invalid(
                "Managed F4SE payload changed after preparation.",
            ));
        }
    }
    Ok(data.clone())
}

/// Static compatibility findings for the native plugin DLLs of a profile; loading is unverified.
pub fn plugin_findings(
    files: &[(String, PathBuf)],
    build: &[u32],
    f4se_version: &str,
    op: &Op,
) -> Result<Vec<String>> {
    checked_plugins(files, build, f4se_version, false, op)
}

/// `plugin_findings` that reports an incompatible plugin as a "Warning:" finding instead of failing.
pub fn plugin_warnings(
    files: &[(String, PathBuf)],
    build: &[u32],
    f4se_version: &str,
    op: &Op,
) -> Result<Vec<String>> {
    checked_plugins(files, build, f4se_version, true, op)
}

fn checked_plugins(
    files: &[(String, PathBuf)],
    build: &[u32],
    f4se_version: &str,
    lenient: bool,
    op: &Op,
) -> Result<Vec<String>> {
    let available: BTreeSet<_> = files.iter().map(|(name, _)| fold(name)).collect();
    let mut findings = Vec::new();
    let mut count = 0;
    macro_rules! blocked {
        ($message:expr) => {{
            let message = $message;
            if lenient {
                findings.push(format!("Warning: {message}"));
                continue;
            }
            return Err(Error::invalid(message));
        }};
    }
    for (name, source) in files {
        op.check()?;
        let folded = fold(name);
        if !folded.starts_with("f4se/plugins/") || !folded.ends_with(".dll") {
            continue;
        }
        if count >= 512 {
            return Err(Error::invalid(
                "Native plugin inventory exceeds its 512-DLL limit.",
            ));
        }
        count += 1;
        if machine(source)? != 0x8664 {
            blocked!(format!("{name}: native plugin is not x64."));
        }
        let Some(bytes) =
            pe_exported_data(source, "F4SEPlugin_Version", 604)?.filter(|v| !v.is_empty())
        else {
            findings.push(format!("{name}: compatibility unknown; no static version declaration (legacy plugins may query at runtime)."));
            continue;
        };
        if bytes.len() < 604 {
            return Err(Error::invalid(
                "Native plugin version declaration is truncated.",
            ));
        }
        let word = |offset: usize| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        let (declared, addresses, structures, minimum) = (word(0), word(520), word(524), word(592));
        if declared != 1 {
            findings.push(format!(
                "{name}: compatibility unknown; unsupported declaration version {declared}."
            ));
            continue;
        }
        if build.len() < 3 || f4se_version.is_empty() {
            findings.push(format!("{name}: compatibility unknown; selected game/loader version metadata is unavailable."));
            continue;
        }
        let current = packed(build)?;
        let mut listed = BTreeSet::new();
        for index in 0..16 {
            let value = word(528 + index * 4);
            if value == 0 {
                break;
            }
            listed.insert(value);
        }
        let generation = if build[..3] >= [1, 11, 137][..] {
            4
        } else if build[..3] >= [1, 10, 980][..] {
            2
        } else {
            0
        };
        // OG F4SE (0.6.x) never reads F4SEPlugin_Version; OG+AE plugins list only AE builds there.
        if generation == 0 && pe_exported_data(source, "F4SEPlugin_Query", 1)?.is_some() {
            findings.push(format!("{name}: OG F4SE loads it through F4SEPlugin_Query; the plugin checks the runtime itself."));
            continue;
        }
        let independent = addresses & (1 | generation) != 0
            && structures & (1 | generation) != 0
            && word(600) == 0;
        let dotted = build
            .iter()
            .take(3)
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(".");
        if !independent && !listed.contains(&current) {
            blocked!(format!("{name}: declared runtime list does not support {dotted}."));
        }
        if generation != 0 && addresses & generation != 0 {
            let path = format!("f4se/plugins/version-{}-0.bin", dotted.replace('.', "-"));
            if !available.contains(&path) {
                blocked!(format!("{name}: declared Address Library dependency is missing {path} for this target."));
            }
        }
        let f4se: Vec<i64> = f4se_version
            .split('.')
            .map(|v| v.parse().map_err(|_| Error::invalid("Invalid F4SE version.")))
            .collect::<Result<_>>()?;
        if minimum > pe_packed_runtime(&f4se)? {
            blocked!(format!("{name}: requires a newer F4SE than this target."));
        }
        findings.push(if addresses != 0 || structures != 0 {
            format!("{name}: declares version-independent flags; exact build/address-library behavior remains unverified.")
        } else {
            format!("{name}: static runtime declaration includes this build; successful loading remains unverified.")
        });
    }
    Ok(findings)
}
