#[path = "db_support/mod.rs"]
mod support;

use mod_manager::op::{CancelToken, NoCheckpoint, NoProgress, Op};
use mod_manager::organization;
use support::{add_mod, atomically, enlist, profile, rows};

fn seeded() -> (tempfile::TempDir, mod_manager::db::Db) {
    let (dir, db) = support::library();
    profile(db.conn(), "p");
    for (index, id) in ["m1", "m2", "m3"].iter().enumerate() {
        add_mod(db.conn(), id, id, "external");
        enlist(db.conn(), "p", id, index as i64, "");
    }
    (dir, db)
}

#[test]
fn bulk_move_group_enable_then_undo_restores_rows() {
    let (_dir, db) = seeded();
    let conn = db.conn();
    let before = rows(conn, "p");
    let selected = vec!["m1".to_string(), "m2".to_string()];
    atomically(conn, |c| {
        organization::bulk(
            c,
            "p",
            selected.clone(),
            Some(false),
            Some("Custom/Textures"),
            Some(2),
            None,
            &Op::none(),
        )
    })
    .unwrap();
    let after = rows(conn, "p");
    let ids: Vec<&str> = after.iter().map(|r| r["mod_id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["m3", "m1", "m2"]);
    for row in after.iter().filter(|r| r["mod_id"] == "m1" || r["mod_id"] == "m2") {
        assert_eq!(row["enabled"], 0);
        assert_eq!(row["group_name"], "Custom/Textures");
    }
    atomically(conn, |c| organization::undo(c, "p", &Op::none())).unwrap();
    assert_eq!(rows(conn, "p"), before);
}

#[test]
fn cancel_and_stale_undo_preserve_later_changes() {
    let (_dir, db) = seeded();
    let conn = db.conn();
    let group = atomically(conn, |c| {
        organization::separator(c, "p", "Visual", "Visual", &Op::none())
    })
    .unwrap();
    let before = rows(conn, "p");
    let cancel = CancelToken::new();
    cancel.cancel();
    let op = Op {
        cancel: &cancel,
        progress: &NoProgress,
        checkpoint: &NoCheckpoint,
    };
    let cancelled = atomically(conn, |c| {
        organization::bulk(c, "p", vec![group.clone()], None, Some("Changed"), None, None, &op)
    });
    assert!(cancelled.unwrap_err().is_cancelled());
    assert_eq!(rows(conn, "p"), before);

    atomically(conn, |c| organization::separator(c, "p", "Later", "Later", &Op::none())).unwrap();
    conn.execute(
        "UPDATE entries SET group_name='External edit' WHERE profile_id='p' AND mod_id=?",
        [&group],
    )
    .unwrap();
    let stale = atomically(conn, |c| organization::undo(c, "p", &Op::none()));
    assert!(stale.unwrap_err().to_string().contains("changed after"));
    let edited = rows(conn, "p")
        .into_iter()
        .find(|r| r["mod_id"] == group.as_str())
        .unwrap();
    assert_eq!(edited["group_name"], "External edit");
}
