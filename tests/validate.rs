//! Validation: files geopkg and GDAL write conform; each planted fault is found under its requirement, and
//! nothing else is.

use std::collections::BTreeSet;

use geopkg::{DataType, Edit, GeoPackage, Geometry, GeometryType, NewLayer, Report, Value};

/// A GeoPackage with a point layer of three features (srs 4326, spatial index) and an attribute table.
fn base() -> GeoPackage {
    let mut gpkg = GeoPackage::new().unwrap();
    let mut edit = gpkg.edit().unwrap();
    edit.create_layer(
        &NewLayer::features("places", GeometryType::Point, 4326).column("name", DataType::Text),
    )
    .unwrap();
    for i in 0..3 {
        let g = Geometry::point(4326, [f64::from(i), f64::from(i)]);
        edit.insert("places", &[("geom", g.as_slice().into()), ("name", "p".into())]).unwrap();
    }
    edit.create_layer(&NewLayer::attributes("notes").column("size", DataType::SmallInt)).unwrap();
    edit.insert("notes", &[("size", 7.into())]).unwrap();
    edit.commit().unwrap();
    gpkg
}

fn requirements(report: &Report) -> BTreeSet<u16> {
    report.findings().iter().map(geopkg::Finding::requirement).collect()
}

/// Plants a fault with `plant` in a fresh base and returns the requirements found broken.
fn planted(plant: impl FnOnce(&mut Edit<'_>)) -> BTreeSet<u16> {
    let mut gpkg = base();
    let mut edit = gpkg.edit().unwrap();
    plant(&mut edit);
    edit.commit().unwrap();
    let report = gpkg.validate();
    println!("{report}");
    requirements(&report)
}

#[test]
fn files_geopkg_and_gdal_write_conform() {
    let report = base().validate();
    assert!(report.is_conforming(), "{report}");
    assert_eq!(report.version(), 10_400);
    assert!(report.unchecked().is_empty(), "{report}");
    for fixture in ["tests/data/points.gpkg", "tests/data/constraints.gpkg"] {
        let report = GeoPackage::open(fixture).unwrap().validate();
        assert!(report.is_conforming(), "{fixture}: {report}");
        assert_eq!(report.version(), 10_200);
    }
}

#[test]
fn contents_faults_are_found() {
    let set = |c: &'static str, v: Value<'static>| {
        move |e: &mut Edit<'_>| e.update("gpkg_contents", 1, &[(c, v)]).unwrap()
    };
    assert_eq!(planted(set("last_change", "yesterday".into())), [15].into());
    assert_eq!(planted(set("data_type", "Features".into())), [18].into());
    // srs 999 is also a foreign key into gpkg_spatial_ref_sys, and differs from the geometry column's.
    assert_eq!(planted(set("srs_id", 999.into())), [7, 16, 146].into());
    assert_eq!(
        planted(|e| e.update("gpkg_contents", 2, &[("data_type", "Attributes".into())]).unwrap()),
        [118].into()
    );
}

#[test]
fn reference_system_faults_are_found() {
    assert_eq!(planted(|e| assert!(e.delete("gpkg_spatial_ref_sys", 0).unwrap())), [11].into());
    let undefined =
        |e: &mut Edit<'_>| e.update("gpkg_spatial_ref_sys", -1, &[("definition", "none".into())]).unwrap();
    assert_eq!(planted(undefined), [11].into());
}

#[test]
fn geometry_column_faults_are_found() {
    let set = |c: &'static str, v: Value<'static>| {
        move |e: &mut Edit<'_>| e.update("gpkg_geometry_columns", 1, &[(c, v)]).unwrap()
    };
    assert_eq!(planted(set("z", 5.into())), [27].into());
    // Points in a column the table declares POINT and gpkg_geometry_columns calls LINESTRING.
    assert_eq!(planted(set("geometry_type_name", "LINESTRING".into())), [31, 32].into());
    assert_eq!(planted(set("geometry_type_name", "Point".into())), [25].into());
    // Geometries of srs 4326 in a column of srs 0, which gpkg_contents says is 4326.
    assert_eq!(planted(set("srs_id", 0.into())), [33, 146].into());
    assert_eq!(planted(set("m", 1.into())), [28].into());
    assert_eq!(planted(|e| assert!(e.delete("gpkg_geometry_columns", 1).unwrap())), [22].into());
}

#[test]
fn geometry_faults_are_found() {
    // An empty point with an envelope: the empty flag with envelope code 1.
    let mut blob = b"GP\x00\x13".to_vec();
    blob.extend_from_slice(&4326i32.to_le_bytes());
    for v in [0.0f64, 0.0, 0.0, 0.0] {
        blob.extend_from_slice(&v.to_le_bytes());
    }
    blob.extend_from_slice(&[1, 1, 0, 0, 0]);
    blob.extend_from_slice(&f64::NAN.to_le_bytes());
    blob.extend_from_slice(&f64::NAN.to_le_bytes());
    assert_eq!(
        planted(|e| e.update("places", 2, &[("geom", blob.as_slice().into())]).unwrap()),
        [152].into()
    );
    // A SMALLINT out of range.
    assert_eq!(planted(|e| e.update("notes", 1, &[("size", 40_000.into())]).unwrap()), [5].into());
}

#[test]
fn extension_and_index_faults_are_found() {
    let ext = |c: &'static str, v: Value<'static>| {
        move |e: &mut Edit<'_>| e.update("gpkg_extensions", 1, &[(c, v)]).unwrap()
    };
    assert_eq!(planted(ext("scope", "read-only".into())), [64].into());
    assert_eq!(planted(ext("extension_name", "gpkg_rtree".into())), [62, 76].into());
    assert_eq!(planted(ext("column_name", "nothing".into())), [61, 76].into());
    assert_eq!(planted(|e| assert!(e.delete("gpkg_extensions", 1).unwrap())), [76].into());
}

#[test]
fn the_file_name_is_checked() {
    let dir = std::env::temp_dir().join(format!("geopkg-validate-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("data.sqlite");
    let _ = std::fs::remove_file(&path);
    drop(GeoPackage::create(&path).unwrap());
    let report = geopkg::validate(&geopkg::sqlite::Database::open(&path).unwrap());
    assert_eq!(requirements(&report), [3].into(), "{report}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn findings_say_where_and_how_to_fix() {
    let mut gpkg = base();
    let mut edit = gpkg.edit().unwrap();
    edit.update("notes", 1, &[("size", 40_000.into())]).unwrap();
    edit.commit().unwrap();
    let report = gpkg.validate();
    let [f] = report.findings() else { panic!("{report}") };
    assert_eq!((f.table_name(), f.column_name(), f.row_id()), (Some("notes"), Some("size"), Some(1)));
    assert_eq!(
        f.to_string(),
        "Requirement 5 (table notes, row 1, column size): the value is not a SMALLINT. Fix: store a value of the \
         declared type"
    );
}

#[test]
fn findings_about_many_rows_are_capped() {
    let mut gpkg = base();
    let mut edit = gpkg.edit().unwrap();
    for _ in 0..30 {
        edit.insert("notes", &[("size", 40_000.into())]).unwrap();
    }
    edit.commit().unwrap();
    let report = gpkg.validate();
    assert_eq!((report.findings().len(), report.omitted()), (10, 20));
    assert!(!report.is_conforming());
}

#[test]
fn an_index_out_of_step_with_its_table_is_found() {
    let gpkg = base();
    let db = gpkg.database();
    let nodes = db.table("rtree_places_geom_node").unwrap();
    let row = db.row(nodes, 1).unwrap().unwrap();
    let Value::Blob(root) = row.get(1).unwrap() else { panic!() };
    // The root is a leaf of three cells (id, minx, maxx, miny, maxy): move the second cell's box away and make
    // the third cell's id one without a row, in the file's bytes, where the node occurs once.
    let mut patched = root.to_vec();
    patched[4 + 24 + 8..4 + 24 + 12].copy_from_slice(&100f32.to_be_bytes());
    patched[4 + 48..4 + 48 + 8].copy_from_slice(&99i64.to_be_bytes());
    let mut bytes = gpkg.to_bytes().unwrap();
    let at = bytes.windows(root.len()).position(|w| w == root).unwrap();
    bytes[at..at + root.len()].copy_from_slice(&patched);
    drop(row);
    let report = GeoPackage::from_bytes(bytes).unwrap().validate();
    let rows: Vec<(u16, Option<i64>)> =
        report.findings().iter().map(|f| (f.requirement(), f.row_id())).collect();
    // SQLite's integrity check (as rtreecheck) sees the tree damaged; GeoPackage's check sees it out of step.
    let want = [(6, Some(1)), (6, Some(99)), (6, None), (77, Some(2)), (77, Some(99)), (77, Some(3))];
    assert_eq!(rows, want, "{report}");
}
