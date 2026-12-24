#[path = "db_support/mod.rs"]
mod support;

use mod_manager::op::Op;
use mod_manager::organization;
use support::{add_mod, atomically, enlist, profile};

fn files(conn: &rusqlite::Connection) -> serde_json::Value {
    let text: String = conn.query_row("SELECT files FROM profiles WHERE id='p'", [], |r| r.get(0)).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn toggle(conn: &rusqlite::Connection, enabled: bool) {
    atomically(conn, |c| organization::bulk(c, "p", vec!["m".into()], Some(enabled), None, None, None, &Op::none())).unwrap();
}

#[test]
fn enable_activates_new_and_known_plugins_and_disable_deactivates() {
    let (dir, db) = support::library();
    let conn = db.conn();
    profile(conn, "p");
    let initial = serde_json::json!({
        "_modbox_game": "fo4",
        "plugins.txt": "*Fallout4.esm\n*Other.esp\nA.esp\n",
        "loadorder.txt": "Fallout4.esm\nOther.esp\nA.esp\n",
    });
    conn.execute("UPDATE profiles SET files=? WHERE id='p'", [initial.to_string()]).unwrap();
    add_mod(conn, "m", "m", "external");
    let source = dir.path().join("mod");
    std::fs::create_dir(&source).unwrap();
    for name in ["A.esp", "B.esm"] {
        std::fs::write(source.join(name), b"x").unwrap();
    }
    conn.execute("UPDATE mods SET source=? WHERE id='m'", [source.to_string_lossy().as_ref()]).unwrap();
    enlist(conn, "p", "m", 0, "");
    conn.execute("UPDATE entries SET enabled=0", []).unwrap();

    toggle(conn, true);
    let f = files(conn);
    // B.esm is new and joins after the masters; A.esp keeps its slot and is activated.
    assert_eq!(f["loadorder.txt"], "Fallout4.esm\nB.esm\nOther.esp\nA.esp\n");
    assert_eq!(f["plugins.txt"], "*Fallout4.esm\n*B.esm\n*Other.esp\n*A.esp\n");

    toggle(conn, false);
    assert_eq!(files(conn)["plugins.txt"], "*Fallout4.esm\n*Other.esp\n");
    assert_eq!(files(conn)["loadorder.txt"], "Fallout4.esm\nB.esm\nOther.esp\nA.esp\n");

    toggle(conn, true);
    assert_eq!(files(conn)["plugins.txt"], "*Fallout4.esm\n*B.esm\n*Other.esp\n*A.esp\n");
}
