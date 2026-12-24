//! The native halves of two CK jobs, shared by `modkit ck` and the Mod Builder: merging the CK's
//! previs output into the mod plugin, and the plugin error check before AnimTextData generation.

use std::path::{Path, PathBuf};

use esp_authoring_core::editor::validate::{Severity, validate};
use esp_authoring_core::editor::{EditorSession, SessionOptions};
use esp_authoring_core::previs_merge::merge_previs_native;

use crate::automation::{CkError, CkJob, PrevisMerger};

/// `creation_lib.nif.previs_merge`: merges the CK output staged in `previs_tmp/` into the mod plugin.
/// Merge warnings go to `on_warning`.
pub struct NativePrevisMerger<'a> {
    pub job: &'a CkJob<'a>,
    pub on_warning: &'a mut dyn FnMut(&str),
}

impl NativePrevisMerger<'_> {
    fn merge(&mut self, include_combined: bool, include_previs: bool) -> Result<(), CkError> {
        let previs_tmp = self.job.mod_dir.join("previs_tmp");
        let combined = previs_tmp.join("CombinedObjects.esp");
        let previs = previs_tmp.join("PreVis.esp");
        if include_combined && !source_vfs::is_file(&combined) {
            return Err(CkError::Step(format!("CombinedObjects.esp not found in {}", previs_tmp.display())));
        }
        if include_previs && !source_vfs::is_file(&previs) {
            return Err(CkError::Step(format!("PreVis.esp not found in {}", previs_tmp.display())));
        }
        let plugin = self.job.mod_dir.join(format!("{}.{}", self.job.mod_name, self.job.plugin_ext));
        if !source_vfs::is_file(&plugin) {
            return Err(CkError::PluginMissing(plugin));
        }
        let data_dir = self.job.mod_dir.join("data");
        let text = |p: &Path| p.to_string_lossy().into_owned();
        let (_, _, missing_uvds, _, warnings) = merge_previs_native(
            &text(&plugin),
            include_combined.then(|| text(&combined)).as_deref(),
            include_previs.then(|| text(&previs)).as_deref(),
            Some(self.job.game),
            source_vfs::is_dir(&data_dir).then(|| text(&data_dir)).as_deref(),
        )
        .map_err(|e| CkError::Step(e.message().to_string()))?;
        if missing_uvds > 0 {
            (self.on_warning)(&format!("Previs merge skipped VISI for {missing_uvds} cell(s) with missing .uvd files"));
        }
        for warning in warnings {
            (self.on_warning)(&warning);
        }
        Ok(())
    }
}

impl PrevisMerger for NativePrevisMerger<'_> {
    fn merge_precombined(&mut self) -> Result<(), CkError> {
        self.merge(true, false)
    }

    fn merge_previs(&mut self) -> Result<(), CkError> {
        self.merge(false, true)
    }
}

/// Where a check line goes: the session's WARNING/ERROR log lines (`Log`) or a non-error issue (`Issue`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckLine {
    Log,
    Issue,
}

/// Loads the plugin with `master_search_paths`, reports non-error issues, and fails with the first
/// ten errors.
pub fn check_plugin_errors_before_animdata(
    plugin_file: &Path,
    game: &str,
    master_search_paths: Vec<PathBuf>,
    on_line: &mut dyn FnMut(CheckLine, &str),
) -> Result<(), CkError> {
    let mut session = EditorSession::new(SessionOptions {
        default_game: game.to_string(),
        auto_scan_conflicts: false,
        master_search_paths,
        lazy_masters: false,
        game_paths: None,
    });
    let result = (|| {
        let handle = session.load(plugin_file, Some(game), None).map_err(|e| CkError::Step(e.message().to_string()))?.handle;
        for line in session.take_log() {
            if let Some((level @ ("WARNING" | "ERROR"), message)) = line.split_once(": ") {
                on_line(CheckLine::Log, &format!("{level}:creation_lib.esp.editor.session:{message}"));
            }
        }
        let report = validate(&session, Some(handle)).map_err(|e| CkError::Step(e.message().to_string()))?;
        for issue in report.issues.iter().filter(|i| i.severity != Severity::Error) {
            on_line(CheckLine::Issue, &format!("{}: {}", issue.severity.as_str().to_uppercase(), issue.message));
        }
        let errors: Vec<_> = report.issues.iter().filter(|i| i.severity == Severity::Error).collect();
        if errors.is_empty() {
            return Ok(());
        }
        let lines: Vec<String> = errors
            .iter()
            .take(10)
            .map(|i| {
                let form_id = i.form_id.map_or_else(|| "--------".to_string(), |id| format!("{id:08X}"));
                format!("{} {} {form_id}: {}", i.severity.as_str().to_uppercase(), i.plugin_name, i.message)
            })
            .collect();
        let extra = if errors.len() <= 10 { String::new() } else { format!("\n... {} more issue(s)", errors.len() - 10) };
        Err(CkError::Step(format!("ESP validation failed before AnimTextData generation:\n{}{extra}", lines.join("\n"))))
    })();
    session.close_all();
    result
}
