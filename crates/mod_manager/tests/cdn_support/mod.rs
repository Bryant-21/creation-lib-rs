#![allow(dead_code)]
//! Generated CDN responses for the download tests; nothing here touches the network.

use mod_manager::download_transfer::TransferSource;
use mod_manager::error::Result;
use mod_manager::nexus::{NxmLink, parse_nxm};
use mod_manager::nexus_transport::{NexusRequest, NexusResponse};
use serde_json::{Value, json};
use std::sync::Mutex;

pub const LINK: &str =
    "nxm://fallout4/mods/123/files/456?key=fixture-key&expires=4000000000&user_id=42";

pub fn link() -> NxmLink {
    parse_nxm(LINK).unwrap()
}

pub fn md5_hex(data: &[u8]) -> String {
    use md5::{Digest, Md5};
    format!("{:x}", Md5::digest(data))
}

pub type RangedReply = Box<dyn Fn(&Cdn) -> NexusResponse + Send + Sync>;

/// A fake CDN: serves `payload`, honouring `Range`, in a chosen misbehaving `mode`.
pub struct Cdn {
    pub payload: Vec<u8>,
    pub etag: Mutex<String>,
    pub mode: Mutex<String>,
    pub expected_md5: bool,
    pub requests: Mutex<Vec<NexusRequest>>,
    /// Overrides the response for ranged requests (the 416 error fixtures).
    pub ranged: Mutex<Option<RangedReply>>,
}

impl Cdn {
    pub fn new() -> Self {
        Self {
            payload: b"generated-fixture".repeat(200_000),
            etag: Mutex::new("\"fixture-v1\"".into()),
            mode: Mutex::new("normal".into()),
            expected_md5: true,
            requests: Mutex::default(),
            ranged: Mutex::default(),
        }
    }

    pub fn set_mode(&self, mode: &str) {
        *self.mode.lock().unwrap() = mode.into();
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    pub fn last_header(&self, name: &str) -> Option<String> {
        self.requests
            .lock()
            .unwrap()
            .last()
            .and_then(|r| r.header(name).map(str::to_owned))
    }
}

impl TransferSource for Cdn {
    fn version(&self) -> String {
        "1.0.0".into()
    }

    fn resolve(&self, _: &NxmLink) -> Result<(Value, String)> {
        Ok((
            json!({"file_name": "Fixture.zip", "version": "1.2",
                   "md5": if self.expected_md5 { md5_hex(&self.payload) } else { String::new() }}),
            "https://files.nexusmods.com/Fixture.zip?ticket=fixture-private-ticket".into(),
        ))
    }

    fn open(&self, request: NexusRequest, _: &[u16]) -> Result<NexusResponse> {
        assert_eq!(
            url::Url::parse(&request.url).unwrap().host_str(),
            Some("files.nexusmods.com")
        );
        assert!(request.header("apikey").is_none());
        let range = request.header("range").map(str::to_owned);
        self.requests.lock().unwrap().push(request);
        if range.is_some()
            && let Some(custom) = self.ranged.lock().unwrap().as_ref()
        {
            return Ok(custom(self));
        }
        let mode = self.mode.lock().unwrap().clone();
        let total = self.payload.len();
        let mut offset = range.as_deref().map_or(0, |r| {
            r.split('=')
                .nth(1)
                .unwrap()
                .split('-')
                .next()
                .unwrap()
                .parse()
                .unwrap()
        });
        if mode == "restart" {
            offset = 0;
        }
        let mut payload = self.payload[offset..].to_vec();
        let mut headers = vec![
            ("Content-Length".to_owned(), payload.len().to_string()),
            ("ETag".to_owned(), self.etag.lock().unwrap().clone()),
        ];
        let set = |headers: &mut Vec<(String, String)>, name: &str, value: String| {
            headers.retain(|(key, _)| key != name);
            headers.push((name.into(), value));
        };
        let mut status = if offset != 0 { 206 } else { 200 };
        if mode == "unknown" {
            headers.retain(|(key, _)| key != "Content-Length");
        }
        if offset != 0 {
            set(
                &mut headers,
                "Content-Range",
                format!("bytes {offset}-{}/{total}", total - 1),
            );
        }
        if mode == "unknown" && offset == total {
            status = 416;
            set(&mut headers, "Content-Range", format!("bytes */{total}"));
        }
        match mode.as_str() {
            "bad-range" => set(
                &mut headers,
                "Content-Range",
                format!("bytes 0-{}/{total}", total - 1),
            ),
            "empty-range" => {
                payload.clear();
                set(&mut headers, "Content-Length", "0".into());
                set(
                    &mut headers,
                    "Content-Range",
                    format!("bytes {offset}-{}/{offset}", offset as i64 - 1),
                );
            }
            "shorter-total" => {
                payload.truncate(32);
                set(&mut headers, "Content-Length", "32".into());
                set(
                    &mut headers,
                    "Content-Range",
                    format!("bytes {offset}-{}/{}", offset + 31, offset + 32),
                );
            }
            "truncated" => payload.truncate(1024 * 1024),
            "oversized" => set(
                &mut headers,
                "Content-Length",
                (9u64 * 1024 * 1024 * 1024).to_string(),
            ),
            _ => {}
        }
        let headers: Vec<(&str, &str)> = headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        Ok(NexusResponse::from_bytes(status, &headers, &payload))
    }
}
