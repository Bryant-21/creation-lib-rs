use crate::encoding;
use crate::error::{Error, Result};
use crate::fs::relative_path;
use crate::nexus_transport::{NexusRequest, NexusResponse, NexusTransport};
use crate::op::Op;
use crate::payload::{DownloadFile, NexusSource};
use md5::Md5;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use unicode_casefold::UnicodeCaseFold;

pub const GAMES: &[&str] = &[
    "fallout4",
    "fallout76",
    "skyrimspecialedition",
    "skyrim",
    "fallout3",
    "newvegas",
    "starfield",
];
fn domain(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
fn identifier(value: &str) -> Option<u64> {
    if value.is_empty()
        || value.len() > 12
        || value.starts_with('0')
        || !value.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    value.parse().ok()
}

pub fn nexus_error(message: impl Into<String>) -> Error {
    Error::Nexus {
        message: message.into(),
        retry_after: 3600.0,
        http_status: None,
    }
}

pub fn game_domain(name: &str) -> String {
    let compact: String = name
        .case_fold()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect();
    match compact.as_str() {
        "fo4" => "fallout4".into(),
        "fo76" => "fallout76".into(),
        "skyrimse" => "skyrimspecialedition".into(),
        "fo3" => "fallout3".into(),
        "fnv" | "falloutnewvegas" => "newvegas".into(),
        value if GAMES.contains(&value) => compact,
        _ => String::new(),
    }
}

pub fn nexus_game_domain(name: &str) -> String {
    game_domain(name)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NxmLink {
    pub game: String,
    pub mod_id: u64,
    pub file_id: u64,
    pub key: String,
    pub expires: u64,
    pub user_id: u64,
}

impl NxmLink {
    pub fn identity(&self) -> (&str, u64, u64) {
        (&self.game, self.mod_id, self.file_id)
    }

    pub fn label(&self) -> String {
        format!(
            "{} / mod {} / file {}",
            self.game, self.mod_id, self.file_id
        )
    }

    /// `expires` is a Unix timestamp; 0 means the link carries no expiry.
    pub fn check_expiry(&self, now: f64) -> Result<()> {
        if self.expires != 0 && self.expires as f64 <= now {
            return Err(nexus_error(
                "This browser download link expired. Request a fresh Mod Manager Download link from Nexus.",
            ));
        }
        Ok(())
    }
}

pub fn parse_nxm(raw: &str) -> Result<NxmLink> {
    if raw.len() > 4096
        || raw
            .chars()
            .any(|c| c.is_whitespace() || c < ' ' || c == '\u{7f}' || "\"<>".contains(c))
    {
        return Err(nexus_error("Invalid Nexus browser link."));
    }
    let invalid = || {
        nexus_error(
            "Invalid Nexus mod/file link. Collection links and other URL forms are not supported.",
        )
    };
    let (scheme, rest) = raw.split_once("://").ok_or_else(invalid)?;
    let (game, rest) = rest.split_once('/').ok_or_else(invalid)?;
    if !scheme.eq_ignore_ascii_case("nxm") || !domain(game) || rest.contains('#') {
        return Err(invalid());
    }
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let parts: Vec<_> = path.split('/').collect();
    if parts.len() != 4 || parts[0] != "mods" || parts[2] != "files" {
        return Err(invalid());
    }
    let mod_id = identifier(parts[1]).ok_or_else(invalid)?;
    let file_id = identifier(parts[3]).ok_or_else(invalid)?;
    let mut parameters = BTreeMap::new();
    if !query.is_empty() {
        let fields: Vec<_> = query.split('&').collect();
        if fields.len() > 3 || fields.iter().any(|v| !v.contains('=')) {
            return Err(invalid());
        }
        for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if !matches!(name.as_ref(), "key" | "expires" | "user_id")
                || value.is_empty()
                || parameters
                    .insert(name.into_owned(), value.into_owned())
                    .is_some()
            {
                return Err(invalid());
            }
        }
    }
    if parameters.contains_key("key") != parameters.contains_key("expires") {
        return Err(invalid());
    }
    let key = parameters.get("key").map(String::as_str).unwrap_or("");
    if key.len() > 1024
        || key
            .bytes()
            .any(|b| !b.is_ascii_alphanumeric() && !b"_+-=".contains(&b))
    {
        return Err(invalid());
    }
    let expires = parameters
        .get("expires")
        .map(|v| identifier(v).ok_or_else(invalid))
        .transpose()?
        .unwrap_or(0);
    let user_id = parameters
        .get("user_id")
        .map(|v| identifier(v).ok_or_else(invalid))
        .transpose()?
        .unwrap_or(0);
    Ok(NxmLink {
        game: game.into(),
        mod_id,
        file_id,
        key: key.into(),
        expires,
        user_id,
    })
}

pub fn cdn_url(raw: &str) -> Result<String> {
    let invalid = || nexus_error(crate::nexus_transport::CDN_REDIRECT);
    if raw.chars().any(|c| c.is_whitespace() || c < ' ') {
        return Err(invalid());
    }
    let url = url::Url::parse(raw).map_err(|_| invalid())?;
    let host = url.host_str().unwrap_or("");
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some_and(|v| v != 443)
        || !["nexusmods.com", "nexus-cdn.com"]
            .iter()
            .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
    {
        return Err(invalid());
    }
    Ok(raw.into())
}

pub fn nexus_key(api_key: &str) -> Result<()> {
    if api_key.is_empty()
        || api_key.len() > 4096
        || !api_key.bytes().all(|b| (0x21..=0x7e).contains(&b))
    {
        return Err(nexus_error("Enter your Nexus API key for this session."));
    }
    Ok(())
}

pub fn nexus_http_error(status: u16, retry: &str) -> Error {
    let retry = retry
        .parse::<u64>()
        .map(|v| v.clamp(60, 86400))
        .unwrap_or(3600);
    let message = match status {
        401 => "Nexus authentication failed. Reconnect with a valid session API key.".into(),
        403 => {
            "Nexus denied this request. Check the link's account, expiry, and download entitlement."
                .into()
        }
        404 => "This Nexus mod or file is unavailable or was removed.".into(),
        429 => "Nexus rate limit reached. Automatic checks will back off.".into(),
        _ => format!("Nexus request failed (HTTP {status})."),
    };
    Error::Nexus {
        message,
        retry_after: retry as f64,
        http_status: Some(status),
    }
}

pub fn mod_identity(game: &str, id: &Value) -> Result<()> {
    if !GAMES.contains(&game)
        || id
            .as_u64()
            .is_none_or(|id| id == 0 || id >= 1_000_000_000_000)
    {
        return Err(nexus_error("This mod has no supported Nexus identity."));
    }
    Ok(())
}

const API_LIMIT: u64 = 2 * 1024 * 1024;
const DOWNLOAD_LIMIT: u64 = 8 * 1024u64.pow(3);
const INTERRUPTED: &str = "Nexus response was interrupted. Check the connection and retry.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NexusUser {
    pub user_id: i64,
    pub name: String,
    pub premium: bool,
}

pub struct NexusClient {
    api_key: String,
    version: String,
    pub user: Option<NexusUser>,
    transport: Arc<dyn NexusTransport>,
}

impl NexusClient {
    pub fn new(api_key: &str, transport: Arc<dyn NexusTransport>) -> Result<Self> {
        nexus_key(api_key)?;
        Ok(Self {
            api_key: api_key.into(),
            version: "1.0.0".into(),
            user: None,
            transport,
        })
    }

    pub fn with_version(mut self, version: &str) -> Self {
        self.version = version.into();
        self
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    pub fn forget(&mut self) {
        self.api_key.clear();
        self.user = None;
    }

    pub fn for_transfer(&self) -> Self {
        Self {
            api_key: self.api_key.clone(),
            version: self.version.clone(),
            user: self.user.clone(),
            transport: self.transport.clone(),
        }
    }

    /// Statuses outside 2xx become errors; `accepted` lets a download keep e.g. 206 and 416.
    pub fn open(&self, request: NexusRequest, accepted: &[u16]) -> Result<NexusResponse> {
        let api = request.api;
        let response = self.transport.send(request)?;
        if (200..300).contains(&response.status) || (!api && accepted.contains(&response.status)) {
            return Ok(response);
        }
        Err(nexus_http_error(
            response.status,
            response.header("retry-after").unwrap_or("3600"),
        ))
    }

    pub fn read(response: &mut NexusResponse, limit: u64) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        (&mut response.body)
            .take(limit)
            .read_to_end(&mut data)
            .map_err(|_| nexus_error(INTERRUPTED))?;
        Ok(data)
    }

    fn json(
        &self,
        endpoint: &str,
        parameters: Value,
        method: &str,
        body: Value,
        allow_empty: bool,
    ) -> Result<Value> {
        if self.api_key.is_empty() {
            return Err(nexus_error("Connect a Nexus account for this session first."));
        }
        if !matches!(method, "GET" | "POST" | "DELETE") {
            return Err(nexus_error("Unsupported Nexus API operation."));
        }
        let mut url = format!("https://api.nexusmods.com/v1/{endpoint}");
        if let Some(parameters) = parameters.as_object().filter(|p| !p.is_empty()) {
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            for (name, value) in parameters {
                query.append_pair(
                    name,
                    &value
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| value.to_string()),
                );
            }
            url.push('?');
            url.push_str(&query.finish());
        }
        let mut headers = vec![
            ("apikey".to_owned(), self.api_key.clone()),
            ("Application-Name".into(), "ModBox21".into()),
            ("Application-Version".into(), self.version.clone()),
            ("User-Agent".into(), format!("ModBox21/{}", self.version)),
            ("Protocol-Version".into(), "1.0.0".into()),
            ("Accept".into(), "application/json".into()),
        ];
        let body = (!body.is_null()).then(|| encoding::encode(&body, true, true).into_bytes());
        if body.is_some() {
            headers.push(("Content-Type".into(), "application/json".into()));
        }
        let mut response = self.open(
            NexusRequest {
                url,
                method: method.into(),
                headers,
                body,
                api: true,
            },
            &[],
        )?;
        let status = response.status;
        let data = Self::read(&mut response, API_LIMIT + 1)?;
        json_response(&data, status, allow_empty)
    }

    fn get(&self, endpoint: &str) -> Result<Value> {
        self.json(endpoint, Value::Null, "GET", Value::Null, false)
    }

    pub fn connect(&mut self) -> Result<NexusUser> {
        let user = self.get("users/validate.json")?;
        let Some(user_id) = user.as_object().and(user["user_id"].as_i64()) else {
            return Err(nexus_error("Nexus did not return a valid account identity."));
        };
        let name = user
            .get("name")
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string())
            })
            .unwrap_or_else(|| "Nexus user".into())
            .chars()
            .take(100)
            .collect();
        let user = NexusUser {
            user_id,
            name,
            premium: user["is_premium"].as_bool().unwrap_or(false),
        };
        self.user = Some(user.clone());
        Ok(user)
    }

    pub fn categories(&self, game: &str) -> Result<Value> {
        if !domain(game) {
            return Err(nexus_error("Choose a valid Nexus game domain."));
        }
        self.get(&format!("games/{game}.json"))?
            .get("categories")
            .cloned()
            .ok_or_else(|| nexus_error("Nexus returned no game category catalog."))
    }

    pub fn mod_info(&self, game: &str, mod_id: u64) -> Result<Value> {
        if !domain(game) || mod_id == 0 {
            return Err(nexus_error("This mod has no supported Nexus identity."));
        }
        let value = self.get(&format!("games/{game}/mods/{mod_id}.json"))?;
        if !value.is_object() {
            return Err(nexus_error("Nexus mod metadata is invalid."));
        }
        Ok(value)
    }

    pub fn files(&self, game: &str, mod_id: u64) -> Result<Value> {
        mod_identity(game, &json!(mod_id))?;
        let value = self.get(&format!("games/{game}/mods/{mod_id}/files.json"))?;
        if !value.is_object() {
            return Err(nexus_error("Nexus file inventory is invalid."));
        }
        Ok(value)
    }

    pub fn tracked_mods(&self) -> Result<Value> {
        self.inventory(
            "tracked_mods",
            "Nexus tracked-mod inventory is invalid or exceeds its safety limit.",
        )
    }

    pub fn endorsements(&self) -> Result<Value> {
        self.inventory(
            "endorsements",
            "Nexus endorsement inventory is invalid or exceeds its safety limit.",
        )
    }

    fn inventory(&self, name: &str, invalid: &str) -> Result<Value> {
        let value = self.get(&format!("user/{name}.json"))?;
        if value.as_array().is_none_or(|v| v.len() > 20_000) {
            return Err(nexus_error(invalid));
        }
        Ok(value)
    }

    pub fn track(&self, game: &str, mod_id: u64, enabled: bool) -> Result<Value> {
        mod_identity(game, &json!(mod_id))?;
        self.json(
            "user/tracked_mods.json",
            Value::Null,
            if enabled { "POST" } else { "DELETE" },
            json!({"domain_name": game, "mod_id": mod_id}),
            true,
        )
    }

    pub fn endorse(&self, game: &str, mod_id: u64, version: &str) -> Result<Value> {
        self.endorsement(game, mod_id, version, "endorse")
    }

    pub fn unendorse(&self, game: &str, mod_id: u64, version: &str) -> Result<Value> {
        self.endorsement(game, mod_id, version, "abstain")
    }

    fn endorsement(&self, game: &str, mod_id: u64, version: &str, action: &str) -> Result<Value> {
        mod_identity(game, &json!(mod_id))?;
        if version.chars().count() > 256 || version.chars().any(|c| c < ' ') {
            return Err(nexus_error("The installed Nexus version metadata is invalid."));
        }
        self.json(
            &format!("games/{game}/mods/{mod_id}/{action}.json"),
            Value::Null,
            "POST",
            json!({"Version": version}),
            true,
        )
    }

    /// File metadata and the approved CDN download URL for an nxm link.
    pub fn resolve_link(&self, link: &NxmLink) -> Result<(Value, String)> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        link.check_expiry(now)?;
        let user = self
            .user
            .as_ref()
            .ok_or_else(|| nexus_error("Connect a Nexus account for this session first."))?;
        if link.user_id != 0 && link.user_id as i64 != user.user_id {
            return Err(nexus_error(
                "This browser link belongs to another Nexus account. Generate a new link while signed into the connected account.",
            ));
        }
        if !user.premium && (link.key.is_empty() || link.expires == 0 || link.user_id == 0) {
            return Err(nexus_error(
                "Free accounts need a fresh Mod Manager Download link including its account and expiry parameters.",
            ));
        }
        let base = format!(
            "games/{}/mods/{}/files/{}",
            link.game, link.mod_id, link.file_id
        );
        let metadata = self.get(&format!("{base}.json"))?;
        let filename = metadata["file_name"]
            .as_str()
            .ok_or_else(|| nexus_error("Nexus file metadata is incomplete."))?;
        let filename = relative_path(filename, false)?;
        let extension = filename.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        if filename.contains('/') || !["zip", "7z", "rar", "fomod"].contains(&extension.as_str()) {
            return Err(nexus_error(
                "Nexus file must have a safe mod-archive filename (ZIP, 7z, RAR, or FOMOD).",
            ));
        }
        let parameters = if link.key.is_empty() {
            Value::Null
        } else {
            json!({"key": link.key, "expires": link.expires})
        };
        let mirrors = self.json(
            &format!("{base}/download_link.json"),
            parameters,
            "GET",
            Value::Null,
            false,
        )?;
        let uri = mirrors
            .as_array()
            .and_then(|v| v.first())
            .and_then(|v| v["URI"].as_str())
            .ok_or_else(|| nexus_error("Nexus did not provide an available download mirror."))?;
        Ok((metadata, cdn_url(uri)?))
    }

    /// Streams `url` into the new file `destination`; returns the SHA-256 of what was written.
    pub fn download_file(
        &self,
        url: &str,
        destination: &Path,
        md5: &str,
        op: &Op,
    ) -> Result<String> {
        cdn_url(url)?;
        op.check()?;
        let mut response = self.open(
            NexusRequest {
                url: url.into(),
                method: "GET".into(),
                headers: vec![("User-Agent".into(), format!("ModBox21/{}", self.version))],
                body: None,
                api: false,
            },
            &[],
        )?;
        let total = response
            .header("content-length")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let mut writer = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(destination)?;
        if total > DOWNLOAD_LIMIT {
            return Err(nexus_error("Nexus archive exceeds the 8-GiB download limit."));
        }
        let mut copied = 0u64;
        let mut digest = Sha256::new();
        let mut checksum = Md5::new();
        let mut buffer = vec![0u8; 1024 * 1024];
        loop {
            op.check()?;
            let count = response
                .body
                .read(&mut buffer)
                .map_err(|_| nexus_error(INTERRUPTED))?;
            if count == 0 {
                break;
            }
            let chunk = &buffer[..count];
            copied += count as u64;
            if copied > DOWNLOAD_LIMIT || (total != 0 && copied > total) {
                return Err(nexus_error(
                    "Download size exceeded its advertised or configured limit.",
                ));
            }
            writer.write_all(chunk)?;
            digest.update(chunk);
            checksum.update(chunk);
            op.report(
                (total != 0).then(|| copied as f64 / total as f64),
                &format!("{} bytes downloaded", thousands(copied)),
            );
        }
        if copied == 0 || (total != 0 && copied != total) {
            return Err(nexus_error(
                "Download ended before the complete archive was received.",
            ));
        }
        if !md5.is_empty()
            && (md5.len() != 32
                || !md5.bytes().all(|b| b.is_ascii_hexdigit())
                || format!("{:x}", checksum.finalize()) != md5.to_ascii_lowercase())
        {
            return Err(nexus_error("Downloaded archive failed the Nexus file checksum."));
        }
        op.check()?;
        Ok(format!("{:x}", digest.finalize()))
    }
}

impl NexusSource for NexusClient {
    fn resolve(&self, link: &NxmLink) -> Result<(DownloadFile, String)> {
        let (metadata, url) = self.resolve_link(link)?;
        let version = match &metadata["version"] {
            Value::Null => String::new(),
            Value::String(version) => version.clone(),
            other => other.to_string(),
        };
        Ok((
            DownloadFile {
                file_name: metadata["file_name"].as_str().unwrap_or("").into(),
                md5: metadata["md5"].as_str().unwrap_or("").into(),
                version,
            },
            url,
        ))
    }

    fn download(&self, url: &str, destination: &Path, md5: &str, op: &Op) -> Result<String> {
        self.download_file(url, destination, md5, op)
    }
}

fn json_response(data: &[u8], status: u16, allow_empty: bool) -> Result<Value> {
    if status == 202 {
        return Err(nexus_error(
            "Nexus accepted the request but its outcome is unconfirmed. Refresh account state before retrying.",
        ));
    }
    if data.len() as u64 > API_LIMIT {
        return Err(nexus_error("Nexus API response exceeds the safety limit."));
    }
    if allow_empty && data.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    serde_json::from_slice(data).map_err(|_| nexus_error("Nexus returned an invalid API response."))
}

fn thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut formatted = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(c);
    }
    formatted
}
