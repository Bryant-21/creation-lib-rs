//! Fallout 4 names copied into a plugin without string tables stay readable in every language.
use std::collections::HashMap;

use esp_authoring_core::plugin_api::{NewRecord, Plugin};
use esp_authoring_core::plugin_runtime::plugin_handle_record_subrecords_native;
use serde_json::json;

#[test]
fn names_copied_out_of_string_tables_keep_their_letters() {
    let names = ["ラッドローチ", "Радтаракан", "Ćma", "辐射蟑螂", "Boîte à outils", "Stimpak"];
    let fallout4 = Plugin::new("Fallout4.esm", "fo4").unwrap();
    fallout4.set_header_field("is_localized", &json!(true)).unwrap();
    let ids: Vec<u32> = (0..names.len() as u32).map(|index| 0x900 + index).collect();
    for id in &ids {
        let subrecords = vec![("EDID".into(), format!("Item{id:X}\0").into_bytes(), None), ("FULL".into(), id.to_le_bytes().to_vec(), None)];
        fallout4
            .add_record(NewRecord { signature: "MISC".into(), form_id: *id, flags: 0, version_control: 0, form_version: Some(131), version2: Some(0), subrecords })
            .unwrap();
    }
    let table: HashMap<u32, String> = ids.iter().copied().zip(names.map(String::from)).collect();
    fallout4.set_localized_strings(table, None, None).unwrap();

    let london = Plugin::new("LondonWorldSpace.esm", "fo4").unwrap();
    london.add_master("Fallout4.esm", 0).unwrap();
    assert_eq!(london.copy_overrides(&fallout4, &ids).unwrap(), ids);
    let stored = |id: u32| {
        let subrecords = plugin_handle_record_subrecords_native(london.handle(), id).unwrap().unwrap();
        subrecords.into_iter().find(|(sig, ..)| sig == "FULL").unwrap().1
    };
    let expected: [&[u8]; 6] = [
        "ラッドローチ\0".as_bytes(),
        "Радтаракан\0".as_bytes(),
        "Ćma\0".as_bytes(),
        "辐射蟑螂\0".as_bytes(),
        // Windows-1252 text stays Windows-1252, like London's own; Fusion Framework shows both
        b"Bo\xEEte \xE0 outils\0",
        b"Stimpak\0",
    ];
    for (id, expected) in ids.iter().zip(expected) {
        assert_eq!(stored(*id), expected, "{:?}", String::from_utf8_lossy(&stored(*id)));
        // an authoring edit (London's race clone) writes the text again
        let mut record = london.read_authoring_record(*id, false).unwrap().unwrap();
        (record["signature"], record["form_id"]) = ("MISC".into(), format!("{id:06X}:Fallout4.esm").into());
        london.upsert_authoring_record(&record).unwrap();
        assert_eq!(stored(*id), expected, "after an authoring edit");
    }
}
