// pulldown-cmark -> Dear ImGui. Parse once with [`Markdown::new`], draw every frame.
use dear_app::imgui::{MouseButton, MouseCursor, StyleColor as C, TableFlags, TableOptions, TableSizingPolicy, Ui};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::fonts::{self, UiFonts};
use crate::widgets::{scaled, semantic_color};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
    pub link: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Heading(u8, Vec<Span>),
    Paragraph(Vec<Span>),
    Code(String),
    Quote(Vec<Block>),
    List { start: Option<u64>, items: Vec<Vec<Block>> },
    Table { head: Vec<Vec<Span>>, rows: Vec<Vec<Vec<Span>>> },
    Rule,
}

pub struct Markdown {
    blocks: Vec<Block>,
}

enum Frame {
    Root(Vec<Block>),
    Quote(Vec<Block>),
    Item(Vec<Block>),
    List(Option<u64>, Vec<Vec<Block>>),
    Table { head: Vec<Vec<Span>>, rows: Vec<Vec<Vec<Span>>>, row: Vec<Vec<Span>> },
}

#[derive(Default)]
struct Inline {
    spans: Vec<Span>,
    bold: u32,
    italic: u32,
    strike: u32,
    links: Vec<String>,
}

impl Inline {
    fn push(&mut self, text: &str, code: bool) {
        self.spans.push(Span {
            text: text.to_owned(),
            bold: self.bold > 0,
            italic: self.italic > 0,
            code,
            strike: self.strike > 0,
            link: self.links.last().cloned(),
        });
    }
}

fn push_block(stack: &mut [Frame], block: Block) {
    if let Some(Frame::Root(blocks) | Frame::Quote(blocks) | Frame::Item(blocks)) = stack.last_mut() {
        blocks.push(block);
    }
}

fn flush_paragraph(stack: &mut [Frame], inline: &mut Inline) {
    if !inline.spans.is_empty() {
        push_block(stack, Block::Paragraph(std::mem::take(&mut inline.spans)));
    }
}

impl Markdown {
    pub fn new(source: &str) -> Self {
        let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
        let mut stack = vec![Frame::Root(Vec::new())];
        let mut inline = Inline::default();
        let mut code_block: Option<String> = None;
        for event in Parser::new_ext(source, options) {
            if let Some(code) = &mut code_block {
                match event {
                    Event::Text(text) => code.push_str(&text),
                    Event::End(TagEnd::CodeBlock) => {
                        let text = code_block.take().unwrap_or_default();
                        push_block(&mut stack, Block::Code(text.trim_end_matches('\n').to_owned()));
                    }
                    _ => {}
                }
                continue;
            }
            match event {
                Event::Start(tag) => match tag {
                    Tag::Strong => inline.bold += 1,
                    Tag::Emphasis => inline.italic += 1,
                    Tag::Strikethrough => inline.strike += 1,
                    Tag::Link { dest_url, .. } => inline.links.push(dest_url.into_string()),
                    Tag::CodeBlock(_) => {
                        flush_paragraph(&mut stack, &mut inline);
                        code_block = Some(String::new());
                    }
                    Tag::BlockQuote(_) => stack.push(Frame::Quote(Vec::new())),
                    Tag::List(start) => {
                        flush_paragraph(&mut stack, &mut inline);
                        stack.push(Frame::List(start, Vec::new()));
                    }
                    Tag::Item => stack.push(Frame::Item(Vec::new())),
                    Tag::Table(_) => stack.push(Frame::Table { head: Vec::new(), rows: Vec::new(), row: Vec::new() }),
                    _ => {}
                },
                Event::End(tag) => match tag {
                    TagEnd::Strong => inline.bold = inline.bold.saturating_sub(1),
                    TagEnd::Emphasis => inline.italic = inline.italic.saturating_sub(1),
                    TagEnd::Strikethrough => inline.strike = inline.strike.saturating_sub(1),
                    TagEnd::Link => {
                        inline.links.pop();
                    }
                    TagEnd::Paragraph => flush_paragraph(&mut stack, &mut inline),
                    TagEnd::Heading(level) => {
                        let level = match level {
                            HeadingLevel::H1 => 1,
                            HeadingLevel::H2 => 2,
                            HeadingLevel::H3 => 3,
                            HeadingLevel::H4 => 4,
                            HeadingLevel::H5 => 5,
                            HeadingLevel::H6 => 6,
                        };
                        push_block(&mut stack, Block::Heading(level, std::mem::take(&mut inline.spans)));
                    }
                    TagEnd::BlockQuote(_) => {
                        flush_paragraph(&mut stack, &mut inline);
                        if let Some(Frame::Quote(blocks)) = stack.pop() {
                            push_block(&mut stack, Block::Quote(blocks));
                        }
                    }
                    TagEnd::Item => {
                        flush_paragraph(&mut stack, &mut inline);
                        if let Some(Frame::Item(blocks)) = stack.pop()
                            && let Some(Frame::List(_, items)) = stack.last_mut()
                        {
                            items.push(blocks);
                        }
                    }
                    TagEnd::List(_) => {
                        if let Some(Frame::List(start, items)) = stack.pop() {
                            push_block(&mut stack, Block::List { start, items });
                        }
                    }
                    TagEnd::TableCell => {
                        let cell = std::mem::take(&mut inline.spans);
                        if let Some(Frame::Table { row, .. }) = stack.last_mut() {
                            row.push(cell);
                        }
                    }
                    TagEnd::TableHead => {
                        if let Some(Frame::Table { head, row, .. }) = stack.last_mut() {
                            *head = std::mem::take(row);
                        }
                    }
                    TagEnd::TableRow => {
                        if let Some(Frame::Table { rows, row, .. }) = stack.last_mut() {
                            rows.push(std::mem::take(row));
                        }
                    }
                    TagEnd::Table => {
                        if let Some(Frame::Table { head, rows, .. }) = stack.pop() {
                            push_block(&mut stack, Block::Table { head, rows });
                        }
                    }
                    _ => {}
                },
                Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => inline.push(&text, false),
                Event::Code(text) => inline.push(&text, true),
                Event::SoftBreak => inline.push(" ", false),
                Event::HardBreak => inline.push("\n", false),
                Event::Rule => push_block(&mut stack, Block::Rule),
                Event::TaskListMarker(done) => inline.push(if done { "[x] " } else { "[\u{a0}] " }, false),
                _ => {}
            }
        }
        flush_paragraph(&mut stack, &mut inline);
        let Some(Frame::Root(blocks)) = stack.into_iter().next() else { unreachable!("root frame is never popped") };
        Self { blocks }
    }

    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// Returns the URL of a link clicked this frame; the caller opens it.
    pub fn draw(&self, ui: &Ui) -> Option<String> {
        let mut state = DrawState { clicked: None, tables: 0 };
        draw_blocks(ui, &self.blocks, &mut state);
        state.clicked
    }
}

struct DrawState {
    clicked: Option<String>,
    tables: usize,
}

const HEADING_SCALE: [f32; 6] = [2.0, 1.5, 1.17, 1.0, 0.9, 0.8];

fn draw_blocks(ui: &Ui, blocks: &[Block], state: &mut DrawState) {
    for (index, block) in blocks.iter().enumerate() {
        if index > 0 {
            ui.spacing();
        }
        match block {
            Block::Heading(level, spans) => {
                let scale = HEADING_SCALE[usize::from(level - 1)];
                draw_spans(ui, spans, ui.current_font_size() * scale, true, state);
                if *level <= 2 {
                    ui.separator();
                }
            }
            Block::Paragraph(spans) => draw_spans(ui, spans, ui.current_font_size(), false, state),
            Block::Code(text) => draw_code(ui, text),
            Block::Quote(inner) => {
                let start = ui.cursor_screen_pos();
                ui.indent_by(scaled(ui, 14.0));
                draw_blocks(ui, inner, state);
                ui.unindent_by(scaled(ui, 14.0));
                let end = ui.cursor_screen_pos()[1] - ui.clone_style().item_spacing()[1];
                ui.get_window_draw_list()
                    .add_rect(start, [start[0] + scaled(ui, 3.0), end.max(start[1])], ui.get_color_u32(C::Border))
                    .filled(true)
                    .build();
            }
            Block::List { start, items } => draw_list(ui, *start, items, state),
            Block::Table { head, rows } => draw_table(ui, head, rows, state),
            Block::Rule => ui.separator(),
        }
    }
}

fn draw_list(ui: &Ui, start: Option<u64>, items: &[Vec<Block>], state: &mut DrawState) {
    let indent = scaled(ui, 22.0);
    for (index, item) in items.iter().enumerate() {
        let marker = match start {
            Some(first) => format!("{}.", first + index as u64),
            None => "\u{2022}".to_owned(),
        };
        let pos = ui.cursor_screen_pos();
        let width = ui.calc_text_size(&marker)[0];
        ui.get_window_draw_list().add_text(
            [pos[0] + indent - width - scaled(ui, 6.0), pos[1]],
            ui.get_color_u32(C::Text),
            &marker,
        );
        ui.indent_by(indent);
        draw_blocks(ui, item, state);
        ui.unindent_by(indent);
    }
}

fn draw_code(ui: &Ui, text: &str) {
    let _mono = fonts::push_mono(ui);
    let pad = scaled(ui, 8.0);
    let line_height = ui.current_font_size() * 1.2;
    let pos = ui.cursor_screen_pos();
    let width = ui.content_region_avail()[0].max(1.0);
    let lines = text.lines().count().max(1) as f32;
    let height = lines * line_height + 2.0 * pad;
    let draw = ui.get_window_draw_list();
    draw.add_rect(pos, [pos[0] + width, pos[1] + height], ui.get_color_u32(C::FrameBg))
        .filled(true)
        .rounding(scaled(ui, 4.0))
        .build();
    {
        let _clip = draw.push_clip_rect(pos, [pos[0] + width, pos[1] + height], true);
        for (i, line) in text.lines().enumerate() {
            draw.add_text([pos[0] + pad, pos[1] + pad + i as f32 * line_height], ui.get_color_u32(C::Text), line);
        }
    }
    ui.dummy([width, height]);
}

fn draw_table(ui: &Ui, head: &[Vec<Span>], rows: &[Vec<Vec<Span>>], state: &mut DrawState) {
    let columns = head.len().max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if columns == 0 {
        return;
    }
    state.tables += 1;
    let id = format!("##md_table_{}", state.tables);
    let options = TableOptions::new()
        .flags(TableFlags::BORDERS | TableFlags::ROW_BG)
        .sizing_policy(TableSizingPolicy::StretchSame);
    let Some(_table) = ui.begin_table_with_flags(&id, columns, options) else { return };
    let mut draw_row = |cells: &[Vec<Span>], bold: bool| {
        ui.table_next_row();
        for column in 0..columns {
            ui.table_set_column_index(column);
            if let Some(cell) = cells.get(column) {
                draw_spans(ui, cell, ui.current_font_size(), bold, state);
            }
        }
    };
    draw_row(head, true);
    for row in rows {
        draw_row(row, false);
    }
}

fn pick_font(fonts: Option<UiFonts>, bold: bool, italic: bool, code: bool) -> Option<dear_app::imgui::FontId> {
    let fonts = fonts?;
    Some(match (code, bold, italic) {
        (true, ..) => fonts.mono,
        (_, true, true) => fonts.bold_italic,
        (_, true, false) => fonts.bold,
        (_, false, true) => fonts.italic,
        _ => fonts.body,
    })
}

/// Greedy word wrap; words keep their trailing space so the next span continues inline.
fn draw_spans(ui: &Ui, spans: &[Span], size: f32, bold: bool, state: &mut DrawState) {
    let installed = fonts::ui_fonts();
    let width = ui.content_region_avail()[0].max(1.0);
    let origin = ui.cursor_screen_pos();
    let draw = ui.get_window_draw_list();
    let accent = semantic_color(ui, "accent");
    let (mut x, mut y, mut line_height) = (0.0f32, 0.0f32, 0.0f32);
    for span in spans {
        let _font = ui.push_font_with_size(pick_font(installed, bold || span.bold, span.italic, span.code), size);
        let step = size * 1.2;
        let color = if span.link.is_some() { ui.get_color_u32_from_rgba(accent) } else { ui.get_color_u32(C::Text) };
        for word in span.text.split_inclusive([' ', '\n']) {
            if word == "\n" {
                (x, y, line_height) = (0.0, y + line_height.max(step), 0.0);
                continue;
            }
            let word_width = ui.calc_text_size(word)[0];
            let visible_width = ui.calc_text_size(word.trim_end())[0];
            if x > 0.0 && x + visible_width > width {
                (x, y, line_height) = (0.0, y + line_height.max(step), 0.0);
            }
            let min = [origin[0] + x, origin[1] + y];
            let max = [min[0] + visible_width, min[1] + step];
            if span.code {
                draw.add_rect(min, max, ui.get_color_u32(C::FrameBg)).filled(true).rounding(scaled(ui, 3.0)).build();
            }
            draw.add_text(min, color, word.trim_end());
            if span.strike {
                draw.add_line([min[0], min[1] + size * 0.55], [max[0], min[1] + size * 0.55], color).build();
            }
            if let Some(url) = &span.link {
                draw.add_line([min[0], min[1] + size * 1.05], [max[0], min[1] + size * 1.05], color).build();
                if ui.is_window_hovered() && ui.is_mouse_hovering_rect(min, max) {
                    ui.set_mouse_cursor(Some(MouseCursor::Hand));
                    ui.set_tooltip(url);
                    if ui.is_mouse_clicked(MouseButton::Left) {
                        state.clicked = Some(url.clone());
                    }
                }
            }
            x += word_width;
            line_height = line_height.max(step);
        }
    }
    ui.dummy([width, y + line_height]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_blocks_the_help_and_changelog_pages_use() {
        let doc = Markdown::new(
            "# Title\n\nSome **bold** and `code` with [a link](http://x).\n\n- one\n- two\n  - nested\n\n1. a\n2. b\n\n> quote\n\n```\nlet x = 1;\n```\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n---\n",
        );
        let kinds: Vec<&str> = doc
            .blocks()
            .iter()
            .map(|b| match b {
                Block::Heading(..) => "h",
                Block::Paragraph(_) => "p",
                Block::List { start: None, .. } => "ul",
                Block::List { .. } => "ol",
                Block::Quote(_) => "q",
                Block::Code(_) => "code",
                Block::Table { .. } => "table",
                Block::Rule => "rule",
            })
            .collect();
        assert_eq!(kinds, ["h", "p", "ul", "ol", "q", "code", "table", "rule"]);
        let Block::Paragraph(spans) = &doc.blocks()[1] else { unreachable!() };
        assert!(spans.iter().any(|s| s.bold && s.text == "bold"));
        assert!(spans.iter().any(|s| s.code && s.text == "code"));
        assert!(spans.iter().any(|s| s.link.as_deref() == Some("http://x")));
        let Block::List { items, .. } = &doc.blocks()[2] else { unreachable!() };
        assert_eq!(items.len(), 2);
        assert!(items[1].iter().any(|b| matches!(b, Block::List { .. })));
        let Block::Table { head, rows } = &doc.blocks()[6] else { unreachable!() };
        assert_eq!((head.len(), rows.len()), (2, 1));
        assert_eq!(doc.blocks()[5], Block::Code("let x = 1;".into()));
    }
}
