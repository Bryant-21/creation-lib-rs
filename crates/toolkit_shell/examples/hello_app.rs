// `cargo run -p toolkit_shell --example hello_app` (opens a window).
use dear_app::imgui::Ui;
use dear_app::{
    AppConfig, Application, EventContext, FrameContext, GpuContext, InitContext, InitializedContext, PrepareFrameContext,
    RunError,
};
use mk_core::settings::ToolkitSettings;
use toolkit_shell::dock::{DockSlot, DockWindow};
use toolkit_shell::frame::{ShellFrame, configure_io};
use toolkit_shell::host::ToolkitHost;
use toolkit_shell::platform::{self, WindowGlue};
use toolkit_shell::variants::AppVariant;
use toolkit_shell::workspace::Workspace;
use ui_kit::{fonts, theme};

static VARIANT: AppVariant = AppVariant {
    id: "hello",
    exe_name: "Hello",
    window_title: "Hello",
    workspace_ids: Some(&["hello"]),
    default_workspace: "hello",
    icon_path: "",
    include_ai_panel: false,
    include_index_settings: false,
    minimum_window_size: Some((640, 400)),
    start_centered: true,
    auto_hide_single_window_tabs: true,
    fullscreen_workspace: false,
};

struct Hello;

impl Workspace for Hello {
    fn id(&self) -> &str {
        "hello"
    }
    fn name(&self) -> &str {
        "Hello"
    }
    fn icon(&self) -> &str {
        ""
    }
    fn dock_windows(&self) -> Vec<DockWindow> {
        vec![DockWindow { label: "Hello##hello".into(), slot: DockSlot::Main, visible_by_default: true }]
    }
    fn draw_window(&mut self, ui: &Ui, _label: &str) -> anyhow::Result<()> {
        ui.text("Hello from toolkit_shell");
        Ok(())
    }
}

struct App {
    host: ToolkitHost,
    frame: Option<ShellFrame>,
    glue: Option<WindowGlue>,
}

impl Application for App {
    fn configure_imgui(&mut self, context: &mut InitContext<'_>) -> Result<(), RunError> {
        let ctx = context.imgui();
        let fonts = fonts::install(ctx);
        theme::apply(ctx.style_mut(), &theme::get_theme(&self.host.settings().theme), &Default::default(), 1.0);
        configure_io(ctx.io_mut());
        self.host.set_fonts(fonts);
        self.host.attach_addons(ctx, None);
        self.frame = Some(ShellFrame::new(&VARIANT, &self.host, Some(fonts.body)));
        Ok(())
    }

    fn initialized(&mut self, context: &mut InitializedContext<'_>, _gpu: &mut GpuContext<'_>) -> Result<(), RunError> {
        platform::set_dark_title_bar(context.window());
        self.glue = WindowGlue::install(context.window(), context.wake_handle());
        Ok(())
    }

    fn event(&mut self, context: &mut EventContext<'_>) -> Result<(), RunError> {
        if let Some(glue) = &mut self.glue {
            glue.on_event(context.event());
        }
        ui_kit::dpi::event(context);
        Ok(())
    }

    fn prepare_frame(&mut self, context: &mut PrepareFrameContext<'_>) -> Result<(), RunError> {
        ui_kit::dpi::prepare_frame(context);
        self.host.pre_frame(context);
        Ok(())
    }

    fn frame(&mut self, context: &mut FrameContext<'_>) -> Result<(), RunError> {
        if let Some(glue) = &mut self.glue {
            glue.pump(&mut self.host);
        }
        let ui = context.ui();
        if let Some(frame) = &mut self.frame
            && frame.draw(ui, &mut self.host, Some(context.gpu())).exit
        {
            context.request_exit();
        }
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join("toolkit_shell_hello");
    std::fs::create_dir_all(&dir)?;
    let settings = ToolkitSettings::from_path(dir.join("settings.json"), dir.join("editor.json"));
    let host = ToolkitHost::new(settings, vec![Box::new(Hello)]);
    let config = AppConfig { window_title: VARIANT.window_title.to_owned(), ..AppConfig::default() };
    Ok(dear_app::run(config, App { host, frame: None, glue: None })?)
}
