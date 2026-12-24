mod common;

use mod_manager::installer_preview::{self, PreviewKind};
use mod_manager::op::{CancelToken, NoCheckpoint, NoProgress, Op};
use mod_manager::package::{self, DEFAULT_LIMITS, Limits, Package};
use mod_manager::payload::{self, CopySource, ExportFile, ExportPlan};
use std::io::Write;
use std::path::{Path, PathBuf};

fn message<T>(result: mod_manager::error::Result<T>) -> String {
    result.err().expect("expected an error").to_string()
}

fn open(path: &Path) -> Package {
    Package::open(path, &CancelToken::new(), &DEFAULT_LIMITS, true).unwrap()
}

fn write_zip(path: &Path, entries: &[(&str, &[u8], Option<u32>)]) {
    let mut archive = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, data, mode) in entries {
        let mut options = zip::write::SimpleFileOptions::default();
        if let Some(mode) = mode {
            options = options.unix_permissions(*mode);
        }
        archive.start_file(*name, options).unwrap();
        archive.write_all(data).unwrap();
    }
    archive.finish().unwrap();
}

fn read_all(package: &Package, source: &str) -> Vec<u8> {
    package
        .read(source, |stream| {
            let mut data = Vec::new();
            stream.read_to_end(&mut data)?;
            Ok(data)
        })
        .unwrap()
}

#[cfg(windows)]
fn junction(link: &Path, target: &Path) {
    let normalized = |path: &Path| path.components().collect::<PathBuf>();
    let output = std::process::Command::new("cmd.exe")
        .args(["/c", "mklink", "/J"])
        .arg(normalized(link))
        .arg(normalized(target))
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
}

fn png(directory: &Path, name: &str, width: u32, height: u32, color: [u8; 3]) -> PathBuf {
    let path = directory.join(name);
    image::RgbImage::from_pixel(width, height, image::Rgb(color))
        .save(&path)
        .unwrap();
    path
}

#[test]
fn zip_and_folder_index_the_same_files_and_stream_members() {
    for zipped in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = common::make_package(directory.path(), zipped);
        let package = open(&path);
        assert_eq!(package.config_path, "fomod/ModuleConfig.xml");
        assert_eq!(package.prefix, "");
        assert_eq!(package.files().len(), 8, "zipped={zipped}");
        assert_eq!(read_all(&package, "Base.TXT"), b"base");
        assert!(package.available("standard", true) && !package.available("missing", true));
        assert_eq!(package.sizes()["base.txt"], 4);
        let config = package.read_config().unwrap();
        assert_eq!(config, common::FOMOD_XML.as_bytes());
        let plan = package
            .plain_plan("", &CancelToken::new(), false)
            .unwrap();
        assert!(plan.contains_key("base.txt") && !plan.keys().any(|k| k.starts_with("fomod")));
    }
}

#[test]
fn archive_checks_links_duplicates_unsafe_names_and_ratio() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("bad.zip");
    let open_bad = |limits: &Limits| Package::open(&path, &CancelToken::new(), limits, true);

    let mut archive = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    archive
        .add_symlink("link.txt", "target.txt", zip::write::SimpleFileOptions::default())
        .unwrap();
    archive.finish().unwrap();
    assert!(message(open_bad(&DEFAULT_LIMITS)).starts_with("Archive contains a link or special file"));

    write_zip(&path, &[("a.txt", b"x", None), ("A.TXT", b"y", None)]);
    assert!(message(open_bad(&DEFAULT_LIMITS)).starts_with("Duplicate archive/folder path"));

    write_zip(&path, &[("../escape.txt", b"x", None)]);
    assert!(message(open_bad(&DEFAULT_LIMITS)).contains("Unsafe"));

    write_zip(&path, &[("zeros.bin", &vec![0u8; 1 << 20], None)]);
    let strict = Limits {
        ratio: 10,
        ..DEFAULT_LIMITS
    };
    assert!(message(open_bad(&strict)).starts_with("Suspicious archive expansion ratio"));
    let tiny = Limits {
        files: 0,
        ..DEFAULT_LIMITS
    };
    assert!(message(open_bad(&tiny)).starts_with("Archive entry count exceeds"));

    write_zip(&path, &[("fomod/script.py", b"x", None)]);
    assert!(message(open_bad(&DEFAULT_LIMITS)).starts_with("Executable FOMOD scripts"));
    write_zip(
        &path,
        &[("a/fomod/ModuleConfig.xml", b"<config/>", None), ("b/fomod/ModuleConfig.xml", b"<config/>", None)],
    );
    assert!(message(open_bad(&DEFAULT_LIMITS)).starts_with("Multiple FOMOD configurations"));
    std::fs::write(&path, b"plain").unwrap();
    assert!(message(open_bad(&DEFAULT_LIMITS)).starts_with("Choose an unpacked mod folder"));
}

#[test]
fn wrapped_package_reports_prefix_and_changed_sources_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("package");
    std::fs::create_dir_all(root.join("wrapper/fomod")).unwrap();
    std::fs::write(root.join("wrapper/fomod/ModuleConfig.xml"), "<config/>").unwrap();
    std::fs::write(root.join("wrapper/file.txt"), "generated").unwrap();
    let package = open(&root);
    assert_eq!(package.prefix, "wrapper/");
    assert_eq!(read_all(&package, "wrapper/file.txt"), b"generated");
    std::fs::write(root.join("wrapper/file.txt"), "generated changed").unwrap();
    let error = message(package.read("wrapper/file.txt", |_| Ok(())));
    assert_eq!(error, "Source changed after the package preview: wrapper/file.txt");
    assert!(message(package.validate_sources(&["wrapper/file.txt".into()], &CancelToken::new()))
        .starts_with("Source changed after preview"));
    std::fs::remove_file(root.join("wrapper/file.txt")).unwrap();
    assert!(message(package.validate_sources(&["wrapper/file.txt".into()], &CancelToken::new()))
        .starts_with("Source changed after preview"));

    let archive = directory.path().join("a.zip");
    write_zip(&archive, &[("file.txt", b"generated", None)]);
    let package = open(&archive);
    let mut bytes = std::fs::read(&archive).unwrap();
    bytes.extend_from_slice(b"changed archive");
    std::fs::write(&archive, bytes).unwrap();
    assert!(message(package.read("file.txt", |_| Ok(())))
        .starts_with("Archive changed after the package preview"));
}

#[cfg(windows)]
#[test]
fn payload_open_rechecks_ancestry_after_metadata_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    let payload = source.join("payload");
    std::fs::create_dir_all(&payload).unwrap();
    std::fs::write(payload.join("file.txt"), b"original fixture").unwrap();
    let target = directory.path().join("unrelated fixture");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("file.txt"), b"unrelated bytes must not be read").unwrap();
    let package = Package::open(&source, &CancelToken::new(), &DEFAULT_LIMITS, false).unwrap();
    std::fs::rename(&payload, source.join("retained original")).unwrap();
    junction(&payload, &target);
    let error = message(package.read("payload/file.txt", |_| -> mod_manager::error::Result<()> { panic!("opened an unsafe source") }));
    std::fs::remove_dir(&payload).unwrap();
    assert!(error.contains("reparse"), "{error}");
}

#[test]
fn text_binary_and_utf16_previews_are_inert() {
    let cases: [(&str, Vec<u8>, PreviewKind); 5] = [
        ("readme.txt", b"hello generated fixture".to_vec(), PreviewKind::Text),
        (
            "utf16.txt",
            [vec![0xff, 0xfe], "Generated unicode \u{263a}".encode_utf16().flat_map(u16::to_le_bytes).collect()].concat(),
            PreviewKind::Text,
        ),
        ("binary.bin", vec![0, 0xff, 5], PreviewKind::Hex),
        ("payload.html", b"<script>untrusted()</script>".to_vec(), PreviewKind::Text),
        ("empty.txt", Vec::new(), PreviewKind::Text),
    ];
    for archive in [false, true] {
        for (name, payload, kind) in &cases {
            let directory = tempfile::tempdir().unwrap();
            let path = if archive {
                let path = directory.path().join("fixture.zip");
                write_zip(&path, &[(name, payload, None)]);
                path
            } else {
                let path = directory.path().join("folder");
                std::fs::create_dir(&path).unwrap();
                std::fs::write(path.join(name), payload).unwrap();
                path
            };
            let package = open(&path);
            let preview = installer_preview::package_preview(&package, name, &CancelToken::new()).unwrap();
            assert_eq!(&preview.kind, kind, "{name} archive={archive}");
            assert_eq!(preview.bytes, payload.len());
            assert!(preview.pixels.is_none() && !preview.truncated);
        }
    }
}

#[test]
fn long_text_truncates_without_cutting_utf8_into_hex() {
    let directory = tempfile::tempdir().unwrap();
    let text = format!("{}\u{263a}{}", "a".repeat(65535), "b".repeat(100000));
    std::fs::write(directory.path().join("long.txt"), text).unwrap();
    let package = open(directory.path());
    let preview = installer_preview::package_preview(&package, "long.txt", &CancelToken::new()).unwrap();
    assert_eq!(preview.kind, PreviewKind::Text);
    assert_eq!(preview.text.chars().count(), 32768);
    assert!(preview.truncated);
}

#[test]
fn changed_cancelled_and_oversized_previews_fail() {
    for fault in ["file", "config", "archive", "delete", "cancel", "large", "bad-image"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("source");
        std::fs::create_dir_all(root.join("fomod")).unwrap();
        std::fs::write(root.join("fomod/ModuleConfig.xml"), "<config><moduleName>Fixture</moduleName></config>").unwrap();
        let name = if fault == "bad-image" { "file.png" } else { "file.txt" };
        std::fs::write(root.join(name), if fault == "bad-image" { &b"invalid image"[..] } else { b"generated" }).unwrap();
        if fault == "large" {
            std::fs::File::create(root.join(name)).unwrap().set_len(8 * 1024 * 1024 + 1).unwrap();
        }
        let mut path = root.clone();
        if fault == "archive" {
            path = directory.path().join("archive.zip");
            write_zip(&path, &[(name, b"generated", None)]);
        }
        let cancel = CancelToken::new();
        let package = open(&path);
        match fault {
            "file" => std::fs::write(root.join(name), b"generated changed").unwrap(),
            "config" => std::fs::write(root.join("fomod/ModuleConfig.xml"), "changed metadata").unwrap(),
            "delete" => std::fs::remove_file(root.join(name)).unwrap(),
            "archive" => {
                let mut bytes = std::fs::read(&path).unwrap();
                bytes.extend_from_slice(b"changed archive");
                std::fs::write(&path, bytes).unwrap();
            }
            "cancel" => cancel.cancel(),
            _ => {}
        }
        assert!(installer_preview::package_preview(&package, name, &cancel).is_err(), "{fault}");
        let names: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|n| n == "source" || n == "archive.zip"), "{fault}: {names:?}");
    }
}

#[test]
fn artwork_decodes_bounded_thumbnail_and_rejects_bad_members() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("package");
    std::fs::create_dir(&root).unwrap();
    let path = png(&root, "preview.png", 2048, 1024, [210, 160, 30]);
    let before = std::fs::read(&path).unwrap();
    let package = open(&root);
    let pixels = installer_preview::image(&package, "preview.png", &CancelToken::new()).unwrap();
    assert_eq!(pixels.dimensions(), (1024, 512));
    assert_eq!(pixels.get_pixel(0, 0).0, [210, 160, 30]);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(installer_preview::image(&package, "preview.png", &cancel).unwrap_err().is_cancelled());
    assert!(message(installer_preview::image(&package, "missing.png", &CancelToken::new())).contains("existing package member"));
    assert!(message(installer_preview::image(&package, "../outside.png", &CancelToken::new())).contains("Unsafe"));
}

#[test]
fn invalid_artwork_is_bounded() {
    for fault in ["malformed", "oversized", "stale", "huge-pixels"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("package");
        std::fs::create_dir(&root).unwrap();
        let path = if fault == "malformed" {
            let path = root.join("preview.png");
            std::fs::write(&path, b"generated invalid image").unwrap();
            path
        } else if fault == "huge-pixels" {
            png(&root, "preview.png", 4001, 4000, [0, 0, 0])
        } else {
            png(&root, "preview.png", 10, 10, [0, 0, 0])
        };
        if fault == "oversized" {
            std::fs::write(&path, vec![b'x'; 8 * 1024 * 1024 + 1]).unwrap();
        }
        let package = open(&root);
        if fault == "stale" {
            std::fs::write(&path, b"changed after package review").unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        assert!(installer_preview::image(&package, "preview.png", &CancelToken::new()).is_err(), "{fault}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn info_xml_is_bounded_plain_metadata() {
    let text = "<fomod><Name>Generated Name</Name><Author>Fixture Author</Author><Version>1.2</Version><Id>123</Id><Website>https://example.invalid/fixture</Website><Description>Inert fixture information</Description></fomod>";
    for utf16 in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("fomod")).unwrap();
        let bytes: Vec<u8> = if utf16 {
            [vec![0xff, 0xfe], text.encode_utf16().flat_map(u16::to_le_bytes).collect()].concat()
        } else {
            text.as_bytes().to_vec()
        };
        std::fs::write(directory.path().join("fomod/info.xml"), &bytes).unwrap();
        let package = open(directory.path());
        let data = installer_preview::metadata(&package, &CancelToken::new()).unwrap();
        assert_eq!(data["Name"], "Generated Name");
        assert_eq!(data["Id"], "123");
        assert_eq!(data["Author"], "Fixture Author");
        assert_eq!(std::fs::read(directory.path().join("fomod/info.xml")).unwrap(), bytes);
    }
}

#[test]
fn invalid_info_xml_never_runs_external_content() {
    for text in [
        "<bad/>",
        "<!DOCTYPE fomod [<!ENTITY unsafe SYSTEM \"file:///fixture\">]><fomod/>",
        "<fomod><Name>A</Name><Name>B</Name></fomod>",
        "<fomod><Name><script>inert</script></Name></fomod>",
    ] {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("fomod")).unwrap();
        std::fs::write(directory.path().join("fomod/info.xml"), text).unwrap();
        let package = open(directory.path());
        assert!(installer_preview::metadata(&package, &CancelToken::new()).is_err(), "{text}");
    }
    let directory = tempfile::tempdir().unwrap();
    let package = open(directory.path());
    assert!(installer_preview::metadata(&package, &CancelToken::new()).unwrap().is_empty());
}

fn op() -> (CancelToken, NoProgress, NoCheckpoint) {
    (CancelToken::new(), NoProgress, NoCheckpoint)
}

#[test]
fn copy_plan_records_size_and_sha256_and_detects_changes() {
    for zipped in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = common::make_package(directory.path(), zipped);
        let package = open(&path);
        let destination = directory.path().join("out");
        let (cancel, progress, checkpoint) = op();
        let op = Op {
            cancel: &cancel,
            progress: &progress,
            checkpoint: &checkpoint,
        };
        let sources = [CopySource {
            target: "textures/base.txt",
            package: &package,
            source: "base.txt",
        }];
        let manifest = payload::copy_plan(&sources, &destination, &op, true).unwrap();
        let copied = &manifest["textures/base.txt"];
        assert_eq!(copied.size, 4);
        assert_eq!(copied.sha256, format!("{:x}", sha2_of(b"base")));
        assert_eq!(std::fs::read(destination.join("textures/base.txt")).unwrap(), b"base");
        let again = payload::copy_plan(&sources, &destination, &op, false);
        assert!(again.is_err(), "existing outputs are never overwritten");
    }
}

fn sha2_of(data: &[u8]) -> sha2::digest::Output<sha2::Sha256> {
    use sha2::Digest;
    sha2::Sha256::digest(data)
}

#[test]
fn stage_discard_and_export_round_trip() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("library");
    std::fs::create_dir_all(root.join(".staging")).unwrap();
    let stage = payload::stage(&root).unwrap();
    assert!(stage.is_dir());
    assert!(message(payload::discard(&root, &root)).starts_with("Refused to remove"));
    assert!(message(payload::discard(&root, directory.path())).starts_with("Refused to remove"));
    payload::discard(&root, &stage).unwrap();
    assert!(!stage.exists());

    let source = directory.path().join("source.txt");
    std::fs::write(&source, b"payload").unwrap();
    let (size, modified) = package::signature(&source).unwrap();
    let plan = ExportPlan {
        profile_id: "p".into(),
        profile_name: "P".into(),
        files: [(
            "textures/a.txt".to_string(),
            ExportFile {
                target: "textures/a.txt".into(),
                path: source.to_string_lossy().into_owned(),
                size,
                modified,
            },
        )]
        .into(),
        conflicts: Default::default(),
    };
    let exported = payload::export(&root, &plan, &Op::none()).unwrap();
    assert_eq!(std::fs::read(exported.join("textures/a.txt")).unwrap(), b"payload");
    std::fs::write(&source, b"changed payload").unwrap();
    assert!(message(payload::export(&root, &plan, &Op::none())).starts_with("Source changed after the staging preview"));
    let leftovers = std::fs::read_dir(root.join(".staging")).unwrap().count();
    assert_eq!(leftovers, 0, "failed exports leave no staging folder");
    let json = serde_json::to_value(&plan).unwrap();
    assert!(json["files"]["textures/a.txt"].is_array());
}
