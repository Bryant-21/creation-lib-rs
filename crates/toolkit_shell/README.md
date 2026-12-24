# toolkit_shell

The generic native app shell behind ModBox21, built on [dear-imgui-rs](https://crates.io/crates/dear-imgui-rs)
via `dear-app` (winit + wgpu). It has no modding dependencies, so any desktop tool can use it.

| Crate | What it gives you |
|---|---|
| `ui_kit` | theme and theme editor, fonts, per-monitor DPI (`dpi`) plus `assets/dpi_aware.manifest`, widgets, file dialogs, log panel, markdown, code view, image inspector, audio player, gizmo, crash log (`crash`), offscreen screenshots, settings-page framework |
| `tool_window` | floating tool windows with persisted state and background jobs |
| `toolkit_shell` | workspaces, the dock layout (`MainDockSpace`, five slots), menu bar and toolbar, View menu, user guide, settings window, quit transaction, close veto and file drop (`platform`), window icon and title bar, logging, ImPlot / node-editor / text-editor add-ons |

Settings persist through `mk_core::settings::ToolkitSettings`. The modding parts of ModBox21 (index
building, setup wizard, game paths, the renderer-backed 3D viewport) live in `toolkit_shell_modding`, which
is not part of this layer.

## Hello app

[`examples/hello_app.rs`](examples/hello_app.rs) is the smallest complete app: one workspace with one docked
panel, the theme, fonts, DPI handling and the quit transaction. Run it with
`cargo run -p toolkit_shell --example hello_app`.

The shape is:

1. Implement `workspace::Workspace` (id, name, dock windows, `draw_window`).
2. Build a `host::ToolkitHost` from a `ToolkitSettings` and your workspaces.
3. In `dear_app::Application::configure_imgui`, install fonts and the theme, call `frame::configure_io`, and
   create a `frame::ShellFrame` with a `&'static variants::AppVariant` that describes your app.
   The settings window starts empty: pass your own sections with `ShellFrame::with_settings_window`
   (`SettingsWindow::new(sections)`), and the About version with `with_version`.
4. Each frame, call `ShellFrame::draw` and exit when it returns `exit`.

To embed the DPI manifest in a Windows exe, point your `build.rs` resource script at
`ui_kit/assets/dpi_aware.manifest`, as `modbox21/build.rs` does.
