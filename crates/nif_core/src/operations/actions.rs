//! Undoable NIF mutations (Python `actions.py`). Actions are stateless: `execute` and `undo` take the `NifFile` as a parameter.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use indexmap::IndexMap;

use super::OperationResult;
use crate::model::{NifBlock, NifFile, NifHeader, NifValue};

pub trait NifAction {
    fn execute(&mut self, nif: &mut NifFile) -> OperationResult;
    fn undo(&mut self, nif: &mut NifFile) -> OperationResult;
    fn description(&self) -> String;
}

pub struct SetFieldAction {
    pub block_id: usize,
    pub field_name: String,
    pub old_value: NifValue,
    pub new_value: NifValue,
    description: String,
}

impl SetFieldAction {
    pub fn new(
        block_id: usize,
        field_name: impl Into<String>,
        old_value: NifValue,
        new_value: NifValue,
    ) -> Self {
        let field_name = field_name.into();
        let description = format!("Set {field_name} on block {block_id}");
        Self {
            block_id,
            field_name,
            old_value,
            new_value,
            description,
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    fn apply(&self, nif: &mut NifFile, value: &NifValue, message: String) -> OperationResult {
        match nif.blocks.get_mut(self.block_id) {
            Some(block) => {
                block.set_field_path(&self.field_name, value.clone());
                OperationResult::ok(message, vec![self.block_id])
            }
            None => OperationResult::fail(format!("Block {} not found", self.block_id)),
        }
    }
}

impl NifAction for SetFieldAction {
    fn execute(&mut self, nif: &mut NifFile) -> OperationResult {
        self.apply(nif, &self.new_value.clone(), self.description.clone())
    }

    fn undo(&mut self, nif: &mut NifFile) -> OperationResult {
        self.apply(nif, &self.old_value.clone(), format!("Undo: {}", self.description))
    }

    fn description(&self) -> String {
        self.description.clone()
    }
}

#[derive(Default)]
pub struct SnapshotAction {
    description: String,
    before: Option<(Vec<NifBlock>, NifHeader)>,
    after: Option<(Vec<NifBlock>, NifHeader)>,
}

impl SnapshotAction {
    pub fn new(description: impl Into<String>) -> Self {
        Self {
            description: description.into(),
            ..Self::default()
        }
    }

    pub fn capture_before(&mut self, nif: &NifFile) {
        self.before = Some((nif.blocks.clone(), nif.header.clone()));
    }

    pub fn capture_after(&mut self, nif: &NifFile) {
        self.after = Some((nif.blocks.clone(), nif.header.clone()));
    }
}

impl NifAction for SnapshotAction {
    fn execute(&mut self, nif: &mut NifFile) -> OperationResult {
        match &self.after {
            Some((blocks, header)) => {
                nif.blocks = blocks.clone();
                nif.header = header.clone();
                OperationResult::ok(self.description.clone(), vec![])
            }
            None => OperationResult::fail("No after-state captured"),
        }
    }

    fn undo(&mut self, nif: &mut NifFile) -> OperationResult {
        match &self.before {
            Some((blocks, header)) => {
                nif.blocks = blocks.clone();
                nif.header = header.clone();
                OperationResult::ok(format!("Undo: {}", self.description), vec![])
            }
            None => OperationResult::fail("No before-state captured"),
        }
    }

    fn description(&self) -> String {
        self.description.clone()
    }
}

pub struct CompositeAction {
    pub children: Vec<Box<dyn NifAction>>,
    description: String,
}

impl CompositeAction {
    pub fn new(children: Vec<Box<dyn NifAction>>, description: impl Into<String>) -> Self {
        Self {
            children,
            description: description.into(),
        }
    }
}

impl NifAction for CompositeAction {
    fn execute(&mut self, nif: &mut NifFile) -> OperationResult {
        let ids = self
            .children
            .iter_mut()
            .flat_map(|child| child.execute(nif).modified_block_ids)
            .collect();
        OperationResult::ok(self.description.clone(), ids)
    }

    fn undo(&mut self, nif: &mut NifFile) -> OperationResult {
        let ids = self
            .children
            .iter_mut()
            .rev()
            .flat_map(|child| child.undo(nif).modified_block_ids)
            .collect();
        OperationResult::ok(format!("Undo: {}", self.description), ids)
    }

    fn description(&self) -> String {
        self.description.clone()
    }
}

type VertexFields = IndexMap<String, NifValue>;

pub struct VertexEditAction {
    pub block_id: usize,
    description: String,
    deltas: BTreeMap<usize, (VertexFields, VertexFields)>,
    last_edit: Option<Instant>,
    coalesce: Duration,
}

impl VertexEditAction {
    pub fn new(block_id: usize, description: impl Into<String>) -> Self {
        Self {
            block_id,
            description: description.into(),
            deltas: BTreeMap::new(),
            last_edit: None,
            coalesce: Duration::from_millis(500),
        }
    }

    /// Record an edit; a repeated vertex keeps its first `old_value`.
    pub fn add_delta(&mut self, vertex_index: usize, old_value: VertexFields, new_value: VertexFields) {
        match self.deltas.get_mut(&vertex_index) {
            Some((_, new)) => *new = new_value,
            None => {
                self.deltas.insert(vertex_index, (old_value, new_value));
            }
        }
        self.last_edit = Some(Instant::now());
    }

    pub fn is_coalescing(&self) -> bool {
        self.last_edit.is_some_and(|t| t.elapsed() < self.coalesce)
    }

    fn write(&self, nif: &mut NifFile, forward: bool, message: String) -> OperationResult {
        let Some(block) = nif.blocks.get_mut(self.block_id) else {
            return OperationResult::fail(format!("Block {} not found", self.block_id));
        };
        let Some(NifValue::Array(vertex_data)) = block.get_field_mut("Vertex Data") else {
            return OperationResult::fail("No vertex data");
        };
        if vertex_data.is_empty() {
            return OperationResult::fail("No vertex data");
        }
        for (index, (old, new)) in &self.deltas {
            if let Some(NifValue::Struct(fields)) = vertex_data.get_mut(*index) {
                for (key, value) in if forward { new } else { old } {
                    fields.insert(key.clone(), value.clone());
                }
            }
        }
        OperationResult::ok(message, vec![self.block_id])
    }
}

impl NifAction for VertexEditAction {
    fn execute(&mut self, nif: &mut NifFile) -> OperationResult {
        self.write(nif, true, self.description.clone())
    }

    fn undo(&mut self, nif: &mut NifFile) -> OperationResult {
        self.write(nif, false, format!("Undo: {}", self.description))
    }

    fn description(&self) -> String {
        self.description.clone()
    }
}
