//! LOOT sorting of a plugin draft against fixture plugins and a fixture masterlist (no network).

use mod_manager::loot::{Draft, Lists, sort};
use mod_manager::plugin_state::{Catalog, Plugin};
use mod_manager::text::fold;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn tes4(flags: u32, masters: &[&str]) -> Vec<u8> {
    let mut body = Vec::new();
    let mut sub = |kind: &[u8], data: &[u8]| {
        body.extend_from_slice(kind);
        body.extend_from_slice(&(data.len() as u16).to_le_bytes());
        body.extend_from_slice(data);
    };
    let mut hedr = 1.0f32.to_le_bytes().to_vec();
    hedr.extend_from_slice(&0i32.to_le_bytes());
    hedr.extend_from_slice(&0x800u32.to_le_bytes());
    sub(b"HEDR", &hedr);
    for master in masters {
        sub(b"MAST", format!("{master}\0").as_bytes());
        sub(b"DATA", &[0; 8]);
    }
    let mut record = b"TES4".to_vec();
    record.extend_from_slice(&(body.len() as u32).to_le_bytes());
    record.extend_from_slice(&flags.to_le_bytes());
    record.extend_from_slice(&[0; 8]);
    record.extend_from_slice(&131u16.to_le_bytes());
    record.extend_from_slice(&[0; 2]);
    record.extend(body);
    record
}

struct Fixture {
    _dir: tempfile::TempDir,
    game: PathBuf,
    mods: PathBuf,
    catalog: Arc<Catalog>,
}

/// Fallout4.esm in game Data; A.esp, B.esp (needs A), C.esp, D.esp (inactive) in a mod folder.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let game = dir.path().join("game");
    let mods = dir.path().join("mod");
    std::fs::create_dir_all(game.join("Data")).unwrap();
    std::fs::create_dir_all(&mods).unwrap();
    let mut plugins = Vec::new();
    let mut add = |root: &Path, name: &str, flags: u32, masters: &[&str]| {
        let path = root.join(name);
        std::fs::write(&path, tes4(flags, masters)).unwrap();
        plugins.push(Plugin {
            name: name.into(),
            path: path.to_string_lossy().into_owned(),
            enabled: name != "D.esp",
            forced: name == "Fallout4.esm",
            masters: Some(masters.iter().map(|m| m.to_string()).collect()),
            ..Plugin::default()
        });
    };
    add(&game.join("Data"), "Fallout4.esm", 1, &[]);
    add(&mods, "A.esp", 0, &["Fallout4.esm"]);
    add(&mods, "B.esp", 0, &["Fallout4.esm", "A.esp"]);
    add(&mods, "C.esp", 0, &["Fallout4.esm"]);
    add(&mods, "D.esp", 0, &["Fallout4.esm"]);
    let catalog = Arc::new(Catalog { game: "fo4".into(), plugins, ..Catalog::default() });
    Fixture { _dir: dir, game, mods, catalog }
}

fn draft(f: &Fixture, order: &[&str], locked: &[(&str, usize)]) -> Draft {
    Draft {
        catalog: f.catalog.clone(),
        order: order.iter().map(|s| s.to_string()).collect(),
        active: f.catalog.plugins.iter().filter(|p| p.enabled).map(|p| fold(&p.name)).collect(),
        locked: locked.iter().map(|(n, i)| (n.to_string(), *i)).collect(),
    }
}

const MASTERLIST: &str = "\
globals:
  - type: say
    content: 'fixture general note'
plugins:
  - name: 'C.esp'
    after: [ 'B.esp' ]
    msg:
      - type: warn
        content: 'fixture warning for C'
    inc: [ 'A.esp' ]
";

#[test]
fn masterlist_rules_and_masters_reorder_only_active_slots() {
    let f = fixture();
    let list = f._dir.path().join("masterlist.yaml");
    std::fs::write(&list, MASTERLIST).unwrap();
    let lists = Lists { masterlist: list, prelude: None, userlist: None };
    let d = draft(&f, &["Fallout4.esm", "C.esp", "D.esp", "B.esp", "A.esp"], &[]);
    let sorted = sort(&d, &f.game, vec![f.mods.clone()], Some(&lists)).unwrap();
    assert_eq!(sorted.order, ["Fallout4.esm", "A.esp", "D.esp", "B.esp", "C.esp"]);
    assert_eq!(sorted.moved, 2);
    let has = |plugin: &str, level: &str, text: &str| {
        sorted.messages.iter().any(|m| m.plugin == plugin && m.level == level && m.text.contains(text))
    };
    assert!(has("", "say", "fixture general note"), "{:?}", sorted.messages);
    assert!(has("C.esp", "warn", "fixture warning for C"), "{:?}", sorted.messages);
    assert!(has("C.esp", "incompatible", "A.esp"), "{:?}", sorted.messages);
}

#[test]
fn without_a_masterlist_masters_still_load_first_and_locks_hold() {
    let f = fixture();
    let d = draft(&f, &["Fallout4.esm", "B.esp", "C.esp", "D.esp", "A.esp"], &[("C.esp", 2)]);
    let sorted = sort(&d, &f.game, vec![f.mods.clone()], None).unwrap();
    assert_eq!(sorted.masterlist, "none");
    let pos = |n: &str| sorted.order.iter().position(|v| v == n).unwrap();
    assert!(pos("A.esp") < pos("B.esp"));
    assert_eq!(pos("C.esp"), 2);
    assert_eq!(pos("D.esp"), 3);
    assert_eq!(sorted.order[0], "Fallout4.esm");
}
