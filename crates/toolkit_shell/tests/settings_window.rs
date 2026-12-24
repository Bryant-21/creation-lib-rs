use std::cell::RefCell;
use std::io;
use std::rc::Rc;

use dear_app::imgui::{Context, Ui};
use mk_core::settings::ToolkitSettings;
use toolkit_shell::dock::DockWindow;
use toolkit_shell::host::ToolkitHost;
use toolkit_shell::settings_window::SettingsWindow;
use toolkit_shell::workspace::Workspace;
use ui_kit::settings::SettingsSection;

struct FakeSection(&'static str);

impl SettingsSection for FakeSection {
    fn id(&self) -> &'static str {
        self.0
    }
    fn label(&self) -> &'static str {
        self.0
    }
    fn load(&mut self, _: &ToolkitSettings) {}
    fn draw(&mut self, _: &Ui, _: &mut ToolkitSettings) {}
    fn save(&mut self, _: &mut ToolkitSettings) -> io::Result<()> {
        Ok(())
    }
}

fn sections(ids: &[&'static str]) -> Vec<Box<dyn SettingsSection>> {
    ids.iter().map(|id| Box::new(FakeSection(id)) as Box<dyn SettingsSection>).collect()
}

struct WithSettings(Rc<RefCell<u32>>);

impl Workspace for WithSettings {
    fn id(&self) -> &str {
        "papyrus"
    }
    fn name(&self) -> &str {
        "Papyrus"
    }
    fn icon(&self) -> &str {
        ""
    }
    fn dock_windows(&self) -> Vec<DockWindow> {
        Vec::new()
    }
    fn draw_window(&mut self, _: &Ui, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn draw_settings(&mut self, ui: &Ui) -> bool {
        ui.text("Papyrus settings");
        *self.0.borrow_mut() += 1;
        true
    }
}

fn settings(dir: &tempfile::TempDir) -> ToolkitSettings {
    ToolkitSettings::from_path(dir.path().join("toolkit_settings.json"), dir.path().join("editor.json"))
}

#[test]
fn app_supplied_sections_drive_the_rail_and_unknown_ids_fall_back_to_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let mut hidden = SettingsWindow::new(sections(&["general", "paths"]));
    assert_eq!(hidden.section_ids(), ["general", "paths"]);
    hidden.open("indexes", &settings);
    assert_eq!(hidden.selected_section(), Some("general"));

    let mut full = SettingsWindow::new(sections(&["general", "paths", "indexes"]));
    assert_eq!(full.section_ids(), ["general", "paths", "indexes"]);
    full.open("indexes", &settings);
    assert_eq!(full.selected_section(), Some("indexes"));
    full.open("paths", &settings);
    assert_eq!(full.selected_section(), Some("paths"));
    full.open("ws:papyrus", &settings);
    assert_eq!(full.selected_section(), None);
    assert!(full.is_open());
}

#[test]
fn workspace_page_draws_the_active_workspace_settings() {
    let dir = tempfile::tempdir().unwrap();
    let calls = Rc::new(RefCell::new(0));
    let mut host = ToolkitHost::new(settings(&dir), vec![Box::new(WithSettings(calls.clone()))]);
    host.switch_workspace("papyrus", false).unwrap();
    let mut window = SettingsWindow::new(Vec::new());
    window.open("ws:papyrus", host.settings());

    let mut ctx = Context::create();
    ctx.set_ini_filename(None::<std::path::PathBuf>).unwrap();
    ctx.font_atlas().try_claim_legacy_renderer().expect("legacy font atlas").build();
    ctx.io_mut().set_display_size([1200.0, 800.0]);
    ctx.io_mut().set_delta_time(1.0 / 60.0);
    for _ in 0..2 {
        let ui = ctx.frame();
        window.draw(ui, &mut host);
        let _ = ctx.render_legacy();
    }
    assert_eq!(*calls.borrow(), 2);
    assert!(window.is_open() && !window.saved_and_closed);
}

#[test]
fn save_writes_the_settings_file_and_runs_the_after_save_hook() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = settings(&dir);
    let saved = Rc::new(RefCell::new(0));
    let counter = saved.clone();
    let mut window = SettingsWindow::new(sections(&["general"])).with_after_save(move |_| *counter.borrow_mut() += 1);
    window.open("general", &settings);
    window.save(&mut settings);
    assert!(dir.path().join("toolkit_settings.json").is_file());
    assert_eq!(*saved.borrow(), 1);
}
