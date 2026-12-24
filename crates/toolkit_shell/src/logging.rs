//! Per-run `toolkit-*.log` plus a queue of records for the shared Log panel, tagged with the active workspace.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ui_kit::log_panel::{Level, LogPanel};

const MAX_PENDING: usize = 5000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub level: Level,
    pub workspace: String,
    /// `HH:MM:SS [target] message`, the panel handler's format.
    pub text: String,
}

static PENDING: Mutex<Vec<LogLine>> = Mutex::new(Vec::new());
static ACTIVE_WORKSPACE: Mutex<String> = Mutex::new(String::new());

/// `None` when the log file cannot be created (records still reach the panel).
pub fn install(log_dir: &Path) -> Option<PathBuf> {
    ui_kit::crash::set_sink(|level, target, message| {
        let workspace = ACTIVE_WORKSPACE.lock().unwrap_or_else(|e| e.into_inner()).clone();
        push(log_line(level, &workspace, target, message));
    });
    ui_kit::crash::install(log_dir, "toolkit")
}

fn log_line(level: log::Level, workspace: &str, target: &str, message: &str) -> LogLine {
    LogLine {
        level: panel_level(level),
        workspace: workspace.to_owned(),
        text: format!("{} [{target}] {message}", chrono::Local::now().format("%H:%M:%S")),
    }
}

fn push(line: LogLine) {
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    pending.push(line);
    if pending.len() > MAX_PENDING {
        let excess = pending.len() - MAX_PENDING;
        pending.drain(..excess);
    }
}

pub fn set_active_workspace(id: &str) {
    let mut active = ACTIVE_WORKSPACE.lock().unwrap_or_else(|e| e.into_inner());
    if *active != id {
        id.clone_into(&mut active);
    }
}

pub fn drain() -> Vec<LogLine> {
    std::mem::take(&mut *PENDING.lock().unwrap_or_else(|e| e.into_inner()))
}

pub fn drain_into(panel: &mut LogPanel) {
    for line in drain() {
        panel.push(line.level, line.text);
    }
}

fn panel_level(level: log::Level) -> Level {
    match level {
        log::Level::Error => Level::Error,
        log::Level::Warn => Level::Warn,
        log::Level::Info => Level::Info,
        log::Level::Debug | log::Level::Trace => Level::Debug,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The logger and queue are process-wide and other lib tests log in parallel: match unique messages, and take QUEUE to drain.
    static QUEUE: Mutex<()> = Mutex::new(());

    #[test]
    fn panel_lines_carry_level_workspace_and_time() {
        let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        let line = log_line(log::Level::Warn, "papyrus", "regen", "phase failed");
        assert_eq!((line.level, line.workspace.as_str()), (Level::Warn, "papyrus"));
        assert_eq!(line.text.find(" ["), Some(8));
        assert!(line.text.ends_with(" [regen] phase failed"));

        let marker = format!("queued {}", std::process::id());
        push(log_line(log::Level::Info, "", "nif", &marker));
        let mut panel = LogPanel::new("log");
        drain_into(&mut panel);
        assert!(panel.visible().any(|(level, text)| *level == Level::Info && text.ends_with(&marker)));
    }

    #[test]
    fn records_reach_the_file_and_the_panel() {
        let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("toolkit_shell_logging_{}", std::process::id()));
        let path = install(&dir).expect("log file");
        assert!(path.file_name().unwrap().to_string_lossy().starts_with("toolkit-"));
        let marker = format!("phase failed {}", std::process::id());
        log::warn!(target: "regen", "{marker}");

        let file = std::fs::read_to_string(&path).unwrap();
        // Another logger installed first in this process (only one is allowed) means ours never sees records.
        if !file.contains("[toolkit] Logging started") {
            eprintln!("skipped: another `log` logger was installed first");
            return;
        }
        assert!(file.contains(&format!("WARNING  [regen] {marker}")));
        assert!(drain().iter().any(|l| l.level == Level::Warn && l.text.ends_with(&format!("[regen] {marker}"))));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
