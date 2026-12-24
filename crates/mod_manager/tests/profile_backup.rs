//! Rename/customize steps are replaced by direct updates.

#[path = "db_support/mod.rs"]
mod support;

use mod_manager::op::{CancelToken, NoCheckpoint, NoProgress, Op};
use mod_manager::profile_backup::{self, ProfileHooks};
use serde_json::{Value, json};
use support::{add_mod, atomically, enlist, profile};

const HOOKS: ProfileHooks<'static> = ProfileHooks {
    target: "",
    profile_files: None,
    write_profile_fields: None,
};

fn seeded() -> (tempfile::TempDir, mod_manager::db::Db) {
    let (dir, db) = support::library();
    profile(db.conn(), "p");
    add_mod(db.conn(), "base", "Base", "external");
    enlist(db.conn(), "p", "base", 0, "");
    (dir, db)
}

fn plan_for(conn: &rusqlite::Connection, backup: &str) -> Value {
    let review = atomically(conn, |c| profile_backup::review(c, &HOOKS, "p", backup, &Op::none())).unwrap();
    json!({"expected": review.expected, "backup_digest": review.backup_digest})
}

fn history_len(conn: &rusqlite::Connection) -> usize {
    profile_backup::history(conn, "", "p").unwrap().len()
}

#[test]
fn capture_review_apply_restores_the_profile_name_and_keeps_history() {
    let (_dir, db) = seeded();
    let conn = db.conn();
    let id = atomically(conn, |c| profile_backup::capture(c, &HOOKS, "p", &Op::none())).unwrap();
    conn.execute("UPDATE profiles SET name='Changed local name' WHERE id='p'", [])
        .unwrap();
    let plan = plan_for(conn, &id);
    atomically(conn, |c| profile_backup::apply(c, &HOOKS, "p", &id, &plan, &Op::none())).unwrap();
    let name: String = conn
        .query_row("SELECT name FROM profiles WHERE id='p'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(name, "p");
    assert_eq!(history_len(conn), 2);
}

#[test]
fn cancelled_capture_and_stale_apply_fail_closed() {
    let (_dir, db) = seeded();
    let conn = db.conn();
    let cancel = CancelToken::new();
    cancel.cancel();
    let op = Op {
        cancel: &cancel,
        progress: &NoProgress,
        checkpoint: &NoCheckpoint,
    };
    let cancelled = atomically(conn, |c| profile_backup::capture(c, &HOOKS, "p", &op));
    assert!(cancelled.unwrap_err().is_cancelled());
    assert_eq!(history_len(conn), 0);

    let id = atomically(conn, |c| profile_backup::capture(c, &HOOKS, "p", &Op::none())).unwrap();
    let plan = plan_for(conn, &id);
    conn.execute("UPDATE profiles SET name='Later name' WHERE id='p'", [])
        .unwrap();
    let stale = atomically(conn, |c| profile_backup::apply(c, &HOOKS, "p", &id, &plan, &Op::none()));
    assert!(stale.unwrap_err().to_string().contains("changed after"));
}

#[test]
fn tampered_backup_and_missing_mod_fail_closed() {
    let (_dir, db) = seeded();
    let conn = db.conn();
    let id = atomically(conn, |c| profile_backup::capture(c, &HOOKS, "p", &Op::none())).unwrap();
    let plan = plan_for(conn, &id);

    let snapshot: String = conn
        .query_row("SELECT snapshot FROM profile_backups WHERE id=?", [&id], |r| r.get(0))
        .unwrap();
    let mut data: Value = serde_json::from_str(&snapshot).unwrap();
    data["name"] = json!("Changed backup");
    conn.execute(
        "UPDATE profile_backups SET snapshot=? WHERE id=?",
        [data.to_string(), id.clone()],
    )
    .unwrap();
    let tampered = atomically(conn, |c| profile_backup::apply(c, &HOOKS, "p", &id, &plan, &Op::none()));
    assert!(tampered.unwrap_err().to_string().contains("backup changed"));

    conn.execute("DELETE FROM entries WHERE mod_id='base'", []).unwrap();
    conn.execute("DELETE FROM mods WHERE id='base'", []).unwrap();
    let missing = atomically(conn, |c| profile_backup::review(c, &HOOKS, "p", &id, &Op::none()));
    assert!(missing.unwrap_err().to_string().contains("missing"));
}

