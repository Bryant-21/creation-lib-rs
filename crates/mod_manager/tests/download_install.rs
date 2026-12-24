mod common;
mod library_support;

use mod_manager::download_install::{DownloadMetadata, capture, destination, validate};
use mod_manager::library::Library;
use mod_manager::library_view::LibraryView;
use mod_manager::mo2_inspection::inspect;
use mod_manager::mo2_migration::augment;
use mod_manager::nexus_state::{NexusFile, State};
use mod_manager::op::{CancelToken, Op};
use mod_manager::transactions::NexusOrigin;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use library_support::*;

fn archive(path: &Path, content: &[u8]) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    writer
        .start_file("file.txt", zip::write::SimpleFileOptions::default())
        .unwrap();
    writer.write_all(content).unwrap();
    writer.finish().unwrap();
    path.to_path_buf()
}

fn owned_download(library: &Library, file_id: i64) -> PathBuf {
    let path = archive(
        &library
            .root()
            .join("downloads")
            .join(uuid::Uuid::new_v4().simple().to_string())
            .join("replacement.zip"),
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
    let package = open_package(&archive(
        &dir.join(format!("{name}.zip")),
        format!("original {name}").as_bytes(),
    ));
    let options = mod_manager::library_runtime::InstallOptions {
        nexus: Some(NexusOrigin {
            version: "1".into(),
            game: "fallout4".into(),
            mod_id: 123,
            file_id,
        }),
        ..Default::default()
    };
    library
        .install(
            &package,
            &plain_plan(&package),
            name,
            profile,
            &options,
            &none(),
        )
        .unwrap()
}

struct Imported {
    dir: tempfile::TempDir,
    library: Library,
    profile: String,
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
    let library = create(dir.path());
    library.import_mo2(&preview, None, false, &none()).unwrap();
    let profile = library
        .profiles()
        .unwrap()
        .into_iter()
        .find(|p| p.name == "Default")
        .unwrap()
        .id;
    Imported {
        dir,
        library,
        profile,
        path,
    }
}

fn review(
    i: &Imported,
    path: &Path,
    imported: bool,
    states: &BTreeMap<(String, u64), State>,
    op: &Op,
) -> mod_manager::error::Result<mod_manager::download_install::DownloadReview> {
    let view = LibraryView::plain(&i.library);
    i.library
        .db(|db| capture(&view, db.conn(), &i.profile, path, imported, states, op))
}

fn check(
    i: &Imported,
    profile: &str,
    review: &mod_manager::download_install::DownloadReview,
) -> mod_manager::error::Result<()> {
    let view = LibraryView::plain(&i.library);
    i.library
        .db(|db| validate(&view, db.conn(), profile, review, &none()))
}

fn no_states() -> BTreeMap<(String, u64), State> {
    BTreeMap::new()
}

fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    if !root.exists() {
        return files;
    }
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(tree(&path));
        } else {
            files.insert(
                path.to_string_lossy().into_owned(),
                std::fs::read(&path).unwrap(),
            );
        }
    }
    files
}

fn mods(i: &Imported) -> usize {
    std::fs::read_dir(i.library.root().join("mods")).map_or(0, |d| d.count())
}

#[test]
fn imported_download_review_keeps_the_mo2_source_untouched_and_repeats_safely() {
    let i = imported();
    let downloads = i.path.parent().unwrap().to_owned();
    let before = tree(&downloads);
    let first = review(&i, &i.path, true, &no_states(), &none()).unwrap();
    assert!(first.imported);
    assert_eq!(
        first.metadata(),
        &DownloadMetadata {
            game: "fallout4".into(),
            mod_id: 123,
            file_id: 2,
            version: "2".into()
        }
    );
    assert_eq!(mods(&i), 0);
    assert_eq!(tree(&downloads), before);
    check(&i, &i.profile, &first).unwrap();
    let again = review(&i, &i.path, true, &no_states(), &none()).unwrap();
    assert_eq!(first, again);
    // An imported archive is installed as a new owned mod: the destination is the empty id.
    assert_eq!(destination(&first, "", false).unwrap(), "");
}

#[test]
fn replacement_candidates_ambiguous_owned_and_references_require_an_explicit_destination() {
    let i = imported();
    let first = install_owned(&i.library, &i.profile, i.dir.path(), "Owned A", 1);
    let second = install_owned(&i.library, &i.profile, i.dir.path(), "Owned B", 3);
    let referenced = i
        .library
        .rows(&i.profile)
        .unwrap()
        .into_iter()
        .find(|row| row.kind == "external")
        .unwrap();
    execute(
        &i.library,
        &format!(
            "UPDATE mods SET nexus_game='fallout4',nexus_mod_id=123,nexus_file_id=1 WHERE id='{}'",
            referenced.id
        ),
    );
    let path = owned_download(&i.library, 2);
    let state = State::new(
        "fallout4",
        123,
        vec![NexusFile {
            id: 2,
            name: "replacement.zip".into(),
            version: "2".into(),
            category: "Main".into(),
        }],
        vec![(1, 2), (3, 2)],
    );
    let states = BTreeMap::from([(("fallout4".to_owned(), 123), state)]);
    let reviewed = review(&i, &path, false, &states, &none()).unwrap();
    let mut eligible: Vec<_> = reviewed
        .candidates
        .iter()
        .filter(|c| c.eligible)
        .map(|c| c.id.clone())
        .collect();
    eligible.sort();
    let mut expected = vec![first.clone(), second.clone()];
    expected.sort();
    assert_eq!(eligible, expected);
    assert!(
        reviewed
            .candidates
            .iter()
            .filter(|c| c.eligible)
            .all(|c| c.published)
    );
    assert_eq!(destination(&reviewed, "", false).unwrap(), "");
    assert_eq!(destination(&reviewed, &second, false).unwrap(), second);
    for forbidden in [referenced.id.as_str(), "not-reviewed"] {
        let error = destination(&reviewed, forbidden, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("manager-owned"), "{error}");
    }
    let candidate = reviewed
        .candidates
        .iter()
        .find(|c| c.id == referenced.id)
        .unwrap();
    assert!(!candidate.eligible && candidate.overlay_eligible);
    assert_eq!(
        destination(&reviewed, &referenced.id, true).unwrap(),
        referenced.id
    );
    check(&i, &i.profile, &reviewed).unwrap();
}

#[test]
fn frozen_download_review_refuses_stale_and_redirected_sources() {
    for fault in [
        "archive",
        "metadata",
        "destination",
        "profile",
        "outside",
        "missing",
    ] {
        let i = imported();
        let frozen = review(&i, &i.path, true, &no_states(), &none()).unwrap();
        let mut profile = i.profile.clone();
        let configure = |edit: &dyn Fn(&mut serde_json::Value)| {
            i.library
                .db(|db| {
                    let (id, text): (String, String) =
                        db.conn()
                            .query_row("SELECT id,configuration FROM instances", [], |r| {
                                Ok((r.get(0)?, r.get(1)?))
                            })?;
                    let mut config: serde_json::Value = serde_json::from_str(&text).unwrap();
                    edit(&mut config);
                    db.conn().execute(
                        "UPDATE instances SET configuration=? WHERE id=?",
                        rusqlite::params![config.to_string(), id],
                    )?;
                    Ok(())
                })
                .unwrap();
        };
        match fault {
            "archive" => {
                let mut bytes = std::fs::read(&i.path).unwrap();
                bytes.extend_from_slice(b"changed");
                std::fs::write(&i.path, bytes).unwrap();
            }
            "metadata" => configure(&|c| {
                c["download_inventory"][0]["metadata"]["version"] = serde_json::json!("later");
            }),
            "destination" => {
                let row = i.library.rows(&i.profile).unwrap().remove(0);
                i.library
                    .customize(
                        &i.profile,
                        &row.id,
                        &mod_manager::library::ModChange {
                            notes: Some("later".into()),
                            ..Default::default()
                        },
                    )
                    .unwrap();
            }
            "profile" => {
                profile = i
                    .library
                    .create_profile("Other", "", "", &none())
                    .unwrap()
                    .id
            }
            "outside" => {
                let redirected = archive(&i.dir.path().join("unrelated.zip"), b"x");
                configure(&|c| {
                    c["download_inventory"][0]["source"] =
                        serde_json::json!(redirected.to_string_lossy());
                });
            }
            _ => std::fs::remove_file(&i.path).unwrap(),
        }
        assert!(check(&i, &profile, &frozen).is_err(), "{fault}");
        assert_eq!(mods(&i), 0, "{fault}");
    }
}

#[test]
fn completed_archive_checksum_is_verified_before_destination_review() {
    let i = imported();
    let path = owned_download(&i.library, 2);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(b"tampered");
    std::fs::write(&path, bytes).unwrap();
    assert!(message(review(&i, &path, false, &no_states(), &none())).contains("checksum"));
}

#[test]
fn an_owned_archive_outside_its_download_folder_is_refused() {
    let i = imported();
    let stray = archive(&i.dir.path().join("stray.zip"), b"x");
    i.library
        .db(|db| {
            db.conn().execute(
                "INSERT INTO downloads VALUES ('fallout4',1,1,?,'1','x')",
                [stray.to_string_lossy()],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(
        message(review(&i, &stray, false, &no_states(), &none()))
            .contains("outside an owned download folder")
    );
}
