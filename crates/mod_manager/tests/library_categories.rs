#[path = "db_support/mod.rs"]
mod support;

use mod_manager::categories;
use mod_manager::op::{CancelToken, NoCheckpoint, NoProgress, Op};
use serde_json::json;
use support::{add_mod, atomically, enlist, profile};

fn seeded() -> (tempfile::TempDir, mod_manager::db::Db) {
    let (dir, db) = support::library();
    profile(db.conn(), "p");
    add_mod(db.conn(), "base", "Base", "owned");
    enlist(db.conn(), "p", "base", 0, "");
    (dir, db)
}

fn inventory(conn: &rusqlite::Connection) -> (Vec<categories::Category>, String) {
    categories::inventory(conn).unwrap()
}

fn token(conn: &rusqlite::Connection) -> String {
    inventory(conn).1
}

#[test]
fn shared_assignment_nested_rename_ids_and_removal() {
    let (_dir, db) = seeded();
    let conn = db.conn();
    atomically(conn, |c| categories::save(c, "Visual/Textures", &json!(123), &Op::none())).unwrap();
    atomically(conn, |c| categories::save(c, "Visual", &json!(0), &Op::none())).unwrap();
    atomically(conn, |c| {
        categories::assign(c, "p", vec!["base".into()], json!("Visual/Textures"), &Op::none())
    })
    .unwrap();
    let expected = token(conn);
    atomically(conn, |c| categories::rename(c, "Visual", "Appearance", &expected, &Op::none())).unwrap();
    let (items, expected) = inventory(conn);
    let textures = items.iter().find(|i| i.name == "Appearance/Textures").unwrap();
    assert_eq!(textures.nexus_id, 123);
    assert_eq!(textures.usage, 1);
    let blocked = atomically(conn, |c| categories::remove(c, "Appearance", &expected, &Op::none()));
    assert!(blocked.unwrap_err().to_string().contains("assigned mods"));
    atomically(conn, |c| categories::assign(c, "p", vec!["base".into()], json!(""), &Op::none())).unwrap();
    let expected = token(conn);
    atomically(conn, |c| categories::remove(c, "Appearance/Textures", &expected, &Op::none())).unwrap();
    let expected = token(conn);
    atomically(conn, |c| categories::remove(c, "Appearance", &expected, &Op::none())).unwrap();
    assert!(inventory(conn).0.iter().all(|i| !i.name.starts_with("Appearance")));
}

#[test]
fn unicode_casefold_update_keeps_one_canonical_category() {
    let (_dir, db) = seeded();
    let conn = db.conn();
    atomically(conn, |c| categories::save(c, "Straße/Ästhetik", &json!(123), &Op::none())).unwrap();
    atomically(conn, |c| categories::save(c, "STRASSE/ÄSTHETIK", &json!(456), &Op::none())).unwrap();
    let (items, _) = inventory(conn);
    let matching: Vec<_> = items
        .iter()
        .filter(|i| categories::fold(&i.name) == "strasse/ästhetik")
        .collect();
    assert_eq!(matching.len(), 1);
    assert_eq!(matching[0].name, "Straße/Ästhetik");
    assert_eq!(matching[0].nexus_id, 456);
}

#[test]
fn stale_collision_cancelled_and_foreign_mod_changes_are_atomic() {
    let (_dir, db) = seeded();
    let conn = db.conn();
    atomically(conn, |c| categories::save(c, "Visual/Textures", &json!(0), &Op::none())).unwrap();
    let stale = token(conn);
    atomically(conn, |c| categories::save(c, "Later", &json!(0), &Op::none())).unwrap();
    let before = inventory(conn);

    let stale_rename = atomically(conn, |c| {
        categories::rename(c, "Visual/Textures", "Other/Textures", &stale, &Op::none())
    });
    assert!(stale_rename.unwrap_err().to_string().contains("changed after review"));
    assert_eq!(inventory(conn), before);

    assert!(atomically(conn, |c| categories::save(c, "../unsafe", &json!(0), &Op::none())).is_err());
    assert_eq!(inventory(conn), before);

    let missing = atomically(conn, |c| {
        categories::assign(c, "p", vec!["missing".into()], json!("Visual"), &Op::none())
    });
    assert!(missing.unwrap_err().to_string().contains("no longer belong"));
    assert_eq!(inventory(conn), before);

    let cancel = CancelToken::new();
    cancel.cancel();
    let op = Op { cancel: &cancel, progress: &NoProgress, checkpoint: &NoCheckpoint };
    let current = token(conn);
    let cancelled = atomically(conn, |c| {
        categories::rename(c, "Visual/Textures", "Other/Textures", &current, &op)
    });
    assert!(cancelled.unwrap_err().is_cancelled());
    assert_eq!(inventory(conn), before);
}
