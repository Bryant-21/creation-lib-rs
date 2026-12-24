#[path = "nexus_support/mod.rs"]
mod support;

use mod_manager::error::{Error, Result};
use mod_manager::nexus::{cdn_url, nexus_error};
use mod_manager::nexus_transport::{NETWORK_FAILURE, NexusResponse};
use mod_manager::op::{CancelToken, NoCheckpoint, Op};
use mod_manager::payload::{self, NexusSource};
use sha2::{Digest, Sha256};
use std::io::Read;
use support::{LINK, connected, link, md5_hex, nexus, status};

const PAYLOAD: &[u8] = b"fixture archive";

#[test]
fn account_entitlement_and_link_ownership() {
    let client = connected(&nexus(PAYLOAD, false));
    let other = link(&LINK.replace("user_id=42", "user_id=43"));
    let error = client.resolve(&other).unwrap_err();
    assert!(error.to_string().contains("another Nexus account"), "{error}");
    let bare = link("nxm://fallout4/mods/123/files/456");
    let error = client.resolve(&bare).unwrap_err();
    assert!(error.to_string().contains("Free accounts"), "{error}");
    let (file, url) = connected(&nexus(PAYLOAD, true)).resolve(&bare).unwrap();
    assert_eq!((file.file_name.as_str(), file.version.as_str()), ("Fixture.zip", "1.2"));
    assert_eq!(file.md5, md5_hex(PAYLOAD));
    assert!(url.starts_with("https://files.nexusmods.com/"));
}

#[test]
fn api_failures_do_not_leak_keys_urls_or_response_body() {
    for code in [401, 403, 404, 429, 500] {
        let fake = support::Fake::new(move |_| status(code, &[("Retry-After", "7200")]));
        let error = fake.client("fixture-session-key").connect().unwrap_err();
        let message = error.to_string();
        assert!(!message.contains("fixture-session-key"), "{code}");
        assert!(!message.contains("private response") && !message.contains("https://"), "{code}");
        assert!(matches!(error, Error::Nexus { retry_after, http_status: Some(s), .. } if retry_after == 7200.0 && s == code));
    }
}

#[test]
fn network_failure_and_untrusted_cdn_targets_are_blocked() {
    let fake = support::Fake::new(|_| Err(nexus_error(NETWORK_FAILURE)));
    let error = fake.client("fixture-session-key").connect().unwrap_err();
    assert!(error.to_string().contains("network"));
    for url in [
        "http://files.nexusmods.com/a",
        "https://nexusmods.com.evil.example/a",
        "https://127.0.0.1/a",
        // Split so the public-snapshot audit does not read the fake credentials as real ones.
        concat!("https://user:secret", "@files.nexusmods.com/a"),
    ] {
        assert!(matches!(cdn_url(url), Err(Error::Nexus { .. })), "{url}");
    }
    assert!(cdn_url("https://files.nexusmods.com/a").is_ok());
}

#[test]
fn missing_or_malformed_key_is_rejected_before_any_request() {
    let fake = nexus(PAYLOAD, false);
    for key in ["", "has space", "line\nbreak"] {
        assert!(mod_manager::nexus::NexusClient::new(key, std::sync::Arc::new(fake.clone())).is_err());
    }
    let mut client = connected(&fake);
    client.forget();
    let before = fake.requests().len();
    let error = client.mod_info("fallout4", 123).unwrap_err();
    assert!(error.to_string().contains("Connect a Nexus account"));
    assert_eq!(fake.requests().len(), before);
    assert!(client.user.is_none() && client.api_key().is_empty());
}

fn download(fake: &support::Fake, name: &str, md5: &str, op: &Op) -> (tempfile::TempDir, Result<String>) {
    let directory = tempfile::tempdir().unwrap();
    let result = fake.client("fixture-session-key").download_file(
        "https://files.nexusmods.com/a",
        &directory.path().join(name),
        md5,
        op,
    );
    (directory, result)
}

#[test]
fn download_streams_verifies_and_hashes() {
    let fake = nexus(PAYLOAD, false);
    let (directory, result) = download(&fake, "ok.zip", &md5_hex(PAYLOAD), &Op::none());
    assert_eq!(result.unwrap(), format!("{:x}", Sha256::digest(PAYLOAD)));
    assert_eq!(std::fs::read(directory.path().join("ok.zip")).unwrap(), PAYLOAD);
    let cdn = fake.requests().pop().unwrap();
    assert!(cdn.header("apikey").is_none() && !cdn.api);
    assert!(cdn.header("user-agent").unwrap().starts_with("ModBox21/"));
}

#[test]
fn download_length_checksum_and_size_failures() {
    let fake = nexus(PAYLOAD, false);
    let (_dir, result) = download(&fake, "bad.zip", &"0".repeat(32), &Op::none());
    assert!(result.unwrap_err().to_string().contains("checksum"));
    let (_dir, result) = download(&fake, "bad.zip", "short", &Op::none());
    assert!(result.unwrap_err().to_string().contains("checksum"));

    let short = support::Fake::new(|_| Ok(NexusResponse::from_bytes(200, &[("Content-Length", "100")], b"short")));
    let (_dir, result) = download(&short, "short.zip", "", &Op::none());
    assert!(result.unwrap_err().to_string().contains("complete"));

    let long = support::Fake::new(|_| Ok(NexusResponse::from_bytes(200, &[("Content-Length", "2")], b"longer")));
    let (_dir, result) = download(&long, "long.zip", "", &Op::none());
    assert!(result.unwrap_err().to_string().contains("exceeded"));

    let huge = support::Fake::new(|_| {
        Ok(NexusResponse::from_bytes(200, &[("Content-Length", &(9u64 << 30).to_string())], b"x"))
    });
    let (_dir, result) = download(&huge, "huge.zip", "", &Op::none());
    assert!(result.unwrap_err().to_string().contains("8-GiB"));

    let empty = support::Fake::new(|_| Ok(NexusResponse::from_bytes(200, &[], b"")));
    let (_dir, result) = download(&empty, "empty.zip", "", &Op::none());
    assert!(result.unwrap_err().to_string().contains("complete"));
}

struct Interrupted;
impl Read for Interrupted {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("fixture-session-key private download URL"))
    }
}

#[test]
fn interrupted_response_errors_hide_transport_details() {
    let fake = support::Fake::new(|_| Ok(NexusResponse::new(200, &[], Interrupted)));
    let (_dir, result) = download(&fake, "interrupted.zip", "", &Op::none());
    let message = result.unwrap_err().to_string();
    assert!(message.contains("interrupted") && !message.contains("fixture-session-key"));
    let error = fake.client("fixture-session-key").mod_info("fallout4", 123).unwrap_err();
    assert!(error.to_string().contains("interrupted") && !error.to_string().contains("fixture-session-key"));
}

#[test]
fn download_nexus_reuses_a_completed_download_and_cleans_up_failures() {
    let (_dir, db) = {
        let directory = tempfile::tempdir().unwrap();
        let db = mod_manager::db::Db::open(&directory.path().join("library.sqlite3"), false).unwrap();
        db.conn().execute_batch(include_str!("../src/library_schema.sql")).unwrap();
        (directory, db)
    };
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".staging")).unwrap();
    let fake = nexus(PAYLOAD, false);
    let client = connected(&fake);
    let nxm = link(LINK);
    let path = payload::download_nexus(root.path(), db.conn(), &client, &nxm, &Op::none()).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), PAYLOAD);
    let before = fake.requests().len();
    assert_eq!(payload::download_nexus(root.path(), db.conn(), &client, &nxm, &Op::none()).unwrap(), path);
    assert_eq!(fake.requests().len(), before);

    let next = link(&LINK.replace("/456?", "/457?"));
    let token = CancelToken::new();
    let progress = |_: Option<f64>, _: &str| token.cancel();
    let op = Op { cancel: &token, progress: &progress, checkpoint: &NoCheckpoint };
    let error = payload::download_nexus(root.path(), db.conn(), &client, &next, &op).unwrap_err();
    assert!(error.is_cancelled());
    let count: i64 = db.conn().query_row("SELECT count(*) FROM downloads", [], |r| r.get(0)).unwrap();
    assert_eq!(count, 1);
    let staged = std::fs::read_dir(root.path().join(".staging")).map_or(0, Iterator::count);
    assert_eq!(staged, 0);
}

#[test]
fn resolve_rejects_unsafe_filenames_and_foreign_mirrors() {
    let unsafe_name = |name: &'static str, mirror: &'static str| {
        support::Fake::new(move |request| {
            let path = request.url.split('?').next().unwrap().to_owned();
            support::json_response(&if path.ends_with("users/validate.json") {
                serde_json::json!({"user_id": 42, "name": "n", "is_premium": true})
            } else if path.ends_with("download_link.json") {
                serde_json::json!([{ "URI": mirror }])
            } else {
                serde_json::json!({"file_name": name})
            })
        })
    };
    let open = link("nxm://fallout4/mods/123/files/456");
    let good = "https://files.nexusmods.com/a";
    for (name, mirror, expect) in [
        ("../escape.zip", good, ""),
        ("tool.exe", good, "safe mod-archive"),
        ("Fixture.zip", "https://evil.example/a", "approved HTTPS CDN"),
    ] {
        let error = connected(&unsafe_name(name, mirror)).resolve_link(&open).unwrap_err();
        assert!(error.to_string().contains(expect), "{name}: {error}");
    }
}
