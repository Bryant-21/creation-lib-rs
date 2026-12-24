//! The browser is a closure; no page opens.

#[path = "db_support/mod.rs"]
mod support;

use mod_manager::nexus_links::{mod_page, open_game, open_mod};
use rusqlite::Connection;
use std::cell::RefCell;

fn seeded() -> (tempfile::TempDir, mod_manager::db::Db) {
    let (dir, db) = support::library();
    let conn = db.conn();
    support::profile(conn, "p");
    conn.execute("UPDATE profiles SET files=? WHERE id='p'", [r#"{"_modbox_game":"fo4"}"#]).unwrap();
    support::add_mod(conn, "m", "Mod", "external");
    support::enlist(conn, "p", "m", 0, "");
    conn.execute("UPDATE mods SET nexus_mod_id=123 WHERE id='m'", []).unwrap();
    (dir, db)
}

fn set_game(conn: &Connection, game: &str) {
    conn.execute("UPDATE mods SET nexus_game=? WHERE id='m'", [game]).unwrap();
}

#[test]
fn known_game_mod_identity_and_origin_game_open_only_static_https_pages() {
    let (_dir, db) = seeded();
    let conn = db.conn();
    let opened = RefCell::new(Vec::new());
    let open = |url: &str| {
        opened.borrow_mut().push(url.to_owned());
        true
    };
    open_game(conn, "p", &open).unwrap();
    open_mod(conn, "p", "m", &open).unwrap();
    set_game(conn, "skyrimse");
    open_mod(conn, "p", "m", &open).unwrap();
    assert_eq!(
        *opened.borrow(),
        [
            "https://www.nexusmods.com/fallout4",
            "https://www.nexusmods.com/fallout4/mods/123",
            "https://www.nexusmods.com/skyrimspecialedition/mods/123",
        ]
    );
}

#[test]
fn unknown_origin_game_and_missing_membership_never_guess_a_link() {
    let (_dir, db) = seeded();
    let conn = db.conn();
    set_game(conn, "https://unexpected.invalid/script");
    assert!(mod_page(conn, "p", "m").unwrap_err().to_string().contains("game identity"));
    conn.execute("DELETE FROM entries WHERE profile_id='p' AND mod_id='m'", []).unwrap();
    assert!(mod_page(conn, "p", "m").unwrap_err().to_string().contains("mod identity"));
}
