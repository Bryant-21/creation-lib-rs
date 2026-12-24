#![allow(dead_code)]
//! Fake Nexus transport: no test touches the network or the user's credentials.

use mod_manager::error::Result;
use mod_manager::nexus::{NexusClient, NxmLink, parse_nxm};
use mod_manager::nexus_transport::{NexusRequest, NexusResponse, NexusTransport};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

pub const LINK: &str =
    "nxm://fallout4/mods/123/files/456?key=fixture-key&expires=4000000000&user_id=42";

type Handler = dyn Fn(&NexusRequest) -> Result<NexusResponse> + Send + Sync;

#[derive(Clone)]
pub struct Fake {
    requests: Arc<Mutex<Vec<NexusRequest>>>,
    handler: Arc<Handler>,
}

impl Fake {
    pub fn new(handler: impl Fn(&NexusRequest) -> Result<NexusResponse> + Send + Sync + 'static) -> Self {
        Self {
            requests: Arc::default(),
            handler: Arc::new(handler),
        }
    }

    pub fn requests(&self) -> Vec<NexusRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn paths(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|request| url::Url::parse(&request.url).unwrap().path().to_owned())
            .collect()
    }

    pub fn client(&self, key: &str) -> NexusClient {
        NexusClient::new(key, Arc::new(self.clone())).unwrap()
    }
}

impl NexusTransport for Fake {
    fn send(&self, request: NexusRequest) -> Result<NexusResponse> {
        let response = (self.handler)(&request);
        self.requests.lock().unwrap().push(request);
        response
    }
}

pub fn json_response(value: &Value) -> Result<NexusResponse> {
    Ok(NexusResponse::from_bytes(200, &[], value.to_string().as_bytes()))
}

pub fn md5_hex(data: &[u8]) -> String {
    use md5::{Digest, Md5};
    format!("{:x}", Md5::digest(data))
}

/// A fake transport: validate, download link, file metadata, CDN payload.
pub fn nexus(payload: &'static [u8], premium: bool) -> Fake {
    Fake::new(move |request| {
        let url = url::Url::parse(&request.url).unwrap();
        let host = url.host_str().unwrap();
        if host == "files.nexusmods.com" {
            assert!(request.header("apikey").is_none());
            return Ok(NexusResponse::from_bytes(
                200,
                &[("Content-Length", &payload.len().to_string())],
                payload,
            ));
        }
        assert_eq!(host, "api.nexusmods.com");
        assert_eq!(request.header("application-name"), Some("ModBox21"));
        assert!(request.header("application-version").is_some());
        let path = url.path();
        json_response(&if path.ends_with("users/validate.json") {
            json!({"user_id": 42, "name": "Fixture account", "is_premium": premium})
        } else if path.ends_with("download_link.json") {
            json!([{"URI": "https://files.nexusmods.com/fixture.zip?ticket=fixture-ticket"}])
        } else if path.contains("/files/") {
            json!({"file_name": "Fixture.zip", "version": "1.2", "md5": md5_hex(payload)})
        } else {
            json!({"version": "1.3"})
        })
    })
}

pub fn connected(fake: &Fake) -> NexusClient {
    let mut client = fake.client("fixture-session-key");
    client.connect().unwrap();
    client
}

pub fn link(raw: &str) -> NxmLink {
    parse_nxm(raw).unwrap()
}

pub fn status(code: u16, headers: &[(&str, &str)]) -> Result<NexusResponse> {
    Ok(NexusResponse::from_bytes(code, headers, b"private response"))
}
