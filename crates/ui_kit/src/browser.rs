//! Shared half of the behaivor and NIF browser dialogs.

use dear_app::imgui::{
    MouseButton, SelectableFlags, TableColumnFlags, TableFlags, TableOptions, TableSizingPolicy, Ui,
};

/// Column 0 is the selectable name column.
pub trait BrowserSource {
    /// `(header, stretch weight)` per column.
    fn columns(&self) -> &[(&'static str, f32)];
    fn row_count(&self) -> usize;
    fn row_id(&self, row: usize) -> &str;
    fn cell(&self, row: usize, column: usize) -> String;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowAction {
    Select(String),
    /// Double-click on this row id.
    Open(String),
}

/// Table height left after the detail panel and the button rows (two separators between).
pub fn results_table_height(ui: &Ui, detail_height: f32) -> f32 {
    let spacing = ui.clone_style().item_spacing()[1];
    (ui.content_region_avail()[1] - detail_height - ui.frame_height_with_spacing() * 2.0 - 2.0 * (spacing + 1.0)).max(80.0)
}

pub fn results_table(ui: &Ui, id: &str, source: &dyn BrowserSource, selected: Option<&str>, height: f32) -> Option<RowAction> {
    let columns = source.columns();
    let flags = TableFlags::BORDERS_INNER_H | TableFlags::ROW_BG | TableFlags::SCROLL_Y | TableFlags::RESIZABLE | TableFlags::SORTABLE;
    let options = TableOptions::new().flags(flags).sizing_policy(TableSizingPolicy::StretchProp);
    let _table = ui.begin_table_with_sizing(id, columns.len(), options, [0.0, height], 0.0)?;
    for (i, (name, weight)) in columns.iter().enumerate() {
        let column_flags = if i == 0 { TableColumnFlags::DEFAULT_SORT } else { TableColumnFlags::NONE };
        ui.table_setup_column_stretch_weight(name, column_flags, *weight);
    }
    ui.table_setup_scroll_freeze(0, 1);
    ui.table_headers_row();
    let mut action = None;
    for row in 0..source.row_count() {
        let row_id = source.row_id(row);
        ui.table_next_row();
        ui.table_next_column();
        let label = format!("{}##row_{row_id}", source.cell(row, 0));
        let row_flags = SelectableFlags::SPAN_ALL_COLUMNS | SelectableFlags::ALLOW_DOUBLE_CLICK;
        if ui.selectable_config(label).selected(selected == Some(row_id)).flags(row_flags).build() {
            action = Some(if ui.is_mouse_double_clicked(MouseButton::Left) {
                RowAction::Open(row_id.to_owned())
            } else {
                RowAction::Select(row_id.to_owned())
            });
        }
        for column in 1..columns.len() {
            ui.table_next_column();
            ui.text(source.cell(row, column));
        }
    }
    action
}

/// "Label (n):", up to `max_show` bullets, then "... and k more".
pub fn detail_list(ui: &Ui, label: &str, items: &[String], max_show: usize) {
    ui.text(format!("{label} ({}):", items.len()));
    if items.is_empty() {
        ui.text_disabled("  (none)");
        return;
    }
    for item in items.iter().take(max_show) {
        ui.bullet_text(item);
    }
    if items.len() > max_show {
        ui.text_disabled(format!("  ... and {} more", items.len() - max_show));
    }
}
