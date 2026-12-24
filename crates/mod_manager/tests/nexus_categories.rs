#[path = "db_support/mod.rs"]
mod support;
#[path = "nexus_support/mod.rs"]
mod fakes;

use mod_manager::categories;
use mod_manager::nexus::NexusClient;
use mod_manager::nexus_categories::nexus_catalog;
use mod_manager::op::{CancelToken, NoCheckpoint, NoProgress, Op};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use support::atomically;

fn catalog() -> Value {
    json!([
        {"category_id": 3, "name": "Rifles", "parent_category": 2},
        {"category_id": 1, "name": "Fallout 4", "parent_category": false},
        {"category_id": 2, "name": "Weapons", "parent_category": 1},
    ])
}

fn client(rows: Value) -> (NexusClient, fakes::Fake) {
    let rows = Arc::new(Mutex::new(rows));
    let fake = fakes::Fake::new(move |_| fakes::json_response(&json!({"categories": rows.lock().unwrap().clone()})));
    (fake.client("fixture"), fake)
}

fn run(conn: &rusqlite::Connection, client: Option<&NexusClient>, game: &str, refresh: bool, merge: bool) -> mod_manager::error::Result<Value> {
    atomically(conn, |c| nexus_catalog(c, client, game, refresh, merge, &Op::none()))
}

fn entry<'a>(result: &'a Value, id: i64) -> &'a Value {
    result["categories"].as_array().unwrap().iter().find(|r| r["id"] == id).unwrap()
}

#[test]
fn full_hierarchy_cache_import_and_local_rename_survive_a_reopen() {
    let (_dir, db) = support::library();
    let conn = db.conn();
    let (client, fake) = client(catalog());
    atomically(conn, |c| categories::save(c, "My own category", &json!(0), &Op::none())).unwrap();
    let first = run(conn, Some(&client), "fallout4", true, true).unwrap();
    assert_eq!(first["imported"], 3);
    assert_eq!(fake.paths(), ["/v1/games/fallout4.json"]);
    assert_eq!(entry(&first, 3)["path"], "Fallout 4/Weapons/Rifles");
    let (items, token) = categories::inventory(conn).unwrap();
    assert!(items.iter().any(|c| c.name == "Fallout 4/Weapons"));
    atomically(conn, |c| categories::rename(c, "Fallout 4/Weapons", "Equipment", &token, &Op::none())).unwrap();

    let offline = run(conn, None, "fallout4", false, true).unwrap();
    assert_eq!(offline["imported"], 0);
    assert_eq!(entry(&offline, 3)["local_name"], "Equipment/Rifles");
    let names: std::collections::BTreeSet<_> = categories::inventory(conn).unwrap().0.into_iter().map(|c| c.name).collect();
    let expected = ["My own category", "Fallout 4", "Equipment", "Equipment/Rifles"].map(String::from);
    assert_eq!(names, expected.into_iter().collect());
}

#[test]
fn invalid_catalog_preserves_the_previous_cache_and_local_categories() {
    let doubled = {
        let mut rows = catalog();
        let first = rows[0].clone();
        rows.as_array_mut().unwrap().push(first);
        rows
    };
    for invalid in [
        json!([]),
        doubled,
        json!([{"category_id": 1, "name": "Cycle", "parent_category": 1}]),
        json!([{"category_id": 1, "name": "Missing", "parent_category": 9}]),
        json!([{"category_id": 1, "name": "", "parent_category": false}]),
    ] {
        let (_dir, db) = support::library();
        let conn = db.conn();
        let before = run(conn, Some(&client(catalog()).0), "fallout4", true, true).unwrap();
        assert!(run(conn, Some(&client(invalid.clone()).0), "fallout4", true, true).is_err(), "{invalid}");
        let after = run(conn, None, "fallout4", false, false).unwrap();
        assert_eq!(after["categories"], before["categories"]);
    }
}

#[test]
fn category_domains_stay_separate_and_a_cancel_does_not_commit() {
    let (_dir, db) = support::library();
    let conn = db.conn();
    run(conn, Some(&client(catalog()).0), "fallout4", true, true).unwrap();
    let other = json!([{"category_id": 1, "name": "Skyrim", "parent_category": false}]);
    run(conn, Some(&client(other).0), "skyrim", true, true).unwrap();
    assert_eq!(run(conn, None, "skyrim", false, false).unwrap()["categories"].as_array().unwrap().len(), 1);
    assert_eq!(run(conn, None, "fallout4", false, false).unwrap()["categories"].as_array().unwrap().len(), 3);

    let token = CancelToken::new();
    token.cancel();
    let op = Op { cancel: &token, progress: &NoProgress, checkpoint: &NoCheckpoint };
    let error = atomically(conn, |c| nexus_catalog(c, Some(&client(catalog()).0), "fallout4", true, true, &op)).unwrap_err();
    assert!(error.is_cancelled());
}
