#[path = "nexus_support/mod.rs"]
mod support;

use mod_manager::error::Result;
use mod_manager::nexus_transport::{NexusRequest, NexusResponse};
use mod_manager::nexus_batch::{self, Identity};
use mod_manager::nexus_state::inspect;
use mod_manager::op::{CancelToken, NoProgress};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use support::{Fake, json_response, status};

fn fixture_data() -> Value {
    let files: Vec<Value> = [(1, "Old version"), (2, "Archived"), (3, "Main"), (4, "Optional")]
        .iter()
        .map(|(id, category)| {
            json!({"file_id": id, "file_name": format!("Fixture-{id}.zip"), "version": id.to_string(), "category_name": category})
        })
        .collect();
    let updates: Vec<Value> = [(1, 2), (2, 3), (1, 4)]
        .iter()
        .map(|(old, new)| json!({"old_file_id": old, "new_file_id": new}))
        .collect();
    json!({"files": files, "file_updates": updates})
}

#[derive(Clone)]
struct Wire {
    data: Arc<Mutex<Value>>,
    endorsements: Arc<Mutex<Value>>,
    tracked: Arc<Mutex<Value>>,
}

impl Wire {
    fn new() -> Self {
        Self {
            data: Arc::new(Mutex::new(fixture_data())),
            endorsements: Arc::new(Mutex::new(json!([{"domain_name": "fallout4", "mod_id": 123, "status": "Endorsed"}]))),
            tracked: Arc::new(Mutex::new(json!([{"domain_name": "fallout4", "mod_id": 123}]))),
        }
    }

    fn transport(&self) -> Fake {
        let wire = self.clone();
        Fake::new(move |request| {
            let path = request.url.split('?').next().unwrap().to_owned();
            json_response(&if path.ends_with("files.json") {
                wire.data.lock().unwrap().clone()
            } else if path.ends_with("endorsements.json") {
                wire.endorsements.lock().unwrap().clone()
            } else if path.ends_with("tracked_mods.json") && request.method == "GET" {
                wire.tracked.lock().unwrap().clone()
            } else {
                json!({"message": "Fixture accepted"})
            })
        })
    }
}

#[test]
fn files_follow_the_published_update_chain_and_read_dedicated_account_endpoints() {
    let wire = Wire::new();
    let fake = wire.transport();
    let client = fake.client("fixture-secret");
    let state = inspect(&client, "fallout4", 123, &CancelToken::new()).unwrap();
    let ids = |id| state.replacements(id).iter().map(|file| file.id).collect::<Vec<_>>();
    assert_eq!(ids(1), [3, 4]);
    assert!(ids(3).is_empty() && ids(999).is_empty());
    assert_eq!((state.endorsement.as_str(), state.tracked), ("Endorsed", Some(true)));
    assert_eq!(
        fake.paths(),
        ["/v1/games/fallout4/mods/123/files.json", "/v1/user/endorsements.json", "/v1/user/tracked_mods.json"]
    );
    assert!(state.has_replacement(1) && state.has_replacement(2) && !state.has_replacement(3));
    assert_eq!(state.cached(), [1]);
    *wire.endorsements.lock().unwrap() = json!([]);
    *wire.tracked.lock().unwrap() = json!([]);
    let state = inspect(&client, "fallout4", 123, &CancelToken::new()).unwrap();
    assert_eq!((state.endorsement.as_str(), state.tracked), ("Undecided", Some(false)));
}

#[test]
fn account_request_contract_uses_json_version_and_identity_without_url_credentials() {
    let fake = Wire::new().transport();
    let client = fake.client("fixture-secret");
    client.endorse("fallout4", 123, "1.2").unwrap();
    client.track("fallout4", 123, true).unwrap();
    client.track("fallout4", 123, false).unwrap();
    let requests = fake.requests();
    assert_eq!(requests.iter().map(|r| r.method.as_str()).collect::<Vec<_>>(), ["POST", "POST", "DELETE"]);
    let bodies: Vec<Value> = requests.iter().map(|r| serde_json::from_slice(r.body.as_ref().unwrap()).unwrap()).collect();
    assert_eq!(
        bodies,
        [json!({"Version": "1.2"}), json!({"domain_name": "fallout4", "mod_id": 123}), json!({"domain_name": "fallout4", "mod_id": 123})]
    );
    assert!(requests.iter().all(|r| r.header("content-type") == Some("application/json")));
    assert!(requests.iter().all(|r| !r.url.contains("fixture-secret")));
    assert!(requests.iter().all(|r| r.header("apikey") == Some("fixture-secret")));
    assert_eq!(fake.paths()[0], "/v1/games/fallout4/mods/123/endorse.json");
    client.unendorse("fallout4", 123, "1.2").unwrap();
    assert_eq!(fake.paths()[3], "/v1/games/fallout4/mods/123/abstain.json");
}

#[test]
fn invalid_metadata_and_account_identity_fail_without_update_inference() {
    for invalid in ["cycle", "unsafe", "duplicate", "oversized", "bad-id", "duplicate-endorsement"] {
        let wire = Wire::new();
        {
            let mut data = wire.data.lock().unwrap();
            match invalid {
                "cycle" => data["file_updates"].as_array_mut().unwrap().push(json!({"old_file_id": 3, "new_file_id": 1})),
                "unsafe" => data["files"][0]["file_name"] = json!("../escape.zip"),
                "duplicate" => {
                    let first = data["files"][0].clone();
                    data["files"].as_array_mut().unwrap().push(first);
                }
                "oversized" => {
                    let files = data["files"].as_array().unwrap().clone();
                    let big: Vec<_> = std::iter::repeat_n(files, 2501).flatten().collect();
                    data["files"] = json!(big);
                }
                "bad-id" => data["files"][0]["file_id"] = json!(true),
                _ => {
                    let mut endorsements = wire.endorsements.lock().unwrap();
                    let doubled: Vec<_> = endorsements.as_array().unwrap().iter().cycle().take(2).cloned().collect();
                    *endorsements = json!(doubled);
                }
            }
        }
        let client = wire.transport().client("fixture-secret");
        let error = inspect(&client, "fallout4", 123, &CancelToken::new());
        assert!(error.is_err(), "{invalid}");
    }
}

#[test]
fn oversized_and_invalid_api_bodies_are_rejected() {
    let big = Fake::new(|_| Ok(mod_manager::nexus_transport::NexusResponse::from_bytes(200, &[], &vec![b' '; 2 * 1024 * 1024 + 1])));
    assert!(big.client("k").mod_info("fallout4", 1).unwrap_err().to_string().contains("safety limit"));
    let junk = Fake::new(|_| Ok(mod_manager::nexus_transport::NexusResponse::from_bytes(200, &[], b"<html>")));
    assert!(junk.client("k").mod_info("fallout4", 1).unwrap_err().to_string().contains("invalid API response"));
    let empty = Fake::new(|_| Ok(mod_manager::nexus_transport::NexusResponse::from_bytes(200, &[], b"  ")));
    assert!(empty.client("k").track("fallout4", 1, true).unwrap().is_null());
}

fn identities(count: u64) -> Vec<Identity> {
    (1..=count).map(|id| ("fallout4".to_owned(), id)).collect()
}

fn batch_response(request: &NexusRequest) -> Result<NexusResponse> {
    let path = request.url.split('?').next().unwrap().to_owned();
    if path.ends_with("/files.json") {
        json_response(&fixture_data())
    } else if path.ends_with("endorsements.json") || path.ends_with("tracked_mods.json") {
        json_response(&json!([]))
    } else {
        json_response(&json!({"version": "2"}))
    }
}

fn batch_transport() -> Fake {
    Fake::new(batch_response)
}

#[test]
fn batch_reports_progress_warms_installed_replacements_and_keeps_unknowns_unknown() {
    let fake = batch_transport();
    let client = fake.client("k");
    let seen = Mutex::new(Vec::new());
    let progress = |fraction: Option<f64>, detail: &str| seen.lock().unwrap().push((fraction, detail.to_owned()));
    let installed: BTreeMap<Identity, Vec<u64>> = BTreeMap::from([(("fallout4".to_owned(), 1), vec![1, 1, 2])]);
    let batch = nexus_batch::read(&client, &identities(2), &CancelToken::new(), &progress, Some(&installed)).unwrap();
    let state = batch.states[&("fallout4".to_owned(), 1)].as_ref().unwrap();
    assert_eq!(state.cached(), [1, 2]);
    assert_eq!(batch.versions[&("fallout4".to_owned(), 1)].as_deref(), Some("2"));
    assert_eq!(state.endorsement, "Undecided");
    let seen = seen.into_inner().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1], (Some(1.0), "Read 2 of 2 Nexus mod identities".to_owned()));
}

#[test]
fn batch_stops_reading_after_an_auth_or_rate_failure_and_never_invents_facts() {
    for code in [401, 403, 429] {
        let fake = Fake::new(move |_| status(code, &[("Retry-After", "600")]));
        let batch = nexus_batch::read(&fake.client("k"), &identities(3), &CancelToken::new(), &NoProgress, None).unwrap();
        assert_eq!(fake.requests().len(), 1, "{code}");
        assert!(batch.states.values().all(Option::is_none) && batch.versions.values().all(Option::is_none));
        assert_eq!(batch.retry_after, 600);
        assert_eq!(batch.issues.len(), 1, "{code}");
    }
    let fake = Fake::new(|request| {
        if request.url.contains("/mods/2.json") {
            status(404, &[])
        } else {
            batch_response(request)
        }
    });
    let batch = nexus_batch::read(&fake.client("k"), &identities(3), &CancelToken::new(), &NoProgress, None).unwrap();
    assert_eq!(batch.versions[&("fallout4".to_owned(), 2)], None);
    assert_eq!(batch.versions[&("fallout4".to_owned(), 3)].as_deref(), Some("2"));
    assert!(batch.issues.iter().any(|issue| issue.starts_with("Mod 2 version")));
    assert!(batch.retry_after == 60);
}
