//! Scale fixture for the local conflict scan: many nested providers with overlapping paths.

mod library_support;
mod profile_support;

use mod_manager::archive_index::ArchiveReader;
use mod_manager::conflicts::FileIndex;
use mod_manager::error::Result;
use mod_manager::op::Op;
use mod_manager::status::scan;
use serde_json::{Value, json};
use std::fmt::Write;
use std::path::Path;
use std::time::Instant;
use profile_support::*;

fn lister(path: &Path, _: &Op) -> Result<Value> {
    let files = bsarchive_native::list_archive_files(path).unwrap();
    Ok(json!({"format": "BA2", "file_count": files.len(), "files": files}))
}

/// `mods` providers of `files` each; every third file path is shared by all providers.
fn library(mods: usize, files: usize) -> Standalone {
    let s = standalone();
    let root = s.dir.path().join("MO2").join("mods");
    let names: Vec<Vec<String>> = (0..mods)
        .map(|m| {
            (0..files)
                .map(|f| match f % 3 {
                    0 => format!("textures/shared/set{}/file{f}.dds", f % 17),
                    1 => format!("meshes/mod{m}/part{}/deep/file{f}.nif", f % 23),
                    _ => format!("Textures/Mod{m}/Sub{}/File{f}.DDS", f % 11),
                })
                .collect()
        })
        .collect();
    for (m, list) in names.iter().enumerate() {
        let refs: Vec<&str> = list.iter().map(String::as_str).collect();
        provider(&s, &root, &format!("mod{m:03}"), &refs, m as i64, m % 10 != 9);
    }
    std::fs::write(root.join("mod001/hidden.txt.mohidden"), "hidden").unwrap();
    let base: Vec<String> = (0..files * 4).map(|f| format!("textures/shared/set{}/file{f}.dds", f % 17)).collect();
    ba2_fixture(&s.game.join("Data/Base - Textures.ba2"), &base.iter().map(String::as_str).collect::<Vec<_>>());
    s.set_files(|files| {
        files["Fallout4.ini"] = json!("[Archive]\nsResourceArchiveList=Base - Textures.ba2\n");
    });
    s
}

/// Everything a scan decides, without temp-dir paths or timestamps.
fn dump(index: &FileIndex, root: &Path) -> String {
    let mut out = String::new();
    for entry in &index.files {
        write!(out, "{}|", entry.path).unwrap();
        for p in &entry.providers {
            let path = Path::new(&p.path).strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            let modified = std::fs::metadata(&p.path).unwrap().modified().unwrap();
            let nanos = modified.duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i64;
            assert_eq!(p.modified, nanos, "{}", p.path);
            write!(out, "{},{},{},{},{},{},{};", p.mod_id, p.name, p.priority, p.enabled, p.hidden, path, p.size).unwrap();
        }
        writeln!(out, "{:?}", entry.winner().map(|w| &w.mod_id)).unwrap();
    }
    out
}

fn digest(text: &str) -> String {
    use md5::{Digest, Md5};
    format!("{:x}", Md5::digest(text.as_bytes()))
}

/// Pins the scan's output on a generated library; an optimization must not change it.
#[test]
fn optimized_scan_matches_the_reference_output() {
    let s = library(12, 60);
    let reader: &ArchiveReader = &lister;
    let publish = |_: &mod_manager::status::StatusIndex| {};
    let (status, combined) = scan(&s.scope(), &s.profile, &Op::none(), &publish, Some(reader), None).unwrap();
    let combined = combined.unwrap();
    let text = dump(&status.loose, s.dir.path());
    let mut states = String::new();
    for (id, set) in &status.states {
        writeln!(states, "{id}={set:?}").unwrap();
    }
    let mut merged = String::new();
    for entry in combined.entries() {
        writeln!(merged, "{} {:?} {}", entry.path, entry.winner.as_ref().map(|w| w.name()), entry.reason).unwrap();
    }
    assert_eq!(status.loose.files.len(), 502);
    assert_eq!(digest(&text), "763f9be63f29bb3457d12ecbbdf0f603");
    assert_eq!(digest(&states), "70f24028cf5127ef2adb095e63446be1");
    assert_eq!(digest(&merged), "83f200d8df1413d09915ce43cd1b87a2");
    assert_eq!(status.issues, Vec::<String>::new());
}

#[cfg(windows)]
fn peak_working_set() -> u64 {
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        page_faults: u32,
        peak_working_set: usize,
        rest: [usize; 7],
    }
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
    }
    let mut counters = Counters { cb: size_of::<Counters>() as u32, ..Default::default() };
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    counters.peak_working_set as u64
}

/// Times the background scan on a real library: `REAL_LIBRARY=<root> [REAL_PROFILE=Default]
/// [REAL_COLD=1] [REAL_ROUNDS=2]`; `REAL_COLD` empties that library's archive cache first.
#[test]
#[ignore = "timing on a real library; run explicitly in release"]
#[cfg(windows)]
fn real_library_timing() {
    let Ok(root) = std::env::var("REAL_LIBRARY") else { return };
    let (library, _) = mod_manager::library_runtime::Library::open(&root, false).unwrap();
    let name = std::env::var("REAL_PROFILE").unwrap_or_else(|_| "Default".into());
    let profile = library.profiles().unwrap().into_iter().find(|p| p.name == name).unwrap().id;
    if std::env::var("REAL_COLD").is_ok() {
        library.db(|db| Ok(db.conn().execute("DELETE FROM archive_metadata", [])?)).unwrap();
    }
    let registry = mod_manager::extensions::builtin_registry();
    let resolve = |path: &str, loose: Option<&_>, archives: &[_], settings: &_, game: &str| {
        registry.resolve_archive(path, loose, archives, settings, game)
    };
    let scope = mod_manager::plugin_inventory::Scope::plain(&library);
    let publish = |_: &mod_manager::status::StatusIndex| {};
    let rounds = std::env::var("REAL_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(2);
    for round in 0..rounds {
        let started = Instant::now();
        let (status, combined) = scan(&scope, &profile, &Op::none(), &publish, None, Some(&resolve)).unwrap();
        let combined = combined.unwrap_or_else(|| panic!("{:?}", status.issues));
        println!(
            "round {round}: scan {:?}, {} loose paths, {} combined paths, {} issues, peak {} MiB",
            started.elapsed(),
            status.loose.files.len(),
            combined.len(),
            status.issues.len(),
            peak_working_set() >> 20
        );
        if std::env::var("REAL_DIGEST").is_ok() && round + 1 == rounds {
            let mut merged = String::new();
            for e in combined.entries() {
                let active = e.active().iter().map(|c| c.name()).collect::<Vec<_>>();
                writeln!(merged, "{}|{:?}|{}|{active:?}|{}", e.path, e.winner.as_ref().map(|w| w.name()), e.reason, e.providers().len()).unwrap();
            }
            let mut states = String::new();
            for (id, set) in &status.states {
                writeln!(states, "{id}={set:?}").unwrap();
            }
            let mut members = String::new();
            for m in &combined.archives.members {
                writeln!(members, "{}|{:?}", m.path, m.archives.iter().map(|a| &a.name).collect::<Vec<_>>()).unwrap();
            }
            let mut tree = combined.tree.clone();
            let top = tree.visible(&[], "").iter().filter(|r| r.entry.is_none()).map(|r| r.path.clone()).collect::<Vec<_>>();
            let mut rows = format!("{:?}", tree.visible(&top, ""));
            rows += &format!("{:?}", tree.visible(&[], "workshop"));
            println!(
                "digests: merged {} states {} members {} tree {} issues {:?}",
                digest(&merged), digest(&states), digest(&members), digest(&rows), status.issues
            );
        }
    }
}
