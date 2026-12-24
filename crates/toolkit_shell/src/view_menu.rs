//! Thread-local dock-window visibility store: the dock frame reads it and workspaces' `draw_menu` toggle it through [`draw`].

use std::cell::RefCell;
use std::collections::HashMap;

use dear_app::imgui::Ui;

thread_local! {
    static VISIBLE: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
    static SHARED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// `Files##papyrus` -> `Files`.
pub fn display_name(label: &str) -> &str {
    label.find("##").map_or(label, |at| &label[..at])
}

/// An existing entry keeps its state.
pub fn register(label: &str, visible_by_default: bool) {
    VISIBLE.with_borrow_mut(|map| {
        map.entry(label.to_owned()).or_insert(visible_by_default);
    });
}

pub fn is_visible(label: &str) -> Option<bool> {
    VISIBLE.with_borrow(|map| map.get(label).copied())
}

/// False when the label is unknown.
pub fn set_visible(label: &str, visible: bool) -> bool {
    VISIBLE.with_borrow_mut(|map| map.get_mut(label).map(|slot| *slot = visible).is_some())
}

pub fn toggle(label: &str) -> bool {
    is_visible(label).is_some_and(|visible| set_visible(label, !visible))
}

/// Panels listed under every View menu (`["Log"]`).
pub fn set_shared_labels(labels: &[&str]) {
    SHARED.with_borrow_mut(|shared| *shared = labels.iter().map(|l| (*l).to_owned()).collect());
}

pub fn shared_labels() -> Vec<String> {
    SHARED.with_borrow(Clone::clone)
}

pub fn draw(ui: &Ui, workspace_labels: &[&str]) {
    draw_named(ui, workspace_labels, "View");
}

pub fn draw_named(ui: &Ui, workspace_labels: &[&str], menu_label: &str) {
    let Some(_menu) = ui.begin_menu(menu_label) else { return };
    let item = |label: &str| {
        if let Some(visible) = is_visible(label)
            && ui.menu_item_enabled_selected(display_name(label), None::<&str>, visible, true)
        {
            set_visible(label, !visible);
        }
    };
    workspace_labels.iter().for_each(|label| item(label));
    let shared = shared_labels();
    if !shared.is_empty() {
        ui.separator();
        shared.iter().for_each(|label| item(label));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_name_strips_the_first_suffix_only() {
        assert_eq!(display_name("Files##papyrus"), "Files");
        assert_eq!(display_name("Log"), "Log");
        assert_eq!(display_name("A##b##c"), "A");
        assert_eq!(display_name(""), "");
    }

    #[test]
    fn unknown_labels_are_none_and_known_ones_toggle() {
        assert_eq!(is_visible("Missing##x"), None);
        assert!(!toggle("Missing##x"));
        register("Files##papyrus", true);
        register("Files##papyrus", false);
        assert_eq!(is_visible("Files##papyrus"), Some(true), "re-registering keeps state");
        assert!(toggle("Files##papyrus"));
        assert_eq!(is_visible("Files##papyrus"), Some(false));
    }
}
