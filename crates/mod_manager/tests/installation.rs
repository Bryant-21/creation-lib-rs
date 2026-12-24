mod library_support;
mod fomod_support;

use mod_manager::error::Error;
use mod_manager::installation::{
    MergeOptions, include_sources, merge, merge_preview, remap, source_tree,
};
use mod_manager::library::ModChange;
use mod_manager::op::{CancelToken, Op};
use std::collections::BTreeMap;
use std::sync::Arc;
use library_support::*;
use fomod_support::map;

fn edits(items: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
    items
        .iter()
        .map(|(k, v)| (k.to_string(), v.map(str::to_string)))
        .collect()
}

#[test]
fn manual_mapping_renames_relocates_excludes_and_preserves_sources() {
    let base = map(&[
        ("textures/a.dds", "source/a.dds"),
        ("b.esp", "source/b.esp"),
        ("readme.txt", "source/readme.txt"),
    ]);
    let changed = remap(
        &base,
        &edits(&[("textures/a.dds", Some("textures/custom/a.dds")), ("readme.txt", None)]),
        false,
        &Op::none(),
    )
    .unwrap();
    assert_eq!(
        changed,
        map(&[("textures/custom/a.dds", "source/a.dds"), ("b.esp", "source/b.esp")])
    );
    assert_eq!(base["readme.txt"], "source/readme.txt");
}

#[test]
fn additional_source_tree_and_explicit_destinations_preserve_package() {
    let dir = tempfile::tempdir().unwrap();
    let root = write_folder(
        &dir.path().join("package"),
        &[
            ("optional/extra.txt", "generated extra"),
            ("required.txt", "generated required"),
            ("hidden.mohidden", "hidden"),
            ("meta.ini", "metadata"),
        ],
    );
    let package = open_package(&root);
    let mut tree = source_tree(&package, &Op::none()).unwrap();
    let paths = |rows: &[mod_manager::trees::DataRow]| -> Vec<String> {
        rows.iter().map(|r| r.path.clone()).collect()
    };
    assert_eq!(paths(tree.visible(&[], "")), ["optional", "required.txt"]);
    assert_eq!(paths(tree.visible(&[], "extra")), ["optional", "optional/extra.txt"]);
    let base = map(&[("required.txt", "required.txt")]);
    let added = include_sources(
        &package,
        &base,
        &map(&[("custom/extra.txt", "OPTIONAL/EXTRA.TXT")]),
        &Op::none(),
    )
    .unwrap();
    assert_eq!(added["custom/extra.txt"], "optional/extra.txt");
    for extra in [
        ("required.TXT", "optional/extra.txt"),
        ("../escape", "optional/extra.txt"),
        ("extra", "missing"),
        ("extra", "meta.ini"),
        ("extra", "hidden.mohidden"),
    ] {
        let result = include_sources(&package, &base, &map(&[extra]), &Op::none());
        assert!(matches!(result, Err(Error::Invalid(_))), "{extra:?}");
    }
    let emptied = remap(&base, &edits(&[("required.txt", None)]), true, &Op::none()).unwrap();
    assert_eq!(
        include_sources(&package, &emptied, &map(&[("extra.txt", "optional/extra.txt")]), &Op::none())
            .unwrap(),
        map(&[("extra.txt", "optional/extra.txt")])
    );
    assert_eq!(
        std::fs::read_to_string(root.join("optional/extra.txt")).unwrap(),
        "generated extra"
    );
}

#[test]
fn invalid_or_stale_manual_mapping_fails() {
    let base = map(&[("a.txt", "a.txt"), ("b.txt", "b.txt")]);
    let cases: [Vec<(&str, Option<&str>)>; 5] = [
        vec![("a.txt", Some("../a.txt"))],
        vec![("a.txt", Some("A.txt")), ("b.txt", Some("a.TXT"))],
        vec![("a.txt", Some("folder")), ("b.txt", Some("folder/file"))],
        vec![("a.txt", None), ("b.txt", None)],
        vec![("changed.txt", Some("elsewhere.txt"))],
    ];
    for case in cases {
        let result = remap(&base, &edits(&case), false, &Op::none());
        assert!(matches!(result, Err(Error::Invalid(_))), "{case:?}");
    }
}

fn read(path: std::path::PathBuf) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn merge_preserves_unmatched_hidden_customization_nexus_and_full_backup() {
    let o = setup_owned();
    let clone = o.library.create_profile("Clone", &o.profile, "", &none()).unwrap().id;
    o.library
        .customize(
            &clone,
            &o.mod_id,
            &ModChange {
                enabled: Some(false),
                group: Some("Nested/Fixture".into()),
                notes: Some("keep note".into()),
                ..ModChange::default()
            },
        )
        .unwrap();
    let owned = o.library.root().join("mods").join(&o.mod_id);
    std::fs::write(owned.join("keep.ini"), "user-owned unmatched content").unwrap();
    std::fs::write(owned.join("hidden.txt.mohidden"), "hidden user-owned content").unwrap();
    std::fs::create_dir_all(owned.join("empty/nested")).unwrap();
    let review = o.library.review_owned(&o.mod_id, &none()).unwrap();
    let before = o.library.rows(&clone).unwrap().remove(0);
    let source_before = digest(&o.replacement);
    let incoming = Arc::new(open_package(&o.replacement));
    let plan = plain_plan(&incoming);
    let pairs = merge_preview(&o.library, &review, &incoming, &plan, &none()).unwrap();
    let targets: std::collections::BTreeSet<_> = pairs.iter().map(|p| p.0.as_str()).collect();
    assert_eq!(targets, ["keep.ini", "hidden.txt.mohidden", "file.txt", "extra.txt"].into());
    let id = merge(&o.library, &review, &incoming, &plan, &MergeOptions::default(), &none()).unwrap();
    assert_eq!(id, o.mod_id);
    assert_eq!(read(owned.join("file.txt")), "replacement");
    assert_eq!(read(owned.join("keep.ini")), "user-owned unmatched content");
    assert_eq!(read(owned.join("hidden.txt.mohidden")), "hidden user-owned content");
    assert!(owned.join("empty/nested").is_dir());
    let after = o.library.rows(&clone).unwrap().remove(0);
    assert_eq!(
        (&after.id, &after.group, after.enabled, after.priority, &after.notes),
        (&before.id, &before.group, before.enabled, before.priority, &before.notes)
    );
    let backup = o.library.history().unwrap().remove(0);
    assert_eq!(read(std::path::PathBuf::from(&backup.path).join("file.txt")), "original");
    assert_eq!(digest(&o.replacement), source_before);
    let review = o.library.review_owned(&o.mod_id, &none()).unwrap();
    o.library.restore(&backup.id, Some(&review), None, &none()).unwrap();
    assert_eq!(read(owned.join("file.txt")), "original");
    assert!(!owned.join("extra.txt").exists());
}

#[test]
fn merge_cancel_failure_and_stale_review_preserve_owned_content() {
    for outcome in ["cancelled", "failed", "stale"] {
        let o = setup_owned();
        let owned = o.library.root().join("mods").join(&o.mod_id);
        let review = o.library.review_owned(&o.mod_id, &none()).unwrap();
        if outcome == "stale" {
            std::fs::write(owned.join("late.ini"), "user edit after review").unwrap();
        }
        let incoming = Arc::new(open_package(&o.replacement));
        let plan = plain_plan(&incoming);
        let cancel = CancelToken::new();
        let result = match outcome {
            "cancelled" => {
                let checkpoint = CancelAt("transactions.placed", &cancel);
                merge(&o.library, &review, &incoming, &plan, &MergeOptions::default(), &op(&cancel, &checkpoint))
            }
            "failed" => {
                let checkpoint = FailAt("transactions.placed");
                merge(&o.library, &review, &incoming, &plan, &MergeOptions::default(), &op(&cancel, &checkpoint))
            }
            _ => merge(&o.library, &review, &incoming, &plan, &MergeOptions::default(), &none()),
        };
        let error = result.err().unwrap_or_else(|| panic!("{outcome}: merge succeeded"));
        match outcome {
            "cancelled" => assert!(error.is_cancelled(), "{error}"),
            "failed" => assert!(matches!(error, Error::Io(_)), "{error}"),
            _ => assert!(matches!(error, Error::Invalid(_)), "{error}"),
        }
        assert_eq!(read(owned.join("file.txt")), "original", "{outcome}");
        assert!(!owned.join("extra.txt").exists(), "{outcome}");
        assert_eq!(owned.join("late.ini").exists(), outcome == "stale", "{outcome}");
        assert!(o.library.history().unwrap().is_empty(), "{outcome}");
    }
}
