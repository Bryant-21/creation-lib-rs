use mod_manager::columns::{self, Input, MAX, ORDER};

fn sum(columns: &[columns::Column]) -> f64 {
    columns.iter().map(|c| c.width).sum()
}

#[test]
fn default_geometry_keeps_name_and_status_and_hides_optional_annotations() {
    let result = columns::layout(400.0, &["status", "version", "category", "nexus"].map(String::from), &Input::default());
    let keys: Vec<_> = result.iter().map(|c| c.key).collect();
    assert_eq!(keys, ["enabled", "priority", "name", "status"]);
    assert!(result[2].width >= 160.0);
    assert!((sum(&result) - 400.0).abs() < 1e-9);
    for pair in result.windows(2) {
        assert!((pair[1].offset - (pair[0].offset + pair[0].width)).abs() < 1e-9);
    }
}

#[test]
fn explicit_geometry_scrolls_and_persists_order_instead_of_losing_requested_fields() {
    let resized = columns::resized(&Input::default(), "name", Some(500.0)).unwrap();
    let config = columns::moved(&resized.input(), "status", "name").unwrap();
    let result = columns::layout(
        400.0,
        &["status", "notes", "version"].map(String::from),
        &config.input(),
    );
    let keys: Vec<_> = result.iter().map(|c| c.key).collect();
    assert_eq!(
        keys,
        ["enabled", "priority", "status", "name", "version", "notes"]
    );
    assert_eq!(result.iter().find(|c| c.key == "name").unwrap().width, 500.0);
    assert!(sum(&result) > 400.0);
    assert_eq!(columns::normalize(&config.input()), config);
    assert_eq!(columns::moved(&config.input(), "status", "status").unwrap(), config);
}

#[test]
fn old_or_malformed_preferences_keep_every_required_column() {
    let value = columns::normalize(&Input {
        order: ["notes", "name", "notes", "unknown"].map(String::from).to_vec(),
        widths: vec![("notes".into(), 90_000.0)],
    });
    assert_eq!(value.order[..2], [7, 2]);
    let mut all = value.order.clone();
    all.sort_unstable();
    assert_eq!(all, (0..8).collect::<Vec<_>>());
    assert_eq!(value.widths[7], Some(MAX[7]));
    assert_eq!(value.widths.iter().flatten().count(), 1);
    assert_eq!(
        columns::normalize(&Input::default()).order,
        (0..8).collect::<Vec<_>>()
    );
    assert_eq!(ORDER.len(), 8);
}
