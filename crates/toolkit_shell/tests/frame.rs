use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Mutex;

use dear_app::imgui::{Context, FontId, Key, Ui};
use mk_core::settings::ToolkitSettings;
use toolkit_shell::dock::{DockSlot, DockWindow};
use toolkit_shell::frame::{ShellFrame, configure_io};
use toolkit_shell::host::ToolkitHost;
use toolkit_shell::user_guide::UserGuide;
use toolkit_shell::variants::AppVariant;
use toolkit_shell::view_menu;
use toolkit_shell::workspace::Workspace;

static VARIANT: AppVariant = AppVariant { id: "full", exe_name: "App", window_title: "App", default_workspace: "demo", ..AppVariant::DEFAULT };

// One live ImGui context per process.
static LOCK: Mutex<()> = Mutex::new(());

type Calls = Rc<RefCell<Vec<String>>>;

struct Demo {
    calls: Calls,
    quit: Rc<Cell<bool>>,
}

impl Workspace for Demo {
    fn id(&self) -> &str {
        "demo"
    }
    fn name(&self) -> &str {
        "Demo"
    }
    fn icon(&self) -> &str {
        ""
    }
    fn dock_windows(&self) -> Vec<DockWindow> {
        [
            ("Files##demo", DockSlot::Left, true),
            ("Outline##demo", DockSlot::LeftBottom, true),
            ("Editor##demo", DockSlot::Main, true),
            ("Properties##demo", DockSlot::Right, true),
            ("Output##demo", DockSlot::Bottom, false),
        ]
        .into_iter()
        .map(|(label, slot, visible_by_default)| DockWindow { label: label.into(), slot, visible_by_default })
        .collect()
    }
    fn draw_window(&mut self, ui: &Ui, label: &str) -> anyhow::Result<()> {
        ui.text(label);
        self.calls.borrow_mut().push(label.to_owned());
        Ok(())
    }
    fn toolbar(&mut self, ui: &Ui, _icon_font: FontId) -> bool {
        self.calls.borrow_mut().push("toolbar".into());
        ui.button("\u{f0c7}");
        true
    }
    fn take_quit_request(&mut self) -> bool {
        self.quit.take()
    }
    fn user_guide(&self) -> Option<UserGuide> {
        UserGuide::from_body("Demo", "demo", "# Demo\n\nGuide body.")
    }
}

#[test]
fn shell_frame_docks_the_active_workspace_and_runs_the_quit_transaction() {
    let _lock = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let settings = ToolkitSettings::from_path(dir.path().join("toolkit_settings.json"), dir.path().join("editor.json"));
    let calls = Calls::default();
    let quit = Rc::new(Cell::new(false));
    let mut host = ToolkitHost::new(settings, vec![Box::new(Demo { calls: calls.clone(), quit: quit.clone() })]);
    let mut frame = ShellFrame::new(&VARIANT, &host, None);

    assert_eq!(frame.dock.slot_labels(DockSlot::Bottom), ["Log", "Output##demo"]);
    assert_eq!(frame.dock.slot_labels(DockSlot::Right), ["Properties##demo", "Help##demo"]);
    assert_eq!(view_menu::is_visible("Help##demo"), Some(false));
    assert_eq!(view_menu::is_visible("Log"), Some(false));

    let mut ctx = Context::create();
    ctx.set_ini_filename(None::<std::path::PathBuf>).unwrap();
    ctx.font_atlas().try_claim_legacy_renderer().expect("legacy font atlas").build();
    configure_io(ctx.io_mut());
    ctx.io_mut().set_display_size([1400.0, 900.0]);
    ctx.io_mut().set_delta_time(1.0 / 60.0);
    let mut run = |host: &mut ToolkitHost, frame: &mut ShellFrame| {
        let ui = ctx.frame();
        let outcome = frame.draw(ui, host, None);
        let _ = ctx.render_legacy();
        outcome
    };
    for _ in 0..3 {
        assert!(!run(&mut host, &mut frame).exit);
    }
    assert_eq!(host.active_id(), Some("demo"));
    let drawn = calls.borrow().clone();
    for label in ["Files##demo", "Outline##demo", "Editor##demo", "Properties##demo", "toolbar"] {
        assert!(drawn.iter().any(|c| c == label), "{label} not drawn: {drawn:?}");
    }
    assert!(!drawn.iter().any(|c| c == "Output##demo"), "hidden by default");

    view_menu::set_visible("Output##demo", true);
    run(&mut host, &mut frame);
    assert!(calls.borrow().iter().any(|c| c == "Output##demo"));

    quit.set(true);
    assert!(run(&mut host, &mut frame).exit, "the workspace's own Quit runs the quit transaction");
    assert!(!quit.get(), "the request is taken once");
}

struct TwoPages {
    id: &'static str,
    calls: Calls,
}

impl Workspace for TwoPages {
    fn id(&self) -> &str {
        self.id
    }
    fn name(&self) -> &str {
        self.id
    }
    fn icon(&self) -> &str {
        ""
    }
    fn dock_windows(&self) -> Vec<DockWindow> {
        ["First", "Second"]
            .map(|page| DockWindow { label: format!("{page}##{}", self.id), slot: DockSlot::Main, visible_by_default: true })
            .into()
    }
    fn draw_window(&mut self, ui: &Ui, label: &str) -> anyhow::Result<()> {
        ui.text(label);
        self.calls.borrow_mut().push(label.to_owned());
        Ok(())
    }
}

#[test]
fn a_workspace_opens_on_its_first_main_tab_each_time() {
    let _lock = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let settings = ToolkitSettings::from_path(dir.path().join("toolkit_settings.json"), dir.path().join("editor.json"));
    let calls = Calls::default();
    let pages = |id| Box::new(TwoPages { id, calls: calls.clone() }) as Box<dyn Workspace>;
    let mut host = ToolkitHost::new(settings, vec![pages("demo"), pages("other")]);
    let mut frame = ShellFrame::new(&VARIANT, &host, None);
    let mut ctx = Context::create();
    ctx.set_ini_filename(None::<std::path::PathBuf>).unwrap();
    ctx.font_atlas().try_claim_legacy_renderer().expect("legacy font atlas").build();
    configure_io(ctx.io_mut());
    ctx.io_mut().set_display_size([1400.0, 900.0]);
    ctx.io_mut().set_delta_time(1.0 / 60.0);
    let mut shown = |host: &mut ToolkitHost| {
        for _ in 0..6 {
            calls.borrow_mut().clear();
            frame.draw(ctx.frame(), host, None);
            let _ = ctx.render_legacy();
        }
        calls.borrow().clone()
    };
    assert_eq!(shown(&mut host), ["First##demo"]);
    host.switch_workspace("other", false).unwrap();
    assert_eq!(shown(&mut host), ["First##other"]);
    host.switch_workspace("demo", false).unwrap();
    assert_eq!(shown(&mut host), ["First##demo"]);
}

struct OwnHelp {
    calls: Calls,
}

impl Workspace for OwnHelp {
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
        vec![
            DockWindow { label: "Editor##papyrus".into(), slot: DockSlot::Main, visible_by_default: true },
            DockWindow { label: "Help##papyrus".into(), slot: DockSlot::Right, visible_by_default: false },
        ]
    }
    fn draw_window(&mut self, ui: &Ui, label: &str) -> anyhow::Result<()> {
        ui.text(label);
        self.calls.borrow_mut().push(label.to_owned());
        Ok(())
    }
    fn user_guide(&self) -> Option<UserGuide> {
        UserGuide::from_body("Papyrus", "papyrus", "# Papyrus\n\nGuide body.")
    }
}

#[test]
fn f1_toggles_a_help_window_the_workspace_declares_itself() {
    let _lock = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let settings = ToolkitSettings::from_path(dir.path().join("toolkit_settings.json"), dir.path().join("editor.json"));
    let calls = Calls::default();
    let mut host = ToolkitHost::new(settings, vec![Box::new(OwnHelp { calls: calls.clone() })]);
    let mut frame = ShellFrame::new(&VARIANT, &host, None);
    assert_eq!(frame.dock.slot_labels(DockSlot::Right), ["Help##papyrus"], "no generated duplicate");

    let mut ctx = Context::create();
    ctx.set_ini_filename(None::<std::path::PathBuf>).unwrap();
    ctx.font_atlas().try_claim_legacy_renderer().expect("legacy font atlas").build();
    configure_io(ctx.io_mut());
    ctx.io_mut().set_display_size([1400.0, 900.0]);
    ctx.io_mut().set_delta_time(1.0 / 60.0);
    let mut run = |host: &mut ToolkitHost, frame: &mut ShellFrame, f1: Option<bool>| {
        if let Some(down) = f1 {
            ctx.io_mut().add_key_event(Key::F1, down);
        }
        let ui = ctx.frame();
        frame.draw(ui, host, None);
        let _ = ctx.render_legacy();
    };
    for _ in 0..2 {
        run(&mut host, &mut frame, None);
    }
    assert!(!calls.borrow().iter().any(|c| c == "Help##papyrus"));

    run(&mut host, &mut frame, Some(true));
    run(&mut host, &mut frame, Some(false));
    assert_eq!(view_menu::is_visible("Help##papyrus"), Some(true));
    run(&mut host, &mut frame, None);
    assert!(calls.borrow().iter().any(|c| c == "Help##papyrus"), "the workspace draws its own help body");

    run(&mut host, &mut frame, Some(true));
    run(&mut host, &mut frame, Some(false));
    assert_eq!(view_menu::is_visible("Help##papyrus"), Some(false));
}

fn window_depth() -> i32 {
    // SAFETY: only called while a frame is being built, so a context is current.
    unsafe { (*dear_app::imgui::sys::igGetCurrentContext()).CurrentWindowStack.Size }
}

struct Probe {
    depth: Rc<Cell<i32>>,
}

impl tool_window::ToolWindow for Probe {
    fn id(&self) -> &'static str {
        "probe"
    }
    fn title(&self) -> &str {
        "Probe"
    }
    fn default_size(&self) -> [f32; 2] {
        [1.0, 1.0]
    }
    fn draw_content(&mut self, ui: &Ui) {
        ui.text("probe content");
        self.depth.set(window_depth());
    }
    fn settings(&self) -> serde_json::Value {
        serde_json::Value::Null
    }
    fn cleanup(&mut self) {}
}

struct Plain {
    depth: Rc<Cell<i32>>,
}

impl Workspace for Plain {
    fn id(&self) -> &str {
        "probe"
    }
    fn name(&self) -> &str {
        "Probe"
    }
    fn icon(&self) -> &str {
        ""
    }
    fn dock_windows(&self) -> Vec<DockWindow> {
        vec![DockWindow { label: "Probe##probe".into(), slot: DockSlot::Main, visible_by_default: true }]
    }
    fn draw_window(&mut self, ui: &Ui, _: &str) -> anyhow::Result<()> {
        ui.text("probe content");
        self.depth.set(window_depth());
        Ok(())
    }
}

fn content_depth(workspace: Box<dyn Workspace>, depth: &Cell<i32>) -> i32 {
    let _lock = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let settings = ToolkitSettings::from_path(dir.path().join("toolkit_settings.json"), dir.path().join("editor.json"));
    let mut host = ToolkitHost::new(settings, vec![workspace]);
    let mut frame = ShellFrame::new(&VARIANT, &host, None);
    let mut ctx = Context::create();
    ctx.set_ini_filename(None::<std::path::PathBuf>).unwrap();
    ctx.font_atlas().try_claim_legacy_renderer().expect("legacy font atlas").build();
    configure_io(ctx.io_mut());
    ctx.io_mut().set_display_size([1400.0, 900.0]);
    ctx.io_mut().set_delta_time(1.0 / 60.0);
    for _ in 0..3 {
        let ui = ctx.frame();
        frame.draw(ui, &mut host, None);
        let _ = ctx.render_legacy();
    }
    depth.get()
}

#[test]
fn tool_workspace_draws_in_the_shell_dock_window_not_a_nested_one() {
    let (tool_depth, plain_depth) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
    let tool = toolkit_shell::tool_workspace::ToolWorkspace::new("probe", "Probe", "P", Probe { depth: tool_depth.clone() });
    let tool = content_depth(Box::new(tool), &tool_depth);
    let plain = content_depth(Box::new(Plain { depth: plain_depth.clone() }), &plain_depth);
    assert!(plain > 0);
    assert_eq!(tool, plain, "ToolWorkspace began a second window inside the dock window");
}
