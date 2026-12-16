//! Creating GeoPackages and layers: the files reopen, every structure checks out, refusals name the reason.
#![allow(clippy::cast_possible_truncation, clippy::cast_precision_loss, clippy::cast_possible_wrap)]

use geopkg::{
    DataType, Dimension, Envelope, ErrorKind, GeoPackage, Geometry, GeometryType, NewLayer, Srs, Value,
};

fn point(x: f64, y: f64) -> Vec<u8> {
    Geometry::point(4326, [x, y])
}

fn sound(gpkg: &GeoPackage) {
    let db = gpkg.database();
    assert_eq!(db.integrity_check(), Vec::new());
    assert_eq!(db.foreign_key_check(), Vec::new());
}

#[test]
fn a_new_geopackage_has_the_required_tables_and_reference_systems() {
    let gpkg = GeoPackage::new().unwrap();
    let header = gpkg.database().header();
    assert_eq!(header.application_id, 0x4750_4B47);
    assert_eq!(header.user_version, 10_400);
    assert_eq!(gpkg.layers().count(), 0);
    let db = gpkg.database();
    let srs = db.table("gpkg_spatial_ref_sys").unwrap();
    let ids: Vec<i64> =
        db.rows(srs).unwrap().map(|r| r.unwrap().get_by_name("srs_id").unwrap().as_i64().unwrap()).collect();
    assert_eq!(ids, [-1, 0, 4326]);
    sound(&gpkg);
}

#[test]
fn a_layer_is_created_filled_and_found_through_its_spatial_index() {
    let mut gpkg = GeoPackage::new().unwrap();
    let mut edit = gpkg.edit().unwrap();
    edit.create_layer(
        &NewLayer::features("parks", GeometryType::Point, 4326)
            .column("name", DataType::Text)
            .not_null()
            .column("area", DataType::Double)
            .default(Value::Real(0.5))
            .column("code", DataType::Integer)
            .unique()
            .description("green spaces"),
    )
    .unwrap();
    for i in 0..500 {
        let x = f64::from(i % 25);
        let y = f64::from(i / 25);
        edit.insert(
            "parks",
            &[("geom", point(x, y).as_slice().into()), ("name", "p".into()), ("code", i64::from(i).into())],
        )
        .unwrap();
    }
    // Reads during the edit scan the new layer.
    assert_eq!(
        edit.layer("parks").unwrap().features_in(Envelope::new(0.0, 0.0, 1.0, 1.0)).unwrap().count(),
        4
    );
    let changeset = edit.commit().unwrap();
    assert!(changeset.is_empty(), "rows of a created layer are not in the changeset");
    sound(&gpkg);
    let layer = gpkg.layer("parks").unwrap();
    assert!(layer.has_spatial_index());
    assert_eq!(layer.count().unwrap(), 500);
    assert_eq!(layer.description(), Some("green spaces"));
    assert_eq!(layer.srs().unwrap().id, 4326);
    let found: Vec<i64> =
        layer.features_in(Envelope::new(2.0, 3.0, 4.0, 5.0)).unwrap().map(|f| f.unwrap().id()).collect();
    let scan: Vec<i64> = layer
        .features()
        .unwrap()
        .map(Result::unwrap)
        .filter(|f| f.envelope().unwrap().is_some_and(|e| e.intersects(&Envelope::new(2.0, 3.0, 4.0, 5.0))))
        .map(|f| f.id())
        .collect();
    assert_eq!(found, scan);
    assert_eq!(found.len(), 9);
    assert_eq!(layer.feature(1).unwrap().unwrap().get("area").unwrap(), Value::Real(0.5));
    let extent = layer.extent().unwrap();
    assert_eq!((extent.min_x, extent.max_x, extent.min_y, extent.max_y), (0.0, 24.0, 0.0, 19.0));
    // Written packed: as few leaves as hold the entries, every one full but one.
    let db = gpkg.database();
    let nodes = db.table("rtree_parks_geom_node").unwrap();
    let blobs: Vec<Vec<u8>> = db
        .rows(nodes)
        .unwrap()
        .map(|r| match r.unwrap().get(1).unwrap() {
            Value::Blob(b) => b.to_vec(),
            v => panic!("{v:?}"),
        })
        .collect();
    let cells = |b: &[u8]| usize::from(u16::from_be_bytes([b[2], b[3]]));
    let capacity = (blobs[0].len() - 4) / 24; // 8-byte id and four 4-byte bounds a cell
    let leaves: Vec<usize> = blobs[1..].iter().map(|b| cells(b)).collect();
    assert_eq!(u16::from_be_bytes([blobs[0][0], blobs[0][1]]), 1, "a root over leaves");
    assert_eq!(leaves.len(), 500usize.div_ceil(capacity));
    assert_eq!(leaves.iter().filter(|&&n| n < capacity).count(), 1, "{leaves:?}");
    assert_eq!(leaves.iter().sum::<usize>(), 500);
}

#[test]
fn constraints_of_created_columns_hold() {
    let mut gpkg = GeoPackage::new().unwrap();
    let mut edit = gpkg.edit().unwrap();
    edit.create_layer(
        &NewLayer::attributes("notes")
            .column("text", DataType::Text)
            .not_null()
            .column("key", DataType::Text)
            .unique(),
    )
    .unwrap();
    edit.insert("notes", &[("text", "a".into()), ("key", "k".into())]).unwrap();
    let e = edit.insert("notes", &[("text", "b".into()), ("key", "k".into())]).unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::UniqueViolation);
    let mut edit = gpkg.edit().unwrap();
    edit.create_layer(&NewLayer::attributes("notes").column("text", DataType::Text).not_null()).unwrap();
    let e = edit.insert("notes", &[]).unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::NotNull);
}

#[test]
fn geometries_must_fit_their_layer() {
    let mut gpkg = GeoPackage::new().unwrap();
    let mut edit = gpkg.edit().unwrap();
    edit.create_layer(&NewLayer::features("lines", GeometryType::LineString, 4326)).unwrap();
    let e = edit.insert("lines", &[("geom", point(1.0, 2.0).as_slice().into())]).unwrap_err();
    assert!(matches!(e.kind(), ErrorKind::GeometryMismatch(_)), "{e}");
    edit.create_layer(&NewLayer::features("any", GeometryType::Geometry, 0)).unwrap();
    let e = edit.insert("any", &[("geom", point(1.0, 2.0).as_slice().into())]).unwrap_err();
    assert!(matches!(e.kind(), ErrorKind::GeometryMismatch(_)), "srs 4326 in a layer of srs 0: {e}");
    edit.insert("any", &[("geom", Geometry::point(0, [1.0, 2.0]).as_slice().into())]).unwrap();
    edit.create_layer(&NewLayer::features("z", GeometryType::Point, 4326).z(Dimension::Mandatory)).unwrap();
    let e = edit.insert("z", &[("geom", point(1.0, 2.0).as_slice().into())]).unwrap_err();
    assert!(matches!(e.kind(), ErrorKind::GeometryMismatch("the layer requires z values")), "{e}");
}

#[test]
fn refusals_name_the_reason_and_write_nothing() {
    let mut gpkg = GeoPackage::new().unwrap();
    let mut edit = gpkg.edit().unwrap();
    edit.create_layer(&NewLayer::attributes("t")).unwrap();
    for (layer, why) in [
        (NewLayer::attributes("T"), "the name is taken"),
        (NewLayer::attributes("gpkg_x"), "names starting with sqlite_, gpkg_ or rtree_ are reserved"),
        (NewLayer::attributes(""), "a layer needs a name"),
        (
            NewLayer::attributes("u").column("a", DataType::Text).column("A", DataType::Text),
            "column names must be unique and not fid or the geometry column's",
        ),
        (
            NewLayer::attributes("u").column("fid", DataType::Text),
            "column names must be unique and not fid or the geometry column's",
        ),
        (
            NewLayer::attributes("u").not_null(),
            "not_null, unique and default apply to a column added before them",
        ),
    ] {
        let e = edit.create_layer(&layer).unwrap_err();
        assert_eq!(e.kind(), &ErrorKind::InvalidLayer(why));
    }
    let e = edit.create_layer(&NewLayer::features("u", GeometryType::Point, 25832)).unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::NoSuchSrs(25832));
    edit.add_srs(&Srs::new(
        25832,
        "ETRS89 / UTM zone 32N",
        "EPSG",
        25832,
        "PROJCS[\"ETRS89 / UTM zone 32N\"]",
    ))
    .unwrap();
    edit.create_layer(&NewLayer::features("u", GeometryType::Point, 25832)).unwrap();
    let e = edit.add_srs(&Srs::new(25832, "other", "EPSG", 25832, "PROJCS[\"other\"]")).unwrap_err();
    assert!(matches!(e.kind(), ErrorKind::InvalidLayer(_)));
    // A dropped edit leaves no trace.
    drop(edit);
    assert!(gpkg.database().table("t").is_err());
}

#[test]
fn names_with_quotes_spaces_and_letters_beyond_ascii_are_kept() {
    let mut gpkg = GeoPackage::new().unwrap();
    let mut edit = gpkg.edit().unwrap();
    let name = "Straßen \"neu\"";
    edit.create_layer(
        &NewLayer::features(name, GeometryType::Point, 4326).column("Größe ' m", DataType::Double),
    )
    .unwrap();
    edit.insert(name, &[("geom", point(1.0, 1.0).as_slice().into()), ("Größe ' m", 2.5.into())]).unwrap();
    edit.commit().unwrap();
    let layer = gpkg.layer(name).unwrap();
    assert_eq!(layer.feature(1).unwrap().unwrap().get("Größe ' m").unwrap(), Value::Real(2.5));
    assert_eq!(layer.features_in(Envelope::new(0.0, 0.0, 2.0, 2.0)).unwrap().count(), 1);
    sound(&gpkg);
}

#[test]
fn every_data_type_and_geometry_type_can_be_created() {
    let mut gpkg = GeoPackage::new().unwrap();
    let mut edit = gpkg.edit().unwrap();
    let types = DataType::ALL;
    assert!(types.iter().all(|t| DataType::from_name(&t.name().to_lowercase()) == Some(*t)));
    let mut layer = NewLayer::attributes("all");
    for (i, t) in types.iter().enumerate() {
        layer = layer.column(&format!("c{i}"), *t);
    }
    edit.create_layer(&layer).unwrap();
    for code in 0..15 {
        let t = GeometryType::from_code(code).unwrap();
        edit.create_layer(&NewLayer::features(&format!("g{code}"), t, 4326)).unwrap();
    }
    edit.commit().unwrap();
    for code in 0..15 {
        let t = GeometryType::from_code(code).unwrap();
        assert_eq!(gpkg.layer(&format!("g{code}")).unwrap().geometry_type(), Some(t.name()));
    }
    let columns: Vec<&str> = gpkg
        .layer("all")
        .unwrap()
        .table()
        .columns()
        .iter()
        .map(geopkg::sqlite::Column::declared_type)
        .collect();
    assert_eq!(columns[1..], types.map(DataType::name));
    sound(&gpkg);
}

#[test]
fn a_layer_is_added_to_a_file_gdal_wrote() {
    let mut gpkg = GeoPackage::from_bytes(std::fs::read("tests/data/points.gpkg").unwrap()).unwrap();
    let before: Vec<String> = gpkg.layers().map(|l| l.unwrap().name().to_string()).collect();
    let mut edit = gpkg.edit().unwrap();
    edit.create_layer(&NewLayer::features("added", GeometryType::Point, 4326)).unwrap();
    edit.insert("added", &[("geom", point(13.4, 52.5).as_slice().into())]).unwrap();
    edit.insert("points", &[("geom", point(13.4, 52.5).as_slice().into())]).unwrap();
    let changeset = edit.commit().unwrap();
    // The changeset holds the change to the existing layer only.
    let cs = geopkg::Changeset::parse(&changeset).unwrap();
    assert_eq!(cs.changes().map(|c| c.table().name().to_string()).collect::<Vec<_>>(), ["points"]);
    let after: Vec<String> = gpkg.layers().map(|l| l.unwrap().name().to_string()).collect();
    assert_eq!(after.len(), before.len() + 1);
    assert_eq!(gpkg.layer("added").unwrap().count().unwrap(), 1);
    sound(&gpkg);
}

#[test]
fn a_file_is_created_complete_and_never_over_another() {
    let dir = std::env::temp_dir().join(format!("geopkg-create-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("new.gpkg");
    let _ = std::fs::remove_file(&path);
    let mut gpkg = GeoPackage::create(&path).unwrap();
    let mut edit = gpkg.edit().unwrap();
    edit.create_layer(&NewLayer::features("p", GeometryType::Point, 4326)).unwrap();
    edit.insert("p", &[("geom", point(1.0, 2.0).as_slice().into())]).unwrap();
    edit.commit().unwrap();
    drop(gpkg);
    let gpkg = GeoPackage::open(&path).unwrap();
    assert_eq!(gpkg.layer("p").unwrap().count().unwrap(), 1);
    sound(&gpkg);
    let e = GeoPackage::create(&path).unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::Io(std::io::ErrorKind::AlreadyExists));
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left");
    drop(gpkg);
    let gpkg = GeoPackage::open(&path).unwrap();
    assert_eq!(gpkg.layer("p").unwrap().count().unwrap(), 1, "the file is unchanged");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn lines_and_polygons_from_coordinates_go_in_and_come_back() {
    use geopkg::Shape;
    let mut gpkg = GeoPackage::new().unwrap();
    let mut edit = gpkg.edit().unwrap();
    edit.create_layer(&NewLayer::features("roads", GeometryType::LineString, 4326).z(Dimension::Mandatory))
        .unwrap();
    edit.create_layer(&NewLayer::features("parks", GeometryType::MultiPolygon, 4326)).unwrap();
    let road = Geometry::line_string(4326, &[[13.40, 52.52, 34.0], [13.41, 52.53, 35.5]]).unwrap();
    edit.insert("roads", &[("geom", (&road).into())]).unwrap();
    let park = Geometry::multi_polygon(4326, &[[[[0.0, 0.0], [2.0, 0.0], [2.0, 2.0]]]]).unwrap();
    edit.insert("parks", &[("geom", (&park).into())]).unwrap();
    // A layer of line strings takes no polygon.
    let square = Geometry::polygon(4326, &[[[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]]]).unwrap();
    assert!(matches!(
        edit.insert("parks", &[("geom", (&square).into())]).unwrap_err().kind(),
        ErrorKind::GeometryMismatch { .. }
    ));
    edit.commit().unwrap();
    sound(&gpkg);
    assert!(gpkg.validate().is_conforming(), "{}", gpkg.validate());

    let roads = gpkg.layer("roads").unwrap();
    let found = roads.features_in(Envelope::new(13.0, 52.0, 14.0, 53.0)).unwrap().next().unwrap().unwrap();
    let Shape::LineString(line) = found.geometry().unwrap().unwrap().shape().unwrap() else { panic!() };
    let z: Vec<Option<f64>> = line.map(|c| c.z).collect();
    assert_eq!(z, [Some(34.0), Some(35.5)]);
    let parks = gpkg.layer("parks").unwrap();
    let extent = parks.features_in(Envelope::new(1.0, 1.0, 1.5, 1.5)).unwrap().count();
    assert_eq!(extent, 1);
}
