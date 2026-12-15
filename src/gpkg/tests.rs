//! GeoPackage layer tests on the GDAL-written tests/data/points.gpkg, with its R-tree and rows damaged in place.

use alloc::vec::Vec;

use super::GeoPackage;
use crate::error::ErrorKind;
use crate::geometry::Envelope;
use crate::sqlite::Database;
use crate::value::Value;

const FILE: &[u8] = include_bytes!("../../tests/data/points.gpkg");

/// The position in the file of the R-tree node `n` of the points layer.
fn node_at(n: i64) -> usize {
    let db = Database::from_bytes(FILE).unwrap();
    let nodes = db.table("rtree_points_geom_node").unwrap();
    let row = db.row(nodes, n).unwrap().unwrap();
    let Value::Blob(blob) = row.get(1).unwrap() else { panic!("not a blob") };
    let at = FILE.windows(blob.len()).position(|w| w == blob).unwrap();
    assert_eq!(FILE.windows(blob.len()).filter(|w| *w == blob).count(), 1);
    at
}

fn query(bytes: Vec<u8>, bbox: Envelope) -> crate::Result<Vec<i64>> {
    let gpkg = GeoPackage::from_bytes(bytes)?;
    let layer = gpkg.layer("points")?;
    layer.features_in(bbox)?.map(|f| f.map(|f| f.id())).collect()
}

const ALL: Envelope = Envelope { min_x: -180.0, max_x: 180.0, min_y: -90.0, max_y: 90.0, z: None, m: None };

#[test]
fn the_index_finds_every_feature() {
    assert_eq!(query(FILE.to_vec(), ALL).unwrap(), (1..=1002).collect::<Vec<_>>());
}

#[test]
fn a_cycle_in_the_index_is_an_error() {
    let root = node_at(1);
    // The root's depth is 1: its cells name child nodes. Point the first one back at the root.
    assert_eq!(&FILE[root..root + 2], &[0, 1]);
    let mut bytes = FILE.to_vec();
    bytes[root + 4..root + 12].copy_from_slice(&1i64.to_be_bytes());
    let error = query(bytes, ALL).unwrap_err();
    assert_eq!(error.kind(), &ErrorKind::InvalidRTree("a node is reached twice"));
    assert_eq!(error.table(), Some("points"));
}

#[test]
fn a_missing_or_short_node_is_an_error() {
    let root = node_at(1);
    let mut bytes = FILE.to_vec();
    bytes[root + 4..root + 12].copy_from_slice(&9999i64.to_be_bytes());
    assert_eq!(
        query(bytes, ALL).unwrap_err().kind(),
        &ErrorKind::InvalidRTree("a node the tree points to does not exist")
    );
    // A cell count larger than the node.
    let mut bytes = FILE.to_vec();
    bytes[root + 2..root + 4].copy_from_slice(&u16::MAX.to_be_bytes());
    assert_eq!(
        query(bytes, ALL).unwrap_err().kind(),
        &ErrorKind::InvalidRTree("a node holds fewer cells than it counts")
    );
    // A depth past the limit.
    let mut bytes = FILE.to_vec();
    bytes[root..root + 2].copy_from_slice(&1000u16.to_be_bytes());
    assert_eq!(query(bytes, ALL).unwrap_err().kind(), &ErrorKind::TreeTooDeep);
}

#[test]
fn a_box_from_the_index_is_checked_against_the_feature() {
    // Widen a leaf's box to the whole world: the feature is a candidate everywhere, and still found only where
    // its own envelope is.
    let leaf = node_at(2);
    let mut bytes = FILE.to_vec();
    let first = i64::from_be_bytes(bytes[leaf + 4..leaf + 12].try_into().unwrap());
    for (i, v) in [-180f32, 180.0, -90.0, 90.0].iter().enumerate() {
        let at = leaf + 12 + 4 * i;
        bytes[at..at + 4].copy_from_slice(&v.to_be_bytes());
    }
    let far = Envelope::new(100.0, -50.0, 101.0, -49.0);
    assert_eq!(query(bytes.clone(), far).unwrap(), [] as [i64; 0]);
    let gpkg = GeoPackage::from_bytes(bytes).unwrap();
    let e = gpkg.layer("points").unwrap().feature(first).unwrap().unwrap().envelope().unwrap().unwrap();
    let around = Envelope::new(e.min_x, e.min_y, e.max_x, e.max_y);
    assert!(query(FILE.to_vec(), around).unwrap().contains(&first));
}

#[test]
fn a_bad_geometry_is_an_error_in_a_box_and_a_null_in_geojson() {
    let db = Database::from_bytes(FILE).unwrap();
    let table = db.table("points").unwrap();
    let row = db.row(table, 13).unwrap().unwrap();
    let Value::Blob(blob) = row.get(1).unwrap() else { panic!("not a blob") };
    // The bytes can also lie in a freed page: damage the copy the row is read from.
    let bytes = (0..FILE.len() - blob.len())
        .filter(|&at| &FILE[at..at + blob.len()] == blob)
        .map(|at| {
            let mut bytes = FILE.to_vec();
            bytes[at] = b'X'; // the magic "GP"
            bytes
        })
        .find(|bytes| {
            let db = Database::from_bytes(bytes.clone()).unwrap();
            let row = db.row(db.table("points").unwrap(), 13).unwrap().unwrap();
            row.get(1).unwrap() != Value::Blob(blob)
        })
        .unwrap();
    let gpkg = GeoPackage::from_bytes(bytes).unwrap();
    let layer = gpkg.layer("points").unwrap();
    let error =
        layer.features_in(Envelope::new(13.0, 52.0, 14.0, 53.0)).unwrap().find_map(Result::err).unwrap();
    assert_eq!(error.kind(), &ErrorKind::InvalidGeometryMagic);
    assert_eq!((error.table(), error.row()), (Some("points"), Some(13)));
    let mut out = alloc::string::String::new();
    layer.feature(13).unwrap().unwrap().write_geojson(&mut out).unwrap();
    assert!(out.contains("\"geometry\":null,\"geometry_error\":"), "{out}");
}

#[test]
fn the_same_file_diffs_to_nothing_and_an_edit_to_one_update() {
    let base = Database::from_bytes(FILE).unwrap();
    assert_eq!(crate::diff(&base, &base).unwrap(), Vec::<u8>::new());
    let at = FILE.windows(16).position(|w| w == b"check the bridge").unwrap();
    let mut bytes = FILE.to_vec();
    bytes[at..at + 16].copy_from_slice(b"check the BRIDGE");
    let modified = Database::from_bytes(bytes).unwrap();
    let changeset = crate::diff(&base, &modified).unwrap();
    let parsed = crate::Changeset::parse(&changeset).unwrap();
    let changes: Vec<_> = parsed.changes().collect();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].table().name(), "notes");
    assert_eq!(changes[0].op(), crate::Op::Update);
    assert_eq!(changes[0].new().get(1), Some(Value::Text(b"check the BRIDGE")));
    assert_eq!(changes[0].old().get(2), None);
}

#[test]
fn different_schemas_do_not_diff() {
    let base = Database::from_bytes(FILE).unwrap();
    // Rename the notes table's column "done" to "DONE" in its CREATE TABLE text.
    let sql = base.table("notes").unwrap().sql().unwrap().as_bytes().to_vec();
    let at = FILE.windows(sql.len()).position(|w| w == sql).unwrap();
    let column = sql.windows(6).position(|w| w == b"\"done\"").unwrap();
    let mut bytes = FILE.to_vec();
    bytes[at + column + 1..at + column + 5].copy_from_slice(b"DONE");
    let modified = Database::from_bytes(bytes).unwrap();
    let error = crate::diff(&base, &modified).unwrap_err();
    assert_eq!((error.kind(), error.table()), (&ErrorKind::DifferentSchema, Some("notes")));
}
