#[path = "nexus_support/mod.rs"]
mod support;

use mod_manager::error::{Error, Result};
use mod_manager::nexus::{NexusClient, NexusUser, NxmLink};
use mod_manager::nexus_reviews::*;
use mod_manager::op::{CancelToken, NoProgress};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use support::{Fake, link, status};

struct TestSession {
    client: Option<NexusClient>,
    rows: RefCell<Vec<ModRow>>,
    profile: Arc<Mutex<String>>,
    target: Arc<Mutex<String>>,
    configured_game: String,
    pending: RefCell<Vec<(LinkIdentity, NxmLink)>>,
    pins: RefCell<BTreeMap<LinkIdentity, DestinationPin>>,
    queued: RefCell<Vec<NxmLink>>,
    active: RefCell<Vec<LinkIdentity>>,
    downloads_active: bool,
    rate_blocked: bool,
}

fn row(index: u64) -> ModRow {
    ModRow {
        id: index.to_string(),
        name: format!("Fixture {index}"),
        kind: "external".into(),
        version: "1.2".into(),
        nexus_game: "fallout4".into(),
        nexus_mod_id: index + 1,
        nexus_file_id: index + 1,
    }
}

fn account(fake: &Fake) -> NexusClient {
    let mut client = fake.client("fixture-session-key");
    client.user = Some(NexusUser { user_id: 42, name: "Mock account".into(), premium: true });
    client
}

impl TestSession {
    fn new(client: Option<NexusClient>) -> Self {
        Self {
            client,
            rows: RefCell::new((0..3).map(row).collect()),
            profile: Arc::new(Mutex::new("profile".into())),
            target: Arc::new(Mutex::new(String::new())),
            configured_game: "Fallout 4".into(),
            pending: RefCell::default(),
            pins: RefCell::default(),
            queued: RefCell::default(),
            active: RefCell::default(),
            downloads_active: false,
            rate_blocked: false,
        }
    }

    fn change(&self, index: usize, edit: impl Fn(&mut ModRow)) {
        edit(&mut self.rows.borrow_mut()[index]);
    }

    fn accept(&self, raw: &str) {
        let link = link(raw);
        let (game, mod_id, file_id) = link.identity();
        let identity = (game.to_owned(), mod_id, file_id);
        let mut pending = self.pending.borrow_mut();
        pending.retain(|(known, _)| known != &identity);
        pending.push((identity, link));
    }
}

impl Session for TestSession {
    fn client(&self) -> Option<&NexusClient> {
        self.client.as_ref()
    }
    fn row(&self, mod_id: &str) -> Option<ModRow> {
        self.rows.borrow().iter().find(|row| row.id == mod_id).cloned()
    }
    fn context(&self) -> Value {
        json!({
            "user": self.client.as_ref().and_then(|c| c.user.as_ref()).map(|u| u.user_id),
            "profile": *self.profile.lock().unwrap(),
            "target": *self.target.lock().unwrap(),
            "rows": self.rows.borrow().iter().map(|r| (&r.id, &r.version, &r.nexus_game, r.nexus_mod_id, r.nexus_file_id)).collect::<Vec<_>>(),
        })
    }
    fn destination(&self) -> Destination {
        destination(&DestinationFacts {
            library: Some(("library".into(), "C:/library".into())),
            profile: Some(ProfileFacts { id: self.profile.lock().unwrap().clone(), name: "Fixture".into(), game: "fo4".into() }),
            target: None,
            configured_game_name: self.configured_game.clone(),
        })
    }
    fn pending_links(&self) -> Vec<(LinkIdentity, NxmLink)> {
        self.pending.borrow().clone()
    }
    fn pending_destination(&self, identity: &LinkIdentity) -> Option<DestinationPin> {
        self.pins.borrow().get(identity).cloned()
    }
    fn transfer_active(&self, identity: &LinkIdentity) -> bool {
        self.active.borrow().contains(identity)
    }
    fn downloads_active(&self) -> bool {
        self.downloads_active
    }
    fn rate_blocked(&self) -> bool {
        self.rate_blocked
    }
    fn schedule_download(&self, link: &NxmLink) -> Result<()> {
        if link.mod_id == 102 {
            return Err(Error::invalid("fixture refused"));
        }
        self.queued.borrow_mut().push(link.clone());
        Ok(())
    }
}

/// Records `(method, path, nexus mod id)`; answers `errors[mod id]` instead of success.
fn wire(errors: &[(u64, u16)], hook: impl Fn() + Send + Sync + 'static) -> Fake {
    let errors: BTreeMap<u64, u16> = errors.iter().copied().collect();
    Fake::new(move |request| {
        hook();
        let url = url::Url::parse(&request.url).unwrap();
        let from_path = url.path().split("/mods/").nth(1).and_then(|rest| rest.split(['/', '.']).next()?.parse().ok());
        let from_body = request.body.as_ref().and_then(|body| serde_json::from_slice::<Value>(body).ok()?["mod_id"].as_u64());
        match from_path.or(from_body).and_then(|id| errors.get(&id)) {
            Some(code) => status(*code, &[("Retry-After", "600")]),
            None => support::json_response(&json!({"message": "accepted"})),
        }
    })
}

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| v.to_string()).collect()
}

fn keys(values: &[&str]) -> Vec<ItemKey> {
    values.iter().map(|v| ItemKey::Mod(v.to_string())).collect()
}

fn run_all(session: &TestSession, plan: &BulkReview, selected: &[&str]) -> Result<BulkResult> {
    let items = bulk_validate(session, plan, &keys(selected))?;
    bulk_run(session, plan, &items, &CancelToken::new(), &NoProgress)
}

#[test]
fn review_only_reads_local_metadata_then_selected_actions_send_once() {
    for action in ["endorse", "unendorse", "track", "untrack"] {
        let fake = wire(&[], || {});
        let session = TestSession::new(Some(account(&fake)));
        let plan = bulk_account(&session, &ids(&["0", "1", "2"]), action).unwrap();
        assert!(fake.requests().is_empty());
        let result = run_all(&session, &plan, &["0", "2"]).unwrap();
        assert_eq!(fake.requests().len(), 2);
        assert_eq!(result.rows.len(), 2);
        assert!(result.rows.iter().all(|(_, state)| state.contains("refresh")));
        let methods: Vec<_> = fake.requests().iter().map(|r| r.method.clone()).collect();
        assert_eq!(methods, [if action == "untrack" { "DELETE" } else { "POST" }; 2]);
        if action == "unendorse" {
            assert!(fake.paths()[0].ends_with("/abstain.json"));
        }
    }
}

#[test]
fn auth_and_rate_failures_stop_the_following_items_with_unknown_outcome() {
    for code in [401, 403, 429] {
        let fake = wire(&[(2, code)], || {});
        let session = TestSession::new(Some(account(&fake)));
        let plan = bulk_account(&session, &ids(&["0", "1", "2"]), "endorse").unwrap();
        let result = run_all(&session, &plan, &["0", "1", "2"]).unwrap();
        assert_eq!(fake.requests().len(), 2, "{code}");
        assert!(result.stopped && result.retry_after == 600);
        assert!(result.rows[1].1.contains("unconfirmed") && result.rows[2].1 == "Not sent");
    }
}

#[test]
fn cancellation_and_context_change_keep_partial_outcomes() {
    for when in ["before", "after-first", "context-after-first"] {
        let cancel = CancelToken::new();
        let session_holder: Arc<Mutex<Option<Arc<Mutex<String>>>>> = Arc::default();
        let hook: Box<dyn Fn() + Send + Sync> = match when {
            "after-first" => {
                let cancel = cancel.clone();
                Box::new(move || cancel.cancel())
            }
            "context-after-first" => {
                let holder = session_holder.clone();
                Box::new(move || {
                    if let Some(target) = holder.lock().unwrap().as_ref() {
                        *target.lock().unwrap() = "changed".into();
                    }
                })
            }
            _ => Box::new(|| {}),
        };
        let fake = wire(&[], move || hook());
        let session = TestSession::new(Some(account(&fake)));
        *session_holder.lock().unwrap() = Some(session.target.clone());
        let plan = bulk_account(&session, &ids(&["0", "1", "2"]), "untrack").unwrap();
        let items = bulk_validate(&session, &plan, &keys(&["0", "1", "2"])).unwrap();
        if when == "before" {
            cancel.cancel();
        }
        let result = bulk_run(&session, &plan, &items, &cancel, &NoProgress).unwrap();
        let sent = usize::from(when != "before");
        assert!(result.stopped, "{when}");
        assert_eq!(fake.requests().len(), sent, "{when}");
        assert!(result.rows[sent..].iter().all(|(_, state)| state.contains("Not sent")), "{when}");
    }
}

#[test]
fn stale_account_review_rejects_before_any_request() {
    for change in ["account", "profile", "file", "version"] {
        let fake = wire(&[], || {});
        let mut session = TestSession::new(Some(account(&fake)));
        let plan = bulk_account(&session, &ids(&["0"]), "track").unwrap();
        match change {
            "account" => session.client.as_mut().unwrap().user.as_mut().unwrap().user_id = 43,
            "profile" => *session.profile.lock().unwrap() = "other".into(),
            "file" => session.change(0, |row| row.nexus_file_id = 999),
            _ => session.change(0, |row| row.version = "2".into()),
        }
        let error = bulk_validate(&session, &plan, &keys(&["0"])).unwrap_err();
        assert!(matches!(error, Error::Nexus { .. }) && error.to_string().contains("changed"), "{change}");
        assert!(fake.requests().is_empty());
    }
}

#[test]
fn duplicate_identity_deduplicates_writes_and_requires_a_version_choice() {
    let fake = wire(&[], || {});
    let session = TestSession::new(Some(account(&fake)));
    session.change(1, |row| row.nexus_mod_id = 1);
    let plan = bulk_account(&session, &ids(&["0", "1"]), "endorse").unwrap();
    let result = run_all(&session, &plan, &["0", "1"]).unwrap();
    assert_eq!(fake.requests().len(), 1);
    assert!(result.rows[1].1.contains("already sent once"));
    session.change(1, |row| row.version = "2".into());
    let plan = bulk_account(&session, &ids(&["0", "1"]), "endorse").unwrap();
    let error = bulk_validate(&session, &plan, &keys(&["0", "1"])).unwrap_err();
    assert!(error.to_string().contains("one installed version"));
    assert_eq!(bulk_validate(&session, &plan, &keys(&["1"])).unwrap().len(), 1);
}

fn dl(index: u64) -> String {
    format!("nxm://fallout4/mods/{}/files/{}?key=fixture-key-{index}&expires=4000000000&user_id=42", 100 + index, index + 1)
}

fn downloads_session() -> TestSession {
    let session = TestSession::new(Some(account(&wire(&[], || {}))));
    for index in 0..3 {
        session.accept(&dl(index));
    }
    session
}

fn link_keys(session: &TestSession) -> Vec<ItemKey> {
    session.pending.borrow().iter().map(|((g, m, f), _)| ItemKey::Link(g.clone(), *m, *f)).collect()
}

#[test]
fn bulk_downloads_queue_each_reviewed_request_and_report_refusals() {
    let session = downloads_session();
    let plan = bulk_downloads(&session).unwrap();
    assert!(plan.items.iter().all(|item| item.issue.is_empty()));
    assert_eq!((plan.kind.as_str(), plan.action.as_str()), ("downloads", "queue"));
    let result = bulk_queue(&session, &plan, &link_keys(&session)).unwrap();
    assert_eq!(result.rows.len(), 3);
    assert_eq!(session.queued.borrow().len(), 2);
    assert!(result.rows[0].1.starts_with("Queued for owned download"));
    assert_eq!(result.rows[2].1, "Not queued: fixture refused");
}

#[test]
fn unavailable_download_requests_are_blocked_in_review() {
    for problem in ["expired", "other-account", "free-bare", "wrong-game", "other-destination", "active"] {
        let mut session = TestSession::new(Some(account(&wire(&[], || {}))));
        session.accept(&dl(0));
        let identity = session.pending.borrow()[0].0.clone();
        let replacement = |edit: &dyn Fn(&mut NxmLink)| {
            let mut pending = session.pending.borrow_mut();
            edit(&mut pending[0].1);
        };
        match problem {
            "expired" => replacement(&|l| l.expires = 1),
            "other-account" => replacement(&|l| l.user_id = 43),
            "free-bare" => {
                session.client.as_mut().unwrap().user.as_mut().unwrap().premium = false;
                replacement(&|l| (l.key, l.expires, l.user_id) = (String::new(), 0, 0));
            }
            "wrong-game" => replacement(&|l| l.game = "skyrim".into()),
            "other-destination" => {
                session.pins.borrow_mut().insert(identity.clone(), ("other".into(), "other".into(), "other".into(), String::new(), "fallout4".into()));
            }
            _ => session.active.borrow_mut().push(identity.clone()),
        }
        let plan = bulk_downloads(&session).unwrap();
        assert!(!plan.items[0].issue.is_empty(), "{problem}");
        let key = ItemKey::Link(identity.0, identity.1, identity.2);
        assert!(bulk_validate(&session, &plan, &[key]).is_err(), "{problem}");
    }
}

#[test]
fn refreshing_a_browser_key_invalidates_the_download_batch_without_queueing() {
    let session = TestSession::new(Some(account(&wire(&[], || {}))));
    session.accept(&dl(0));
    let plan = bulk_downloads(&session).unwrap();
    session.accept(&dl(0).replace("fixture-key-0", "replacement-fixture-key"));
    let error = bulk_queue(&session, &plan, &link_keys(&session)).unwrap_err();
    assert!(error.to_string().contains("changed"));
    assert!(session.queued.borrow().is_empty());
}

#[test]
fn destination_resolution_and_validation() {
    let facts = DestinationFacts {
        library: Some(("lib".into(), "C:/lib".into())),
        profile: Some(ProfileFacts { id: "p".into(), name: "P".into(), game: "Skyrim Special Edition".into() }),
        target: None,
        configured_game_name: String::new(),
    };
    let skyrim = destination(&facts);
    assert!(skyrim.ready && skyrim.game == "skyrimspecialedition");
    let unknown = DestinationFacts {
        profile: Some(ProfileFacts { id: "p".into(), name: "P".into(), game: "Mystery".into() }),
        ..facts.clone()
    };
    assert!(!destination(&unknown).ready);
    let configured = DestinationFacts { configured_game_name: "Fallout 4".into(), ..unknown.clone() };
    assert_eq!(destination(&configured).game, "fallout4");
    let targeted = DestinationFacts {
        target: Some(TargetFacts { id: "t".into(), name: "T".into(), game_root: "C:/game".into() }),
        ..facts
    };
    let current = destination(&targeted);
    assert_eq!((current.game.as_str(), current.target_root.as_str()), ("fallout4", "C:/game"));
    assert_eq!(destination_pin(&current).4, "fallout4");
    destination_validate(&current, &current).unwrap();
    assert!(destination_validate(&current, &skyrim).is_err());
    assert!(destination_validate(&destination(&unknown), &destination(&unknown)).is_err());
}
