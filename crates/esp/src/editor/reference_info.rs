//! Pre-warms the native back-reference index (port of `editor/reference_info.py`; xEdit's `mniNavBuildRef`).

use crate::editor::session::EditorSession;
use crate::plugin_runtime as rt;

type ProgressFn<'a> = &'a mut dyn FnMut(&str, usize, usize);

/// Touches every loaded plugin once so later ReferencedBy lookups are instant. Returns the total record count of the
/// plugins that built; `on_progress(plugin_name, done, total)` fires once per plugin, then `("done", total, total)`.
pub fn build_reference_index(
    session: &mut EditorSession,
    mut on_progress: Option<ProgressFn<'_>>,
) -> usize {
    let plugins: Vec<(u64, String)> = session.plugins().iter().map(|p| (p.handle, p.plugin_name.clone())).collect();
    let total_plugins = plugins.len();
    let mut total_records = 0;
    for (i, (handle, name)) in plugins.iter().enumerate() {
        if let Some(progress) = on_progress.as_mut() {
            progress(name, i, total_plugins);
        }
        if rt::plugin_handle_force_build_refs_section_native(*handle).is_err() {
            session.push_log(format!("ERROR: force_build_refs_section failed for {name}"));
            continue;
        }
        total_records += session.get_by_handle(*handle).and_then(|p| p.plugin().record_count().ok()).unwrap_or(0);
    }
    if let Some(progress) = on_progress.as_mut() {
        progress("done", total_plugins, total_plugins);
    }
    total_records
}
