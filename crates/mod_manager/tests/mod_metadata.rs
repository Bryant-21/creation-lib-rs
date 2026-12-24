#[path = "db_support/mod.rs"]
mod support;

use mod_manager::metadata;
use mod_manager::op::Op;
use mod_manager::organization;
use serde_json::{Value, json};
use support::{add_mod, atomically, enlist, profile, rows};

fn seeded() -> (tempfile::TempDir, mod_manager::db::Db) {
    let (dir, db) = support::library();
    profile(db.conn(), "p");
    profile(db.conn(), "other");
    add_mod(db.conn(), "ext", "External", "external");
    db.conn()
        .execute(
            "UPDATE mods SET source='C:/mods/ext', nexus_game='fallout4', nexus_mod_id=123, nexus_file_id=456 WHERE id='ext'",
            [],
        )
        .unwrap();
    add_mod(db.conn(), "sep", "Separator", "separator");
    enlist(db.conn(), "p", "ext", 0, "");
    enlist(db.conn(), "p", "sep", 1, "");
    (dir, db)
}

fn name_of(conn: &rusqlite::Connection, id: &str) -> String {
    conn.query_row("SELECT name FROM mods WHERE id=?", [id], |r| r.get(0))
        .unwrap()
}

#[test]
fn invalid_titles_never_change_metadata() {
    let (_dir, db) = seeded();
    let conn = db.conn();
    let (_, expected) = metadata::name_review(conn, "p", "ext", &Op::none()).unwrap();
    let long = "x".repeat(201);
    for name in ["", "   ", long.as_str(), "newline\nname"] {
        let result = atomically(conn, |c| {
            metadata::name_apply(c, "p", "ext", name, &expected, false, &Op::none())
        });
        assert!(result.is_err(), "{name:?} should be rejected");
        assert_eq!(name_of(conn, "ext"), "External");
    }
}

#[test]
fn stale_title_target_is_not_overwritten() {
    let (_dir, db) = seeded();
    let conn = db.conn();
    for change in [
        "UPDATE mods SET name='changed' WHERE id='ext'",
        "UPDATE mods SET source='changed' WHERE id='ext'",
        "DELETE FROM entries WHERE profile_id='p' AND mod_id='ext'",
    ] {
        let (_, expected) = metadata::name_review(conn, "p", "ext", &Op::none()).unwrap();
        conn.execute_batch(change).unwrap();
        let before = rows(conn, "p");
        let result = atomically(conn, |c| {
            metadata::name_apply(c, "p", "ext", "Unexpected replacement", &expected, false, &Op::none())
        });
        assert!(result.is_err(), "{change} should make the review stale");
        assert_eq!(rows(conn, "p"), before);
        conn.execute_batch("UPDATE mods SET name='External', source='C:/mods/ext' WHERE id='ext'")
            .unwrap();
        conn.execute("INSERT OR IGNORE INTO entries(profile_id,mod_id,priority,enabled,group_name) VALUES ('p','ext',0,1,'')", [])
            .unwrap();
    }
}

#[test]
fn shared_fields_round_trip_and_normalize() {
    assert_eq!(
        metadata::field_value("version", json!(" 2.4-local ")).unwrap(),
        json!("2.4-local")
    );
    assert_eq!(
        metadata::field_value("notes", json!("first\nsecond")).unwrap(),
        json!("first\nsecond")
    );
    assert_eq!(
        metadata::field_value("category", json!("Textures\nVisual/Other\ntextures")).unwrap(),
        json!(["Textures", "Visual/Other"])
    );
    assert_eq!(metadata::field_value("priority", json!("9")).unwrap(), json!(9));
}

#[test]
fn field_edits_persist_and_invalid_values_leave_state_unchanged() {
    let (_dir, db) = seeded();
    let conn = db.conn();
    let (_, expected) = metadata::review(conn, "p", "ext", "version", &Op::none()).unwrap();
    atomically(conn, |c| {
        metadata::apply(c, "p", "ext", "version", json!(" 2.4-local "), &expected, "lib", "lib", &Op::none())
    })
    .unwrap();
    let version: String = conn
        .query_row("SELECT version FROM mods WHERE id='ext'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, "2.4-local");

    let before = rows(conn, "p");
    let (_, expected) = metadata::review(conn, "p", "ext", "notes", &Op::none()).unwrap();
    let long_notes = "x".repeat(16385);
    let invalid: [(&str, Value); 4] = [
        ("version", json!("x".repeat(201))),
        ("notes", json!(long_notes)),
        ("notes", json!("bad\u{0}")),
        ("category", json!("../bad")),
    ];
    for (field, value) in invalid {
        let result = atomically(conn, |c| {
            metadata::apply(c, "p", "ext", field, value, &expected, "lib", "lib", &Op::none())
        });
        assert!(result.is_err(), "{field} should reject the value");
        assert_eq!(rows(conn, "p"), before);
    }
}

#[test]
fn priority_is_profile_local_and_undoable() {
    let (_dir, db) = seeded();
    let conn = db.conn();
    add_mod(conn, "third", "Third", "external");
    enlist(conn, "p", "third", 2, "");
    enlist(conn, "other", "ext", 0, "");
    let before = rows(conn, "p");
    let unchanged_other = rows(conn, "other");
    let (_, expected) = metadata::review(conn, "p", "ext", "priority", &Op::none()).unwrap();
    atomically(conn, |c| {
        metadata::apply(c, "p", "ext", "priority", json!("2"), &expected, "lib", "lib", &Op::none())
    })
    .unwrap();
    let moved = rows(conn, "p");
    assert_eq!(moved.last().unwrap()["mod_id"], "ext");
    assert_eq!(rows(conn, "other"), unchanged_other);
    atomically(conn, |c| organization::undo(c, "p", &Op::none())).unwrap();
    assert_eq!(rows(conn, "p"), before);
}
