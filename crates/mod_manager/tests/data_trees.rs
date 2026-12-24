use mod_manager::op::CancelToken;
use mod_manager::trees::DataTree;

fn paths() -> Vec<String> {
    ["Textures/a.dds", "textures/Nested/b.dds", "textures/c.dds", "root.esp"]
        .map(String::from)
        .to_vec()
}

fn listing(rows: &[mod_manager::trees::DataRow]) -> Vec<(String, usize)> {
    rows.iter().map(|r| (r.path.clone(), r.depth)).collect()
}

#[test]
fn virtual_hierarchy_collapses_filters_case_aliases_and_caches() {
    let mut tree = DataTree::new(paths(), &CancelToken::new()).unwrap();
    let closed = tree.visible(&[], "").to_vec();
    assert_eq!(listing(&closed), [("Textures".into(), 0), ("root.esp".into(), 0)]);
    assert_eq!(tree.visible(&[], ""), closed.as_slice());
    let expanded = tree.visible(&["textures".to_string()], "");
    let names: Vec<_> = expanded.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        names,
        ["Textures", "Textures/Nested", "Textures/a.dds", "textures/c.dds", "root.esp"]
    );
    assert_eq!(expanded[2].entry, Some(0));
    let filtered = tree.visible(&[], "b.dds");
    assert_eq!(
        listing(filtered),
        [("Textures".into(), 0), ("Textures/Nested".into(), 1), ("textures/Nested/b.dds".into(), 2)]
    );
}
