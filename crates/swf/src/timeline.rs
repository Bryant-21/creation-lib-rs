//! SWF timeline model: frames, display list, sprites.
//!
//! The display list is cumulative: each frame modifies the previous frame's
//! list through PlaceObject2 (add/update) and RemoveObject2 (delete). Placements
//! are keyed by depth, which is also their stacking order.

use std::collections::{BTreeMap, BTreeSet};

use crate::types::Matrix;

#[derive(Debug, Clone, PartialEq)]
pub struct DisplayEntry {
    pub character_id: u16,
    pub matrix: Matrix,
    pub color_transform: Option<Vec<u8>>,
    pub name: Option<String>,
    pub ratio: Option<u16>,
    pub clip_depth: Option<u16>,
}

impl DisplayEntry {
    pub fn new(character_id: u16, matrix: Matrix) -> Self {
        Self {
            character_id,
            matrix,
            color_transform: None,
            name: None,
            ratio: None,
            clip_depth: None,
        }
    }
}

/// One frame: the deltas it applies to the display list.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Frame {
    pub label: Option<String>,
    pub placements: BTreeMap<u16, DisplayEntry>,
    pub removals: BTreeSet<u16>,
}

impl Frame {
    pub fn place(&mut self, depth: u16, entry: DisplayEntry) {
        self.placements.insert(depth, entry);
    }

    pub fn remove(&mut self, depth: u16) {
        self.removals.insert(depth);
    }

    /// Update only the transform at a depth placed in this frame (PlaceObject2 move).
    pub fn update_transform(&mut self, depth: u16, matrix: Matrix) {
        if let Some(entry) = self.placements.get_mut(&depth) {
            entry.matrix = matrix;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Timeline {
    pub frames: Vec<Frame>,
}

impl Timeline {
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    /// Effective display list after applying frames `0..=frame_index`.
    pub fn display_list_at(&self, frame_index: usize) -> BTreeMap<u16, DisplayEntry> {
        let mut list = BTreeMap::new();
        for frame in self.frames.iter().take(frame_index + 1) {
            for depth in &frame.removals {
                list.remove(depth);
            }
            for (depth, entry) in &frame.placements {
                list.insert(*depth, entry.clone());
            }
        }
        list
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpriteDef {
    pub sprite_id: u16,
    pub timeline: Timeline,
}
