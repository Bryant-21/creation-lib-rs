use crate::error::Result;
use crate::nexus::{cdn_url, nexus_error};
use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::time::Duration;

const REDIRECT_LIMIT: usize = 10;

pub const NETWORK_FAILURE: &str = "Nexus network request failed. Check the connection and retry.";
pub const API_REDIRECT: &str =
    "Unexpected redirect from the Nexus API; credentials were not forwarded.";
pub const CDN_REDIRECT: &str =
    "Nexus returned a download destination outside the approved HTTPS CDN hosts.";

/// `api` selects the redirect rule: API calls never follow a redirect, downloads only follow
/// redirects that stay on the approved CDN hosts.
#[derive(Debug, Clone)]
pub struct NexusRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub api: bool,
}

impl NexusRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

pub struct NexusResponse {
    pub status: u16,
    /// Lower-cased names.
    pub headers: BTreeMap<String, String>,
    pub body: Box<dyn Read + Send>,
}

impl NexusResponse {
    pub fn new(status: u16, headers: &[(&str, &str)], body: impl Read + Send + 'static) -> Self {
        Self {
            status,
            headers: headers
                .iter()
                .map(|(key, value)| (key.to_ascii_lowercase(), (*value).to_owned()))
                .collect(),
            body: Box::new(body),
        }
    }

    pub fn from_bytes(status: u16, headers: &[(&str, &str)], body: &[u8]) -> Self {
        Self::new(status, headers, Cursor::new(body.to_vec()))
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// Sends one request and returns whatever status the server answered; the client maps statuses.
/// Connection failures are returned as `Error::Nexus` with `NETWORK_FAILURE`.
pub trait NexusTransport: Send + Sync {
    fn send(&self, request: NexusRequest) -> Result<NexusResponse>;
}

pub struct HttpTransport {
    api: reqwest::blocking::Client,
    cdn: reqwest::blocking::Client,
}

impl HttpTransport {
    pub fn new() -> Result<Self> {
        let build = |policy, total: Option<Duration>| {
            let mut builder = reqwest::blocking::Client::builder()
                .redirect(policy)
                .connect_timeout(Duration::from_secs(15));
            // shortcut: downloads have no read timeout (reqwest::blocking lacks one); a stalled
            // transfer is stopped by cancel/pause between chunks.
            if let Some(total) = total {
                builder = builder.timeout(total);
            }
            builder.build().map_err(|_| nexus_error(NETWORK_FAILURE))
        };
        Ok(Self {
            api: build(
                reqwest::redirect::Policy::custom(|attempt| attempt.error(API_REDIRECT)),
                Some(Duration::from_secs(15)),
            )?,
            cdn: build(
                reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() >= REDIRECT_LIMIT {
                        return attempt.error("too many redirects");
                    }
                    match cdn_url(attempt.url().as_str()) {
                        Ok(_) => attempt.follow(),
                        Err(error) => attempt.error(error.to_string()),
                    }
                }),
                None,
            )?,
        })
    }
}

impl NexusTransport for HttpTransport {
    fn send(&self, request: NexusRequest) -> Result<NexusResponse> {
        let method = reqwest::Method::from_bytes(request.method.as_bytes())
            .map_err(|_| nexus_error("Unsupported Nexus API operation."))?;
        let client = if request.api { &self.api } else { &self.cdn };
        let mut builder = client.request(method, &request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let response = builder.send().map_err(|error| {
            if !error.is_redirect() {
                nexus_error(NETWORK_FAILURE)
            } else if request.api {
                nexus_error(API_REDIRECT)
            } else {
                nexus_error(CDN_REDIRECT)
            }
        })?;
        let headers = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
            })
            .collect();
        Ok(NexusResponse {
            status: response.status().as_u16(),
            headers,
            body: Box::new(response),
        })
    }
}
