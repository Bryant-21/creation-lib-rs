use crate::error::{Error, Result};

pub const ORDER: [&str; 8] = [
    "enabled", "priority", "name", "status", "version", "category", "nexus", "notes",
];
pub const LABELS: [&str; 8] = [
    "On", "Priority", "Mod name", "Status", "Version", "Category", "ID", "Notes",
];
pub const DEFAULT: [f64; 8] = [38., 76., 280., 78., 96., 150., 62., 130.];
pub const MIN: [f64; 8] = [28., 54., 120., 28., 48., 48., 42., 48.];
pub const MAX: [f64; 8] = [100., 220., 1200., 360., 600., 800., 220., 1200.];

/// Raw saved configuration: the `order` keys and `widths` entries as stored (unknown keys are
/// dropped by `normalize`; widths are finite numbers).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Input {
    pub order: Vec<String>,
    pub widths: Vec<(String, f64)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub order: Vec<usize>,
    pub widths: [Option<f64>; 8],
}

impl Config {
    pub fn input(&self) -> Input {
        Input {
            order: self.order.iter().map(|&i| ORDER[i].to_string()).collect(),
            widths: self.widths.iter().enumerate().filter_map(|(i, w)| w.map(|w| (ORDER[i].to_string(), w))).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub key: &'static str,
    pub label: &'static str,
    pub offset: f64,
    pub width: f64,
}

pub fn normalize(input: &Input) -> Config {
    let mut order = vec![];
    let mut widths = [None; 8];
    for key in &input.order {
        if let Some(index) = ORDER.iter().position(|&v| v == key.as_str()).filter(|i| !order.contains(i)) {
            order.push(index);
        }
    }
    for (key, value) in &input.widths {
        if let Some(index) = ORDER.iter().position(|&v| v == key.as_str()) {
            widths[index] = Some(value.clamp(MIN[index], MAX[index]));
        }
    }
    for index in 0..8 {
        if !order.contains(&index) {
            order.push(index);
        }
    }
    Config { order, widths }
}

pub fn resized(input: &Input, key: &str, size: Option<f64>) -> Result<Config> {
    let (Some(index), Some(size)) = (ORDER.iter().position(|&v| v == key), size) else {
        return Err(Error::invalid("Choose a finite width for a known mod column."));
    };
    let mut config = normalize(input);
    config.widths[index] = Some(size.clamp(MIN[index], MAX[index]));
    Ok(config)
}

pub fn moved(input: &Input, key: &str, before: &str) -> Result<Config> {
    let (Some(index), Some(before)) = (
        ORDER.iter().position(|&v| v == key),
        ORDER.iter().position(|&v| v == before),
    ) else {
        return Err(Error::invalid("Column order contains an unknown column."));
    };
    let mut config = normalize(input);
    if index != before {
        config.order.retain(|&v| v != index);
        let position = config.order.iter().position(|&v| v == before).unwrap();
        config.order.insert(position, index);
    }
    Ok(config)
}

pub fn layout(available: f64, visible: &[String], input: &Input) -> Vec<Column> {
    let Config { order, widths: supplied } = normalize(input);
    let mut visible_keys = [false; 8];
    for key in visible {
        if let Some(i) = ORDER.iter().position(|&v| v == key.as_str()) {
            visible_keys[i] = true;
        }
    }
    let mut chosen = [true, true, true, false, false, false, false, false];
    let mut widths = DEFAULT;
    for i in 0..8 {
        if let Some(width) = supplied[i] {
            widths[i] = width;
        }
    }
    if supplied.iter().any(Option::is_some) || order != (0..8).collect::<Vec<_>>() {
        for i in 0..8 {
            chosen[i] |= visible_keys[i];
        }
        let other: f64 = (0..8)
            .filter(|&i| i != 2 && chosen[i])
            .map(|i| widths[i])
            .sum();
        if supplied[2].is_none() {
            widths[2] = (available - other).max(160.);
        }
    } else {
        let mut budget = (available - 274.).max(0.);
        for i in 3..8 {
            if visible_keys[i] {
                let size = if i == 3 {
                    widths[i].min(budget.max(28.))
                } else {
                    widths[i]
                };
                if i == 3 || size <= budget {
                    chosen[i] = true;
                    widths[i] = size;
                    budget -= size;
                }
            }
        }
        widths[2] = (available
            - (0..8)
                .filter(|&i| i != 2 && chosen[i])
                .map(|i| widths[i])
                .sum::<f64>())
        .max(120.);
    }
    let mut columns = vec![];
    let mut offset = 0.;
    for i in order {
        if chosen[i] {
            columns.push(Column {
                key: ORDER[i],
                label: LABELS[i],
                offset,
                width: widths[i],
            });
            offset += widths[i];
        }
    }
    columns
}
