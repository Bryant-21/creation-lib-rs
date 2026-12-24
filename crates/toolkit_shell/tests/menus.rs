use dear_app::imgui::{Context, Ui};
use mk_core::settings::ToolkitSettings;
use toolkit_shell::dock::{DockSlot, DockWindow};
use toolkit_shell::host::ToolkitHost;
use toolkit_shell::menus::draw_menu_bar;
use toolkit_shell::workspace::Workspace;

struct Named(&'static str);

impl Workspace for Named {
    fn id(&self) -> &str {
        self.0
    }
    fn name(&self) -> &str {
        self.0
    }
    fn icon(&self) -> &str {
        ""
    }
    fn dock_windows(&self) -> Vec<DockWindow> {
        vec![DockWindow { label: format!("Main##{}", self.0), slot: DockSlot::Main, visible_by_default: true }]
    }
    fn draw_window(&mut self, _: &Ui, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

#[test]
fn menu_bar_draws_in_both_modes_with_a_partial_registry() {
    let dir = tempfile::tempdir().unwrap();
    let settings = ToolkitSettings::from_path(dir.path().join("toolkit_settings.json"), dir.path().join("editor.json"));
    let workspaces: Vec<Box<dyn Workspace>> = vec![Box::new(Named("nif")), Box::new(Named("search"))];
    let mut host = ToolkitHost::new(settings, workspaces);
    host.switch_workspace("nif", false).unwrap();

    let mut ctx = Context::create();
    ctx.set_ini_filename(None::<std::path::PathBuf>).unwrap();
    ctx.font_atlas().try_claim_legacy_renderer().expect("legacy font atlas").build();
    ctx.io_mut().set_display_size([1200.0, 800.0]);
    ctx.io_mut().set_delta_time(1.0 / 60.0);
    for standalone in [false, true] {
        let ui = ctx.frame();
        if let Some(_bar) = ui.begin_main_menu_bar() {
            assert_eq!(draw_menu_bar(ui, &mut host, standalone), None);
        }
        let _ = ctx.render_legacy();
    }
    assert_eq!(host.active_id(), Some("nif"));
}
