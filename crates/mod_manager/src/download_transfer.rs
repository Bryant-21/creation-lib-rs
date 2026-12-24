//! Resumable HTTP transfer of one queued download into its owned partial file.

use crate::downloads::{
    DownloadJob, DownloadQueue, JobRecord, LIMIT, archive_filename, download_etag, download_hash,
    download_paths, download_verify_md5, hex, job_lock,
};
use crate::error::{Error, Result};
use crate::fs::{free_space, relative_path};
use crate::nexus::{NexusClient, NxmLink, cdn_url, nexus_error};
use crate::nexus_transport::{NexusRequest, NexusResponse};
use crate::op::Op;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const TRANSFER_SECONDS: u64 = 1800;
const IO_FAILED: &str = "Owned download I/O failed. Its checkpoint was retained for review/resume.";

/// What a transfer needs from the Nexus client; tests substitute their own.
pub trait TransferSource: Sync {
    fn version(&self) -> String;
    /// File metadata and the approved CDN URL for the link.
    fn resolve(&self, link: &NxmLink) -> Result<(Value, String)>;
    fn open(&self, request: NexusRequest, accepted: &[u16]) -> Result<NexusResponse>;
}

impl TransferSource for NexusClient {
    fn version(&self) -> String {
        NexusClient::version(self).into()
    }

    fn resolve(&self, link: &NxmLink) -> Result<(Value, String)> {
        self.resolve_link(link)
    }

    fn open(&self, request: NexusRequest, accepted: &[u16]) -> Result<NexusResponse> {
        NexusClient::open(self, request, accepted)
    }
}

fn bytes_message(count: u64) -> String {
    let digits = count.to_string();
    let mut result = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(c);
    }
    format!("Downloading {result} bytes")
}

/// The text a failed run reports, `None` for errors that must propagate unchanged.
fn failure_message(error: &Error) -> Option<String> {
    match error {
        Error::Invalid(message)
        | Error::DownloadFailed(message)
        | Error::Nexus { message, .. }
        | Error::MigrationInterrupted { message, .. }
        | Error::Mo2MigrationFailed { message, .. } => Some(message.clone()),
        Error::Io(_) => Some(IO_FAILED.into()),
        _ => None,
    }
}

impl DownloadQueue<'_> {
    /// Runs or resumes the job under its process lock and returns the archive path.
    /// Cancellation checkpoints the partial and returns `DownloadPaused`; ordinary failures are
    /// stored as `failed` and returned as `DownloadFailed`.
    pub fn run(
        &self,
        id: &str,
        client: Option<&dyn TransferSource>,
        link: Option<&NxmLink>,
        op: &Op,
    ) -> Result<PathBuf> {
        let _lock = job_lock(self.library, id)?;
        let mut job = self.get(id)?;
        let (partial, folder) = download_paths(self.library.root(), &job.id)?;
        if job.state == "complete" {
            let target: PathBuf = folder
                .join(relative_path(&job.record.filename, false)?)
                .components()
                .collect();
            crate::fs::reject_links(&target)?;
            let (digest, size) = download_hash(&target, None, op)?;
            if hex(&digest) != job.record.sha256 || job.record.bytes != size {
                return Err(Error::invalid(
                    "Completed download changed. Review the owned archive before reusing it.",
                ));
            }
            return Ok(target);
        }
        if job.state == "finalizing" {
            return match self.finish(&job, &partial, &folder, op) {
                Err(error) if error.is_cancelled() => Err(Error::DownloadPaused),
                result => result,
            };
        }
        let link = link.cloned().unwrap_or_else(|| NxmLink {
            game: job.game.clone(),
            mod_id: job.mod_id,
            file_id: job.file_id,
            key: String::new(),
            expires: 0,
            user_id: 0,
        });
        if link.identity() != (job.game.as_str(), job.mod_id, job.file_id) {
            return Err(nexus_error(
                "The fresh browser link identifies a different queued file.",
            ));
        }
        match self.transfer(&mut job, &partial, &folder, client, &link, op) {
            Err(error) if error.is_cancelled() => {
                if job.state != "finalizing" {
                    let record = job.record.clone();
                    self.store(&mut job, "paused", &record)?;
                }
                Err(Error::DownloadPaused)
            }
            Err(error) => match failure_message(&error) {
                Some(message) => {
                    if job.state != "finalizing" {
                        let record = job.record.clone();
                        self.store(&mut job, "failed", &record)?;
                    }
                    Err(Error::DownloadFailed(message))
                }
                None => Err(error),
            },
            ok => ok,
        }
    }

    fn transfer(
        &self,
        job: &mut DownloadJob,
        partial: &Path,
        folder: &Path,
        client: Option<&dyn TransferSource>,
        link: &NxmLink,
        op: &Op,
    ) -> Result<PathBuf> {
        let mut record = job.record.clone();
        let mut digest = Sha256::new();
        let mut count = 0u64;
        op.check()?;
        if partial.exists() {
            count = record.bytes;
            if count > LIMIT {
                return Err(Error::invalid("Invalid owned partial checkpoint size."));
            }
            digest = download_hash(partial, Some(count), op)?.0;
            if hex(&digest) != record.sha256 {
                return Err(Error::invalid(
                    "Owned partial data changed. Remove this queued download before restarting it.",
                ));
            }
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(partial)?
                .set_len(count)?;
            if count != 0 && record.total == count {
                download_verify_md5(partial, &record.md5, op)?;
                op.check()?;
                self.store(job, "finalizing", &record)?;
                return self.finish(job, partial, folder, op);
            }
        }
        let client =
            client.ok_or_else(|| nexus_error("Connect a Nexus account for this session first."))?;
        let (metadata, url) = client.resolve(link)?;
        cdn_url(&url)?;
        let filename = relative_path(crate::text::field(&metadata, "file_name"), false)?;
        let version = metadata
            .get("version")
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string())
            })
            .unwrap_or_default();
        let md5 = match &metadata["md5"] {
            Value::Null => "",
            other => other
                .as_str()
                .ok_or_else(|| nexus_error("Nexus returned an invalid expected checksum."))?,
        };
        if !archive_filename(&filename) || version.chars().count() > 256 {
            return Err(nexus_error(
                "Nexus returned invalid archive filename/version metadata.",
            ));
        }
        if !md5.is_empty() && (md5.len() != 32 || !md5.bytes().all(|b| b.is_ascii_hexdigit())) {
            return Err(nexus_error("Nexus returned an invalid expected checksum."));
        }
        let etag = download_etag(&record.etag);
        if record.filename != filename || record.md5 != md5 || etag.is_empty() {
            count = 0;
            digest = Sha256::new();
        }
        let mut headers = vec![
            (
                "User-Agent".to_owned(),
                format!("ModBox21/{}", client.version()),
            ),
            ("Accept-Encoding".into(), "identity".into()),
        ];
        if count != 0 {
            headers.push(("Range".into(), format!("bytes={count}-")));
            headers.push(("If-Range".into(), etag.clone()));
        }
        op.check()?;
        let mut response = client.open(
            NexusRequest {
                url,
                method: "GET".into(),
                headers,
                body: None,
                api: false,
            },
            &[416],
        )?;
        let completed = (|| -> Result<Option<PathBuf>> {
            if !response
                .header("content-encoding")
                .unwrap_or("identity")
                .eq_ignore_ascii_case("identity")
            {
                return Err(nexus_error(
                    "Download content encoding cannot be matched to the saved archive bytes.",
                ));
            }
            let status = response.status;
            let response_etag = download_etag(response.header("etag").unwrap_or(""));
            let remaining = match response.header("content-length").unwrap_or("") {
                "" => None,
                length => Some(
                    length
                        .parse::<u64>()
                        .map_err(|_| nexus_error("Download has an invalid Content-Length."))?,
                ),
            };
            if status == 416 {
                let total = response
                    .header("content-range")
                    .and_then(|v| v.strip_prefix("bytes */"))
                    .and_then(|v| v.parse::<u64>().ok());
                if count == 0
                    || total != Some(count)
                    || response_etag != etag
                    || (record.total != 0 && record.total != count)
                {
                    return Err(nexus_error(
                        "Download EOF response does not prove the saved prefix is complete. Partial data was retained.",
                    ));
                }
                download_verify_md5(partial, md5, op)?;
                record.total = count;
                record.bytes = count;
                record.sha256 = hex(&digest);
                op.check()?;
                self.store(job, "finalizing", &record)?;
                return Ok(Some(self.finish(job, partial, folder, op)?));
            }
            let total = if status == 206 {
                let range = response.header("content-range").unwrap_or("");
                let parts = range
                    .strip_prefix("bytes ")
                    .and_then(|v| v.split_once('/'))
                    .and_then(|(span, total)| {
                        span.split_once('-').map(|(start, end)| (start, end, total))
                    })
                    .and_then(|(start, end, total)| {
                        Some((
                            start.parse::<u64>().ok()?,
                            end.parse::<u64>().ok()?,
                            total.parse::<u64>().ok()?,
                        ))
                    });
                let valid = parts.filter(|(start, end, total)| {
                    count != 0
                        && *start == count
                        && *end >= count
                        && *total > count
                        && *end == total - 1
                        && (record.total == 0 || record.total == *total)
                        && response_etag == etag
                        && remaining.is_none_or(|v| v == total - count)
                });
                valid
                    .ok_or_else(|| nexus_error("Download range/validator does not match the saved checkpoint. Partial data was retained."))?
                    .2
            } else if status == 200 {
                count = 0;
                digest = Sha256::new();
                remaining.unwrap_or(0)
            } else {
                return Err(nexus_error(
                    "Unsupported download response status; partial data was retained.",
                ));
            };
            if total > LIMIT || remaining.is_some_and(|v| v > LIMIT - count) {
                return Err(nexus_error("Download exceeds the 8 GiB safety limit."));
            }
            if free_space(self.library.root())? < remaining.unwrap_or(0).max(1024 * 1024) {
                return Err(Error::invalid("Insufficient free space for this download."));
            }
            record = JobRecord {
                filename: filename.clone(),
                version: version.clone(),
                md5: md5.into(),
                etag: response_etag,
                bytes: count,
                total,
                sha256: hex(&digest),
            };
            self.store(job, "running", &record)?;
            let start = std::time::Instant::now();
            let mut checkpoint = count;
            let mut received = 0u64;
            let mut stream = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .append(count != 0)
                .truncate(count == 0)
                .open(partial)?;
            let mut buffer = vec![0u8; 1024 * 1024];
            let copied = (|| -> Result<()> {
                loop {
                    op.check()?;
                    if start.elapsed().as_secs() > TRANSFER_SECONDS {
                        return Err(nexus_error(
                            "Download exceeded its 30 minute transfer limit; resume the retained checkpoint.",
                        ));
                    }
                    let read = response.body.read(&mut buffer).map_err(|_| {
                        nexus_error("Download was interrupted; resume its owned checkpoint.")
                    })?;
                    if read == 0 {
                        break;
                    }
                    let data = &buffer[..read];
                    if count + read as u64 > LIMIT || (total != 0 && count + read as u64 > total) {
                        return Err(nexus_error(
                            "Download bytes exceed the declared or supported size.",
                        ));
                    }
                    stream.write_all(data)?;
                    digest.update(data);
                    count += read as u64;
                    received += read as u64;
                    record.bytes = count;
                    record.sha256 = hex(&digest);
                    if count - checkpoint >= 8 * 1024 * 1024 {
                        stream.sync_all()?;
                        self.store(job, "running", &record)?;
                        checkpoint = count;
                    }
                    op.report(
                        (total != 0).then(|| count as f64 / total as f64),
                        &bytes_message(count),
                    );
                }
                Ok(())
            })();
            stream.sync_all()?;
            self.store(job, "running", &record)?;
            drop(stream);
            copied?;
            if remaining.is_some_and(|v| received != v)
                || (total != 0 && count != total)
                || count == 0
            {
                return Err(nexus_error(
                    "Download ended before its declared size; partial data was retained.",
                ));
            }
            Ok(None)
        })()?;
        drop(response);
        if let Some(path) = completed {
            return Ok(path);
        }
        download_verify_md5(partial, md5, op)?;
        op.check()?;
        self.store(job, "finalizing", &record)?;
        self.finish(job, partial, folder, op)
    }
}
