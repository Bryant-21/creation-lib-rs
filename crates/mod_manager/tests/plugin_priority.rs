mod profile_support;

use mod_manager::op::Op;
use mod_manager::plugin_priority::{Edit, Manager, Panes, PluginMove, apply, begin, drag_begin, drag_drop};
use mod_manager::plugin_state::{Catalog, Plugin};
use serde_json::json;
use std::sync::Arc;
use profile_support::*;

const NAMES: [&str; 5] = ["Core.esm", "Alpha.esp", "Hidden.esp", "Beta.esp", "Omega.esp"];

fn catalog() -> Arc<Catalog> {
    let plugins = NAMES
        .iter()
        .enumerate()
        .map(|(index, name)| Plugin {
            name: name.to_string(),
            path: format!("fixture/{name}"),
            provider: "generated".into(),
            enabled: true,
            priority: index as i64,
            forced: index == 0,
            header: Some(json!({"flags": {"esm": index == 0}})),
            masters: Some(if index == 0 { vec![] } else { vec!["Core.esm".into()] }),
            ..Plugin::default()
        })
        .collect();
    Arc::new(Catalog {
        profile_id: "local".into(),
        signature: "generated".into(),
        game: "fo4".into(),
        plugins,
        ..Catalog::default()
    })
}

struct Draft {
    catalog: Arc<Catalog>,
    panes: Panes,
}

fn draft() -> Draft {
    let catalog = catalog();
    let panes = Panes {
        catalog: Some(catalog.clone()),
        order: NAMES.iter().map(|n| n.to_string()).collect(),
        active: NAMES.iter().map(|n| n.to_lowercase()).collect(),
        ..Panes::default()
    };
    Draft { catalog, panes }
}

fn mgr(catalog: &Arc<Catalog>) -> Manager<'_> {
    Manager {
        busy: false,
        runtime_active: false,
        library_id: Some("library"),
        profile_id: "local",
        plugin_catalog: Some(catalog),
    }
}

fn manager(d: &Draft) -> Manager<'_> {
    mgr(&d.catalog)
}

fn none() -> Op<'static> {
    Op::none()
}

fn edit(d: &Draft, name: &str) -> Edit {
    begin(&d.panes, &manager(d), name).unwrap()
}

#[test]
fn exact_priority_moves_in_the_full_draft_preserves_selection_and_invalidates_review() {
    let mut d = draft();
    let c = d.catalog.clone();
    d.panes.selected_plugins = ["Alpha.esp", "Omega.esp"].iter().map(|n| n.to_string()).collect();
    d.panes.plan = Some(edit(&d, "Alpha.esp"));
    let plan = edit(&d, "Omega.esp");
    apply(&mut d.panes, &mgr(&c), &plan, "1", &none()).unwrap();
    assert_eq!(d.panes.order, ["Core.esm", "Omega.esp", "Alpha.esp", "Hidden.esp", "Beta.esp"]);
    assert_eq!(d.panes.selected_plugins.len(), 2);
    assert!(d.panes.plan.is_none());
    assert_eq!(d.panes.scroll_plugin.as_deref(), Some("Omega.esp"));
    let plan = edit(&d, "Omega.esp");
    apply(&mut d.panes, &mgr(&c), &plan, "4", &none()).unwrap();
    assert_eq!(d.panes.order, NAMES);
}

#[test]
fn invalid_priority_is_rejected_without_changing_the_draft() {
    for value in ["-1", "5", "99999999999", "1.1", "one", "\u{0661}", ""] {
        let mut d = draft();
        let c = d.catalog.clone();
        let before = d.panes.order.clone();
        d.panes.plan = Some(edit(&d, "Alpha.esp"));
        let plan = edit(&d, "Alpha.esp");
        assert!(invalid(apply(&mut d.panes, &mgr(&c), &plan, value, &none())), "{value:?}");
        assert_eq!(d.panes.order, before);
        assert!(d.panes.plan.is_some());
    }
}

#[test]
fn frozen_edit_rejects_changed_context() {
    for change in ["library", "profile", "catalog", "manager-catalog", "details", "order", "active", "locked", "busy", "runtime"] {
        let mut d = draft();
        let plan = edit(&d, "Alpha.esp");
        let other = Arc::new((*d.catalog).clone());
        let mut library_id = "library";
        let mut profile_id = "local";
        let (mut busy, mut runtime) = (false, false);
        let mut manager_catalog = d.catalog.clone();
        match change {
            "library" => library_id = "other",
            "profile" => profile_id = "other",
            "catalog" => d.panes.catalog = Some(other),
            "manager-catalog" => manager_catalog = other,
            "details" => {
                let mut changed = (*d.catalog).clone();
                changed.plugins.last_mut().unwrap().header = Some(json!({"flags": {"esm": true}}));
                let changed = Arc::new(changed);
                d.panes.catalog = Some(changed.clone());
                manager_catalog = changed;
            }
            "order" => d.panes.order.reverse(),
            "active" => {
                d.panes.active.remove("omega.esp");
            }
            "locked" => {
                d.panes.locked.insert("omega.esp".into(), ("Omega.esp".into(), 4));
            }
            "busy" => busy = true,
            _ => runtime = true,
        }
        let manager = Manager {
            busy,
            runtime_active: runtime,
            library_id: Some(library_id),
            profile_id,
            plugin_catalog: Some(&manager_catalog),
        };
        let before = d.panes.order.clone();
        assert!(invalid(apply(&mut d.panes, &manager, &plan, "2", &none())), "{change}");
        assert_eq!(d.panes.order, before, "{change}");
    }
}

#[test]
fn move_shifts_around_absolute_locks() {
    let mut d = draft();
    let c = d.catalog.clone();
    d.panes.locked.insert("alpha.esp".into(), ("Alpha.esp".into(), 1));
    let plan = edit(&d, "Omega.esp");
    apply(&mut d.panes, &mgr(&c), &plan, "1", &none()).unwrap();
    assert_eq!(d.panes.order, ["Core.esm", "Alpha.esp", "Omega.esp", "Hidden.esp", "Beta.esp"]);
}

fn drag_draft() -> Draft {
    let mut d = draft();
    d.panes.order = ["Core.esm", "A.esp", "Hidden.esp", "B.esp", "C.esp"].iter().map(|n| n.to_string()).collect();
    d.panes.active = ["core.esm", "a.esp"].iter().map(|n| n.to_string()).collect();
    d.panes.selected_plugins = ["A.esp", "B.esp"].iter().map(|n| n.to_string()).collect();
    d
}

fn slot(d: &mut Draft, origin: &str, target: &str) -> Option<PluginMove> {
    let gesture = drag_begin(&d.panes, &manager(d), origin).unwrap();
    let result = drag_drop(&d.panes, &manager(d), &gesture, target).unwrap();
    if let Some(request) = &result {
        let moving: Vec<_> = d.panes.order.iter().filter(|n| request.selected.contains(n)).cloned().collect();
        let mut remaining: Vec<_> = d.panes.order.iter().filter(|n| !request.selected.contains(n)).cloned().collect();
        remaining.splice(request.slot..request.slot, moving);
        d.panes.order = remaining;
    }
    result
}

#[test]
fn filtered_noncontiguous_block_preserves_order_and_destination_slot() {
    let mut d = drag_draft();
    slot(&mut d, "B.esp", "C.esp");
    assert_eq!(d.panes.order, ["Core.esm", "Hidden.esp", "A.esp", "B.esp", "C.esp"]);
    slot(&mut d, "A.esp", "Hidden.esp");
    assert_eq!(d.panes.order, ["Core.esm", "A.esp", "B.esp", "Hidden.esp", "C.esp"]);
    let before = d.panes.order.clone();
    assert_eq!(slot(&mut d, "A.esp", "B.esp"), None);
    assert_eq!(d.panes.order, before);
    let unselected = drag_begin(&d.panes, &manager(&d), "C.esp").unwrap();
    assert_eq!(unselected.selected, ["C.esp"]);
}
