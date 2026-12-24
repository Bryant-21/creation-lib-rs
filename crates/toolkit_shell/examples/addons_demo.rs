// `cargo run -p toolkit_shell --example addons_demo -- --screenshot <png>`.
use std::path::PathBuf;

use dear_app::imgui::{Condition, Context};
use dear_imgui_cte::{CteUiExt, Language, TextEditor};
use dear_implot::{AxisFlags, DragToolFlags, DragToolId};
use dear_node_editor::{LinkId, NodeEditorUiExt, NodeId, PinId, PinKind};
use toolkit_shell::addons::{ShellAddons, node_editor_context};
use ui_kit::{fonts, screenshot, theme};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let mut out = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--screenshot" => out = args.next().map(PathBuf::from),
            other => panic!("unknown argument {other}"),
        }
    }
    let out = out.ok_or("--screenshot <png> is required (the demo has no interactive mode)")?;

    let mut ctx = Context::create();
    ctx.set_ini_filename(None::<PathBuf>)?;
    fonts::install(&mut ctx);
    theme::apply(ctx.style_mut(), &theme::get_theme(theme::DEFAULT_THEME_ID), &theme::ColorOverrides::new(), 1.0);

    let addons = ShellAddons::new(&ctx)?;
    let graph = node_editor_context(&ctx, None, "demo")?;
    let mut cpp = TextEditor::try_create(&ctx)?;
    cpp.set_text("// AS3 stand-in\nint main() {\n    return 0;\n}\n")?;
    cpp.set_language(Some(Language::Cpp));
    let mut json = TextEditor::try_create(&ctx)?;
    json.set_text("{\n  \"name\": \"manifest\",\n  \"version\": 1\n}\n")?;
    json.set_language(Some(Language::Json));

    let xs: Vec<f64> = (0..64).map(|i| f64::from(i) / 8.0).collect();
    let ys: Vec<f64> = xs.iter().map(|x| x.sin()).collect();
    let mut point = (3.0_f64, 0.5_f64);
    let mut first = true;

    screenshot::render_png(&out, &mut ctx, (1100, 760), 12, theme::tokens().background, |ui| {
        let viewport = ui.main_viewport();
        ui.window("Add-ons")
            .position(viewport.work_pos(), Condition::Always)
            .size(viewport.work_size(), Condition::Always)
            .build(|| {
                let plot_ui = addons.plot.get_plot_ui(ui);
                if let Some(_plot) = plot_ui.begin_plot_with_size("Plot", [-1.0, 200.0]) {
                    plot_ui.setup_axes(Some("x"), Some("y"), AxisFlags::NONE, AxisFlags::NONE);
                    plot_ui.plot_line("sin", &xs, &ys);
                    plot_ui.drag_point(DragToolId::new(0), &mut point.0, &mut point.1, [1.0, 0.4, 0.2, 1.0], 6.0, DragToolFlags::NONE);
                }

                let editor = ui.node_editor(&graph, "graph", [-1.0, 200.0]);
                editor.node(NodeId::new(1), |node| {
                    ui.text("Node A");
                    node.pin(PinId::new(11), PinKind::Output, |_| ui.text("out"));
                });
                editor.node(NodeId::new(2), |node| {
                    ui.text("Node B");
                    node.pin(PinId::new(21), PinKind::Input, |_| ui.text("in"));
                });
                if first {
                    editor.set_node_position(NodeId::new(1), [20.0, 20.0]);
                    editor.set_node_position(NodeId::new(2), [260.0, 60.0]);
                    first = false;
                }
                editor.link(LinkId::new(100), PinId::new(11), PinId::new(21));
                editor.end();

                ui.text_editor(&mut cpp, "cpp").size([500.0, 150.0]).build().expect("cpp editor");
                ui.same_line();
                ui.text_editor(&mut json, "json").size([500.0, 150.0]).build().expect("json editor");
            });
    })
}
