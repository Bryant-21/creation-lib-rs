//! F4SE setup: generated PE images and ZIP packages only; nothing official runs.

#[path = "pe_package_support/mod.rs"]
mod support;

use md5::{Digest, Md5};
use mod_manager::error::{Error, Result};
use mod_manager::f4se_setup::{self, Acquire, Opener, Response};
use mod_manager::nexus::NxmLink;
use mod_manager::op::{CancelToken, Op};
use mod_manager::payload::{DownloadFile, NexusSource};
use mod_manager::target_review::{self, TargetRequest};
use mod_manager::target_profiles;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use support::*;

fn f4se_of(world: &World) -> Value {
    world.target().f4se
}

fn state_folder(world: &World) -> PathBuf {
    world
        .library
        .root()
        .join(".launch-targets")
        .join(&world.id)
        .join("f4se")
}

#[test]
fn private_stage_exact_release_scripts_reopen_preserves_existing() {
    for build in [[1, 10, 163, 0], [1, 10, 984, 0], [1, 11, 240, 9]] {
        let world = world(build);
        image(&world.game.join("f4se_loader.exe"), "", b"", Some([0, 1, 0, 0]));
        std::fs::write(world.game.join("Data/custom.txt"), b"custom preserved").unwrap();
        let original = files(&world.game);
        let archive = package(world.root(), build, &Package::default());
        let value = prepare_with(&world, &archive);
        assert!(value.managed() && value.f4se["state"] == "ready");
        let ready = f4se_setup::validate_ready(&value, &Op::none(), None).unwrap();
        assert_eq!(ready["build"], json!(build));
        let stage = PathBuf::from(value.f4se["stage"].as_str().unwrap());
        assert!(!stage.join("src").exists());
        let snapshot = world
            .library
            .db(|db| target_profiles::snapshot(db.conn(), &world.id, &world.profile, false))
            .unwrap();
        assert_eq!(snapshot[1][0]["source"], value.f4se["data"]);
        assert_eq!(files(&world.game), original);
        let names: Vec<_> = value.f4se["root_files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item[0].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            names.contains(&"f4se_steam_loader.dll".to_owned()),
            build[..3] == [1, 10, 163]
        );
        let repeated = prepare_with(&world, &archive);
        assert_eq!(repeated.f4se["manifest"], value.f4se["manifest"]);
        assert!(stage.is_dir(), "the prior complete stage is retained for recovery");
        assert!(
            std::fs::read_dir(state_folder(&world))
                .unwrap()
                .all(|e| !e.unwrap().file_name().to_string_lossy().starts_with("pending-"))
        );
    }
}

#[test]
fn failed_or_cancelled_stage_does_not_publish_or_touch_game() {
    for fault in [
        "loader", "dll", "scripts", "steam", "version", "core", "cancel", "failure", "changed-game",
    ] {
        let world = world([1, 10, 163, 0]);
        let before = f4se_of(&world);
        let omitted = match fault {
            "loader" => "f4se_loader.exe",
            "dll" => "f4se_1_10_163.dll",
            "scripts" => "F4SE.pex",
            "steam" => "f4se_steam_loader.dll",
            _ => "",
        };
        let archive = package(
            world.root(),
            [1, 10, 163, 0],
            &Package {
                omit: omitted.into(),
                version: if fault == "version" { "0.7.9".into() } else { String::new() },
                wrong_core: fault == "core",
            },
        );
        let cancel = CancelToken::new();
        if fault == "cancel" {
            cancel.cancel();
        }
        let game = world.game.clone();
        let hook = At(move |name: &str| {
            if fault == "changed-game" && name == "f4se_setup" {
                image(&game.join("Fallout4.exe"), "", b"", Some([1, 11, 240, 0]));
            }
        });
        let fail = FailAt("f4se_setup");
        let checkpoint: &dyn mod_manager::op::Checkpoint =
            if fault == "failure" { &fail } else { &hook };
        let result = f4se_setup::prepare(
            &world.library,
            &world.id,
            &Acquire {
                archive: Some(&archive),
                ..Default::default()
            },
            &Op {
                cancel: &cancel,
                progress: &mod_manager::op::NoProgress,
                checkpoint,
            },
        );
        assert!(result.is_err(), "{fault}");
        assert_eq!(f4se_of(&world), before, "{fault}");
        let state = state_folder(&world);
        assert!(!state.exists() || std::fs::read_dir(&state).unwrap().next().is_none(), "{fault}");
        assert!(!world.game.join("f4se_loader.exe").exists());
    }
}

/// A Nexus client that serves one ZIP and edits the target record while resolving.
struct FakeNexus {
    payload: Vec<u8>,
    md5: String,
    on_resolve: Box<dyn Fn(&NxmLink) -> Result<()> + Sync>,
}

impl NexusSource for FakeNexus {
    fn resolve(&self, link: &NxmLink) -> Result<(DownloadFile, String)> {
        (self.on_resolve)(link)?;
        Ok((
            DownloadFile {
                file_name: "fixture.zip".into(),
                md5: self.md5.clone(),
                version: String::new(),
            },
            "https://files.nexus-cdn.com/fixture.zip".into(),
        ))
    }

    fn download(&self, _: &str, destination: &Path, _: &str, _: &Op) -> Result<String> {
        std::fs::write(destination, &self.payload)?;
        Ok(format!("{:x}", Md5::digest(&self.payload)))
    }
}

fn nexus(world: &World, build: [u32; 4], bad_md5: bool) -> FakeNexus {
    let archive = package(world.root(), build, &Package::default());
    let payload = std::fs::read(archive).unwrap();
    let md5 = if bad_md5 {
        "0".repeat(32)
    } else {
        format!("{:x}", Md5::digest(&payload))
    };
    FakeNexus {
        payload,
        md5,
        on_resolve: Box::new(|_| Ok(())),
    }
}

#[test]
fn a_target_edited_during_preparation_is_not_overwritten() {
    let world = world([1, 10, 984, 0]);
    let before = f4se_of(&world);
    let mut client = nexus(&world, [1, 10, 984, 0], false);
    let library = world.library.clone();
    let id = world.id.clone();
    client.on_resolve = Box::new(move |_| {
        library.db(|db| {
            let mut record: Value = serde_json::from_str(&db.conn().query_row(
                "SELECT record FROM launch_targets WHERE id=?",
                [&id],
                |row| row.get::<_, String>(0),
            )?)
            .unwrap();
            record["name"] = "External edit".into();
            db.conn().execute(
                "UPDATE launch_targets SET name=?,record=? WHERE id=?",
                rusqlite::params!["External edit", record.to_string(), id],
            )?;
            Ok(())
        })
    });
    let message = message(f4se_setup::prepare(
        &world.library,
        &world.id,
        &Acquire {
            client: Some(&client),
            ..Default::default()
        },
        &Op::none(),
    ));
    assert!(message.contains("changed during F4SE preparation"), "{message}");
    assert_eq!(f4se_of(&world), before);
    assert_eq!(world.target().name, "External edit");
    let state = state_folder(&world);
    assert!(std::fs::read_dir(state).unwrap().next().is_none());
}

#[test]
fn installed_matching_and_custom_mismatch_preserved() {
    let world = world([1, 10, 163, 0]);
    let archive = package(world.root(), [1, 10, 163, 0], &Package::default());
    let mut reader = zip::ZipArchive::new(std::fs::File::open(archive).unwrap()).unwrap();
    for index in 0..reader.len() {
        let mut entry = reader.by_index(index).unwrap();
        let name = entry.name().to_owned();
        if name.contains("/src/") {
            continue;
        }
        let destination = world.game.join(name.split_once('/').unwrap().1);
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        std::io::copy(&mut entry, &mut std::fs::File::create(destination).unwrap()).unwrap();
    }
    let inspected = f4se_setup::inspect_folder(&world.game, &Op::none()).unwrap();
    assert_eq!(inspected["state"], "ready");
    image(&world.game.join("f4se_loader.exe"), "", b"", Some([0, 7, 9, 0]));
    let before = std::fs::read(world.game.join("f4se_loader.exe")).unwrap();
    assert_eq!(
        f4se_setup::inspect_folder(&world.game, &Op::none()).unwrap()["state"],
        "mismatch"
    );
    assert_eq!(std::fs::read(world.game.join("f4se_loader.exe")).unwrap(), before);
}

struct Canned {
    url: &'static str,
    length: &'static str,
    body: &'static [u8],
}

impl Opener for Canned {
    fn open(&self, _: &str) -> std::io::Result<Response> {
        Ok(Response {
            final_url: self.url.into(),
            content_length: self.length.into(),
            body: Box::new(std::io::Cursor::new(self.body.to_vec())),
        })
    }
}

#[test]
fn bounded_official_download_short_bad_redirect_and_nexus_identity() {
    let world = world([1, 10, 163, 0]);
    let short = Canned {
        url: "https://f4se.silverlock.org/beta/fixture.7z",
        length: "100",
        body: b"short",
    };
    let prepare = |opener: &dyn Opener| {
        f4se_setup::prepare(
            &world.library,
            &world.id,
            &Acquire {
                opener: Some(opener),
                ..Default::default()
            },
            &Op::none(),
        )
    };
    assert!(message(prepare(&short)).contains("incomplete"));
    let dir = tempfile::tempdir().unwrap();
    let text = message(f4se_setup::download(
        "http://f4se.silverlock.org/unsafe",
        &dir.path().join("unsafe.zip"),
        &Op::none(),
        &short,
        &f4se_setup::official,
        "",
    ));
    assert!(text.contains("HTTPS"));
    let redirect = Canned {
        url: "https://untrusted.example/fixture.7z",
        length: "100",
        body: b"data",
    };
    assert!(message(prepare(&redirect)).contains("HTTPS"));
    image(&world.game.join("Fallout4.exe"), "", b"", Some([1, 11, 240, 0]));
    let text = message(f4se_setup::prepare(
        &world.library,
        &world.id,
        &Acquire::default(),
        &Op::none(),
    ));
    assert!(text.contains("session account"), "{text}");
    let client = nexus(&world, [1, 11, 240, 0], false);
    let text = message(f4se_setup::prepare(
        &world.library,
        &world.id,
        &Acquire {
            client: Some(&client),
            nxm: "nxm://fallout4/mods/42147/files/1",
            ..Default::default()
        },
        &Op::none(),
    ));
    assert!(text.contains("exact official"), "{text}");
}

fn declaration(mode: &str) -> Vec<u8> {
    let mut raw = vec![0u8; 604];
    let put = |raw: &mut Vec<u8>, at: usize, value: u32| {
        raw[at..at + 4].copy_from_slice(&value.to_le_bytes())
    };
    put(&mut raw, 0, 1);
    let packed = |version: &[i64]| mod_manager::pe_metadata::pe_packed_runtime(version).unwrap();
    put(
        &mut raw,
        528,
        if mode == "mismatch" {
            packed(&[1, 11, 240])
        } else {
            packed(&[1, 10, 163])
        },
    );
    if mode == "flags" {
        put(&mut raw, 520, 1);
    }
    if mode == "new-se" {
        put(&mut raw, 592, packed(&[0, 7, 9]));
    }
    raw
}

#[test]
fn static_native_plugin_compatibility_separate_from_provisioning() {
    for mode in ["exact", "mismatch", "flags", "unknown", "new-se", "x86"] {
        let dir = tempfile::tempdir().unwrap();
        let raw = declaration(mode);
        let path = dir.path().join("inert.dll");
        let symbol = if mode == "unknown" { "" } else { "F4SEPlugin_Version" };
        write(
            &path,
            &image_bytes(symbol, &raw, None, if mode == "x86" { 0x14c } else { 0x8664 }),
        );
        let files = [("F4SE/Plugins/fixture.dll".to_owned(), path)];
        let result = f4se_setup::plugin_findings(&files, &[1, 10, 163], "0.6.23", &Op::none());
        if matches!(mode, "mismatch" | "new-se" | "x86") {
            assert!(result.is_err(), "{mode}");
        } else {
            let findings = result.unwrap();
            assert_eq!(findings.len(), 1, "{mode}");
            let word = if mode == "unknown" { "unknown" } else { "unverified" };
            assert!(findings[0].contains(word), "{mode}: {}", findings[0]);
        }
    }
}

#[test]
fn exact_nexus_acquisition_entitlement_private_credentials_and_checksum() {
    for mode in ["premium", "free", "denied", "bad-md5"] {
        let world = world([1, 11, 240, 0]);
        let mut client = nexus(&world, [1, 11, 240, 0], mode == "bad-md5");
        let free = mode == "free";
        let denied = mode == "denied";
        client.on_resolve = Box::new(move |link| {
            assert_eq!(link.identity(), ("fallout4", 42147, 407709));
            if free {
                assert!(link.key == "fixture-secret" && link.user_id == 42);
            }
            if denied {
                return Err(Error::invalid("Mock entitlement denied"));
            }
            Ok(())
        });
        let nxm = if free {
            "nxm://fallout4/mods/42147/files/407709?key=fixture-secret&expires=4000000000&user_id=42"
        } else {
            ""
        };
        let result = f4se_setup::prepare(
            &world.library,
            &world.id,
            &Acquire {
                client: Some(&client),
                nxm,
                ..Default::default()
            },
            &Op::none(),
        );
        if matches!(mode, "denied" | "bad-md5") {
            assert!(result.is_err(), "{mode}");
            assert_ne!(world.target().f4se["state"], "ready");
        } else {
            assert_eq!(result.unwrap().f4se["state"], "ready", "{mode}");
        }
        assert!(!world.game.join("f4se_loader.exe").exists());
        assert!(!json!(world.target()).to_string().contains("fixture-secret"));
    }
}

#[test]
fn changed_managed_game_replaces_the_old_receipt_with_an_unready_build() {
    let world = world([1, 10, 163, 0]);
    let archive = package(world.root(), [1, 10, 163, 0], &Package::default());
    let old = prepare_with(&world, &archive);
    image(&world.game.join("Fallout4.exe"), "", b"", Some([1, 11, 240, 0]));
    let plan = target_review::review(
        &world.library,
        &TargetRequest {
            name: "Target".into(),
            game_root: world.game.to_string_lossy().into_owned(),
            identifier: world.id.clone(),
            ..Default::default()
        },
        &Op::none(),
    )
    .unwrap();
    assert_eq!(plan.target.f4se["state"], "missing");
    assert_eq!(plan.target.f4se["build"].as_array().unwrap()[..3], [json!(1), json!(11), json!(240)]);
    target_review::apply(&world.library, &plan, &Op::none()).unwrap();
    assert!(Path::new(old.f4se["stage"].as_str().unwrap()).is_dir());
    let text = message(f4se_setup::validate_ready(&world.target(), &Op::none(), None));
    assert!(text.contains("not been prepared"), "{text}");
}

#[test]
fn og_loader_ignores_the_ae_runtime_list_of_a_plugin_that_exports_query() {
    let dir = tempfile::tempdir().unwrap();
    let mut raw = image_bytes("F4SEPlugin_Version", &declaration("mismatch"), None, 0x8664);
    // Second export, F4SEPlugin_Query: count/names 2, function/name/ordinal slot 1.
    let put = |raw: &mut Vec<u8>, at: usize, value: u32| raw[at..at + 4].copy_from_slice(&value.to_le_bytes());
    put(&mut raw, 0x400 + 20, 2);
    put(&mut raw, 0x400 + 24, 2);
    put(&mut raw, 0x444, 0x1100);
    put(&mut raw, 0x454, 0x10c0);
    raw[0x462..0x464].copy_from_slice(&1u16.to_le_bytes());
    raw[0x4c0..0x4c0 + 16].copy_from_slice(b"F4SEPlugin_Query");
    let path = write(&dir.path().join("dual.dll"), &raw);
    let files = [("F4SE/Plugins/dual.dll".to_owned(), path)];
    let og = f4se_setup::plugin_findings(&files, &[1, 10, 163], "0.6.23", &Op::none()).unwrap();
    assert!(og[0].contains("F4SEPlugin_Query"), "{}", og[0]);
    assert!(message(f4se_setup::plugin_findings(&files, &[1, 11, 191], "0.7.6", &Op::none())).contains("runtime list"));
    let lenient = f4se_setup::plugin_warnings(&files, &[1, 11, 191], "0.7.6", &Op::none()).unwrap();
    assert!(lenient[0].starts_with("Warning: ") && lenient[0].contains("runtime list"), "{}", lenient[0]);
}

#[test]
fn a_plugin_larger_than_64_mib_is_still_inspected() {
    let dir = tempfile::tempdir().unwrap();
    let mut raw = image_bytes("F4SEPlugin_Version", &declaration("mismatch"), None, 0x8664);
    raw.resize(65 * 1024 * 1024, 0);
    let path = write(&dir.path().join("big.dll"), &raw);
    let files = [("F4SE/Plugins/big.dll".to_owned(), path)];
    assert!(message(f4se_setup::plugin_findings(&files, &[1, 11, 191], "0.7.6", &Op::none())).contains("runtime list"));
}

#[test]
fn native_plugin_flag_generation_missing_address_library_and_breaking_reserve() {
    let dir = tempfile::tempdir().unwrap();
    let mut raw = vec![0u8; 604];
    raw[0..4].copy_from_slice(&1u32.to_le_bytes());
    raw[520..524].copy_from_slice(&4u32.to_le_bytes());
    raw[524..528].copy_from_slice(&4u32.to_le_bytes());
    let plugin = image(&dir.path().join("inert.dll"), "F4SEPlugin_Version", &raw, None);
    let mut files = vec![("F4SE/Plugins/fixture.dll".to_owned(), plugin.clone())];
    let findings = |files: &[(String, PathBuf)], build: &[u32], version: &str| {
        f4se_setup::plugin_findings(files, build, version, &Op::none())
    };
    assert!(message(findings(&files, &[1, 11, 240], "0.7.9")).contains("Address Library"));
    files.push((
        "F4SE/Plugins/version-1-11-240-0.bin".into(),
        dir.path().join("inert-address.bin"),
    ));
    assert!(findings(&files, &[1, 11, 240], "0.7.9").unwrap()[0].contains("unverified"));
    assert!(message(findings(&files, &[1, 10, 984], "0.7.2")).contains("runtime list"));
    raw[600..604].copy_from_slice(&1u32.to_le_bytes());
    image(&plugin, "F4SEPlugin_Version", &raw, None);
    assert!(message(findings(&files, &[1, 11, 240], "0.7.9")).contains("runtime list"));
}
