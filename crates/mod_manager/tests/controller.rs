mod common;
mod controller_support;
mod library_support;

use mod_manager::controller::{Controller, JobState, Query};
use mod_manager::error::Result;
use mod_manager::library::ModChange;
use mod_manager::mo2_inspection::inspect;
use mod_manager::op::{CancelToken, Op};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use controller_support::*;
use library_support::{CancelAt, FailAt};

#[test]
fn destinations_overlapping_the_mo2_instance_are_refused_before_anything_is_created() {
    let dir = tempfile::tempdir().unwrap();
    let instance = common::make_mo2(dir.path());
    let preview = inspect(&instance, &CancelToken::new(), &BTreeMap::new()).unwrap();
    for destination in [
        instance.join("library"),
        instance.join("mods").join("Base").join("inner"),
        instance.parent().unwrap().to_path_buf(),
    ] {
        let error = message(Controller::validate_destination(&destination, Some(&preview)));
        assert!(error.contains("outside the MO2 instance"), "{error}");
        assert!(!destination.join(".modbox21-library.json").exists());
    }
    Controller::validate_destination(&dir.path().join("elsewhere"), Some(&preview)).unwrap();
    Controller::validate_destination(&instance, None).unwrap();
}

#[test]
fn one_job_at_a_time_and_a_running_runtime_blocks_non_runtime_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = controller(dir.path());
    let release = Arc::new(AtomicBool::new(false));
    let wait_for = release.clone();
    c.submit(
        "First",
        false,
        move |_| {
            while !wait_for.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(7)
        },
        |c, value: i32| {
            c.state.status = format!("done {value}");
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(c.state.status, "First");
    let error = message(c.submit("Second", false, |_| Ok(()), |_, _| Ok(())));
    assert_eq!(error, "Wait for the current operation to finish.");
    release.store(true, Ordering::SeqCst);
    settle(&mut c);
    assert_eq!(c.state.status, "done 7");
    assert_eq!(c.state.job_state, JobState::Completed);

    c.state.runtime.runtime_status = json!({"state": "running"});
    assert!(c.runtime_active());
    let error = message(c.submit("Blocked", false, |_| Ok(()), |_, _| Ok(())));
    assert!(error.contains("Close the running native runtime"), "{error}");
    c.submit("Allowed", true, |_| Ok(()), |_, _| Ok(())).unwrap();
    settle(&mut c);
    assert_eq!(c.state.job_state, JobState::Completed);
}

#[test]
fn a_panicking_worker_is_reported_not_propagated() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = controller(dir.path());
    c.submit("Boom", false, |_| -> Result<()> { panic!("generated") }, |_, _| Ok(())).unwrap();
    settle(&mut c);
    assert_eq!(c.state.job_state, JobState::Failed);
    assert!(c.state.error.contains("stopped unexpectedly"), "{}", c.state.error);
}

#[test]
fn committed_job_reports_the_durable_change_refreshes_and_reopening_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = imported(dir.path(), common::make_mo2(dir.path()));
    let c = &mut m.controller;
    let ids: Vec<_> = c.state.rows.iter().filter(|r| r.kind == "external").map(|r| r.id.clone()).collect();
    let review = m.library.review_migration(&ids[..1], &Op::none()).unwrap();
    c.checkpoint = Arc::new(FailAt("transactions.committed"));
    let library = m.library.clone();
    c.state.selected_id = "stale".into();
    c.state.reviews.migration_review = Some(review.clone());
    c.submit("Copy", false, move |op| library.migrate(&review, op), |_, _| Ok(())).unwrap();
    settle(c);
    assert_eq!(c.state.job_state, JobState::Committed);
    assert!(c.state.error.contains("committed"), "{}", c.state.error);
    assert!(c.state.reviews.migration_review.is_none());
    assert_eq!(c.state.status, "Change committed; reopening the library will complete recovery.");
    assert_eq!(c.state.rows.iter().filter(|r| r.kind == "owned").count(), 1);

    let root = c.library.as_ref().unwrap().root().to_path_buf();
    c.open_library(root.to_str().unwrap(), false).unwrap();
    settle(c);
    assert!(!c.recovery_report.is_empty());
    assert!(c.state.status.starts_with("Library recovered"), "{}", c.state.status);
    assert_eq!(c.state.rows.iter().filter(|r| r.kind == "owned").count(), 1);
}

fn partial_migration(outcome: &str) {
    let dir = tempfile::tempdir().unwrap();
    let mut m = imported(dir.path(), common::make_mo2(dir.path()));
    let c = &mut m.controller;
    wait(c, "the provider scan", |c| c.state.indexes.file_index.is_some());
    let ids: Vec<_> = c.state.rows.iter().filter(|r| r.kind == "external").map(|r| r.id.clone()).collect();
    assert!(ids.len() >= 2);
    let review = m.library.review_migration(&ids, &Op::none()).unwrap();
    if outcome == "failed" {
        let occupied = m.library.root().join("mods").join(&ids[1]);
        library_support::write_folder(&occupied, &[("unrelated.txt", "retain")]);
    }
    let library = m.library.clone();
    let cancelling = outcome == "cancelled";
    c.state.reviews.migration_review = Some(review.clone());
    c.submit(
        "Copy",
        false,
        move |op| {
            let cancel = CancelAt("transactions.committed", op.cancel);
            let stopping = Op { cancel: op.cancel, progress: op.progress, checkpoint: &cancel };
            library.migrate(&review, if cancelling { &stopping } else { op })
        },
        |_, _| Ok(()),
    )
    .unwrap();
    settle(c);
    let expected = if outcome == "cancelled" { JobState::Cancelled } else { JobState::Failed };
    assert_eq!(c.state.job_state, expected, "{} / {}", c.state.status, c.state.error);
    assert_eq!(c.state.rows.iter().filter(|r| r.kind == "owned").count(), 1);
    assert_eq!(c.state.origins.len(), 1);
    assert!(c.state.reviews.migration_review.is_none());
    assert!(c.state.indexes.file_index.is_none());
    let text = if outcome == "cancelled" { &c.state.status } else { &c.state.error };
    assert!(text.contains("1 / "), "{text}");
}

#[test]
fn partial_migration_cancel_and_failure_refresh_ownership_and_drop_the_file_index() {
    partial_migration("cancelled");
    partial_migration("failed");
}

#[test]
fn update_check_failures_back_off_exponentially_and_are_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = imported(dir.path(), common::make_mo2(dir.path()));
    let c = &mut m.controller;
    let mut previous = 0.0;
    for expected in [7200.0, 14400.0] {
        c.update_pending = true;
        c.submit("Check", false, |_| -> Result<()> { Err(failure("offline")) }, |_, _| Ok(())).unwrap();
        settle(c);
        assert_eq!(c.state.job_state, JobState::Failed);
        assert!(!c.update_pending);
        let wait = c.updates.next_update - c.now();
        assert!((expected - 60.0..=expected).contains(&wait), "{wait}");
        assert!(c.updates.next_update > previous);
        assert_eq!(c.updates.rate_blocked_until, c.updates.next_update);
        previous = c.updates.next_update;
    }
    c.submit("Other", false, |_| -> Result<()> { Err(failure("offline")) }, |_, _| Ok(())).unwrap();
    settle(c);
    assert_eq!(c.updates.next_update, previous, "a non-update failure leaves the schedule alone");
}

fn query(text: &str, group: &str) -> Query {
    Query { text: text.into(), group: group.into(), ..Query::default() }
}

#[test]
fn filtered_view_is_cached_until_the_rows_or_the_query_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = imported(dir.path(), common::make_mo2(dir.path()));
    let c = &mut m.controller;
    let first = c.filtered(&query("base", "")).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(c.state.rows[first[0]].name, "Base");
    assert!(Arc::ptr_eq(&first, &c.filtered(&query("BASE", "")).unwrap()));
    let id = c.state.rows[first[0]].id.clone();
    let profile = c.state.profile_id.clone();
    m.library
        .customize(&profile, &id, &ModChange { tags: Some("favorite".into()), group: Some("Custom".into()), ..Default::default() })
        .unwrap();
    assert!(Arc::ptr_eq(&first, &c.filtered(&query("base", "")).unwrap()), "rows unchanged until refresh");
    c.refresh().unwrap();
    assert!(!Arc::ptr_eq(&first, &c.filtered(&query("base", "")).unwrap()));
    let found = c.filtered(&query("favorite", "Custom")).unwrap();
    assert_eq!(c.state.rows[found[0]].id, id);
    assert!(c.filtered(&query("favorite", "Other")).unwrap().is_empty());
    let all = c.filtered(&Query::default()).unwrap();
    assert_eq!(all.len(), c.state.rows.len());
    let sorted: Vec<_> = all.iter().map(|&i| c.state.rows[i].priority).collect();
    assert!(sorted.windows(2).all(|w| w[0] <= w[1]));
    let descending = c.filtered(&Query { descending: true, ..Query::default() }).unwrap();
    assert_eq!(descending.iter().rev().copied().collect::<Vec<_>>(), *all);
    let by_name = c.filtered(&Query { sort_by: "name".into(), ..Query::default() }).unwrap();
    let names: Vec<_> = by_name.iter().map(|&i| c.state.rows[i].name.to_lowercase()).collect();
    assert!(names.windows(2).all(|w| w[0] <= w[1]));
    assert!(message(c.filtered(&Query { sort_by: "bogus".into(), ..Query::default() })).contains("Unsupported visual sort column."));
    let bogus = Query { statuses: [("bogus".to_string(), "all".to_string())].into(), ..Query::default() };
    assert!(message(c.filtered(&bogus)).contains("Unsupported mod status filter."));
    let origin = c.filtered(&Query { origin: "external".into(), ..Query::default() }).unwrap();
    assert!(origin.iter().all(|&i| c.state.rows[i].kind == "external") && !origin.is_empty());
    let enabled = c.filtered(&Query { enabled_only: true, ..Query::default() }).unwrap();
    assert!(enabled.iter().all(|&i| c.state.rows[i].enabled));
}

#[test]
fn changed_source_metadata_drops_an_open_review_and_stale_filter_caches() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = imported(dir.path(), common::make_mo2(dir.path()));
    let c = &mut m.controller;
    wait(c, "the baseline observation", |c| c.observer.index().is_some());
    let path = m.instance.join("mods").join("Base").join("meta.ini");
    let cached = c.filtered(&Query::default()).unwrap();
    assert!(Arc::ptr_eq(&cached, &c.filtered(&Query::default()).unwrap()));
    c.state.reviews.source_metadata_review = Some(mod_manager::source_metadata::Review {
        library_id: m.library.id().into(),
        profile_id: c.state.profile_id.clone(),
        mod_id: "base".into(),
        name: "Base".into(),
        profiles: 1,
        source: path.to_string_lossy().into_owned(),
        expected: String::new(),
        inputs: vec![(path.to_string_lossy().into_owned(), (0, 0, 0, 0), String::new())],
        fields: vec![],
    });
    let mut text = std::fs::read(&path).unwrap();
    text.extend(b"\nversion=changed\n");
    std::fs::write(&path, text).unwrap();
    let now = c.now();
    c.observer.invalidate(now);
    wait(c, "the changed observation", |c| c.state.reviews.source_metadata_review.is_none());
    assert_eq!(c.state.status, mod_manager::metadata_observer::REVIEW_INVALIDATED);
    assert!(!Arc::ptr_eq(&cached, &c.filtered(&Query::default()).unwrap()));
}
