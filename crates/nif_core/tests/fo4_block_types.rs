use nif_core_native::fo4_block_types::*;

#[test]
fn table_is_sorted_for_binary_search() {
    assert!(FO4_BLOCK_TYPES.windows(2).all(|pair| pair[0] < pair[1]));
}
