//! Archive index and archive preview, on generated containers only.

mod library_support;
mod profile_support;

use mod_manager::archive_index::{Archive, ArchiveReader, CachedArchives, build, ini_archives, preview, source_stamp, validate};
use mod_manager::conflicts::Provider;
use mod_manager::error::Result;
use mod_manager::installer_preview::PreviewKind;
use mod_manager::library::Library;
use mod_manager::op::{CancelToken, NoCheckpoint, NoProgress, Op};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use profile_support::*;

fn none() -> Op<'static> {
    Op::none()
}

fn cancelled() -> CancelToken {
    let token = CancelToken::new();
    token.cancel();
    token
}

fn op_of(token: &CancelToken) -> Op<'_> {
    Op {
        cancel: token,
        progress: &NoProgress,
        checkpoint: &NoCheckpoint,
    }
}

/// Lists a generated container the way `modkit archive list` would.
fn lister(path: &Path, _: &mod_manager::op::Op) -> Result<Value> {
    let files = bsarchive_native::list_archive_files(path).unwrap();
    Ok(json!({"format": "BA2", "file_count": files.len(), "files": files}))
}

#[test]
fn the_archive_cache_reopens_invalidates_cancels_and_rejects_unsafe_members() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path().join("library"), true).unwrap().0;
    let path = dir.path().join("Generated.ba2");
    ba2_fixture(&path, &["texture.txt"]);
    let calls = AtomicUsize::new(0);
    let reader = |_: &Path, _: &Op| -> Result<Value> {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"format": "BA2", "file_count": 1, "files": ["textures/fixture.txt"]}))
    };
    let cache = CachedArchives {
        library: &library,
        reader: Some(&reader),
    };
    assert_eq!(cache.read(&path, &none()).unwrap()["files"], json!(["textures/fixture.txt"]));
    let reopened = Library::open(library.root(), false).unwrap().0;
    let again = CachedArchives {
        library: &reopened,
        reader: Some(&reader),
    };
    assert_eq!(again.read(&path, &none()).unwrap()["file_count"], 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(b"changed fixture");
    std::fs::write(&path, bytes).unwrap();
    cache.read(&path, &none()).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let token = cancelled();
    assert!(is_cancelled(&cache.read(&path, &op_of(&token))));
    for files in [json!(["../escape"]), json!(["C:/outside"]), json!(["A.txt", "a.txt"])] {
        let data = json!({"file_count": files.as_array().unwrap().len(), "files": files});
        assert!(invalid(validate(&data)), "{data}");
    }
}

#[test]
fn a_cancel_before_the_cache_commit_leaves_no_row() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path().join("library"), true).unwrap().0;
    let path = dir.path().join("Generated.ba2");
    ba2_fixture(&path, &["texture.txt"]);
    let token = CancelToken::new();
    let reader = |_: &Path, _: &Op| -> Result<Value> {
        // The reader finishes, then the cancel arrives before the row is committed.
        token.cancel();
        Ok(json!({"format": "BA2", "file_count": 1, "files": ["texture.txt"]}))
    };
    let cache = CachedArchives {
        library: &library,
        reader: Some(&reader),
    };
    let op = Op {
        cancel: &token,
        progress: &NoProgress,
        checkpoint: &NoCheckpoint,
    };
    assert!(is_cancelled(&cache.read(&path, &op)));
    assert_eq!(library_support::count(&library, "SELECT count(*) FROM archive_metadata"), 0);
}

#[test]
fn ini_lists_honor_the_custom_override() {
    let files = json!({"Fallout4.ini": "[Archive]\nsResourceArchiveList=A.ba2,B.ba2\nsResourceArchiveList2=C.ba2\n",
                       "Fallout4Custom.ini": "[Archive]\nsResourceArchiveList=D.ba2\n"});
    assert_eq!(ini_archives(&files).unwrap(), ["D.ba2", "C.ba2"]);
}

#[test]
fn provenance_shadowing_members_ini_and_plugin_candidates() {
    let s = standalone();
    ba2_fixture(&s.game.join("Data/Base.ba2"), &["textures/shared.txt"]);
    std::fs::write(s.game.join("Data/Addon.esp"), b"generated placeholder").unwrap();
    let package = s.dir.path().join("package");
    std::fs::create_dir_all(&package).unwrap();
    ba2_fixture(&package.join("Base.ba2"), &["textures/shared.txt", "textures/owned.txt"]);
    ba2_fixture(&package.join("Addon - Main.ba2"), &["textures/shared.txt"]);
    library_support::install_folder(&s.library, &package, "Owned archive mod", &s.profile);
    s.set_files(|files| {
        files["plugins.txt"] = json!("*Addon.esp\n");
        files["Fallout4.ini"] = json!("[Archive]\nsResourceArchiveList=Base.ba2\n");
    });
    let before = library_support::digest(&s.game);
    let reader: &ArchiveReader = &lister;
    let index = build(&s.scope(), &s.profile, &none(), Some(reader), None).unwrap();
    let base: Vec<_> = index.archives.iter().filter(|a| a.name == "Base.ba2").collect();
    assert_eq!(base.len(), 2);
    assert_eq!(base.iter().filter(|a| a.selected).count(), 1);
    let chosen = base.iter().find(|a| a.selected).unwrap();
    assert_eq!(chosen.provider.name, "Owned archive mod");
    assert_eq!(chosen.activation, "listed");
    let attached = index.archives.iter().find(|a| a.name == "Addon - Main.ba2").unwrap();
    assert_eq!(attached.activation, "plugin candidate");
    assert!(attached.reason.contains("validation"));
    let common = index.members.iter().find(|m| m.path == "textures/shared.txt").unwrap();
    assert_eq!((common.candidates().len(), common.archives.len()), (2, 2));
    assert!(index.issues.iter().any(|i| i.contains("unverified")));
    assert_eq!(library_support::digest(&s.game), before);
    let token = cancelled();
    assert!(is_cancelled(&build(&s.scope(), &s.profile, &op_of(&token), Some(reader), None)));
}

#[test]
fn a_shared_source_archive_has_exactly_one_selected_provider() {
    let s = standalone();
    let source = s.dir.path().join("shared source");
    std::fs::create_dir_all(&source).unwrap();
    ba2_fixture(&source.join("Base.ba2"), &["fixture.txt"]);
    for priority in 0..2 {
        let id = format!("fixture-{priority}");
        execute(
            &s.library,
            "INSERT INTO mods(id,name,source,kind) VALUES (?,?,?,'external')",
            &[&id.as_str(), &id.as_str(), &source.to_string_lossy().as_ref()],
        );
        execute(&s.library, "INSERT INTO entries VALUES (?,?,?,1,'')", &[&s.profile.as_str(), &id.as_str(), &(priority as i64)]);
    }
    let reader = |_: &Path, _: &Op| -> Result<Value> { Ok(json!({"format": "BA2", "file_count": 1, "files": ["fixture.txt"]})) };
    let index = build(&s.scope(), &s.profile, &none(), Some(&reader), None).unwrap();
    assert_eq!(index.archives.len(), 2);
    assert_eq!(index.archives.iter().filter(|a| a.selected).count(), 1);
    assert_eq!(index.archives.iter().find(|a| a.selected).unwrap().provider.mod_id, "fixture-1");
    assert_eq!(index.members[0].archives.len(), 1);
}

fn pack(source: &Path, output: &Path, kind: &str, compress: bool) {
    bsarchive_native::archive_api::pack_archive_impl(source, output, kind, compress, 0, false, None, None, vec![], vec![]).unwrap();
}

fn archive_for(path: &Path) -> Archive {
    let (size, modified) = source_stamp(path).unwrap();
    Archive {
        name: path.file_name().unwrap().to_string_lossy().into_owned(),
        provider: Provider {
            mod_id: "fixture".into(),
            name: "Generated".into(),
            priority: 0,
            enabled: true,
            hidden: false,
            path: path.to_string_lossy().into_owned(),
            size,
            modified,
        },
        selected: true,
        activation: "listed".into(),
        reason: "fixture".into(),
        rank: 0,
        members: Vec::new(),
        format: String::new(),
    }
}

#[test]
fn native_archive_previews_are_bounded_inert_and_format_independent() {
    for kind in ["fo4og", "fo4", "tes4", "skyrim", "sse"] {
        for compressed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("source");
            std::fs::create_dir_all(source.join("docs")).unwrap();
            std::fs::write(source.join("docs/readme.txt"), "hello archive ".repeat(6000)).unwrap();
            std::fs::write(source.join("docs/binary.bin"), [0u8, 0xff].repeat(3000)).unwrap();
            let utf16: Vec<u8> = [0xFFu8, 0xFE].into_iter().chain("hello \u{263a}".encode_utf16().flat_map(|c| c.to_le_bytes())).collect();
            std::fs::write(source.join("docs/utf16.txt"), utf16).unwrap();
            image::RgbImage::from_pixel(16, 8, image::Rgb([20, 40, 60])).save(source.join("docs/art.png")).unwrap();
            let path = dir.path().join("fixture.ba2");
            pack(&source, &path, kind, compressed);
            let before = std::fs::read(&path).unwrap();
            let archive = archive_for(&path);
            let label = format!("{kind} compressed={compressed}");
            let text = preview(&archive, "DOCS/README.TXT", &none()).unwrap();
            assert!(text.kind == PreviewKind::Text && text.truncated && text.text.chars().count() == 32768, "{label}");
            let binary = preview(&archive, "docs/binary.bin", &none()).unwrap();
            assert!(binary.kind == PreviewKind::Hex && binary.truncated && binary.bytes == 6000, "{label}");
            assert_eq!(preview(&archive, "docs/utf16.txt", &none()).unwrap().text, "hello \u{263a}", "{label}");
            assert_eq!(preview(&archive, "docs/art.png", &none()).unwrap().pixels.unwrap().dimensions(), (16, 8), "{label}");
            let error = bsarchive_native::extract_one_bounded(&path, "docs/readme.txt", 1024).unwrap_err();
            assert!(error.to_lowercase().contains("preview limit") || error.contains("exceeds"), "{label}: {error}");
            assert_eq!(std::fs::read(&path).unwrap(), before, "{label}");
        }
    }
}

#[test]
fn preview_rejects_stale_missing_unsafe_and_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("fixture.txt"), "fixture").unwrap();
    let path = dir.path().join("fixture.ba2");
    pack(&source, &path, "fo4", true);
    let archive = archive_for(&path);
    for name in ["../escape", "C:/outside", "missing.txt"] {
        assert!(invalid(preview(&archive, name, &none())), "{name}");
    }
    let token = cancelled();
    assert!(is_cancelled(&preview(&archive, "fixture.txt", &op_of(&token))));
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(b"changed");
    std::fs::write(&path, bytes).unwrap();
    assert!(message(preview(&archive, "fixture.txt", &none())).contains("changed"));
}
