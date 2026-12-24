use super::OperationResult;
use crate::model::NifFile;

/// Converts a block to a compatible type, keeping the fields both types share. Fields unique to the new type get their
/// schema defaults.
pub fn convert_block_type(nif: &mut NifFile, block_id: usize, new_type: &str) -> OperationResult {
    let Some(block) = nif.get_block(block_id) else {
        return OperationResult::fail(format!("Block {block_id} not found"));
    };
    if block.type_name == new_type {
        return OperationResult::ok(
            format!("Block {block_id} is already {new_type}"),
            vec![block_id],
        );
    }
    let old_type = block.type_name.clone();
    match nif.convert_block_type(block_id, new_type) {
        Ok(_) => OperationResult::ok(
            format!("Converted block {block_id} from {old_type} to {new_type}"),
            vec![block_id],
        ),
        Err(error) => OperationResult::fail(error),
    }
}
