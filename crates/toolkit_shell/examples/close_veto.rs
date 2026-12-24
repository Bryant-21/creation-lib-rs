// Proves the WM_CLOSE veto: clicking X (or Alt+F4) opens "Quit?" and Cancel keeps the window.
// `cargo run -p toolkit_shell --example close_veto [-- --timeout <secs>] [--auto]`
// --auto posts WM_CLOSE to itself, checks the veto and exits 0 (1 on failure).
use std::path::PathBuf;
use std::time::{Duration, Instant};

use dear_app::imgui::Condition;
use dear_app::{AppConfig, Application, EventContext, FrameContext, GpuContext, InitializedContext, RunError, run};
use toolkit_shell::platform::{self, ShellEvents, WindowGlue};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

#[derive(Default)]
struct QuitState {
    pending: bool,
    drops: Vec<PathBuf>,
}

impl ShellEvents for QuitState {
    fn request_quit(&mut self) {
        self.pending = true;
    }
    fn handle_file_drop(&mut self, paths: &[PathBuf], _pos: [f32; 2]) -> bool {
        self.drops.extend_from_slice(paths);
        true
    }
}

struct Demo {
    glue: Option<WindowGlue>,
    state: QuitState,
    auto: bool,
    deadline: Instant,
    frame: u32,
    failed: bool,
    hwnd: HWND,
    auto_cancel: bool,
}

impl Application for Demo {
    fn initialized(&mut self, context: &mut InitializedContext<'_>, _gpu: &mut GpuContext<'_>) -> Result<(), RunError> {
        let window = context.window();
        platform::set_dark_title_bar(window);
        platform::apply_window_geometry(window, Some((640, 360)), true);
        self.hwnd = platform::hwnd_of(window).unwrap_or(std::ptr::null_mut());
        self.glue = WindowGlue::install(window, context.wake_handle());
        if self.glue.is_none() {
            return Err(RunError::Recovery { message: "close veto not installed".into() });
        }
        Ok(())
    }

    fn event(&mut self, context: &mut EventContext<'_>) -> Result<(), RunError> {
        if context.window_id() == context.main_window().id()
            && let Some(glue) = &mut self.glue
        {
            glue.on_event(context.event());
        }
        Ok(())
    }

    fn frame(&mut self, context: &mut FrameContext<'_>) -> Result<(), RunError> {
        if let Some(glue) = &mut self.glue {
            glue.pump(&mut self.state);
        }
        self.frame += 1;
        let ui = context.ui();
        ui.window("close_veto").position([20.0, 20.0], Condition::Always).build(|| {
            ui.text("Click X or press Alt+F4: the window must stay and ask.");
            ui.text(format!("dropped files: {}", self.state.drops.len()));
        });
        if self.state.pending {
            ui.open_popup("Quit?");
            self.state.pending = false;
        }
        let mut quit = false;
        if let Some(_popup) = ui.begin_modal_popup("Quit?") {
            ui.text("Quit the application?");
            if ui.button("Quit") {
                quit = true;
            }
            ui.same_line();
            if ui.button("Cancel") || std::mem::take(&mut self.auto_cancel) {
                ui.close_current_popup();
            }
        }

        if self.auto {
            self.drive_auto(context, ui.is_popup_open("Quit?"));
        }
        if quit || Instant::now() >= self.deadline {
            context.request_exit();
        }
        if self.failed {
            std::process::exit(1);
        }
        Ok(())
    }
}

impl Demo {
    fn drive_auto(&mut self, context: &mut FrameContext<'_>, popup_open: bool) {
        match self.frame {
            10 => {
                // SAFETY: posts to our own live window.
                unsafe { PostMessageW(self.hwnd, WM_CLOSE, 0, 0) };
            }
            30 => {
                if !popup_open {
                    eprintln!("close_veto: FAIL no Quit? popup after WM_CLOSE");
                    self.failed = true;
                }
                self.auto_cancel = true;
            }
            45 => {
                println!("close_veto: OK window survived WM_CLOSE, popup shown and cancelled");
                context.request_exit();
            }
            _ => {}
        }
    }
}

fn main() -> Result<(), RunError> {
    let args: Vec<String> = std::env::args().collect();
    let auto = args.iter().any(|a| a == "--auto");
    let timeout = args.iter().position(|a| a == "--timeout").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(30u64);
    let config = AppConfig { window_title: "close_veto".into(), window_size: (800.0, 450.0), ..Default::default() };
    run(config, Demo { glue: None, state: QuitState::default(), auto, deadline: Instant::now() + Duration::from_secs(timeout), frame: 0, failed: false, hwnd: std::ptr::null_mut(), auto_cancel: false })
}
