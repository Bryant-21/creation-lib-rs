mod library_support;
mod profile_support;

use mod_manager::archive_index::{Archive, ArchiveReader, ini_settings};
use mod_manager::combined_data::{CandidateKind, build, resolve};
use mod_manager::conflicts::{FileEntry, FileIndex, Provider, rows_signature};
use mod_manager::error::Result;
use mod_manager::library::ModRow;
use mod_manager::op::{CancelToken, NoCheckpoint, NoProgress, Op};
use mod_manager::status::{AccountState, Accounts, Inspected, Updates, badges, file_states, inventory, local_matches, scan};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use profile_support::*;

fn none() -> Op<'static> {
    Op::none()
}

fn row(id: &str, name: &str, priority: i64, group: &str, kind: &str) -> ModRow {
    ModRow {
        id: id.into(),
        name: name.into(),
        source: "generated/source".into(),
        kind: kind.into(),
        version: "1".into(),
        category: String::new(),
        notes: String::new(),
        tags: String::new(),
        priority,
        enabled: true,
        group: group.into(),
        nexus_game: String::new(),
        nexus_mod_id: 0,
        nexus_file_id: 0,
        categories: Vec::new(),
    }
}

fn plain(id: &str, name: &str, priority: i64) -> ModRow {
    row(id, name, priority, "", "external")
}

fn nexus(mut row: ModRow, mod_id: i64, file_id: i64) -> ModRow {
    row.nexus_game = "fallout4".into();
    row.nexus_mod_id = mod_id;
    row.nexus_file_id = file_id;
    row
}

fn provider(name: &str, priority: i64, enabled: bool, hidden: bool) -> Provider {
    Provider {
        mod_id: name.into(),
        name: name.into(),
        priority,
        enabled,
        hidden,
        path: name.into(),
        size: 1,
        modified: 1,
    }
}

fn of(row: &ModRow, enabled: bool) -> Provider {
    Provider {
        mod_id: row.id.clone(),
        name: row.name.clone(),
        priority: row.priority,
        enabled,
        hidden: false,
        path: format!("{}/file.txt", row.source),
        size: 1,
        modified: 1,
    }
}

fn archive(name: &str, rank: i64, selected: bool, activation: &str) -> Arc<Archive> {
    Arc::new(Archive {
        name: name.into(),
        provider: provider(name, 0, true, false),
        selected,
        activation: activation.into(),
        reason: "Generated".into(),
        rank,
        members: vec!["textures/shared.txt".into()],
        format: "BA2".into(),
    })
}

fn candidate(name: &str, rank: i64) -> Arc<Archive> {
    archive(name, rank, true, "plugin candidate")
}

#[test]
fn effective_ini_empty_override_and_loose_over_archive_prediction() {
    let settings = ini_settings(&json!({
        "Fallout4.ini": "[Archive]\nbInvalidateOlderFiles=0\nsResourceDataDirsFinal=STRINGS\\\n",
        "Fallout4Custom.ini": "[archive]\nbInvalidateOlderFiles=1\nsResourceDataDirsFinal=\n"
    }))
    .unwrap();
    let loose = FileEntry {
        path: "textures/shared.txt".into(),
        providers: vec![
            provider("base", -1, true, false),
            provider("mod", 1, true, false),
            provider("disabled", 2, false, false),
            provider("hidden", 3, true, true),
        ],
    };
    let archives = [candidate("A - Main.ba2", 1), candidate("B - Main.ba2", 2)];
    let result = resolve(&loose.path, Some(&loose), &archives, &settings, "fo4");
    let winner = result.winner.as_ref().unwrap();
    assert!(winner.kind == CandidateKind::Loose && winner.provider.name == "mod");
    assert_eq!(result.active().len(), 4);
    for unknown in [
        BTreeMap::new(),
        BTreeMap::from([("binvalidateolderfiles".into(), "0".into()), ("sresourcedatadirsfinal".into(), String::new())]),
        BTreeMap::from([("binvalidateolderfiles".into(), "1".into()), ("sresourcedatadirsfinal".into(), "STRINGS\\".into())]),
    ] {
        assert!(resolve(&loose.path, Some(&loose), &archives, &unknown, "fo4").winner.is_none());
    }
}

#[test]
fn archive_order_ambiguity_inactive_and_other_game() {
    let archives = [archive("Base.ba2", 0, true, "listed"), candidate("First - Main.ba2", 2), candidate("Last - Main.ba2", 3)];
    let empty = BTreeMap::new();
    let result = resolve("shared.txt", None, &archives, &empty, "fo4");
    assert_eq!(result.winner.as_ref().unwrap().archive.as_ref().unwrap().name, "Last - Main.ba2");
    assert!(result.reason.contains("predicted"));
    let mut tied = archives.to_vec();
    tied.push(candidate("Tie - Textures.ba2", 3));
    assert!(resolve("shared.txt", None, &tied, &empty, "fo4").winner.is_none());
    assert!(resolve("shared.txt", None, &[candidate("Weird - Extra.ba2", 1)], &empty, "fo4").winner.is_none());
    assert!(resolve("shared.txt", None, &archives, &empty, "skyrimse").winner.is_none());
    let loose = FileEntry {
        path: "shared.txt".into(),
        providers: vec![provider("owned", 0, true, false)],
    };
    let unselected = Arc::new(Archive {
        selected: false,
        ..(*archives[2]).clone()
    });
    let result = resolve(&loose.path, Some(&loose), &[unselected], &empty, "fo4");
    assert_eq!(result.winner.as_ref().unwrap().provider.name, "owned");
    assert_eq!(result.active().len(), 1);
}

fn lister(path: &Path, _: &Op) -> Result<Value> {
    let files = bsarchive_native::list_archive_files(path).unwrap();
    Ok(json!({"format": "BA2", "file_count": files.len(), "files": files}))
}

#[test]
fn generated_archive_and_loose_union_repeat_and_cancel() {
    let s = standalone();
    ba2_fixture(&s.game.join("Data/Base.ba2"), &["textures/shared.txt", "meshes/archive-only.txt"]);
    std::fs::create_dir_all(s.game.join("Data/textures")).unwrap();
    std::fs::write(s.game.join("Data/textures/shared.txt"), "generated").unwrap();
    s.set_files(|files| {
        files["Fallout4.ini"] = json!("[Archive]\nsResourceArchiveList=Base.ba2\n");
        files["Fallout4Custom.ini"] = json!("[Archive]\nbInvalidateOlderFiles=1\nsResourceDataDirsFinal=\n");
    });
    let before = library_support::digest(&s.game);
    let reader: &ArchiveReader = &lister;
    let mut index = build(&s.scope(), &s.profile, &none(), Some(reader), None, None).unwrap();
    let shared = index.entries().find(|e| e.path == "textures/shared.txt").unwrap();
    assert_eq!(shared.active().len(), 2);
    assert_eq!(shared.winner.as_ref().unwrap().kind, CandidateKind::Loose);
    let archived = index.entries().find(|e| e.path == "meshes/archive-only.txt").unwrap();
    assert_eq!(archived.winner.as_ref().unwrap().kind, CandidateKind::Archive);
    assert!(archived.loose.is_none());
    assert_eq!(archived.winner.as_ref().unwrap().name(), "Game Data | Base.ba2");
    let rows = index.tree.visible(&[], "archive-only");
    assert!(rows.iter().any(|r| r.path.ends_with("archive-only.txt")));
    let again = build(&s.scope(), &s.profile, &none(), Some(reader), None, None).unwrap();
    assert_eq!(
        again.entries().map(|e| e.path).collect::<Vec<_>>(),
        index.entries().map(|e| e.path).collect::<Vec<_>>()
    );
    assert!(index.issues.iter().any(|i| i.contains("metadata predictions")));
    assert_eq!(library_support::digest(&s.game), before);
    let token = CancelToken::new();
    token.cancel();
    let op = Op {
        cancel: &token,
        progress: &NoProgress,
        checkpoint: &NoCheckpoint,
    };
    assert!(is_cancelled(&build(&s.scope(), &s.profile, &op, Some(reader), None, None)));
}

struct Account {
    endorsement: &'static str,
    tracked: Option<bool>,
    replaces: Vec<(i64, i64)>,
}

impl AccountState for Account {
    fn endorsement(&self) -> &str {
        self.endorsement
    }
    fn tracked(&self) -> Option<bool> {
        self.tracked
    }
    fn replacements(&self, file_id: i64) -> Vec<i64> {
        self.replaces.iter().filter(|(old, _)| *old == file_id).map(|(_, new)| *new).collect()
    }
}

fn synthetic() -> (Vec<ModRow>, FileIndex, Accounts<Account>) {
    let rows = vec![
        row("anchor", "Group", 0, "Root", "separator"),
        nexus(row("a", "A", 1, "Root/Sub", "external"), 123, 1),
        nexus(row("b", "B", 2, "Root/Sub", "external"), 124, 3),
        row("c", "C", 3, "Other", "external"),
        plain("empty", "Empty", 4),
        ModRow { source: String::new(), ..plain("missing", "Missing", 5) },
        ModRow { enabled: false, ..plain("off", "Off", 6) },
    ];
    let index = FileIndex::new(
        "p".into(),
        "Fixture".into(),
        vec![
            FileEntry { path: "shared.txt".into(), providers: vec![of(&rows[1], true), of(&rows[2], true)] },
            FileEntry { path: "alone.txt".into(), providers: vec![of(&rows[1], true)] },
            FileEntry { path: "c.txt".into(), providers: vec![of(&rows[3], true)] },
            FileEntry { path: "off.txt".into(), providers: vec![of(&rows[6], false)] },
        ],
        Vec::new(),
        rows_signature(&rows),
        Vec::new(),
        None,
    );
    let accounts = Accounts::from([
        (("fallout4".to_string(), 123), Account { endorsement: "Endorsed", tracked: Some(true), replaces: vec![(1, 2)] }),
        (("fallout4".to_string(), 124), Account { endorsement: "Abstained", tracked: Some(false), replaces: vec![] }),
    ]);
    (rows, index, accounts)
}

#[test]
fn stale_partial_inventory_and_unknown_account_are_not_positive_results() {
    let (rows, index, accounts) = synthetic();
    let partial = FileIndex::new(
        index.profile_id.clone(),
        index.profile_name.clone(),
        index.files.clone(),
        vec!["Unavailable source inventory".into()],
        index.signature.clone(),
        Vec::new(),
        None,
    );
    let result = inventory(&rows, Some(Inspected::from(&partial)), &Updates::new(), &accounts);
    assert_eq!(result["a"]["conflicts"], "unknown");
    assert_eq!(result["b"]["conflicts"], "unknown");
    let mut changed = rows.clone();
    changed[1].enabled = false;
    let none_yet = Accounts::<Account>::new();
    let result = inventory(&changed, Some(Inspected::from(&index)), &Updates::new(), &none_yet);
    assert_eq!(result["a"]["conflicts"], "unknown");
    assert_eq!(result["a"]["updates"], "unknown");
    assert_eq!(result["a"]["endorsement"], "unknown");
    assert_eq!(result["a"]["tracking"], "unknown");
}

/// low < middle < high < alone, with a disabled "off" below `alone`.
fn providers(s: &Standalone) -> std::path::PathBuf {
    let root = s.dir.path().join("providers");
    let layout: [(&str, &[&str], bool); 5] = [
        ("low", &["shared/a.txt"], true),
        ("middle", &["shared/a.txt", "shared/b.txt"], true),
        ("high", &["shared/b.txt"], true),
        ("alone", &["unique.txt"], true),
        ("off", &["shared/a.txt"], false),
    ];
    for (priority, (id, names, enabled)) in layout.into_iter().enumerate() {
        provider_mod(s, &root, id, names, priority as i64, enabled);
    }
    root
}

use profile_support::provider as provider_mod;

fn conflict_column(s: &Standalone, index: &mod_manager::status::StatusIndex) -> BTreeMap<String, String> {
    let rows = s.library.rows(&s.profile).unwrap();
    inventory(&rows, Some(Inspected::from(index)), &Updates::new(), &Accounts::<Account>::new())
        .into_iter()
        .map(|(id, state)| (id, state["conflicts"].clone()))
        .collect()
}

#[test]
fn the_scan_reports_conflict_states_and_notices_source_changes() {
    let s = standalone();
    let root = providers(&s);
    let published = std::sync::atomic::AtomicUsize::new(0);
    let publish = |_: &mod_manager::status::StatusIndex| {
        published.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    };
    let (status, combined) = scan(&s.scope(), &s.profile, &none(), &publish, None, None).unwrap();
    assert_eq!(published.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(status.measured && !status.partial, "{:?}", status.issues);
    assert!(combined.is_some());
    let expected: BTreeMap<String, String> = [("low", "loses"), ("middle", "mixed"), ("high", "wins"), ("alone", "uncontested"), ("off", "inactive")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    assert_eq!(conflict_column(&s, &status), expected);
    assert!(local_matches(&status, &s.library.rows(&s.profile).unwrap()));
    s.library
        .customize(&s.profile, "middle", &mod_manager::library::ModChange { enabled: Some(false), ..Default::default() })
        .unwrap();
    assert!(!local_matches(&status, &s.library.rows(&s.profile).unwrap()));
    let (next, _) = scan(&s.scope(), &s.profile, &none(), &publish, None, None).unwrap();
    assert_eq!(conflict_column(&s, &next)["low"], "uncontested");
    std::fs::remove_file(root.join("alone/unique.txt")).unwrap();
    let (last, _) = scan(&s.scope(), &s.profile, &none(), &publish, None, None).unwrap();
    assert_eq!(conflict_column(&s, &last)["alone"], "empty");
}

#[test]
fn applicable_archive_members_and_unresolved_precedence_are_explicit() {
    let s = standalone();
    let root = providers(&s);
    ba2_fixture(&root.join("low/Low.ba2"), &["archive/shared.txt"]);
    ba2_fixture(&root.join("middle/Middle.ba2"), &["archive/shared.txt"]);
    s.set_files(|files| {
        files["Fallout4.ini"] = json!("[Archive]\nsResourceArchiveList=Low.ba2,Middle.ba2\n");
    });
    let reader: &ArchiveReader = &lister;
    let publish = |_: &mod_manager::status::StatusIndex| {};
    let (status, combined) = scan(&s.scope(), &s.profile, &none(), &publish, Some(reader), None).unwrap();
    let combined = combined.unwrap();
    assert_eq!(combined.archives.members.len(), 1);
    assert!(status.states["low"].contains("loses") && status.states["middle"].contains("wins"));
    let states = file_states(Some(Inspected::from(&status)));
    let rows = s.library.rows(&s.profile).unwrap();
    let middle = rows.iter().find(|r| r.id == "middle").unwrap();
    let badge = badges::<Account>(middle, Some(Inspected::from(&status)), &states, &Updates::new(), None, "").0;
    assert!(badge.description.contains("applicable archive members") && badge.description.contains("predictions"));
    assert_eq!(library_support::count(&s.library, "SELECT COUNT(*) FROM archive_metadata"), 2);
    std::fs::create_dir_all(root.join("alone/archive")).unwrap();
    std::fs::write(root.join("alone/archive/shared.txt"), b"loose competitor").unwrap();
    s.set_files(|files| {
        files["Fallout4Custom.ini"] = json!("[Archive]\nbInvalidateOlderFiles=0\nsResourceDataDirsFinal=STRINGS\\\n");
    });
    let (partial, _) = scan(&s.scope(), &s.profile, &none(), &publish, Some(reader), None).unwrap();
    assert!(partial.partial && partial.states["alone"].contains("unresolved"));
    assert_eq!(conflict_column(&s, &partial)["alone"], "unknown");
}

#[test]
fn a_missing_source_keeps_observed_status_as_partial() {
    let s = standalone();
    providers(&s);
    s.library
        .customize(&s.profile, "off", &mod_manager::library::ModChange { enabled: Some(false), ..Default::default() })
        .unwrap();
    execute(&s.library, "UPDATE mods SET source=? WHERE id='off'", &[&s.dir.path().join("missing").to_string_lossy().as_ref()]);
    let publish = |_: &mod_manager::status::StatusIndex| {};
    let (status, _) = scan(&s.scope(), &s.profile, &none(), &publish, None, None).unwrap();
    assert!(status.partial);
    let column = conflict_column(&s, &status);
    assert_eq!(column["middle"], "mixed");
    assert_eq!(column["off"], "unavailable");
    let rows = s.library.rows(&s.profile).unwrap();
    let middle = rows.iter().find(|r| r.id == "middle").unwrap();
    let states = status.states.clone();
    let badge = badges::<Account>(middle, Some(Inspected::from(&status)), &states, &Updates::new(), None, "").0;
    assert!(badge.text == "W/L" && badge.description.contains("Partial inventory"));
}
