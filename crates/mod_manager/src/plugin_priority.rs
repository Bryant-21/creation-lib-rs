//! Exact-priority edits and drag-and-drop moves on the plugin draft, frozen against stale context.

use crate::encoding;
use crate::error::{Error, Result};
use crate::metadata::field_value;
use crate::op::Op;
use crate::plugin_state::{self, Catalog, move_plugins};
use crate::text::fold;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Folded plugin name to `(name, absolute priority)`.
pub type Locks = BTreeMap<String, (String, usize)>;

/// What the controller says about itself.
pub struct Manager<'a> {
    pub busy: bool,
    pub runtime_active: bool,
    /// Id of the open library; `None` when none is open.
    pub library_id: Option<&'a str>,
    pub profile_id: &'a str,
    pub plugin_catalog: Option<&'a Arc<Catalog>>,
}

/// The plugin pane's draft.
#[derive(Debug, Default)]
pub struct Panes {
    pub catalog: Option<Arc<Catalog>>,
    pub order: Vec<String>,
    /// Folded names of the active plugins.
    pub active: BTreeSet<String>,
    pub locked: Locks,
    pub selected_plugins: BTreeSet<String>,
    pub plan: Option<Edit>,
    pub scroll_plugin: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Edit {
    pub library_id: String,
    pub profile_id: String,
    pub catalog: Arc<Catalog>,
    pub details: String,
    pub name: String,
    pub priority: usize,
    pub order: Vec<String>,
    pub active: BTreeSet<String>,
    pub locked: Locks,
}

#[derive(Debug, Clone)]
pub struct Drag {
    pub profile_id: String,
    pub catalog: Arc<Catalog>,
    pub order: Vec<String>,
    pub active: BTreeSet<String>,
    pub locked: Locks,
    pub selected: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginMove {
    pub selected: Vec<String>,
    /// Slot among the unselected plugins.
    pub slot: usize,
}

/// Digest of what the catalog says about each plugin's identity and dependencies.
fn details(catalog: &Catalog) -> String {
    let plugins = catalog
        .plugins
        .iter()
        .map(|p| json!([p.name, p.path, p.mod_id, p.forced, p.header, p.masters]))
        .collect::<Vec<_>>();
    encoding::digest(&Value::Array(plugins), false, false)
}

fn same_catalog(current: &Option<Arc<Catalog>>, frozen: &Arc<Catalog>) -> bool {
    current.as_ref().is_some_and(|c| Arc::ptr_eq(c, frozen))
}

fn wait(action: &str) -> Error {
    Error::invalid(format!(
        "Wait for the current worker and runtime before {action}."
    ))
}

pub fn begin(panes: &Panes, manager: &Manager<'_>, name: &str) -> Result<Edit> {
    let (Some(catalog), Some(library_id)) = (panes.catalog.as_ref(), manager.library_id) else {
        return Err(wait("editing plugin priority"));
    };
    if manager.busy || manager.runtime_active {
        return Err(wait("editing plugin priority"));
    }
    let index = panes.order.iter().position(|n| n == name);
    let Some(index) = index.filter(|_| manager.plugin_catalog.is_some_and(|c| Arc::ptr_eq(c, catalog)))
    else {
        return Err(Error::invalid(
            "Plugin inventory changed. Refresh the draft first.",
        ));
    };
    if catalog
        .plugins
        .iter()
        .find(|p| p.name == name)
        .is_none_or(|p| p.forced)
    {
        return Err(Error::invalid(
            "Required game masters have fixed priorities.",
        ));
    }
    if panes.locked.contains_key(&fold(name)) {
        return Err(Error::invalid(
            "Unlock this plugin priority before editing it.",
        ));
    }
    Ok(Edit {
        library_id: library_id.into(),
        profile_id: manager.profile_id.into(),
        catalog: catalog.clone(),
        details: details(catalog),
        name: name.into(),
        priority: index,
        order: panes.order.clone(),
        active: panes.active.clone(),
        locked: panes.locked.clone(),
    })
}

fn unchanged(panes: &Panes, manager: &Manager<'_>, plan: &Edit) -> Result<()> {
    if manager.busy || manager.runtime_active {
        return Err(wait("changing plugin priority"));
    }
    if manager.library_id != Some(plan.library_id.as_str())
        || manager.profile_id != plan.profile_id
        || !manager
            .plugin_catalog
            .is_some_and(|c| Arc::ptr_eq(c, &plan.catalog))
        || !same_catalog(&panes.catalog, &plan.catalog)
        || details(&plan.catalog) != plan.details
        || panes.order != plan.order
        || panes.active != plan.active
        || panes.locked != plan.locked
    {
        return Err(Error::invalid(
            "The plugin draft changed after opening this edit. Open it again.",
        ));
    }
    Ok(())
}

/// Moves the edited plugin to the typed priority in the draft; the reviewed plan is dropped.
pub fn apply(
    panes: &mut Panes,
    manager: &Manager<'_>,
    plan: &Edit,
    input: &str,
    op: &Op,
) -> Result<()> {
    unchanged(panes, manager, plan)?;
    let priority = field_value("priority", json!(input))?
        .as_u64()
        .unwrap_or(u64::MAX) as usize;
    let count = plan.order.len();
    if priority >= count {
        return Err(Error::invalid(format!(
            "Plugin priority must be between 0 and {}.",
            count.saturating_sub(1)
        )));
    }
    let locks = plan.locked.values().cloned().collect::<Vec<_>>();
    let order = move_plugins(
        &plan.catalog,
        &plan.order,
        std::slice::from_ref(&plan.name),
        priority as i64,
        &locks,
    )?;
    let enabled = plan.active.iter().cloned().collect::<Vec<_>>();
    plugin_state::review(&plan.catalog, Some(&order), Some(&enabled), Some(&locks))?;
    op.check()?;
    op.hit("plugin_priority")?;
    op.check()?;
    unchanged(panes, manager, plan)?;
    panes.order = order;
    panes.plan = None;
    panes.scroll_plugin = Some(plan.name.clone());
    Ok(())
}

/// Freezes the selected block (or just `origin`) for one drag gesture.
pub fn drag_begin(panes: &Panes, manager: &Manager<'_>, origin: &str) -> Result<Drag> {
    let Some(catalog) = panes.catalog.as_ref() else {
        return Err(wait("dragging plugins"));
    };
    if manager.busy || manager.runtime_active {
        return Err(wait("dragging plugins"));
    }
    let chosen = panes.selected_plugins.contains(origin);
    let selected = panes
        .order
        .iter()
        .filter(|name| {
            if chosen {
                panes.selected_plugins.contains(*name)
            } else {
                name.as_str() == origin
            }
        })
        .cloned()
        .collect::<Vec<_>>();
    let count = if chosen {
        panes.selected_plugins.len()
    } else {
        1
    };
    if !panes.order.iter().any(|name| name == origin)
        || selected.is_empty()
        || selected.len() != count
    {
        return Err(Error::invalid(
            "Selected plugins changed; refresh this draft before dragging them.",
        ));
    }
    Ok(Drag {
        profile_id: manager.profile_id.into(),
        catalog: catalog.clone(),
        order: panes.order.clone(),
        active: panes.active.clone(),
        locked: panes.locked.clone(),
        selected,
    })
}

/// Where the drop puts the dragged block, or `None` when it lands on itself.
pub fn drag_drop(
    panes: &Panes,
    manager: &Manager<'_>,
    drag: &Drag,
    target: &str,
) -> Result<Option<PluginMove>> {
    if manager.busy || manager.runtime_active {
        return Err(wait("dropping plugins"));
    }
    if manager.profile_id != drag.profile_id
        || !same_catalog(&panes.catalog, &drag.catalog)
        || panes.order != drag.order
        || panes.active != drag.active
        || panes.locked != drag.locked
    {
        return Err(Error::invalid(
            "The plugin draft changed during this drag. Drag the selection again.",
        ));
    }
    if !drag.order.iter().any(|name| name == target) {
        return Err(Error::invalid(
            "The target plugin changed. Drag the selection again.",
        ));
    }
    if drag.selected.iter().any(|name| name == target) {
        return Ok(None);
    }
    let mut slot = 0;
    for name in &drag.order {
        if name == target {
            break;
        }
        if !drag.selected.contains(name) {
            slot += 1;
        }
    }
    Ok(Some(PluginMove {
        selected: drag.selected.clone(),
        slot,
    }))
}
