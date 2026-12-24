// Renders each ui_kit widget offscreen: `cargo run -p ui_kit --example demo -- --page <name> --out <png>`.
// Pages: markdown, log, image, image-zoom, theme, fonts.
use std::path::PathBuf;

use dear_app::imgui::{Condition, Context, Ui};
use ui_kit::image_inspector::ImageInspector;
use ui_kit::log_panel::{Level, LogPanel};
use ui_kit::markdown::Markdown;
use ui_kit::theme_editor::{ThemeEditor, draw_theme_selector};
use ui_kit::widgets::{action_button, heading, scaled};
use ui_kit::{fonts, screenshot, theme};

const MARKDOWN: &str = "# B.A.C.U.P. changelog\n\n\
Short summary with **bold**, *italic*, ***both***, ~~strike~~, `inline code` and a [link](https://example.com/docs) that wraps across \
the line when the paragraph is long enough to need a second row of text in the window.\n\n\
## Version 0.9\n\n- Added the *theme editor*\n- Fixed **extraction** progress\n  - nested item one\n  - nested item two\n- [x] done task\n- [ ] open task\n\n\
### Steps\n\n1. Pick a project\n2. Run setup\n3. Press **Start**\n\n\
> Block quote: the first run extracts several gigabytes, so keep the disk space warning in mind.\n\n\
```\nmodkit --format compact esp search Fallout4.esm \"*PipePistol*\"\nbacup-regen --help\n```\n\n\
| Column | Meaning | Default |\n|---|---|---|\n| workers | extraction threads | 8 |\n| deploy | packed or loose | **packed** |\n\n---\n\nFooter paragraph after a rule.\n";

fn gradient_image() -> (u32, u32, Vec<u8>) {
    let (w, h) = (64u32, 48u32);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let checker = ((x / 8) + (y / 8)) % 2 == 0;
            let alpha = if x < 6 && y < 6 { 80 } else { 255 };
            rgba.extend_from_slice(&[(x * 4) as u8, (y * 5) as u8, if checker { 200 } else { 60 }, alpha]);
        }
    }
    (w, h, rgba)
}

fn window(ui: &Ui, title: &str, body: impl FnOnce()) {
    let viewport = ui.main_viewport();
    ui.window(title).position(viewport.work_pos(), Condition::Always).size(viewport.work_size(), Condition::Always).build(body);
}

fn page(name: &str, ctx: &mut Context) -> Box<dyn FnMut(&Ui)> {
    match name {
        "markdown" => {
            let doc = Markdown::new(MARKDOWN);
            Box::new(move |ui| window(ui, "Markdown", || {
                if let Some(url) = doc.draw(ui) {
                    println!("clicked {url}");
                }
            }))
        }
        "log" => {
            let mut log = LogPanel::new("demo");
            log.push(Level::Info, "Starting phase 1: Extract archives");
            log.push(Level::Info, "Opened 12 archives (48,213 files)");
            log.push(Level::Warn, "Texture SeventySix/vault_wall_d.dds has no normal map; using flat normal");
            log.push(Level::Error, "Failed phase 4: material conversion: bgsm version 22 not supported (3/410 items)");
            log.push(Level::Debug, "cache hit: meshes/props/lamp01.nif");
            for i in 0..20 {
                log.push(Level::Info, format!("Converted mesh {i} of 20 with a long path that wraps once the window is narrow enough to need it"));
            }
            log.set_level_shown(Level::Debug, true);
            Box::new(move |ui| window(ui, "Log", || log.draw(ui)))
        }
        "image" | "image-zoom" => {
            let (w, h, rgba) = gradient_image();
            let mut inspector = ImageInspector::new(ctx, w, h, rgba).expect("demo image");
            let zoomed = name == "image-zoom";
            if zoomed {
                inspector.set_view(48.0, [3.0, 3.0]);
                ctx.io_mut().add_mouse_pos_event([700.0, 500.0]);
            }
            Box::new(move |ui| window(ui, "Image", || {
                if zoomed {
                    inspector.set_view(48.0, [3.0, 3.0]);
                }
                inspector.draw(ui, "inspector", [0.0, 0.0]);
            }))
        }
        "theme" => {
            let mut editor = ThemeEditor::default();
            editor.open("fallout4", std::collections::HashMap::from([("fallout4".to_owned(), theme::ColorOverrides::from([("button".to_owned(), [0.8, 0.2, 0.2, 1.0])]))]));
            Box::new(move |ui| window(ui, "Themes", || {
                heading(ui, "Theme selector", 21.0);
                draw_theme_selector(ui, "fallout4");
                editor.draw(ui);
            }))
        }
        "theme-selector" => Box::new(|ui| window(ui, "Themes", || {
            heading(ui, "Theme selector", 21.0);
            draw_theme_selector(ui, "fallout4");
        })),
        "fonts" => Box::new(|ui| window(ui, "Fonts", || {
            let tokens = theme::tokens();
            ui.text(format!("body {} / heading {} / small {} px; padding {} gap {} rounding {}", tokens.body_size, tokens.heading_size, tokens.small_size, tokens.padding, tokens.gap, tokens.rounding));
            heading(ui, "Heading at 21 px", tokens.heading_size);
            ui.text("Body text, Roboto 16 px \u{f1bb} icons merged");
            {
                let _small = fonts::push_small(ui);
                ui.text("Small text, Roboto 14 px");
            }
            {
                let _mono = fonts::push_mono(ui);
                ui.text("Mono text, Inconsolata: fn main() { 0O1lI }");
            }
            ui.spacing();
            action_button(ui, "Primary", true, scaled(ui, 120.0), 0.0, "\u{f04b}", true);
        })),
        other => panic!("unknown page {other}"),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (mut name, mut out, mut theme_id, mut size) = ("markdown".to_owned(), PathBuf::from("demo.png"), theme::DEFAULT_THEME_ID.to_owned(), (1100u32, 760u32));
    while let Some(flag) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| panic!("{flag} needs a value"));
        match flag.as_str() {
            "--page" => name = value(),
            "--out" => out = PathBuf::from(value()),
            "--theme" => theme_id = value(),
            "--width" => size.0 = value().parse()?,
            "--height" => size.1 = value().parse()?,
            other => panic!("unknown argument {other}"),
        }
    }
    let mut ctx = Context::create();
    ctx.set_ini_filename(None::<PathBuf>)?;
    fonts::install(&mut ctx);
    theme::apply(ctx.style_mut(), &theme::get_theme(&theme_id), &theme::ColorOverrides::new(), 1.0);
    let mut draw = page(&name, &mut ctx);
    screenshot::render_png(&out, &mut ctx, size, 12, theme::tokens().background, |ui| draw(ui))
}
