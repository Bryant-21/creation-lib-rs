use mod_manager::error::Error;
use mod_manager::nexus::{mod_identity, parse_nxm};
use serde_json::json;

const LINK: &str =
    "nxm://fallout4/mods/123/files/456?key=fixture-key&expires=4000000000&user_id=42";

#[test]
fn link_identity_label_and_expiry() {
    let link = parse_nxm(LINK).unwrap();
    assert_eq!(link.identity(), ("fallout4", 123, 456));
    assert_eq!(link.label(), "fallout4 / mod 123 / file 456");
    assert!(!link.label().contains(&link.key));
    assert_eq!((link.expires, link.user_id), (4_000_000_000, 42));
    link.check_expiry(100.0).unwrap();
    let expired =
        parse_nxm("nxm://fallout4/mods/123/files/456?key=fixture&expires=1&user_id=42").unwrap();
    let error = expired.check_expiry(100.0).unwrap_err();
    assert!(error.to_string().contains("expired"));
    let open = parse_nxm("nxm://fallout4/mods/123/files/456").unwrap();
    open.check_expiry(1e12).unwrap();
}

#[test]
fn invalid_links_fail_without_echoing_input() {
    for url in [
        "https://fallout4/mods/1/files/2",
        "nxm://user@fallout4/mods/1/files/2",
        "nxm://fallout4:90/mods/1/files/2",
        "nxm://fallout4/mods/../files/2",
        "nxm://fallout4/collections/slug/revisions/1",
        "nxm://fallout4/mods/0/files/2",
        "nxm://fallout4/mods/1/files/2#fragment",
        "nxm://fallout4/mods/1/files/2?key=a&expires=2&key=b",
        "nxm://fallout4/mods/1/files/2?key=a",
        "nxm://fallout4/mods/1/files/2?key=%0A&expires=2",
        "nxm://fallout4/mods/1/files/2?unexpected=x",
        "nxm://fallout4/mods/1/files/2\n",
    ] {
        let error = parse_nxm(url).unwrap_err();
        assert!(
            matches!(error, Error::Nexus { retry_after, .. } if retry_after == 3600.0),
            "{url}"
        );
        assert!(!error.to_string().contains(url), "{url}");
    }
}

#[test]
fn mod_identity_needs_a_supported_game_and_positive_id() {
    mod_identity("fallout4", &json!(123)).unwrap();
    for (game, id) in [
        ("fallout4", json!(0)),
        ("fallout4", json!(-1)),
        ("fallout4", json!("5")),
        ("fallout4", json!(1_000_000_000_000u64)),
        ("oblivion", json!(5)),
    ] {
        assert!(mod_identity(game, &id).is_err(), "{game} {id}");
    }
}
