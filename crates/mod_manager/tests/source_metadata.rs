mod common;
mod library_support;

use mod_manager::library::Library;
use mod_manager::mo2_inspection::inspect;
use mod_manager::op::{CancelToken, NoCheckpoint};
use mod_manager::source_metadata::{self as sync, Review};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use library_support::*;

const METADATA: &str = "[General]\nversion=3.4\nnotes=\"Source note\\nsecond line\"\ntags=visual,fixture\ncategory=1,2\ngameName=Fallout4\nmodid=987\n[installedFiles]\nsize=1\n1\\modid=987\n1\\fileid=654\n";

struct Target {
    dir: tempfile::TempDir,
    library: Library,
    profile: String,
    mod_id: String,
    source: PathBuf,
    metadata: PathBuf,
    mapping: PathBuf,
}

fn target() -> Target {
    let dir = tempfile::tempdir().unwrap();
    let source = common::make_mo2(dir.path());
    let library = create(dir.path());
    let preview = inspect(&source, &CancelToken::new(), &BTreeMap::new()).unwrap();
    library.import_mo2(&preview, None, false, &none()).unwrap();
    let profile = library.profiles().unwrap().remove(0).id;
    let row = library
        .rows(&profile)
        .unwrap()
        .into_iter()
        .find(|r| r.name == "Base")
        .unwrap();
    execute(
        &library,
        &format!(
            "UPDATE mods SET name='My alias',notes='My notes',tags='local tag' WHERE id='{}'; INSERT INTO categories VALUES ('Visual/Textures',0)",
            row.id
        ),
    );
    let metadata = source.join("mods/Base/meta.ini");
    std::fs::write(&metadata, METADATA).unwrap();
    let mapping = dir.path().join("categories.dat");
    std::fs::write(&mapping, "1|visual/Textures|0|0\n2|Gameplay/Fixture|0|0\n").unwrap();
    Target {
        dir,
        library,
        profile,
        mod_id: row.id,
        source,
        metadata,
        mapping,
    }
}

fn plan(t: &Target, mapped: bool) -> Review {
    let mapping = if mapped {
        t.mapping.to_string_lossy().into_owned()
    } else {
        String::new()
    };
    sync::review(&t.library, &t.profile, &t.mod_id, &mapping, &none()).unwrap()
}

fn apply(t: &Target, review: &Review, selected: &[&str]) -> mod_manager::error::Result<()> {
    let selected: Vec<String> = selected.iter().map(|s| s.to_string()).collect();
    sync::apply(&t.library, review, &selected, &none())
}

fn field<'a>(review: &'a Review, name: &str) -> &'a sync::Field {
    review.fields.iter().find(|f| f.name == name).unwrap()
}

fn row(t: &Target, library: &Library, profile: &str) -> mod_manager::library::ModRow {
    let _ = t;
    library
        .rows(profile)
        .unwrap()
        .into_iter()
        .find(|r| r.id == t.mod_id)
        .unwrap()
}

#[test]
fn selective_refresh_repeat_import_reopen_undo_preserves_customization_and_payloads() {
    let t = target();
    let before = t.library.rows(&t.profile).unwrap();
    let payloads = digest(&t.source);
    let reviewed = plan(&t, true);
    assert!(reviewed.profiles == 2 && reviewed.fields.iter().all(|f| f.issue.is_empty()));
    assert_eq!(field(&reviewed, "notes").value, json!("Source note\nsecond line"));
    assert_eq!(field(&reviewed, "nexus").value, json!(["fallout4", 987, 654]));
    let categories = field(&reviewed, "categories").value.clone();
    assert_eq!(categories, json!(["Visual/Textures", "Gameplay/Fixture"]));
    apply(&t, &reviewed, &["version", "categories", "nexus"]).unwrap();
    let preview = inspect(&t.source, &CancelToken::new(), &BTreeMap::new()).unwrap();
    t.library.import_mo2(&preview, None, true, &none()).unwrap();
    let (reopened, _) = Library::open(t.library.root(), false).unwrap();
    for profile in reopened.profiles().unwrap() {
        let current = row(&t, &reopened, &profile.id);
        assert_eq!(
            (current.name.as_str(), current.notes.as_str(), current.tags.as_str()),
            ("My alias", "My notes", "local tag")
        );
        assert_eq!(current.version, "3.4");
        assert_eq!(json!(current.categories), categories);
        assert_eq!(
            json!([current.nexus_game, current.nexus_mod_id, current.nexus_file_id]),
            json!(["fallout4", 987, 654])
        );
    }
    assert_eq!(
        sync::undoable(&reopened, &t.profile).unwrap(),
        BTreeSet::from([t.mod_id.clone()])
    );
    sync::undo(&reopened, &t.profile, &t.mod_id, &none()).unwrap();
    assert_eq!(reopened.rows(&t.profile).unwrap(), before);
    assert!(sync::undoable(&reopened, &t.profile).unwrap().is_empty());
    assert_eq!(digest(&t.source), payloads);
}

#[test]
fn explicit_empty_and_missing_fields_and_unresolved_categories() {
    let t = target();
    let unmapped = plan(&t, false);
    assert!(!field(&unmapped, "categories").issue.is_empty());
    assert!(field(&unmapped, "version").issue.is_empty());
    assert!(message(apply(&t, &unmapped, &["categories"])).contains("unavailable"));
    std::fs::write(&t.metadata, "[General]\nnotes=\ncategory=0\nmodid=-1\n").unwrap();
    let reviewed = plan(&t, false);
    assert!(!field(&reviewed, "version").issue.is_empty());
    assert!(!field(&reviewed, "tags").issue.is_empty());
    apply(&t, &reviewed, &["notes", "categories", "nexus"]).unwrap();
    let current = row(&t, &t.library, &t.profile);
    assert!(current.notes.is_empty() && current.version == "1.2" && current.tags == "local tag");
    assert!(current.categories.is_empty());
    assert_eq!((current.nexus_mod_id, current.nexus_file_id), (0, 0));
}

#[test]
fn invalid_source_field_is_unselectable_and_never_overwrites_local_metadata() {
    let long_version = format!("version={}", "x".repeat(201));
    let cases: Vec<(String, &str)> = vec![
        (long_version, "version"),
        ("notes=@Variant(binary)".into(), "notes"),
        ("tags=bad\\ncontrol".into(), "tags"),
        ("modid=99999999999".into(), "nexus"),
        ("modid=10\ngameName=Unknown game".into(), "nexus"),
        ("modid=10\ngameName=Fallout4\nrepository=Other".into(), "nexus"),
        ("modid=10\n[installedFiles]\nsize=129".into(), "nexus"),
        (
            "modid=10\n[installedFiles]\nsize=0\n1\\modid=10\n1\\fileid=12".into(),
            "nexus",
        ),
        ("category=99".into(), "categories"),
    ];
    for (text, name) in cases {
        let t = target();
        std::fs::write(&t.metadata, format!("[General]\n{text}\n")).unwrap();
        let before = t.library.rows(&t.profile).unwrap();
        let payloads = digest(&t.source);
        let reviewed = plan(&t, true);
        assert!(!field(&reviewed, name).issue.is_empty(), "{text}");
        assert!(message(apply(&t, &reviewed, &[name])).contains("unavailable"), "{text}");
        assert_eq!(t.library.rows(&t.profile).unwrap(), before);
        assert_eq!(digest(&t.source), payloads);
    }
}

#[test]
fn changed_inputs_or_local_context_reject_stale_refresh() {
    for change in ["metadata", "mapping", "local", "membership", "taxonomy", "source"] {
        let t = target();
        let reviewed = plan(&t, true);
        match change {
            "metadata" | "mapping" => {
                let path = if change == "metadata" { &t.metadata } else { &t.mapping };
                let mut text = std::fs::read_to_string(path).unwrap();
                text.push_str("\n; later fixture\n");
                std::fs::write(path, text).unwrap();
            }
            "membership" => execute(
                &t.library,
                &format!("UPDATE entries SET enabled=0 WHERE mod_id='{}'", t.mod_id),
            ),
            "taxonomy" => execute(&t.library, "UPDATE categories SET nexus_id=1"),
            other => execute(
                &t.library,
                &format!(
                    "UPDATE mods SET {}='later' WHERE id='{}'",
                    if other == "source" { "source" } else { "notes" },
                    t.mod_id
                ),
            ),
        }
        let before = t.library.rows(&t.profile).unwrap();
        let payloads = digest(&t.source);
        assert!(message(apply(&t, &reviewed, &["version"])).contains("changed"), "{change}");
        assert_eq!(t.library.rows(&t.profile).unwrap(), before, "{change}");
        assert_eq!(digest(&t.source), payloads, "{change}");
    }
}

#[test]
fn cancel_failure_and_commit_boundary_input_change_roll_back() {
    for phase in ["apply", "undo"] {
        for outcome in ["cancelled", "failed", "source-change"] {
            let t = target();
            let reviewed = plan(&t, true);
            if phase == "undo" {
                apply(&t, &reviewed, &["version", "notes"]).unwrap();
            }
            let before = t.library.rows(&t.profile).unwrap();
            let payloads = digest(&t.source);
            let cancel = CancelToken::new();
            let cancel_at = CancelAt("source_metadata", &cancel);
            let fail_at = FailAt("source_metadata");
            let change = At("source_metadata", || {
                std::fs::write(&t.metadata, "[General]\nversion=later\n").unwrap();
            });
            let checkpoint: &dyn mod_manager::op::Checkpoint = match outcome {
                "cancelled" => &cancel_at,
                "failed" => &fail_at,
                _ => &change,
            };
            let hooked = op(&cancel, checkpoint);
            if phase == "undo" && outcome == "source-change" {
                sync::undo(&t.library, &t.profile, &t.mod_id, &hooked).unwrap();
                assert_eq!(row(&t, &t.library, &t.profile).version, "1.2");
            } else {
                let error = if phase == "apply" {
                    sync::apply(&t.library, &reviewed, &["version".to_string()], &hooked)
                } else {
                    sync::undo(&t.library, &t.profile, &t.mod_id, &hooked)
                }
                .unwrap_err();
                match outcome {
                    "cancelled" => assert!(error.is_cancelled(), "{phase}/{outcome}"),
                    "failed" => assert!(error.to_string().contains("fixture failure")),
                    _ => assert!(error.to_string().contains("changed"), "{error}"),
                }
                assert_eq!(t.library.rows(&t.profile).unwrap(), before, "{phase}/{outcome}");
            }
            let current = digest(&t.source);
            assert_eq!(current.keys().collect::<Vec<_>>(), payloads.keys().collect::<Vec<_>>());
            if outcome != "source-change" {
                assert_eq!(current, payloads, "{phase}/{outcome}");
            }
        }
    }
    let _ = NoCheckpoint;
}

#[test]
fn malformed_duplicate_large_linked_and_missing_inputs_are_rejected() {
    let t = target();
    let large = format!("[General]\nversion={}", "x".repeat(sync::LIMIT + 1));
    for text in [
        "[General]\nversion=a\nversion=b\n".to_string(),
        "invalid metadata".to_string(),
        large,
    ] {
        std::fs::write(&t.metadata, text).unwrap();
        assert!(sync::review(&t.library, &t.profile, &t.mod_id, "", &none()).is_err());
    }
    std::fs::remove_file(&t.metadata).unwrap();
    assert!(matches!(
        sync::review(&t.library, &t.profile, &t.mod_id, "", &none()),
        Err(mod_manager::error::Error::Io(_))
    ));
    std::fs::write(&t.metadata, METADATA).unwrap();
    #[cfg(windows)]
    {
        let link = t.dir.path().join("metadata-link");
        junction(&link, t.metadata.parent().unwrap());
        let error = message(sync::review(
            &t.library,
            &t.profile,
            &t.mod_id,
            &link.join("categories.dat").to_string_lossy(),
            &none(),
        ));
        assert!(error.contains("reparse") || error.contains("Links"), "{error}");
    }
    assert!(message(apply(&t, &plan(&t, true), &[])).contains("Choose reviewed"));
    execute(&t.library, &format!("UPDATE mods SET kind='owned' WHERE id='{}'", t.mod_id));
    assert!(message(sync::review(&t.library, &t.profile, &t.mod_id, "", &none())).contains("referenced"));
    execute(&t.library, &format!("UPDATE mods SET kind='external' WHERE id='{}'", t.mod_id));
    let reviewed = plan(&t, true);
    let session = t.library.root().join("runtime/sessions/fixture");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(session.join("status.json"), r#"{"state":"running"}"#).unwrap();
    assert!(message(apply(&t, &reviewed, &["version"])).contains("runtime"));
}

#[test]
fn supported_encodings_and_qsettings_scalars() {
    let text = "[General]\nversion=2.0\nnotes=\"caf\u{e9}\\tline\"\ntags=@@literal\n";
    let utf16: Vec<u8> = [0xff, 0xfe]
        .into_iter()
        .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
        .collect();
    let cp1252: Vec<u8> = text.chars().map(|c| c as u32 as u8).collect();
    let utf8_sig: Vec<u8> = [0xef, 0xbb, 0xbf].into_iter().chain(text.bytes()).collect();
    for (name, bytes) in [("utf-8-sig", utf8_sig), ("utf-16", utf16), ("cp1252", cp1252)] {
        let t = target();
        std::fs::write(&t.metadata, bytes).unwrap();
        let reviewed = plan(&t, false);
        assert_eq!(field(&reviewed, "notes").value, json!("caf\u{e9}\tline"), "{name}");
        assert_eq!(field(&reviewed, "tags").value, json!("@literal"), "{name}");
        assert!(field(&reviewed, "notes").issue.is_empty(), "{name}");
    }
}
