use crate::job::BackgroundJob;
use ui_kit::dear_app::imgui::{Condition, StyleColor, Ui};
use ui_kit::widgets::semantic_color;

pub fn window_label(title: &str, id: &str) -> String {
    format!("{title}###tool_{id}")
}

pub fn draw_window(ui: &Ui, title: &str, id: &str, size: [f32; 2], visible: &mut bool, body: impl FnOnce()) {
    if !*visible {
        return;
    }
    ui.window(window_label(title, id)).size(size.map(|v| ui_kit::widgets::scaled(ui, v)), Condition::FirstUseEver).opened(visible).build(body);
}

/// The result line is hidden while the job runs.
pub fn draw_footer<T>(ui: &Ui, error: &mut String, result: &str, job: Option<&BackgroundJob<T>>) {
    let running = job.is_some_and(|j| j.is_running());
    if !error.is_empty() {
        ui.spacing();
        {
            let _c = ui.push_style_color(StyleColor::Text, semantic_color(ui, "error"));
            ui.text_wrapped(&*error);
        }
        if ui.small_button("Dismiss") {
            error.clear();
        }
    }
    if !result.is_empty() && !running {
        ui.spacing();
        ui.text_colored(semantic_color(ui, "success"), result);
    }
    if let (Some(job), true) = (job, running) {
        ui.spacing();
        ui.separator();
        let p = job.progress();
        ui.progress_bar(p.fraction).size([-1.0, 0.0]).overlay_text(&p.message).build();
        if ui.button("Cancel") {
            job.cancel();
        }
    }
}
