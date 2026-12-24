//! Listing safety rules (no tool needed) and real 7-Zip/NanaZip runs (skipped without one).

use mod_manager::error::Error;
use mod_manager::op::CancelToken;
use mod_manager::sevenzip::{ArchiveLimits, SevenZip, archive_process, executable, parse_listing};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const LIMITS: ArchiveLimits = ArchiveLimits {
    files: 100_000,
    total_bytes: 8 * 1024 * 1024 * 1024,
    file_bytes: 2 * 1024 * 1024 * 1024,
    ratio: 2000,
};

fn listing(properties: &str) -> Vec<u8> {
    format!("Path = fixture\nType = 7z\n----------\n{properties}\n\n").into_bytes()
}

#[test]
fn metadata_rejects_links_collisions_streams_and_limits() {
    for metadata in [
        "Path = a\nSize = 1\nSymbolic Link = outside",
        "Path = a\nSize = 1\nHard Link = outside",
        "Path = a\nSize = 1\nAttributes = lrwxrwxrwx",
        "Path = a\nSize = 1\nAttributes = prw-rw-rw-",
        "Path = a\nSize = 1\nAlternate Stream = +",
        "Path = a\nSize = 1\nAnti = +",
        "Path = a\nSize = 1\nEncrypted = +",
        "Path = a\nSize = 1\nPath = other",
        "Path = a\nnot a metadata line\nSize = 1",
        "Path = a\nSize = -1",
        "Path = a\nSize = 99999999999",
        "Path = a\nSize = 200000\nPacked Size = 1",
        "Path = a\nSize = 1\n\nPath = A\nSize = 1",
    ] {
        assert!(
            matches!(
                parse_listing(&listing(metadata), &LIMITS, 100_000),
                Err(Error::Invalid(_))
            ),
            "{metadata}"
        );
    }
}

#[test]
fn a_plain_listing_yields_files_only() {
    let data = listing("Path = d\nFolder = +\n\nPath = d/a.txt\nSize = 5\nPacked Size = 5");
    let entries = parse_listing(&data, &LIMITS, 100_000).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!((entries[0].name.as_str(), entries[0].size), ("d/a.txt", 5));
}

fn tool() -> Option<PathBuf> {
    let tool = executable().ok();
    if tool.is_none() {
        eprintln!("skipped: 7-Zip/NanaZip is not on PATH");
    }
    tool
}

fn seven_fixture(root: &Path, tool: &Path, encrypted: bool) -> PathBuf {
    let source = root.join("source");
    std::fs::create_dir_all(source.join("sub")).unwrap();
    std::fs::write(source.join("base.txt"), "base payload").unwrap();
    std::fs::write(source.join("sub").join("a.txt"), "nested").unwrap();
    std::fs::write(source.join("@literal.txt"), "literal filename").unwrap();
    let archive = root.join("Fixture.7z");
    let mut command = Command::new(tool);
    command.args(["a", "-t7z", "-bd", "-bsp0"]).arg(&archive).arg(".");
    if encrypted {
        command.args(["-pfixture-password", "-mhe=on"]);
    }
    let output = command.current_dir(&source).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    archive
}

#[test]
fn real_solid_7z_lists_and_streams_members_including_literal_names() {
    let Some(tool) = tool() else { return };
    let temp = tempfile::tempdir().unwrap();
    let archive = seven_fixture(temp.path(), &tool, false);
    let seven = SevenZip::new(&archive, &LIMITS, &CancelToken::new()).unwrap();
    let mut names: Vec<_> = seven.entries.iter().map(|e| e.name.clone()).collect();
    names.sort();
    assert_eq!(names, ["@literal.txt", "base.txt", "sub/a.txt"]);
    let mut stream = seven.open("@literal.txt", None).unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
    stream.finish().unwrap();
    assert_eq!(text, "literal filename");
    assert_eq!(seven.read_config("base.txt").unwrap(), b"base payload");
}

#[test]
fn encrypted_and_corrupt_archives_fail_closed() {
    let Some(tool) = tool() else { return };
    let temp = tempfile::tempdir().unwrap();
    let archive = seven_fixture(temp.path(), &tool, true);
    let error = SevenZip::new(&archive, &LIMITS, &CancelToken::new()).err().unwrap();
    assert!(error.to_string().contains("Archive reader failed"), "{error}");
    let bad = temp.path().join("bad.rar");
    std::fs::write(&bad, b"Rar!\x1a\x07\x00corrupt fixture").unwrap();
    assert!(SevenZip::new(&bad, &LIMITS, &CancelToken::new()).is_err());
    let exe = temp.path().join("not-an-archive.7z");
    std::fs::write(&exe, b"MZ plain executable").unwrap();
    let error = SevenZip::new(&exe, &LIMITS, &CancelToken::new()).err().unwrap();
    assert!(error.to_string().contains("Expected a 7z or RAR archive"));
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in data {
        crc ^= *byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// Synthetic stored RAR4 headers; no third-party payload or compressor.
fn rar_fixture(path: &Path, files: &[(&str, &[u8])]) {
    let header = |data: Vec<u8>| -> Vec<u8> {
        let mut out = ((crc32(&data) & 0xffff) as u16).to_le_bytes().to_vec();
        out.extend(data);
        out
    };
    let mut main = vec![0x73];
    main.extend(0u16.to_le_bytes());
    main.extend(13u16.to_le_bytes());
    main.extend(0u16.to_le_bytes());
    main.extend(0u32.to_le_bytes());
    let mut data = b"Rar!\x1a\x07\x00".to_vec();
    data.extend(header(main));
    for (name, content) in files {
        let mut block = vec![0x74];
        block.extend(0x8000u16.to_le_bytes());
        block.extend((32 + name.len() as u16).to_le_bytes());
        block.extend((content.len() as u32).to_le_bytes());
        block.extend((content.len() as u32).to_le_bytes());
        block.push(2);
        block.extend(crc32(content).to_le_bytes());
        block.extend(0u32.to_le_bytes());
        block.push(20);
        block.push(0x30);
        block.extend((name.len() as u16).to_le_bytes());
        block.extend(0x20u32.to_le_bytes());
        block.extend(name.as_bytes());
        data.extend(header(block));
        data.extend(*content);
    }
    let mut end = vec![0x7b];
    end.extend(0u16.to_le_bytes());
    end.extend(7u16.to_le_bytes());
    data.extend(header(end));
    std::fs::write(path, data).unwrap();
}

#[test]
fn rar_members_resolve_and_unsafe_names_are_rejected_before_any_payload_read() {
    let Some(_) = tool() else { return };
    let temp = tempfile::tempdir().unwrap();
    let ok = temp.path().join("ok.rar");
    rar_fixture(&ok, &[("config.txt", b"stored")]);
    let seven = SevenZip::new(&ok, &LIMITS, &CancelToken::new()).unwrap();
    assert_eq!(seven.read_config("config.txt").unwrap(), b"stored");
    for name in ["../escape.txt", "C:/escape.txt", "/rooted.txt"] {
        let unsafe_rar = temp.path().join("unsafe.rar");
        rar_fixture(&unsafe_rar, &[(name, b"malicious fixture")]);
        assert!(
            SevenZip::new(&unsafe_rar, &LIMITS, &CancelToken::new()).is_err(),
            "{name}"
        );
    }
    assert!(!temp.path().join("escape.txt").exists());
}

fn ping() -> Vec<OsString> {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    vec![
        PathBuf::from(root).join("System32").join("PING.EXE").into(),
        "-n".into(),
        "30".into(),
        "127.0.0.1".into(),
    ]
}

#[test]
fn watchdog_cancels_a_stalled_reader() {
    if !cfg!(windows) {
        return;
    }
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let timer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        trigger.cancel();
    });
    let mut process = archive_process(&ping(), &cancel, Duration::from_secs(60)).unwrap();
    let mut sink = Vec::new();
    let started = std::time::Instant::now();
    process.read_to_end(&mut sink).unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(process.finish().unwrap_err().is_cancelled());
    timer.join().unwrap();
}

#[test]
fn watchdog_enforces_the_time_limit() {
    if !cfg!(windows) {
        return;
    }
    let mut process =
        archive_process(&ping(), &CancelToken::new(), Duration::from_millis(200)).unwrap();
    let mut sink = Vec::new();
    process.read_to_end(&mut sink).unwrap();
    let error = process.finish().unwrap_err();
    assert!(error.to_string().contains("exceeded its time limit"), "{error}");
}
