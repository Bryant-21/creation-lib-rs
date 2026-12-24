use mk_core::settings::ToolkitSettings;

use crate::workspace::Workspace;

pub struct WorkspaceSpec {
    pub id: &'static str,
    pub factory: fn(&ToolkitSettings) -> Box<dyn Workspace>,
}

pub fn create(
    specs: &[WorkspaceSpec],
    settings: &ToolkitSettings,
    ids: Option<&[&str]>,
) -> Vec<(&'static str, Box<dyn Workspace>)> {
    specs
        .iter()
        .filter(|spec| ids.is_none_or(|ids| ids.contains(&spec.id)))
        .map(|spec| (spec.id, (spec.factory)(settings)))
        .collect()
}
