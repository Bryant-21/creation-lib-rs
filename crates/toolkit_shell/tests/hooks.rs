use std::cell::RefCell;
use std::rc::Rc;

use dear_app::imgui::{Context, Ui};
use mk_core::settings::ToolkitSettings;
use toolkit_shell::dock::DockWindow;
use toolkit_shell::host::ToolkitHost;
use toolkit_shell::workspace::{Background, Workspace};
use ui_kit::image_inspector::{ImageInspector, TextureRegistry};

type Events = Rc<RefCell<Vec<String>>>;

struct Hooked {
    id: &'static str,
    events: Events,
    request: Option<&'static str>,
    image: Option<ImageInspector>,
}

impl Workspace for Hooked {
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
        Vec::new()
    }
    fn draw_window(&mut self, _: &Ui, label: &str) -> anyhow::Result<()> {
        self.events.borrow_mut().push(format!("{}:draw_window:{label}", self.id));
        anyhow::ensure!(label != "Broken", "panel failed");
        Ok(())
    }
    fn background(&mut self, bg: &mut Background) {
        self.events.borrow_mut().push(format!("{}:background", self.id));
        bg.switch_to = self.request.take();
    }
    fn pre_frame(&mut self, textures: &mut dyn TextureRegistry) {
        if self.image.is_none() {
            self.image = Some(ImageInspector::new(textures, 2, 2, vec![255; 16]).expect("2x2 image"));
        }
        self.events.borrow_mut().push(format!("{}:pre_frame", self.id));
    }
}

fn hooked(id: &'static str, events: &Events, request: Option<&'static str>) -> Box<dyn Workspace> {
    Box::new(Hooked { id, events: events.clone(), request, image: None })
}

fn host(events: &Events, inbox_request: Option<&'static str>) -> (ToolkitHost, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let settings = ToolkitSettings::from_path(dir.path().join("toolkit_settings.json"), dir.path().join("editor.json"));
    let workspaces = vec![hooked("nif", events, None), hooked("mod_manager", events, inbox_request)];
    (ToolkitHost::new(settings, workspaces), dir)
}

static ONE_CONTEXT: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn background_runs_for_inactive_workspaces_only() {
    let events = Events::default();
    let (mut host, _dir) = host(&events, None);
    host.run_background();
    assert_eq!(*events.borrow(), ["nif:background", "mod_manager:background"], "constructed workspaces run before any activation");
    host.switch_workspace("nif", false).unwrap();
    events.borrow_mut().clear();
    host.run_background();
    assert_eq!(*events.borrow(), ["mod_manager:background"]);
}

#[test]
fn background_switch_request_activates_without_remembering() {
    let events = Events::default();
    let (mut host, _dir) = host(&events, Some("mod_manager"));
    host.switch_workspace("nif", true).unwrap();
    host.run_background();
    assert_eq!(host.active_id(), Some("mod_manager"));
    assert_eq!(host.settings().active_workspace, "nif");
}

#[test]
fn pre_frame_uploads_for_the_active_workspace_only() {
    let _serial = ONE_CONTEXT.lock().unwrap_or_else(|e| e.into_inner());
    let events = Events::default();
    let (mut host, _dir) = host(&events, None);
    let mut ctx = Context::create();
    host.pre_frame(&mut ctx);
    assert!(events.borrow().is_empty());
    host.switch_workspace("mod_manager", false).unwrap();
    host.pre_frame(&mut ctx);
    assert_eq!(*events.borrow(), ["mod_manager:pre_frame"]);
}

#[test]
fn draw_workspace_window_without_gpu_uses_draw_window_and_logs_errors() {
    let _serial = ONE_CONTEXT.lock().unwrap_or_else(|e| e.into_inner());
    let events = Events::default();
    let (mut host, _dir) = host(&events, None);
    host.switch_workspace("nif", false).unwrap();
    let mut ctx = Context::create();
    ctx.set_ini_filename(None::<std::path::PathBuf>).unwrap();
    ctx.font_atlas().try_claim_legacy_renderer().expect("legacy font atlas").build();
    ctx.io_mut().set_display_size([800.0, 600.0]);
    ctx.io_mut().set_delta_time(1.0 / 60.0);
    let ui = ctx.frame();
    assert!(host.draw_workspace_window(ui, "Files##nif", None));
    assert!(!host.draw_workspace_window(ui, "Broken", None));
    let _ = ctx.render_legacy();
    assert_eq!(*events.borrow(), ["nif:draw_window:Files##nif", "nif:draw_window:Broken"]);
}

struct Graph {
    id: &'static str,
    wants_editor: bool,
    editor: Rc<RefCell<Option<dear_node_editor::EditorContext>>>,
}

impl Workspace for Graph {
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
        Vec::new()
    }
    fn draw_window(&mut self, _: &Ui, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn required_addons(&self) -> toolkit_shell::addons::Addons {
        if self.wants_editor { toolkit_shell::addons::Addons::NODE_EDITOR } else { toolkit_shell::addons::Addons::empty() }
    }
    fn attach_node_editor(&mut self, editor: dear_node_editor::EditorContext) {
        *self.editor.borrow_mut() = Some(editor);
    }
}

#[test]
fn node_editor_workspaces_get_their_own_context() {
    let _serial = ONE_CONTEXT.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let settings = ToolkitSettings::from_path(dir.path().join("toolkit_settings.json"), dir.path().join("editor.json"));
    let (behavior, plain) = (Rc::default(), Rc::default());
    let workspaces: Vec<Box<dyn Workspace>> = vec![
        Box::new(Graph { id: "behavior", wants_editor: true, editor: Rc::clone(&behavior) }),
        Box::new(Graph { id: "nif", wants_editor: false, editor: Rc::clone(&plain) }),
    ];
    let mut host = ToolkitHost::new(settings, workspaces);
    let ctx = Context::create();
    let mut asked = Vec::new();
    host.attach_node_editors(|id| {
        asked.push(id.to_owned());
        toolkit_shell::addons::node_editor_context(&ctx, Some(dir.path()), id)
    });
    assert_eq!(asked, ["behavior"]);
    assert!(behavior.borrow().is_some() && plain.borrow().is_none());
    drop(host);
    behavior.borrow_mut().take();
}

#[derive(Default)]
struct Plotting {
    addons: Option<toolkit_shell::addons::Addons>,
    plot: Option<dear_implot::PlotContext>,
    editor: Option<dear_node_editor::EditorContext>,
}

impl Workspace for Plotting {
    fn id(&self) -> &str {
        "voice_changer"
    }
    fn name(&self) -> &str {
        "Voice Changer"
    }
    fn icon(&self) -> &str {
        ""
    }
    fn dock_windows(&self) -> Vec<DockWindow> {
        Vec::new()
    }
    fn draw_window(&mut self, ui: &Ui, _: &str) -> anyhow::Result<()> {
        let plot = self.plot.as_ref().expect("plot context attached");
        let plot_ui = plot.get_plot_ui(ui);
        if let Some(_token) = plot_ui.begin_plot("Waveform") {
            plot_ui.plot_line("samples", &[0.0, 1.0, 0.5], &[0.0, 1.0, 2.0]);
        }
        Ok(())
    }
    fn required_addons(&self) -> toolkit_shell::addons::Addons {
        self.addons.unwrap_or(toolkit_shell::addons::Addons::empty())
    }
    fn attach_plot_context(&mut self, plot: dear_implot::PlotContext) {
        self.plot = Some(plot);
    }
    fn attach_node_editor(&mut self, editor: dear_node_editor::EditorContext) {
        self.editor = Some(editor);
    }
}

#[test]
fn attach_addons_gives_plot_and_node_editor_contexts_usable_while_drawing() {
    use toolkit_shell::addons::Addons;
    let _serial = ONE_CONTEXT.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let settings = ToolkitSettings::from_path(dir.path().join("toolkit_settings.json"), dir.path().join("editor.json"));
    let workspaces: Vec<Box<dyn Workspace>> =
        vec![Box::new(Plotting { addons: Some(Addons::IMPLOT | Addons::NODE_EDITOR), ..Default::default() })];
    let mut host = ToolkitHost::new(settings, workspaces);
    let mut ctx = Context::create();
    ctx.set_ini_filename(None::<std::path::PathBuf>).unwrap();
    ctx.font_atlas().try_claim_legacy_renderer().expect("legacy font atlas").build();
    ctx.io_mut().set_display_size([800.0, 600.0]);
    ctx.io_mut().set_delta_time(1.0 / 60.0);
    host.attach_addons(&ctx, None);
    host.switch_workspace("voice_changer", false).unwrap();
    for _ in 0..2 {
        let ui = ctx.frame();
        ui.window("Waveform##voice_changer").build(|| assert!(host.draw_workspace_window(ui, "Waveform##voice_changer", None)));
        let _ = ctx.render_legacy();
    }

    let mut replaced = ToolkitSettings::from_path(dir.path().join("other.json"), dir.path().join("editor.json"));
    replaced.mod_prefix = "ABC".into();
    host.replace_settings(replaced);
    assert_eq!(host.settings().mod_prefix, "ABC");
    drop(host);
}

struct Extractor {
    pending: Option<String>,
}

impl Workspace for Extractor {
    fn id(&self) -> &str {
        "bsa_extractor"
    }
    fn name(&self) -> &str {
        "BSA Extractor"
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
    fn sync_settings(&mut self, settings: &mut ToolkitSettings) -> bool {
        let Some(dir) = self.pending.take() else { return false };
        settings.paths["fo4"]["extracted_dir"] = dir.into();
        true
    }
}

#[test]
fn a_tools_settings_edit_survives_the_shells_later_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("toolkit_settings.json");
    let settings = ToolkitSettings::from_path(&path, dir.path().join("editor.json"));
    let workspaces: Vec<Box<dyn Workspace>> = vec![Box::new(Extractor { pending: Some("D:/extracted/fo4".into()) })];
    let mut host = ToolkitHost::new(settings, workspaces);
    host.sync_settings();
    let saved = ToolkitSettings::from_path(&path, dir.path().join("editor.json"));
    assert_eq!(saved.get_game_paths("fo4")["extracted_dir"], "D:/extracted/fo4", "saved right away");

    host.sync_settings();
    host.shutdown().unwrap();
    let after = ToolkitSettings::from_path(&path, dir.path().join("editor.json"));
    assert_eq!(after.get_game_paths("fo4")["extracted_dir"], "D:/extracted/fo4", "the shell save keeps it");
}

#[derive(Default)]
struct Coding {
    editors: Vec<dear_imgui_cte::TextEditor>,
}

impl Workspace for Coding {
    fn id(&self) -> &str {
        "coding"
    }
    fn name(&self) -> &str {
        "Coding"
    }
    fn icon(&self) -> &str {
        ""
    }
    fn dock_windows(&self) -> Vec<DockWindow> {
        Vec::new()
    }
    fn required_addons(&self) -> toolkit_shell::addons::Addons {
        toolkit_shell::addons::Addons::TEXT_EDITOR
    }
    fn attach_text_editors(&mut self, make: toolkit_shell::workspace::TextEditorFactory) {
        for _ in 0..2 {
            self.editors.push(make().expect("text editor"));
        }
    }
    fn draw_window(&mut self, ui: &Ui, _label: &str) -> anyhow::Result<()> {
        use dear_imgui_cte::CteUiExt;
        for (i, editor) in self.editors.iter_mut().enumerate() {
            ui.text_editor(editor, format!("editor{i}")).size([300.0, 100.0]).build()?;
        }
        Ok(())
    }
}

#[test]
fn attach_addons_gives_text_editors_only_to_workspaces_that_declare_them() {
    let _serial = ONE_CONTEXT.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let settings = ToolkitSettings::from_path(dir.path().join("toolkit_settings.json"), dir.path().join("editor.json"));
    let workspaces: Vec<Box<dyn Workspace>> = vec![Box::new(Coding::default()), Box::new(Extractor { pending: None })];
    let mut host = ToolkitHost::new(settings, workspaces);
    let mut ctx = Context::create();
    ctx.set_ini_filename(None::<std::path::PathBuf>).unwrap();
    ctx.font_atlas().try_claim_legacy_renderer().expect("legacy font atlas").build();
    ctx.io_mut().set_display_size([800.0, 600.0]);
    ctx.io_mut().set_delta_time(1.0 / 60.0);
    host.attach_addons(&ctx, None);
    host.switch_workspace("coding", false).unwrap();
    for _ in 0..2 {
        let ui = ctx.frame();
        ui.window("Code##coding").build(|| assert!(host.draw_workspace_window(ui, "Code##coding", None)));
        let _ = ctx.render_legacy();
    }
    drop(host);
}
