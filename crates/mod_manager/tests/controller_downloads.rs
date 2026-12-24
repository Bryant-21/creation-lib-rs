//! Controller download queue, download install and Nexus controls. Every Nexus call goes through a fake
//! transport; the credential store is in memory, so nothing touches the network or the user's Credential Manager.

mod common;
mod nexus_support;
mod cdn_support;
mod controller_support;
mod library_support;

use mod_manager::controller::{Controller, JobState};
use mod_manager::download_install::{self, DownloadReview};
use mod_manager::downloads::DownloadQueue;
use mod_manager::error::Result;
use mod_manager::library::{Library, ModChange};
use mod_manager::library_view::LibraryView;
use mod_manager::mo2_inspection::inspect;
use mod_manager::mo2_migration::augment;
use mod_manager::nexus_auth::Credentials;
use mod_manager::nexus_state::{NexusFile, State};
use mod_manager::op::{CancelToken, Op};
use mod_manager::transactions::NexusOrigin;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use nexus_support::{Fake, nexus};
use controller_support::*;
use library_support::{FailAt, none, open_package, plain_plan};

const LINK: &str = "nxm://fallout4/mods/123/files/456?key=fixture-key&expires=4000000000&user_id=42";
const PAYLOAD: &[u8] = b"fixture archive payload";

fn finish(controller: &mut Controller) {
    settle(controller);
    assert!(controller.state.error.is_empty(), "{}", controller.state.error);
}

#[derive(Default)]
struct Memory(Mutex<String>);

impl Credentials for Memory {
    fn read(&self) -> Result<String> {
        Ok(self.0.lock().unwrap().clone())
    }

    fn write(&self, key: &str) -> Result<()> {
        *self.0.lock().unwrap() = key.into();
        Ok(())
    }

    fn delete(&self) -> Result<()> {
        self.0.lock().unwrap().clear();
        Ok(())
    }
}

fn link_identity() -> (String, u64, u64) {
    ("fallout4".into(), 123, 456)
}

/// A controller over a library with one mapped Nexus mod, talking to a fake Nexus.
fn nexus_controller(directory: &Path) -> (Controller, Fake) {
    let library = Library::open(directory.join("library"), true).unwrap().0;
    let profile = library.create_profile("Fixture", "", "", &Op::none()).unwrap().id;
    library
        .db(|db| {
            db.conn().execute(
                "INSERT INTO mods(id,name,source,kind,nexus_game,nexus_mod_id,nexus_file_id,version) VALUES ('mod','Fixture','','external','fallout4',123,1,'1.2')",
                [],
            )?;
            db.conn().execute("INSERT INTO entries VALUES (?,'mod',0,1,'')", [&profile])?;
            Ok(())
        })
        .unwrap();
    let fake = nexus(PAYLOAD, true);
    let mut c = controller(directory);
    c.library = Some(library);
    c.state.profile_id = profile;
    c.refresh().unwrap();
    c.state.instance_configuration = serde_json::json!({"game": {"gamename": "Fallout 4"}});
    c.credentials = Arc::new(Memory::default());
    let factory = fake.clone();
    c.nexus_factory = Arc::new(move |key| Ok(factory.client(key)));
    (c, fake)
}

fn connect(c: &mut Controller) {
    c.connect_nexus("fixture-session-key", false).unwrap();
    finish(c);
    assert_eq!(c.state.status, "Connected to Nexus as Fixture account.");
}

#[test]
fn browser_requests_are_checked_remembered_and_refreshed() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _) = nexus_controller(dir.path());
    let link = c.accept_nxm(LINK, None).unwrap();
    assert_eq!(link.file_id, 456);
    assert!(c.state.status.starts_with("Received Nexus request: fallout4 / mod 123 / file 456."), "{}", c.state.status);
    assert_eq!(c.state.nexus.pending_links.len(), 1);
    let binding = c.state.nexus.pending_destinations[&link_identity()].clone();
    assert!(binding.is_some(), "a library and profile make the destination ready");
    c.accept_nxm(LINK, None).unwrap();
    assert!(c.state.status.starts_with("Refreshed"), "{}", c.state.status);
    assert_eq!(c.state.nexus.pending_links.len(), 1);

    let skyrim = LINK.replace("fallout4", "skyrim");
    assert!(message(c.accept_nxm(&skyrim, None)).contains("Nexus game mismatch"));
    let expired = LINK.replace("4000000000", "1");
    assert!(message(c.accept_nxm(&expired, None)).contains("expired"));
    let mut other = c.destination();
    other.profile_id = "another".into();
    assert!(message(c.accept_nxm(LINK, Some(&other))).contains("Browser destination changed"));
    let current = c.destination();
    c.accept_nxm(LINK, Some(&current)).unwrap();
}

#[test]
fn a_connected_account_downloads_a_pending_request_into_the_library() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _) = nexus_controller(dir.path());
    let identity = link_identity();
    c.accept_nxm(LINK, None).unwrap();
    assert!(message(c.download_nxm(&identity)).contains("connect a Nexus account"));
    connect(&mut c);
    c.download_nxm(&identity).unwrap();
    assert_eq!(c.state.job_state, JobState::Running);
    finish(&mut c);
    assert!(c.state.nexus.pending_links.is_empty());
    assert!(c.state.status.starts_with("Nexus archive ready:"), "{}", c.state.status);
    let record = &c.state.nexus.download_records[0];
    assert_eq!(std::fs::read(&record.path).unwrap(), PAYLOAD);
    assert_eq!(c.state.nexus.download_jobs[0].state, "complete");
}

#[test]
fn a_fully_received_download_finishes_offline_even_when_the_selected_game_differs() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path().join("library"), true).unwrap().0;
    let queue = DownloadQueue::new(&library);
    let cdn = cdn_support::Cdn::new();
    let id = queue.enqueue(&cdn_support::link(), &Op::none()).unwrap();
    let cancel = CancelToken::new();
    let op = Op {
        cancel: &cancel,
        progress: &mod_manager::op::NoProgress,
        checkpoint: &FailAt("downloads.before-commit"),
    };
    queue.run(&id, Some(&cdn), None, &op).unwrap_err();
    let mut c = controller(dir.path());
    c.library = Some(Library::open(library.root(), false).unwrap().0);
    c.state.nexus.nexus_game = "skyrim".into();
    c.refresh().unwrap();
    assert!(c.state.nexus.nexus_client.is_none());
    assert!(Controller::download_local_recovery(&c.state.nexus.download_jobs[0]));
    c.resume_download(&id).unwrap();
    finish(&mut c);
    assert_eq!(std::fs::read(&c.state.nexus.download_records[0].path).unwrap(), cdn.payload);
}

#[test]
fn a_batch_read_clears_stale_results_and_is_discarded_when_the_session_changed() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _) = nexus_controller(dir.path());
    connect(&mut c);
    let key = ("fallout4".to_owned(), 123);
    let stale = State::new("fallout4", 123, vec![NexusFile { id: 1, name: "a".into(), version: "1".into(), category: "Main".into() }], vec![]);
    c.updates.states.insert(key.clone(), stale);
    c.check_nexus_batch(true).unwrap();
    assert!(c.updates.states.is_empty());
    c.state.nexus.nexus_client.as_mut().unwrap().user.as_mut().unwrap().user_id = 43;
    finish(&mut c);
    assert!(c.updates.states.is_empty() && c.updates.updates.is_empty());
    assert!(c.state.status.contains("discarded"), "{}", c.state.status);
}

fn archive(path: &Path, content: &[u8]) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    writer.start_file("file.txt", zip::write::SimpleFileOptions::default()).unwrap();
    writer.write_all(content).unwrap();
    writer.finish().unwrap();
    path.to_path_buf()
}

fn owned_download(library: &Library, file_id: i64) -> PathBuf {
    let path = archive(
        &library.root().join("downloads").join(uuid::Uuid::new_v4().simple().to_string()).join("replacement.zip"),
        b"replacement",
    );
    let checksum = format!("{:x}", Sha256::digest(std::fs::read(&path).unwrap()));
    library
        .db(|db| {
            db.conn().execute(
                "INSERT INTO downloads VALUES ('fallout4',123,?,?,'2',?)",
                rusqlite::params![file_id, path.to_string_lossy(), checksum],
            )?;
            Ok(())
        })
        .unwrap();
    path
}

fn install_owned(library: &Library, profile: &str, dir: &Path, name: &str, file_id: i64) -> String {
    let package = open_package(&archive(&dir.join(format!("{name}.zip")), format!("original {name}").as_bytes()));
    let options = mod_manager::library_runtime::InstallOptions {
        nexus: Some(NexusOrigin { version: "1".into(), game: "fallout4".into(), mod_id: 123, file_id }),
        ..Default::default()
    };
    library.install(&package, &plain_plan(&package), name, profile, &options, &none()).unwrap()
}

fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(tree(&path));
            } else {
                files.insert(path.to_string_lossy().into_owned(), std::fs::read(&path).unwrap());
            }
        }
    }
    files
}

struct Imported {
    dir: tempfile::TempDir,
    c: Controller,
    path: PathBuf,
}

fn imported() -> Imported {
    let dir = tempfile::tempdir().unwrap();
    let source = common::make_mo2(dir.path());
    let path = archive(&source.join("downloads/imported.zip"), b"download payload");
    std::fs::write(
        source.join("downloads/imported.zip.meta"),
        "[General]\ngameName=Fallout4\nmodID=123\nfileID=2\nversion=2\n",
    )
    .unwrap();
    let cancel = CancelToken::new();
    let mut preview = inspect(&source, &cancel, &BTreeMap::new()).unwrap();
    augment(&mut preview, &cancel).unwrap();
    let library = Library::open(dir.path().join("manager"), true).unwrap().0;
    library.import_mo2(&preview, None, false, &none()).unwrap();
    let mut c = controller(dir.path());
    c.library = Some(library);
    c.refresh().unwrap();
    Imported { dir, c, path }
}

fn capture(c: &Controller, path: &Path, imported: bool, states: &BTreeMap<(String, u64), State>) -> DownloadReview {
    let library = c.library.as_ref().unwrap();
    let view = LibraryView::plain(library);
    library
        .db(|db| download_install::capture(&view, db.conn(), &c.state.profile_id, path, imported, states, &none()))
        .unwrap()
}

fn review_and_install(c: &mut Controller, path: &Path, replace: &str, imported: bool, name: &str) {
    let review = capture(c, path, imported, &BTreeMap::new());
    c.prepare_install(path, replace, false, Some(review), "").unwrap();
    finish(c);
    c.review_install("").unwrap();
    finish(c);
    c.install(name, "").unwrap();
}

#[test]
fn an_imported_download_installs_without_touching_its_source_and_a_repeat_is_refused() {
    let Imported { dir: _dir, mut c, path } = imported();
    let downloads = path.parent().unwrap().to_owned();
    let before = tree(&downloads);
    let review = capture(&c, &path, true, &BTreeMap::new());
    assert!(review.imported);
    assert_eq!(review.metadata().file_id, 2);
    assert_eq!(std::fs::read_dir(c.library.as_ref().unwrap().root().join("mods")).unwrap().count(), 0);
    review_and_install(&mut c, &path, "", true, "Imported archive");
    finish(&mut c);
    let installed = c.state.selected_id.clone();
    assert_eq!(c.state.rows[c.state.rows_by_id[&installed]].nexus_file_id, 2);
    let root = c.library.as_ref().unwrap().root().to_owned();
    assert_eq!(std::fs::read(root.join("mods").join(&installed).join("file.txt")).unwrap(), b"download payload");
    assert_eq!(std::fs::read_dir(root.join("downloads")).unwrap().count(), 0);
    assert_eq!(tree(&downloads), before);

    review_and_install(&mut c, &path, "", true, "Imported archive");
    settle(&mut c);
    assert_eq!(c.state.job_state, JobState::Failed);
    assert!(c.state.error.contains("already has this name"), "{}", c.state.error);
    assert_eq!(c.state.rows.iter().filter(|row| row.kind == "owned").count(), 1);
    assert_eq!(std::fs::read_dir(root.join(".staging")).unwrap().count(), 0);
}

#[test]
fn a_download_install_that_stops_rolls_back_and_keeps_the_archive() {
    for (cancelled, replacement) in [(true, false), (false, false), (true, true), (false, true)] {
        let Imported { dir, mut c, path } = imported();
        let library = c.library.clone().unwrap();
        let profile = c.state.profile_id.clone();
        let (path, mod_id) = if replacement {
            let id = install_owned(&library, &profile, dir.path(), "Owned", 1);
            let path = owned_download(&library, 2);
            c.refresh().unwrap();
            (path, id)
        } else {
            (path, String::new())
        };
        let before = library.rows(&profile).unwrap();
        let originals = tree(&library.root().join("mods"));
        let review = capture(&c, &path, !replacement, &BTreeMap::new());
        c.prepare_install(&path, &mod_id, false, Some(review), "").unwrap();
        finish(&mut c);
        c.review_install("").unwrap();
        finish(&mut c);
        let archive_bytes = std::fs::read(&path).unwrap();
        c.checkpoint = if cancelled {
            Arc::new(CancelAtPlaced)
        } else {
            Arc::new(FailAt("transactions.placed"))
        };
        c.install(if replacement { "Owned" } else { "Never installed" }, "").unwrap();
        settle(&mut c);
        let expected = if cancelled { JobState::Cancelled } else { JobState::Failed };
        assert_eq!(c.state.job_state, expected, "{cancelled} {replacement}: {}", c.state.error);
        assert_eq!(library.rows(&profile).unwrap(), before);
        assert_eq!(tree(&library.root().join("mods")), originals);
        assert_eq!(std::fs::read(&path).unwrap(), archive_bytes);
        assert!(c.state.install.prepared.is_some());
        assert!(library.history().unwrap().is_empty());
        assert_eq!(std::fs::read_dir(library.root().join(".staging")).unwrap().count(), 0);
    }
}

struct CancelAtPlaced;

impl mod_manager::op::Checkpoint for CancelAtPlaced {
    fn hit(&self, name: &str) -> Result<()> {
        if name == "transactions.placed" { Err(mod_manager::error::Error::cancelled()) } else { Ok(()) }
    }
}

#[test]
fn an_owned_update_installs_over_the_explicitly_chosen_destination() {
    let Imported { dir, mut c, .. } = imported();
    let library = c.library.clone().unwrap();
    let profile = c.state.profile_id.clone();
    let first = install_owned(&library, &profile, dir.path(), "Owned A", 1);
    let second = install_owned(&library, &profile, dir.path(), "Owned B", 3);
    let path = owned_download(&library, 2);
    c.refresh().unwrap();
    let clone = library.create_profile("Clone", &profile, "", &none()).unwrap().id;
    library
        .customize(&clone, &second, &ModChange { enabled: Some(false), group: Some("Keep/Sub".into()), ..ModChange::default() })
        .unwrap();
    let review = capture(&c, &path, false, &BTreeMap::new());
    c.prepare_install(&path, &second, false, Some(review), "").unwrap();
    finish(&mut c);
    assert_eq!(c.state.install.prepared.as_ref().unwrap().replacement_review.as_ref().unwrap().profiles.len(), 2);
    c.review_install("").unwrap();
    finish(&mut c);
    c.install("Owned B", "").unwrap();
    finish(&mut c);
    assert_eq!(c.state.selected_id, second);
    assert_eq!(c.state.rows[c.state.rows_by_id[&first]].nexus_file_id, 1);
    assert_eq!(c.state.rows[c.state.rows_by_id[&second]].nexus_file_id, 2);
    let cloned = library.rows(&clone).unwrap().into_iter().find(|row| row.id == second).unwrap();
    assert!(!cloned.enabled && cloned.group == "Keep/Sub");
    assert_eq!(library.history().unwrap()[0].mod_id, second);
}

#[test]
fn a_download_review_for_another_archive_is_refused_before_anything_is_read() {
    let Imported { dir, mut c, path } = imported();
    let review = capture(&c, &path, true, &BTreeMap::new());
    let other = archive(&dir.path().join("other.zip"), b"other");
    c.prepare_install(&other, "", false, Some(review), "").unwrap();
    settle(&mut c);
    assert_eq!(c.state.job_state, JobState::Failed);
    assert!(c.state.error.contains("Download archive differs"), "{}", c.state.error);
    assert!(c.state.install.prepared.is_none());
}
