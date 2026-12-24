//! The library as a job sees it: cloned onto the worker thread together with the launch target.

use super::Controller;
use crate::library_runtime::Library;
use crate::library_view::TargetState;
use crate::plugin_inventory::Scope;

pub(super) struct Captured {
    pub library: Library,
    target: Option<TargetState>,
}

impl Captured {
    pub(super) fn scope(&self) -> Scope<'_> {
        match &self.target {
            Some(target) => Scope::targeted(&self.library, target.clone()),
            None => Scope::plain(&self.library),
        }
    }
}

impl Controller {
    /// The library and target `scope()` would use now, for a worker.
    pub(super) fn capture(&self) -> Option<Captured> {
        let library = self.library.clone()?;
        let target = match &self.context_target {
            Some(target)
                if !self.state.target_id.is_empty() && target.target_id == self.state.target_id =>
            {
                Some(target.clone())
            }
            _ => None,
        };
        Some(Captured { library, target })
    }
}
