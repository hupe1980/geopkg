//! Reading GeoPackages: tests/data/points.gpkg, which GDAL wrote, and tests/data/hostile.gpkg, which SQLite wrote
//! with names GDAL would not write (both made by oracle/fixtures.py).
#![allow(clippy::unreadable_literal, clippy::cast_precision_loss, clippy::cast_possible_truncation)]

use geopkg::sqlite::Database;
use geopkg::{Envelope, GeoPackage, LayerKind, Value};

const POINTS: &str = "tests/data/points.gpkg";

fn gpkg() -> GeoPackage {
    GeoPackage::open(POINTS).unwrap()
}

#[test]
fn layers_come_from_gpkg_contents() {
    let gpkg = gpkg();
    let layers: Vec<_> = gpkg.layers().map(Result::unwrap).collect();
    let names: Vec<_> = layers.iter().map(|l| (l.name(), l.kind())).collect();
    assert_eq!(
        names,
        [("points", LayerKind::Features), ("roads", LayerKind::Features), ("notes", LayerKind::Attributes)]
    );

    let points = gpkg.layer("POINTS").unwrap();
    assert_eq!(points.geometry_column(), Some("geom"));
    assert_eq!(points.geometry_type(), Some("POINT"));
    assert!(points.has_spatial_index());
    let srs = points.srs().unwrap();
    assert_eq!((srs.id, srs.organization.as_str(), srs.organization_id), (4326, "EPSG", 4326));
    assert!(srs.definition.starts_with("GEOGCS"));
    let extent = points.extent().unwrap();
    assert_eq!(
        (extent.min_x, extent.min_y, extent.max_x, extent.max_y),
        (6.011692, 47.008551, 14.990875, 54.972884)
    );

    let notes = gpkg.layer("notes").unwrap();
    assert_eq!(notes.geometry_column(), None);
    assert!(!notes.has_spatial_index());
    assert!(notes.features_in(Envelope::new(0.0, 0.0, 1.0, 1.0)).is_err());

    let missing = gpkg.layer("nope").unwrap_err();
    assert_eq!(missing.table(), Some("nope"));
}

#[test]
fn features_carry_ids_values_and_geometry() {
    let gpkg = gpkg();
    let points = gpkg.layer("points").unwrap();
    assert_eq!(points.count().unwrap(), 1002);

    let ids: Vec<i64> = points.features().unwrap().map(|f| f.unwrap().id()).collect();
    assert_eq!(ids, (1..=1002).collect::<Vec<_>>());

    let first = points.feature(1).unwrap().unwrap();
    assert!(first.get("name").unwrap().is_null());
    assert_eq!(first.get("population").unwrap(), Value::Integer(2_730_217));
    assert_eq!(first.get("score").unwrap(), Value::Real(0.048_286_423_626_812_35));
    assert_eq!(first.get("fid").unwrap(), Value::Integer(1));
    let envelope = first.envelope().unwrap().unwrap();
    assert_eq!((envelope.min_x, envelope.min_y), (8.914495, 48.206793));
    let properties: Vec<_> = first.properties().map(|(name, _)| name).collect();
    assert_eq!(properties, ["name", "population", "score"]);
    assert!(first.get("nope").is_err());

    assert!(points.feature(0).unwrap().is_none());
    assert!(points.feature(1003).unwrap().is_none());
    let names =
        points.features().unwrap().filter(|f| f.as_ref().unwrap().get("name").unwrap().is_null()).count();
    assert_eq!(names, 100);
}

#[test]
fn a_bbox_query_is_exact_and_in_id_order() {
    let gpkg = gpkg();
    let points = gpkg.layer("points").unwrap();
    let ids = |bbox| -> Vec<i64> { points.features_in(bbox).unwrap().map(|f| f.unwrap().id()).collect() };
    // 1001 lies on the corner; 1002 lies 1e-6 outside, where the index's 32-bit box lets it in.
    assert_eq!(
        ids(Envelope::new(13.0, 52.0, 14.0, 53.0)),
        [13, 152, 187, 309, 332, 358, 382, 417, 515, 552, 563, 626, 787, 901, 938, 1001]
    );
    assert_eq!(
        ids(Envelope::new(6.0, 47.0, 7.0, 48.0)),
        [52, 134, 182, 207, 212, 233, 242, 396, 492, 571, 620, 824, 836, 843, 907, 940, 964]
    );
    assert_eq!(ids(Envelope::new(100.0, 0.0, 101.0, 1.0)), [] as [i64; 0]);
    assert_eq!(ids(Envelope::new(-1e300, -1e300, 1e300, 1e300)).len(), 1002);
}

#[test]
fn the_index_agrees_with_a_scan() {
    let gpkg = gpkg();
    let points = gpkg.layer("points").unwrap();
    let all: Vec<(i64, Envelope)> = points
        .features()
        .unwrap()
        .map(|f| f.unwrap())
        .map(|f| (f.id(), f.envelope().unwrap().unwrap()))
        .collect();
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = move |lo: f64, hi: f64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        lo + (hi - lo) * (seed >> 11) as f64 / (1u64 << 53) as f64
    };
    for _ in 0..200 {
        let (x, y) = (next(5.0, 16.0), next(46.0, 56.0));
        let bbox = Envelope::new(x, y, x + next(0.0, 3.0), y + next(0.0, 3.0));
        let expected: Vec<i64> = all.iter().filter(|(_, e)| e.intersects(&bbox)).map(|(id, _)| *id).collect();
        let found: Vec<i64> = points.features_in(bbox).unwrap().map(|f| f.unwrap().id()).collect();
        assert_eq!(found, expected, "{bbox:?}");
    }
}

#[test]
fn a_layer_writes_as_geojson() {
    let gpkg = gpkg();
    let roads = gpkg.layer("roads").unwrap().features().unwrap().to_geojson().unwrap();
    let json: serde_json::Value = serde_json::from_str(&roads).unwrap();
    assert_eq!(json["type"], "FeatureCollection");
    let features = json["features"].as_array().unwrap();
    assert_eq!(features.len(), 2);
    assert_eq!(features[0]["id"], 1);
    assert_eq!(features[0]["geometry"]["type"], "LineString");
    assert_eq!(
        features[0]["geometry"]["coordinates"],
        serde_json::json!([[0.0, 0.0], [10.0, 10.0], [20.0, 5.0]])
    );
    assert_eq!(features[1]["properties"]["ref"], "quote \" and\nnewline");

    let notes = gpkg.layer("notes").unwrap().features().unwrap().to_geojson().unwrap();
    let json: serde_json::Value = serde_json::from_str(&notes).unwrap();
    assert_eq!(json["features"][0]["geometry"], serde_json::Value::Null);
    assert_eq!(json["features"][0]["properties"], serde_json::json!({"note": "check the bridge", "done": 0}));

    let points = gpkg.layer("points").unwrap();
    let some = points.features_in(Envelope::new(13.0, 52.0, 14.0, 53.0)).unwrap().to_geojson().unwrap();
    let json: serde_json::Value = serde_json::from_str(&some).unwrap();
    assert_eq!(json["features"].as_array().unwrap().len(), 16);
    assert_eq!(json["features"][15]["properties"]["name"], "edge");
}

/// tests/data/hostile.gpkg: table, geometry column and attribute named with a quote, a newline and an ANSI
/// escape, and a text value that is not UTF-8.
const HOSTILE_TABLE: &str = "odd \"layer\"\n\x1b[31mred";
const HOSTILE_COLUMN: &str = "say \"hi\"\n\x1b[0m";

#[test]
fn hostile_names_and_bytes_give_valid_geojson() {
    let gpkg = GeoPackage::open("tests/data/hostile.gpkg").unwrap();
    let layer = gpkg.layer(HOSTILE_TABLE).unwrap();
    assert_eq!(layer.geometry_column(), Some("g\"eom"));
    let json: serde_json::Value =
        serde_json::from_str(&layer.features().unwrap().to_geojson().unwrap()).unwrap();
    let feature = &json["features"][0];
    assert_eq!(feature["geometry"], serde_json::json!({"type": "Point", "coordinates": [13.0, 52.0]}));
    assert_eq!(feature["properties"], serde_json::json!({HOSTILE_COLUMN: "\u{fffd}A"}));
}

#[test]
fn an_error_in_a_hostile_table_is_one_line_without_values() {
    let mut bytes = std::fs::read("tests/data/hostile.gpkg").unwrap();
    // The row's record header: its size, the fid alias (NULL), a 29-byte blob, a 2-byte text. Serial type 10
    // is reserved (fileformat2 §2.1).
    let header = [4, 0, 12 + 2 * 29, 13 + 2 * 2, b'G', b'P'];
    let at = bytes.windows(header.len()).position(|w| w == header).unwrap();
    bytes[at + 3] = 10;
    let gpkg = GeoPackage::from_bytes(bytes).unwrap();
    let error = gpkg.layer(HOSTILE_TABLE).unwrap().feature(1).unwrap_err();
    let message = error.to_string();
    assert_eq!(error.table(), Some(HOSTILE_TABLE));
    assert!(!message.contains(['\n', '\x1b']), "{message}");
    assert!(message.contains("\\u{1b}[31mred"), "{message}");
}

#[test]
fn opening_writes_nothing() {
    let dir = std::env::temp_dir().join(format!("geopkg-readonly-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("points.gpkg");
    let wal = dir.join("points.gpkg-wal");
    // A WAL-mode file (write and read version 2, fileformat2 §1.3.3) with a log beside it, as a running QGIS
    // leaves them; the log's header does not check out, so it holds no commit.
    let mut bytes = std::fs::read(POINTS).unwrap();
    bytes[18..20].copy_from_slice(&[2, 2]);
    std::fs::write(&path, &bytes).unwrap();
    std::fs::write(&wal, [0x37, 0x7f, 0x06, 0x82].repeat(8)).unwrap();
    let state = |p: &std::path::Path| {
        let meta = std::fs::metadata(p).unwrap();
        (std::fs::read(p).unwrap(), meta.modified().unwrap(), meta.permissions())
    };
    for p in [&path, &wal] {
        let mut permissions = std::fs::metadata(p).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(p, permissions).unwrap();
    }
    let before = [state(&path), state(&wal)];

    let gpkg = GeoPackage::open(&path).unwrap();
    for layer in gpkg.layers() {
        for feature in layer.unwrap().features().unwrap() {
            feature.unwrap();
        }
    }
    drop(gpkg);

    assert_eq!([state(&path), state(&wal)], before);
    let mut names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
    names.sort();
    assert_eq!(names, ["points.gpkg", "points.gpkg-wal"]);
    for p in [&path, &wal] {
        let mut permissions = std::fs::metadata(p).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(p, permissions).unwrap();
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_missing_file_is_an_error() {
    let e = GeoPackage::open("tests/data/does-not-exist.gpkg").unwrap_err();
    assert!(e.to_string().contains("not found") || e.to_string().contains("No such"), "{e}");
}

/// Reads everything a reader can reach; errors are fine, panics and hangs are not.
fn read_all(bytes: Vec<u8>) {
    let Ok(db) = Database::from_bytes(bytes) else { return };
    if let Ok(original) = Database::open(POINTS) {
        let _ = geopkg::diff(&original, &db);
    }
    for table in db.tables() {
        if let Ok(rows) = db.rows(table) {
            for row in rows.take(5000) {
                let Ok(row) = row else { break };
                for i in 0..row.len() {
                    let _ = row.get(i);
                }
            }
        }
    }
    let Ok(gpkg) = GeoPackage::from_database(db) else { return };
    for layer in gpkg.layers() {
        let Ok(layer) = layer else { continue };
        let _ = layer.count();
        if let Ok(features) = layer.features() {
            for feature in features.take(5000).flatten() {
                let _ = feature.write_geojson(&mut String::new());
            }
        }
        if let Ok(features) = layer.features_in(Envelope::new(10.0, 50.0, 12.0, 52.0)) {
            let _ = features.take(5000).count();
        }
    }
}

#[test]
fn damaged_files_are_errors_not_panics() {
    let original = std::fs::read(POINTS).unwrap();
    let page = 4096;
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for start in (0..original.len()).step_by(page) {
        for _ in 0..4 {
            let mut bytes = original.clone();
            let at = start + (next() as usize % page).min(original.len() - start - 1);
            bytes[at] ^= (next() as u8) | 1;
            read_all(bytes);
        }
        // A page header: what decides page type, cell counts and child pointers.
        let header = if start == 0 { 100 } else { start };
        for offset in 0..12 {
            let mut bytes = original.clone();
            bytes[header + offset] = 0xff;
            read_all(bytes);
        }
        // Cut at the page boundary and in the middle of a page.
        read_all(original[..start.max(1)].to_vec());
        read_all(original[..start + 1733].to_vec());
    }
}

#[test]
fn a_geopackage_can_be_shared_across_threads() {
    fn shared<T: Send + Sync>() {}
    shared::<GeoPackage>();
    shared::<Database>();
    let gpkg = gpkg();
    let names = ["points", "roads", "notes"];
    let counts: Vec<usize> = std::thread::scope(|s| {
        let gpkg = &gpkg;
        let handles: Vec<_> = names
            .iter()
            .map(|&n| s.spawn(move || gpkg.layer(n).unwrap().features().unwrap().count()))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(counts, [1002, 2, 1]);
}
