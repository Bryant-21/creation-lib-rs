//! Canonical dump equal to `asdict(get_schema(game))` (minus `notes`/`target_map`),
//! in the shape of the recorded goldens: records as an object in Python insertion order, enums by id.

use serde_json::{Map, Value, json};

use super::get_schema;
use crate::error::EspResult;

pub fn schema_baseline_json(game: &str) -> EspResult<Value> {
    let schema = get_schema(game)?;
    let mut records = Map::new();
    for record in &schema.records {
        records.insert(record.sig.clone(), serde_json::to_value(record).expect("record serializes"));
    }
    let mut enums = Map::new();
    for (id, def) in &schema.enums {
        enums.insert(id.clone(), serde_json::to_value(def).expect("enum serializes"));
    }
    Ok(json!({
        "game": schema.game,
        "header_version": schema.header_version,
        "localized_support": schema.localized_support,
        "records": records,
        "enums": enums,
    }))
}
