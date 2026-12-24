//! Per-run `<app>-YYYYMMDD-HHMMSS-pid<pid>.log` (newest 20 kept) for records at DEBUG+, panics and unhandled Windows exceptions.

use std::backtrace::Backtrace;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_BACKUPS: usize = 20;

static LOG_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);
static LOG_FILE: Mutex<Option<File>> = Mutex::new(None);

type Sink = Box<dyn Fn(log::Level, &str, &str) + Send + Sync>;
static SINK: OnceLock<Sink> = OnceLock::new();

/// Returns the log path, or `None` after a warning on stderr: the app continues without a log file.
pub fn install(log_dir: &Path, app_name: &str) -> Option<PathBuf> {
    let path = match create_log_file(log_dir, app_name) {
        Ok(path) => path,
        Err(err) => {
            eprintln!("Log file unavailable: {err}");
            return None;
        }
    };
    *LOG_FILE.lock().unwrap_or_else(|e| e.into_inner()) = OpenOptions::new().append(true).open(&path).ok();
    *LOG_PATH.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.clone());
    // A second install in one process (tests) keeps the first logger; it writes to the newest file.
    if log::set_boxed_logger(Box::new(FileLogger)).is_ok() {
        log::set_max_level(log::LevelFilter::Debug);
    }
    log::info!(target: app_name, "Logging started \u{2014} {}", path.display());

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let message = format!(
            "Unhandled exception in thread {}\n{info}\n{}",
            thread.name().unwrap_or("<unnamed>"),
            Backtrace::force_capture()
        );
        append(&run_log_path(), "CRITICAL", "unhandled", &message);
        previous(info);
    }));
    #[cfg(windows)]
    seh::install();
    Some(path)
}

/// Also hands every record to `sink(level, target, message)` (the toolkit's log panel). First call wins.
pub fn set_sink(sink: impl Fn(log::Level, &str, &str) + Send + Sync + 'static) {
    let _ = SINK.set(Box::new(sink));
}

pub fn run_log_path() -> PathBuf {
    LOG_PATH.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

struct FileLogger;

impl log::Log for FileLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        // wgpu/naga adapter enumeration, winit tracing spans and symphonia MP3 glitches flood the log at info.
        let backend_noise = ["wgpu", "naga", "winit", "tracing::span", "symphonia"]
            .iter()
            .any(|prefix| metadata.target().starts_with(prefix));
        metadata.level() <= if backend_noise { log::Level::Warn } else { log::Level::Debug }
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let message = record.args().to_string();
        let level = level_name(record.level());
        if let Some(file) = LOG_FILE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let _ = file.write_all(format_record(level, record.target(), &message).as_bytes());
        }
        if record.level() <= log::Level::Info {
            eprintln!("{level:<8} [{}] {message}", record.target());
        }
        if let Some(sink) = SINK.get() {
            sink(record.level(), record.target(), &message);
        }
    }

    fn flush(&self) {
        if let Some(file) = LOG_FILE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let _ = file.flush();
        }
    }
}

pub fn level_name(level: log::Level) -> &'static str {
    match level {
        log::Level::Error => "ERROR",
        log::Level::Warn => "WARNING",
        log::Level::Info => "INFO",
        log::Level::Debug | log::Level::Trace => "DEBUG",
    }
}

fn create_log_file(dir: &Path, app_name: &str) -> std::io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    prune_old_logs(dir, app_name, MAX_BACKUPS);
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let pid = std::process::id();
    let mut path = dir.join(format!("{app_name}-{stamp}-pid{pid}.log"));
    for suffix in 1..1000 {
        if !path.exists() {
            break;
        }
        path = dir.join(format!("{app_name}-{stamp}-pid{pid}-{suffix}.log"));
    }
    fs::write(&path, "")?;
    Ok(path)
}

/// Keeps the newest `max_backups - 1` `<app>-*.log` files so the new run makes `max_backups`.
fn prune_old_logs(dir: &Path, app_name: &str, max_backups: usize) {
    let prefix = format!("{app_name}-");
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut logs: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with(&prefix) && name.ends_with(".log")
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    logs.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (_, old) in logs.into_iter().skip(max_backups.saturating_sub(1)) {
        let _ = fs::remove_file(old); // another process may still hold it open
    }
}

fn format_record(level: &str, logger: &str, message: &str) -> String {
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S,%3f");
    format!("{now} {level:<8} [{logger}] {message}\n")
}

fn append(path: &Path, level: &str, logger: &str, message: &str) {
    if let Ok(mut file) = OpenOptions::new().append(true).open(path) {
        let _ = file.write_all(format_record(level, logger, message).as_bytes());
    }
}

#[cfg(windows)]
mod seh {
    use std::ffi::c_void;

    #[repr(C)]
    struct ExceptionRecord {
        code: u32,
        flags: u32,
        record: *mut ExceptionRecord,
        address: *mut c_void,
    }

    #[repr(C)]
    struct ExceptionPointers {
        record: *mut ExceptionRecord,
    }

    type Filter = unsafe extern "system" fn(*const ExceptionPointers) -> i32;

    unsafe extern "system" {
        fn SetUnhandledExceptionFilter(filter: Option<Filter>) -> Option<Filter>;
    }

    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    unsafe extern "system" fn filter(pointers: *const ExceptionPointers) -> i32 {
        // SAFETY: Windows passes valid exception pointers to the filter.
        let (code, address) = unsafe {
            let record = &*(*pointers).record;
            (record.code, record.address)
        };
        let message =
            format!("Unhandled Windows exception 0x{code:08X} at {address:p}\n{}", super::Backtrace::force_capture());
        super::append(&super::run_log_path(), "CRITICAL", "unhandled", &message);
        EXCEPTION_CONTINUE_SEARCH
    }

    pub fn install() {
        // SAFETY: registers a process-wide filter once at startup.
        unsafe { SetUnhandledExceptionFilter(Some(filter)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // One process-wide logger and panic hook: everything that installs runs in this one test.
    #[test]
    fn install_logs_records_panics_and_prunes() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..25 {
            fs::write(dir.path().join(format!("toolkit-old{i:02}.log")), "").unwrap();
        }
        fs::write(dir.path().join("bacup-other.log"), "").unwrap();
        let path = install(dir.path(), "toolkit").expect("log file");
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("toolkit-") && name.contains("-pid") && name.ends_with(".log"), "{name}");
        let kept = fs::read_dir(dir.path()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("toolkit-")).count();
        assert_eq!(kept, MAX_BACKUPS);
        assert!(dir.path().join("bacup-other.log").exists());

        log::warn!(target: "regen", "phase failed");
        log::debug!(target: "creation_lib.build.deployer", "copied");
        log::trace!(target: "noise", "not written");
        log::info!(target: "wgpu_hal::vulkan::adapter", "adapter noise");
        log::warn!(target: "wgpu_core::device", "gpu warning");
        log::debug!(target: "tracing::span", "winit::Window::inner_size;");
        log::debug!(target: "winit::window", "winit::Window::set_ime_allowed; allowed=true");
        let _ = std::panic::catch_unwind(|| panic!("boom for crash test"));
        let _ = std::panic::take_hook();

        let log = fs::read_to_string(&path).unwrap();
        assert!(log.contains("INFO     [toolkit] Logging started"));
        assert!(log.contains("WARNING  [regen] phase failed"), "{log}");
        assert!(log.contains("DEBUG    [creation_lib.build.deployer] copied"));
        assert!(!log.contains("not written"));
        assert!(!log.contains("adapter noise"));
        assert!(log.contains("WARNING  [wgpu_core::device] gpu warning"));
        assert!(!log.contains("winit::Window"));
        assert!(log.contains("CRITICAL [unhandled] Unhandled exception in thread"));
        assert!(log.contains("boom for crash test"));
    }

    #[test]
    fn unusable_log_dir_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "x").unwrap();
        assert!(install(&file.join("logs"), "toolkit").is_none());
    }

}
