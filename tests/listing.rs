//! Listings stay valid JSON whatever bytes the table names and values hold.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use geopkg::{Builder, Changeset, Schema, Value};

#[test]
fn hostile_names_and_bytes_list_as_valid_json() {
    let name = "a\"b\\c\nd\u{1b}[31m\u{2028}";
    let text: &[u8] = &[b'o', 0xff, 0xfe, b'k', 0x00, b'"'];
    let bytes = Builder::changeset()
        .table(name, 2, &[0])
        .unwrap()
        .insert(&[1.into(), Value::Text(text)])
        .unwrap()
        .finish();
    let changeset = Changeset::parse(&bytes).unwrap();

    let json = changeset.to_json();
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    let entries = parsed["geodiff"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["table"], name);
    assert_eq!(json.matches("\"table\":").count(), 1);
    assert_eq!(entries[0]["changes"][1]["new"], "o\u{fffd}\u{fffd}k\u{0}\"");

    let geojson = changeset.to_geojson(&Schema::new().table(name, &["id", "note"]));
    let parsed: serde_json::Value = serde_json::from_str(&geojson).unwrap();
    let features = parsed["features"].as_array().unwrap();
    assert_eq!(features.len(), 1);
    assert_eq!(features[0]["properties"]["_table"], name);
    assert_eq!(geojson.matches("\"_table\":").count(), 1);
    assert_eq!(features[0]["properties"]["note"], "o\u{fffd}\u{fffd}k\u{0}\"");
}
