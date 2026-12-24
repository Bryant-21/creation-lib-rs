use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use dear_app::AppWakeHandle;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, GWLP_WNDPROC, IMAGE_ICON, LR_LOADFROMFILE, LoadImageW, SendMessageW, SetWindowLongPtrW, WM_CLOSE,
    WM_SETICON,
};
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::WindowEvent;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::host::ToolkitHost;

pub const DEFAULT_WINDOW_SIZE: (i64, i64) = (1600, 900);
const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
const DWMWA_USE_IMMERSIVE_DARK_MODE_PRE_20H1: u32 = 19;
const ICON_SMALL: usize = 0;
const ICON_BIG: usize = 1;

pub trait ShellEvents {
    fn request_quit(&mut self);
    fn handle_file_drop(&mut self, paths: &[PathBuf], pos: [f32; 2]) -> bool;
}

impl ShellEvents for ToolkitHost {
    fn request_quit(&mut self) {
        ToolkitHost::request_quit(self)
    }
    fn handle_file_drop(&mut self, paths: &[PathBuf], pos: [f32; 2]) -> bool {
        ToolkitHost::handle_file_drop(self, paths, pos)
    }
}

/// Settings size (non-positive = unset, falls back to 1600x900), raised to the variant minimum.
pub fn initial_window_size(settings_width: i64, settings_height: i64, minimum: Option<(u32, u32)>) -> (u32, u32) {
    let pick = |value: i64, default: i64| if value > 0 { value } else { default };
    let mut width = pick(settings_width, DEFAULT_WINDOW_SIZE.0).clamp(1, i64::from(u32::MAX)) as u32;
    let mut height = pick(settings_height, DEFAULT_WINDOW_SIZE.1).clamp(1, i64::from(u32::MAX)) as u32;
    if let Some((min_width, min_height)) = minimum {
        width = width.max(min_width);
        height = height.max(min_height);
    }
    (width, height)
}

pub fn ini_path(ini_dir: &Path, ini_name: Option<&str>, variant_id: &str) -> PathBuf {
    match ini_name {
        Some(name) => ini_dir.join(format!("{name}.ini")),
        None => ini_dir.join(format!("toolkit-{variant_id}.ini")),
    }
}

/// `variant_icon` is the variant's icon path as the registry stores it (`resource/icons/x.ico`).
pub fn resolve_window_icon_path(resource_dir: &Path, variant_icon: Option<&str>) -> Option<PathBuf> {
    let variant = variant_icon.map(|icon| {
        let icon = Path::new(icon);
        match icon.strip_prefix("resource") {
            Ok(rest) => resource_dir.join(rest),
            Err(_) => resource_dir.join(icon),
        }
    });
    variant.into_iter().chain([resource_dir.join("icon.ico")]).find(|candidate| candidate.is_file())
}

pub fn signal_ready_file() {
    let Ok(ready) = std::env::var("MODBOX21_READY_FILE") else { return };
    let ready = ready.trim();
    if ready.is_empty() {
        return;
    }
    let path = Path::new(ready);
    let write = || -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, "ready\n")
    };
    match write() {
        Ok(()) => log::info!("Ready signal written: {}", path.display()),
        Err(error) => log::warn!("Failed to write ready signal {}: {error}", path.display()),
    }
}

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(Some(0)).collect()
}

/// Call before the window is created so the taskbar groups by variant.
pub fn set_app_user_model_id(variant_id: &str) {
    let id = wide(format!("ModBox21.{variant_id}"));
    // SAFETY: `id` is a NUL-terminated UTF-16 string that outlives the call.
    let hr = unsafe { SetCurrentProcessExplicitAppUserModelID(id.as_ptr()) };
    if hr < 0 {
        log::warn!("SetCurrentProcessExplicitAppUserModelID failed: {hr:#x}");
    }
}

/// The release exe is GUI-subsystem, so CLI modes (`--fixture list`, `--help`) borrow the parent console;
/// redirected handles stay.
pub fn attach_parent_console() {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE};
    // SAFETY: plain Win32 calls without pointers; AttachConsole fails harmlessly when there is no parent console.
    unsafe {
        if GetStdHandle(STD_OUTPUT_HANDLE).is_null() {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

pub fn hwnd_of(window: &Window) -> Option<HWND> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as HWND),
        _ => None,
    }
}

pub fn set_dark_title_bar(window: &Window) {
    let Some(hwnd) = hwnd_of(window) else { return };
    let enabled: i32 = 1;
    for attribute in [DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_USE_IMMERSIVE_DARK_MODE_PRE_20H1] {
        // SAFETY: `enabled` is a live i32 and the size matches.
        let hr = unsafe { DwmSetWindowAttribute(hwnd, attribute, (&raw const enabled).cast(), size_of::<i32>() as u32) };
        if hr == 0 {
            return;
        }
    }
    log::warn!("Could not enable dark title bar");
}

pub fn set_window_icon(window: &Window, icon_path: &Path) {
    let Some(hwnd) = hwnd_of(window) else { return };
    let path = wide(icon_path);
    for (size, slot) in [(32, ICON_BIG), (16, ICON_SMALL)] {
        // SAFETY: `path` is NUL-terminated; LR_LOADFROMFILE makes the instance argument null.
        let icon = unsafe { LoadImageW(std::ptr::null_mut(), path.as_ptr(), IMAGE_ICON, size, size, LR_LOADFROMFILE) };
        if icon.is_null() {
            log::warn!("Window icon: LoadImageW({size}x{size}) failed for {}", icon_path.display());
            continue;
        }
        // SAFETY: valid window and icon handles; the window owns the icon from here.
        unsafe { SendMessageW(hwnd, WM_SETICON, slot, icon as LPARAM) };
    }
}

pub fn apply_window_geometry(window: &Window, minimum: Option<(u32, u32)>, centered: bool) {
    if let Some((width, height)) = minimum {
        window.set_min_inner_size(Some(LogicalSize::new(width, height)));
    }
    if !centered {
        return;
    }
    let Some(monitor) = window.current_monitor().or_else(|| window.primary_monitor()) else { return };
    let outer = window.outer_size();
    let origin = monitor.position();
    let area = monitor.size();
    let x = origin.x + (area.width as i32 - outer.width as i32) / 2;
    let y = origin.y + (area.height as i32 - outer.height as i32) / 2;
    window.set_outer_position(PhysicalPosition::new(x, y));
}

static CLOSE_REQUESTED: AtomicBool = AtomicBool::new(false);
static ORIGINAL_WNDPROC: AtomicIsize = AtomicIsize::new(0);
static WAKE: Mutex<Option<AppWakeHandle>> = Mutex::new(None);

fn handle_close_message() {
    CLOSE_REQUESTED.store(true, Ordering::SeqCst);
    if let Some(wake) = WAKE.lock().ok().and_then(|guard| guard.clone()) {
        let _ = wake.request_redraw();
    }
}

unsafe extern "system" fn close_veto_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == WM_CLOSE {
        handle_close_message();
        return 0;
    }
    let original = ORIGINAL_WNDPROC.load(Ordering::SeqCst);
    // SAFETY: `original` is the procedure that `install` replaced; it is non-zero while this proc is installed.
    unsafe { CallWindowProcW(std::mem::transmute::<isize, windows_sys::Win32::UI::WindowsAndMessaging::WNDPROC>(original), hwnd, message, wparam, lparam) }
}

pub struct WindowGlue {
    hwnd: HWND,
    cursor: [f32; 2],
    drops: Vec<PathBuf>,
}

impl WindowGlue {
    /// Swallows WM_CLOSE (the X button and Alt+F4) so the shell can run its quit transaction.
    pub fn install(window: &Window, wake: AppWakeHandle) -> Option<Self> {
        let hwnd = hwnd_of(window)?;
        *WAKE.lock().ok()? = Some(wake);
        CLOSE_REQUESTED.store(false, Ordering::SeqCst);
        // SAFETY: replaces the procedure of a window owned by this process's UI thread; the previous one is chained.
        let previous = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, close_veto_proc as *const () as isize) };
        if previous == 0 {
            log::warn!("Close veto: SetWindowLongPtrW failed");
            return None;
        }
        ORIGINAL_WNDPROC.store(previous, Ordering::SeqCst);
        Some(Self { hwnd, cursor: [0.0, 0.0], drops: Vec::new() })
    }

    pub fn on_event(&mut self, event: &WindowEvent) {
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = [position.x as f32, position.y as f32];
            }
            WindowEvent::DroppedFile(path) => self.drops.push(path.clone()),
            _ => {}
        }
    }

    pub fn pump<H: ShellEvents>(&mut self, host: &mut H) -> bool {
        if CLOSE_REQUESTED.swap(false, Ordering::SeqCst) {
            host.request_quit();
        }
        if self.drops.is_empty() {
            return false;
        }
        let paths = std::mem::take(&mut self.drops);
        host.handle_file_drop(&paths, self.cursor)
    }
}

impl Drop for WindowGlue {
    fn drop(&mut self) {
        let original = ORIGINAL_WNDPROC.swap(0, Ordering::SeqCst);
        if original != 0 {
            // SAFETY: restores the procedure saved by `install` on the same window.
            unsafe { SetWindowLongPtrW(self.hwnd, GWLP_WNDPROC, original) };
        }
        if let Ok(mut wake) = WAKE.lock() {
            *wake = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // CLOSE_REQUESTED is process-global, so tests that pump must not interleave.
    static PUMP_LOCK: Mutex<()> = Mutex::new(());

    #[derive(Default)]
    struct FakeHost {
        quits: u32,
        drops: Vec<(Vec<PathBuf>, [f32; 2])>,
        accept: bool,
    }

    impl ShellEvents for FakeHost {
        fn request_quit(&mut self) {
            self.quits += 1;
        }
        fn handle_file_drop(&mut self, paths: &[PathBuf], pos: [f32; 2]) -> bool {
            self.drops.push((paths.to_vec(), pos));
            self.accept
        }
    }

    fn glue() -> WindowGlue {
        WindowGlue { hwnd: std::ptr::null_mut(), cursor: [0.0; 2], drops: Vec::new() }
    }

    #[test]
    fn size_defaults_and_clamps_to_variant_minimum() {
        assert_eq!(initial_window_size(0, 0, None), (1600, 900));
        assert_eq!(initial_window_size(1280, 720, Some((1024, 720))), (1280, 720));
        assert_eq!(initial_window_size(800, 600, Some((1024, 720))), (1024, 720));
        assert_eq!(initial_window_size(-5, 2000, Some((760, 560))), (1600, 2000));
    }

    #[test]
    fn icon_prefers_variant_icon_then_root_fallback() {
        let tmp = std::env::temp_dir().join(format!("mk_icon_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("icons")).unwrap();
        std::fs::write(tmp.join("icon.ico"), b"root").unwrap();
        assert_eq!(resolve_window_icon_path(&tmp, Some("resource/icons/nif.ico")), Some(tmp.join("icon.ico")));
        std::fs::write(tmp.join("icons").join("nif.ico"), b"variant").unwrap();
        assert_eq!(resolve_window_icon_path(&tmp, Some("resource/icons/nif.ico")), Some(tmp.join("icons").join("nif.ico")));
        assert_eq!(resolve_window_icon_path(&tmp, None), Some(tmp.join("icon.ico")));
        std::fs::remove_file(tmp.join("icon.ico")).unwrap();
        assert_eq!(resolve_window_icon_path(&tmp, None), None);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn close_message_is_swallowed_and_forwarded_once() {
        let _guard = PUMP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut glue = glue();
        let mut host = FakeHost::default();
        assert!(!glue.pump(&mut host));
        assert_eq!(host.quits, 0);
        // SAFETY: WM_CLOSE returns before the hwnd or the chained procedure is touched.
        let result = unsafe { close_veto_proc(std::ptr::null_mut(), WM_CLOSE, 0, 0) };
        assert_eq!(result, 0);
        glue.pump(&mut host);
        glue.pump(&mut host);
        assert_eq!(host.quits, 1);
    }

    #[test]
    fn drops_are_batched_with_the_last_cursor_position() {
        let _guard = PUMP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut glue = glue();
        let mut host = FakeHost { accept: true, ..Default::default() };
        glue.on_event(
            &WindowEvent::CursorMoved { device_id: winit::event::DeviceId::dummy(), position: PhysicalPosition::new(300.0, 150.0) },
        );
        glue.on_event(&WindowEvent::DroppedFile(PathBuf::from("a.nif")));
        glue.on_event(&WindowEvent::DroppedFile(PathBuf::from("b.nif")));
        assert!(glue.pump(&mut host));
        assert_eq!(host.drops, vec![(vec![PathBuf::from("a.nif"), PathBuf::from("b.nif")], [300.0, 150.0])]);
        assert!(!glue.pump(&mut host));
        assert_eq!(host.drops.len(), 1);
    }

    #[test]
    fn ready_file_is_written_when_env_is_set() {
        let root = std::env::temp_dir().join(format!("mk_ready_{}", std::process::id()));
        let file = root.join("sub").join("ready.txt");
        // SAFETY: only this test touches the variable.
        unsafe { std::env::set_var("MODBOX21_READY_FILE", &file) };
        signal_ready_file();
        unsafe { std::env::remove_var("MODBOX21_READY_FILE") };
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "ready\n");
        let _ = std::fs::remove_dir_all(&root);
    }
}
