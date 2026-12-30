//! Menu bar: the Workspace menu (App menu for standalone variants), then the active workspace's menus, View and Help.

use dear_app::imgui::Ui;

use crate::host::ToolkitHost;
use crate::user_guide::draw_help_menu;
use crate::view_menu;

pub const TEXTURE_WORKSPACE_IDS: &[&str] = &[
    "mat_copier",
    "mat_v22_upgrader",
    "texture_upgrader",
    "dds_inspector",
    "dds_png",
    "dds_resizer",
    "color_report",
    "image_utils",
    "img_upscaler",
    "img_quantizer",
];

pub const MAIN_IDS: &[&str] = &["mod_builder", "mod_manager", "esp_editor", "nif", "papyrus", "swf"];

/// Workspace submenus: `(label, sections separated by a separator)`. Ids without a workspace are skipped.
pub const GROUPS: &[(&str, &[&[&str]])] = &[
    ("Textures", &[&["palette", "materials"], TEXTURE_WORKSPACE_IDS]),
    ("Audio", &[&["voice_changer", "voice_browser"], &["audio_extractor", "gun_fire", "laser_beam"]]),
    ("Mesh", &[&["weight_painter", "cloth_maker", "vehicle_maker"]]),
    ("Animations", &[&["bone_editor", "aligner"]]),
    ("Havok", &[&["behavior"], &["annotation_extract", "hkx_packer", "hkx_converter"]]),
    ("NIF", &[&["nif_validation_report", "nif_collision", "nif_fbx", "bulk_nif"]]),
    (
        "Mod Tools",
        &[&[
            "subgraph_maker",
            "bsa_viewer",
            "bsa_extractor",
            "mass_bsa",
            "archlist_creator",
            "folder_renamer",
            "modlist_merger",
            "verified_creations",
            "catalog_editor",
            "poi_editor",
            "re_db",
        ]],
    ),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuAction {
    /// `general`, `paths` or `ws:<id>`.
    OpenSettings(String),
    Theme,
    About,
    Quit,
    ToggleUserGuide,
}

pub fn menu_ids() -> Vec<&'static str> {
    let mut ids = MAIN_IDS.to_vec();
    for (_, sections) in GROUPS {
        sections.iter().for_each(|section| ids.extend_from_slice(section));
    }
    ids
}

/// The caller owns `begin_main_menu_bar`.
pub fn draw_menu_bar(ui: &Ui, host: &mut ToolkitHost, standalone: bool) -> Option<MenuAction> {
    let mut action = if standalone {
        draw_app_menu(ui, host)
    } else {
        draw_workspace_menu(ui, host)
    };
    view_menu::set_shared_labels(&host.shared_panel_labels());
    let workspace = host.active_workspace_mut()?;
    workspace.draw_menu(ui);
    let windows = workspace.dock_windows();
    view_menu::draw(ui, &windows.iter().map(|w| w.label.as_str()).collect::<Vec<_>>());
    if draw_help_menu(ui, workspace.user_guide().is_some()) {
        action = Some(MenuAction::ToggleUserGuide);
    }
    action
}

fn draw_workspace_menu(ui: &Ui, host: &mut ToolkitHost) -> Option<MenuAction> {
    let _menu = ui.begin_menu("Workspace")?;
    workspace_items(ui, host, MAIN_IDS);
    ui.separator();
    for (label, sections) in GROUPS {
        if let Some(_group) = ui.begin_menu(label) {
            for (index, section) in sections.iter().enumerate() {
                if index > 0 {
                    ui.separator();
                }
                workspace_items(ui, host, section);
            }
        }
    }
    ui.separator();
    let mut action = settings_menu(ui, host);
    ui.separator();
    action = about_quit(ui).or(action);
    action
}

fn draw_app_menu(ui: &Ui, host: &ToolkitHost) -> Option<MenuAction> {
    let _menu = ui.begin_menu("App")?;
    let action = settings_menu(ui, host);
    ui.separator();
    about_quit(ui).or(action)
}

fn settings_menu(ui: &Ui, host: &ToolkitHost) -> Option<MenuAction> {
    let _menu = ui.begin_menu("Settings")?;
    let mut action = None;
    if ui.menu_item("General...") {
        action = Some(MenuAction::OpenSettings("general".into()));
    }
    if ui.menu_item("Paths...") {
        action = Some(MenuAction::OpenSettings("paths".into()));
    }
    let active = host.active_id().map(|id| (id.to_owned(), host.workspaces().iter().find(|w| w.id() == id).map(|w| w.name().to_owned())));
    if let Some((id, Some(name))) = active
        && ui.menu_item(format!("{name}..."))
    {
        action = Some(MenuAction::OpenSettings(format!("ws:{id}")));
    }
    ui.separator();
    if ui.menu_item("Theme...") {
        action = Some(MenuAction::Theme);
    }
    action
}

fn about_quit(ui: &Ui) -> Option<MenuAction> {
    let about = ui.menu_item("About");
    let quit = ui.menu_item("Quit");
    if quit {
        Some(MenuAction::Quit)
    } else {
        about.then_some(MenuAction::About)
    }
}

fn workspace_items(ui: &Ui, host: &mut ToolkitHost, ids: &[&str]) {
    for id in ids {
        let Some(name) = host.workspaces().iter().find(|w| w.id() == *id).map(|w| w.name().to_owned()) else { continue };
        let active = host.active_id() == Some(*id);
        let _id = ui.push_id(*id);
        if ui.menu_item_enabled_selected(format!("{name}###workspace"), None::<&str>, active, true)
            && !active
            && let Err(error) = host.switch_workspace(id, true)
        {
            log::error!("{error:#}");
        }
    }
}
