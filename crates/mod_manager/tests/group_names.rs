//! The Library-level runtime guard and `import_mo2` steps are not covered here.

#[path = "db_support/mod.rs"]
mod support;

use mod_manager::error::{Error, Result};
use mod_manager::op::{CancelToken, Checkpoint, NoCheckpoint, NoProgress, Op};
use mod_manager::organization;
use support::{add_mod, atomically, enlist, profile, rows};

struct FailAt(&'static str);

impl Checkpoint for FailAt {
    fn hit(&self, name: &str) -> Result<()> {
        if name == self.0 {
            Err(Error::invalid("generated group rename failure"))
        } else {
            Ok(())
        }
    }
}

fn seeded() -> (tempfile::TempDir, mod_manager::db::Db, String) {
    let (dir, db) = support::library();
    profile(db.conn(), "p");
    for (index, id) in ["m1", "m2", "m3", "m4"].iter().enumerate() {
        add_mod(db.conn(), id, id, "external");
        enlist(db.conn(), "p", id, index as i64, "");
    }
    let conn = db.conn();
    atomically(conn, |c| {
        organization::bulk(
            c,
            "p",
            vec!["m1".into(), "m2".into()],
            None,
            Some("Visual/Textures"),
            None,
            None,
            &Op::none(),
        )
    })
    .unwrap();
    atomically(conn, |c| {
        organization::bulk(
            c,
            "p",
            vec!["m3".into(), "m4".into()],
            None,
            Some("Other"),
            None,
            None,
            &Op::none(),
        )
    })
    .unwrap();
    let (_, digest) = organization::group_review(conn, "p", "Visual", &Op::none()).unwrap();
    (dir, db, digest)
}

fn groups(conn: &rusqlite::Connection) -> Vec<String> {
    rows(conn, "p")
        .iter()
        .map(|r| r["group_name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn group_and_descendants_rename_and_undo() {
    let (_dir, db, digest) = seeded();
    let conn = db.conn();
    let before = rows(conn, "p");
    let (count, _) = organization::group_review(conn, "p", "Visual", &Op::none()).unwrap();
    assert_eq!(count, 2);
    atomically(conn, |c| {
        organization::group_apply(c, "p", "Visual", "Custom", &digest, "lib", "lib", &Op::none())
    })
    .unwrap();
    assert_eq!(
        groups(conn),
        ["Custom/Textures", "Custom/Textures", "Other", "Other"]
    );
    atomically(conn, |c| organization::undo(c, "p", &Op::none())).unwrap();
    assert_eq!(rows(conn, "p"), before);
}

#[test]
fn collision_invalid_or_long_descendant_is_preserved() {
    let (_dir, db, digest) = seeded();
    let conn = db.conn();
    let before = rows(conn, "p");
    let long = "x".repeat(201);
    let long_descendant = "x".repeat(195);
    for replacement in ["Other", "other", "../Bad", "Bad\0", long.as_str(), long_descendant.as_str()] {
        let result = atomically(conn, |c| {
            organization::group_apply(c, "p", "Visual", replacement, &digest, "lib", "lib", &Op::none())
        });
        assert!(result.is_err(), "{replacement:?} should be rejected");
        assert_eq!(rows(conn, "p"), before);
    }
}

#[test]
fn stale_cancelled_and_failed_apply_preserve_changes() {
    let (_dir, db, digest) = seeded();
    let conn = db.conn();
    let before = rows(conn, "p");

    let stale = atomically(conn, |c| {
        organization::group_apply(c, "p", "Visual", "Changed", "stale", "lib", "lib", &Op::none())
    });
    assert!(stale.unwrap_err().to_string().contains("review this group again"));
    assert_eq!(rows(conn, "p"), before);

    let cancel = CancelToken::new();
    cancel.cancel();
    let op = Op {
        cancel: &cancel,
        progress: &NoProgress,
        checkpoint: &NoCheckpoint,
    };
    let cancelled = atomically(conn, |c| {
        organization::group_apply(c, "p", "Visual", "Changed", &digest, "lib", "lib", &op)
    });
    assert!(cancelled.unwrap_err().is_cancelled());
    assert_eq!(rows(conn, "p"), before);

    let failing = FailAt("organization");
    let token = CancelToken::new();
    let op = Op {
        cancel: &token,
        progress: &NoProgress,
        checkpoint: &failing,
    };
    let failed = atomically(conn, |c| {
        organization::group_apply(c, "p", "Visual", "Changed", &digest, "lib", "lib", &op)
    });
    assert!(failed
        .unwrap_err()
        .to_string()
        .contains("generated group rename failure"));
    assert_eq!(rows(conn, "p"), before);
}
