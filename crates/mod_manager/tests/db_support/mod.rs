#![allow(dead_code)]

use mod_manager::db::Db;
use mod_manager::error::Result;
use rusqlite::Connection;
use serde_json::Value;

const SCHEMA: &str = include_str!("../../src/library_schema.sql");

/// A fresh library database with the schema and the `mods` columns added by `library_schema`.
pub fn library() -> (tempfile::TempDir, Db) {
    let directory = tempfile::tempdir().unwrap();
    let db = Db::open(&directory.path().join("library.sqlite3"), false).unwrap();
    db.conn().execute_batch(SCHEMA).unwrap();
    for (name, definition) in [
        ("nexus_game", "TEXT NOT NULL DEFAULT ''"),
        ("nexus_mod_id", "INTEGER NOT NULL DEFAULT 0"),
        ("nexus_file_id", "INTEGER NOT NULL DEFAULT 0"),
        ("manifest", "TEXT NOT NULL DEFAULT ''"),
        ("categories_json", "TEXT NOT NULL DEFAULT ''"),
    ] {
        db.conn()
            .execute_batch(&format!("ALTER TABLE mods ADD COLUMN {name} {definition}"))
            .unwrap();
    }
    (directory, db)
}

pub fn profile(conn: &Connection, id: &str) {
    conn.execute(
        "INSERT INTO profiles(id,name,source,files) VALUES (?,?,'','{}')",
        [id, id],
    )
    .unwrap();
}

pub fn add_mod(conn: &Connection, id: &str, name: &str, kind: &str) {
    conn.execute(
        "INSERT INTO mods(id,name,source,kind,category,categories_json) VALUES (?,?,'',?,'','')",
        [id, name, kind],
    )
    .unwrap();
}

pub fn enlist(conn: &Connection, profile: &str, mod_id: &str, priority: i64, group: &str) {
    conn.execute(
        "INSERT INTO entries(profile_id,mod_id,priority,enabled,group_name) VALUES (?,?,?,1,?)",
        rusqlite::params![profile, mod_id, priority, group],
    )
    .unwrap();
}

/// Runs a writer as one transaction: commits on success, rolls back on error. The native writers
/// open their own `BEGIN IMMEDIATE`, so the test owns the commit.
pub fn atomically<T>(conn: &Connection, body: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let value = body(conn);
    if value.is_ok() {
        conn.execute_batch("COMMIT").unwrap();
    } else {
        let _ = conn.execute_batch("ROLLBACK");
    }
    value
}

pub fn rows(conn: &Connection, profile: &str) -> Vec<Value> {
    mod_manager::organization::entries(conn, profile).unwrap()
}
