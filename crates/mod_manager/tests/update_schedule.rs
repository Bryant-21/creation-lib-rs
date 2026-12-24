mod library_support;

use mod_manager::library::{Library, ModRow};
use mod_manager::nexus_batch::Identity;
use mod_manager::nexus_state::{NexusFile, State};
use mod_manager::update_schedule::{Completed, Inventory, Times, UpdateSchedule};
use serde_json::json;
use std::collections::BTreeMap;
use library_support::create;

const HOURS: f64 = 6.0;

fn rows(count: u64) -> Vec<ModRow> {
    (1..=count)
        .map(|id| {
            serde_json::from_value(json!({
                "id": format!("m{id}"), "name": format!("Mod {id}"), "source": "", "kind": "external",
                "version": "", "category": "", "notes": "", "tags": "", "priority": id,
                "enabled": true, "group": "", "nexus_game": "fallout4", "nexus_mod_id": id,
            }))
            .unwrap()
        })
        .collect()
}

fn inventory<'a>(library: &'a Library, rows: &'a [ModRow], revision: u64) -> Inventory<'a> {
    Inventory {
        library: Some(library),
        profile_id: "",
        target_id: "",
        account: 42,
        rows,
        rows_revision: revision,
        update_hours: HOURS,
    }
}

/// One `tick_updates` + finished check: returns the mod ids that were requested.
fn check(
    schedule: &mut UpdateSchedule,
    inventory: &Inventory,
    times: Times,
    manual: bool,
) -> Vec<u64> {
    let ids = schedule.prepare(inventory, false, times).unwrap();
    let batch = schedule.select(&ids, manual, HOURS, times);
    schedule.begin(&batch, false);
    let versions: BTreeMap<Identity, Option<String>> = batch
        .iter()
        .map(|id| (id.clone(), Some("2".to_string())))
        .collect();
    let completed = Completed {
        versions: &versions,
        states: None,
        retry_after: 0.0,
    };
    if !batch.is_empty() {
        schedule
            .complete(inventory, &batch, &completed, times)
            .unwrap();
    }
    batch.iter().map(|(_, id)| *id).collect()
}

#[test]
fn full_automatic_sweep_continues_after_short_pause_and_resumes_on_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let rows = rows(45);
    let mut wall = 1_000_000.0;
    let mono = 50.0;
    let mut schedule = UpdateSchedule::default();
    let first = check(
        &mut schedule,
        &inventory(&library, &rows, 1),
        Times { wall, mono },
        false,
    );
    assert_eq!(first, (1..=20).collect::<Vec<_>>());
    let wait = schedule.next_update - mono;
    assert!(wait > 55.0 && wait <= 61.0, "{wait}");

    wall += 61.0;
    let mut schedule = UpdateSchedule::default();
    let times = Times { wall, mono };
    let second = check(&mut schedule, &inventory(&library, &rows, 1), times, false);
    assert_eq!(second, (21..=40).collect::<Vec<_>>());
    assert_eq!(schedule.updates.len(), 40);

    wall += 61.0;
    let times = Times { wall, mono };
    let third = check(&mut schedule, &inventory(&library, &rows, 1), times, false);
    assert_eq!(third, (41..=45).collect::<Vec<_>>());
    assert_eq!(schedule.updates.len(), 45);
    assert!(schedule.next_update - mono > 5.0 * 3600.0);
    assert!(check(&mut schedule, &inventory(&library, &rows, 1), times, false).is_empty());
}

#[test]
fn rate_backoff_survives_reopen_and_blocks_the_next_check() {
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let rows = rows(45);
    let times = Times {
        wall: 2_000_000.0,
        mono: 10.0,
    };
    let mut schedule = UpdateSchedule::default();
    schedule
        .prepare(&inventory(&library, &rows, 1), false, times)
        .unwrap();
    schedule.failed(Some(&library), 7200.0, times).unwrap();
    assert_eq!(schedule.blocked(), times.wall + 7200.0);

    let mut reopened = UpdateSchedule::default();
    reopened
        .prepare(&inventory(&library, &rows, 1), true, times)
        .unwrap();
    assert!(reopened.rate_blocked_until - times.mono > 7000.0);
    assert!(reopened.next_update - times.mono > 7000.0);
}

#[test]
fn file_states_round_trip_through_the_saved_schedule() {
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let rows = rows(1);
    let times = Times {
        wall: 4_000_000.0,
        mono: 1.0,
    };
    let id: Identity = ("fallout4".into(), 1);
    let file = |id, name: &str, category: &str| NexusFile {
        id,
        name: name.into(),
        version: "1".into(),
        category: category.into(),
    };
    let mut state = State::new(
        "fallout4",
        1,
        vec![file(10, "old", "MAIN"), file(11, "new", "MAIN")],
        vec![(10, 11)],
    );
    state.endorsement = "Endorsed".into();
    let mut schedule = UpdateSchedule::default();
    let inventory = inventory(&library, &rows, 1);
    schedule.prepare(&inventory, true, times).unwrap();
    let versions = BTreeMap::from([(id.clone(), Some("2".to_string()))]);
    let states = BTreeMap::from([(id.clone(), Some(state))]);
    let completed = Completed {
        versions: &versions,
        states: Some(&states),
        retry_after: 0.0,
    };
    schedule
        .complete(&inventory, std::slice::from_ref(&id), &completed, times)
        .unwrap();

    let mut reopened = UpdateSchedule::default();
    reopened
        .prepare(
            &inventory,
            true,
            Times {
                wall: times.wall + 61.0,
                mono: times.mono,
            },
        )
        .unwrap();
    assert_eq!(reopened.updates[&id], "2");
    let restored = &reopened.states[&id];
    assert!(restored.has_replacement(10) && !restored.has_replacement(11));
    assert_eq!(restored.endorsement, "Endorsed");
}
