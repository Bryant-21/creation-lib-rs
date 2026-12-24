//! Bounded, supervised calls to the modkit CLI for plugin/archive metadata.

use crate::error::{Error, Result};
use crate::fs::reject_links;
use crate::op::Op;
use crate::read_process::ReadProcess;
use serde_json::Value;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_BYTES: u64 = 8 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);
const ERROR_LIMIT: u64 = 1024 * 1024;
const TIMED_OUT: &str = "modkit metadata inspection exceeded its time limit.";

fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

/// The running modkit itself, else the modkit built beside this executable, else PATH.
fn modkit(message: &str) -> Result<String> {
    let current = std::env::current_exe().ok();
    current
        .iter()
        .flat_map(|exe| {
            let sibling = |name: &str| exe.parent().map(|dir| dir.join(name));
            [
                exe.file_stem().is_some_and(|s| s == "modkit").then(|| exe.clone()),
                sibling("modkit.exe"),
                sibling("modkit"),
            ]
        })
        .flatten()
        .find(|path| path.is_file())
        .or_else(|| ["modkit.exe", "modkit"].into_iter().find_map(which))
        .map(|path| path.to_string_lossy().into_owned())
        .ok_or_else(|| Error::invalid(message))
}

fn size(file: &File) -> Result<u64> {
    Ok(file.metadata()?.len())
}

fn error_text(file: &mut File) -> Result<String> {
    file.seek(SeekFrom::Start(size(file)?.saturating_sub(2000)))?;
    let mut bytes = Vec::new();
    file.take(2000).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

struct Bounds {
    output: u64,
    errors: u64,
    timeout: Duration,
    exceeded: &'static str,
    timed_out: &'static str,
}

/// Runs `argv` with redirected output until it exits. `Ok(exit code)` leaves both files
/// positioned for the caller; the output/time/cancel bounds are enforced while it runs.
fn supervise(
    argv: &[String],
    output: &File,
    errors: &File,
    op: &Op,
    bounds: &Bounds,
) -> Result<u32> {
    let mut process = ReadProcess::new(argv, output, errors).map_err(|error| match error {
        Error::Io(error) => Error::invalid(format!(
            "Could not start modkit metadata inspection: {error}"
        )),
        other => other,
    })?;
    let result = (|| {
        let started = Instant::now();
        let code = loop {
            if let Some(code) = process.poll()? {
                break code;
            }
            op.check()?;
            if started.elapsed() > bounds.timeout {
                return Err(Error::invalid(bounds.timed_out));
            }
            if size(output)? > bounds.output || size(errors)? > bounds.errors {
                return Err(Error::invalid(bounds.exceeded));
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        op.check()?;
        if size(output)? > bounds.output || size(errors)? > bounds.errors {
            return Err(Error::invalid(bounds.exceeded));
        }
        Ok(code)
    })();
    // A timeout/cancel kill can outlast the cleanup wait; report the cause, not the cleanup.
    let closed = process.close();
    let code = result?;
    closed?;
    Ok(code)
}

pub fn run_argv_json(
    argv: &[String],
    op: &Op,
    max_bytes: u64,
    timeout: Duration,
) -> Result<Value> {
    let mut output = tempfile::tempfile()?;
    let mut errors = tempfile::tempfile()?;
    let code = supervise(
        argv,
        &output,
        &errors,
        op,
        &Bounds {
            output: max_bytes,
            errors: ERROR_LIMIT,
            timeout,
            exceeded: "modkit metadata output exceeded its safety limit.",
            timed_out: TIMED_OUT,
        },
    )?;
    if code != 0 {
        return Err(Error::invalid(format!(
            "modkit could not inspect this file: {}",
            error_text(&mut errors)?
        )));
    }
    output.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    (&mut output).take(max_bytes).read_to_end(&mut bytes)?;
    let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    serde_json::from_slice(text).map_err(|_| Error::invalid("modkit returned invalid JSON metadata."))
}

/// `modkit --format json [--game g] <command>`; only read-only metadata commands are allowed.
pub fn run_json(command: &[&str], game: &str, op: &Op) -> Result<Value> {
    run_json_bounded(command, game, op, MAX_BYTES, TIMEOUT)
}

/// `run_json` with the caller's output and time limits (archive listings are larger).
pub fn run_json_bounded(
    command: &[&str],
    game: &str,
    op: &Op,
    max_bytes: u64,
    timeout: Duration,
) -> Result<Value> {
    let allowed = (command.len() == 3
        && (command[..2] == ["esp", "header"] || command[..2] == ["archive", "list"]))
        || (command.len() == 4 && command[..3] == ["esp", "masters", "list"]);
    if !allowed {
        return Err(Error::invalid(
            "This reader accepts only supported read-only metadata commands.",
        ));
    }
    let mut argv = vec![
        modkit("The supported modkit CLI is required for metadata inspection.")?,
        "--format".into(),
        "json".into(),
    ];
    if !game.is_empty() {
        argv.extend(["--game".into(), game.into()]);
    }
    argv.extend(command.iter().map(|v| v.to_string()));
    op.check()?;
    run_argv_json(&argv, op, max_bytes, timeout).map_err(|error| match error {
        Error::Invalid(text) if text == TIMED_OUT => {
            Error::invalid(format!("Timed out reading {}.", command[command.len() - 1]))
        }
        other => other,
    })
}

/// Stages an ESM-flag change: `output` receives a copy of `source` with the flag set or cleared.
pub fn plugin_write_flag(source: &Path, output: &Path, action: &str, op: &Op) -> Result<()> {
    if !["esm", "no-esm"].contains(&action) || source == output {
        return Err(Error::invalid(
            "Only staged ESM-flag changes are supported by this writer.",
        ));
    }
    reject_links(source)?;
    reject_links(output)?;
    if output.exists() {
        return Err(Error::invalid("Plugin flag stage is occupied."));
    }
    let argv = vec![
        modkit("The supported modkit CLI is required to edit the master flag.")?,
        "--game".into(),
        "fo4".into(),
        "--format".into(),
        "json".into(),
        "esp".into(),
        "header".into(),
        source.to_string_lossy().into_owned(),
        format!("--{action}"),
        "--output".into(),
        output.to_string_lossy().into_owned(),
    ];
    op.check()?;
    let stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    const BOUND: u64 = 2 * 1024 * 1024;
    let code = supervise(
        &argv,
        &stdout,
        &stderr,
        op,
        &Bounds {
            output: BOUND,
            errors: BOUND,
            timeout: Duration::from_secs(60),
            exceeded: "Plugin flag CLI exceeded its time/output bound.",
            timed_out: "Plugin flag CLI exceeded its time/output bound.",
        },
    )?;
    if code != 0 {
        return Err(Error::invalid(format!(
            "Master flag edit failed: {}",
            error_text(&mut stderr)?
        )));
    }
    if !output.is_file() {
        return Err(Error::invalid("Master flag CLI produced no staged plugin."));
    }
    Ok(())
}
