//! Features as an Arrow IPC stream, read back with arrow-rs.

use arrow_array::cast::AsArray;
use arrow_array::types::{Float64Type, Int64Type};
use arrow_array::{Array, RecordBatch};
use arrow_ipc::reader::StreamReader;
use arrow_schema::{DataType, SchemaRef};
use geopkg::{Envelope, Features, GeoPackage, Value};

const POINTS: &str = "tests/data/points.gpkg";

fn read(features: Features<'_>, rows: usize) -> (SchemaRef, Vec<RecordBatch>) {
    let bytes = features.to_arrow(rows).to_bytes().unwrap();
    let reader = StreamReader::try_new(&bytes[..], None).unwrap();
    let schema = reader.schema();
    (schema, reader.map(Result::unwrap).collect())
}

#[test]
fn a_layer_becomes_typed_batches() {
    let gpkg = GeoPackage::open(POINTS).unwrap();
    let points = gpkg.layer("points").unwrap();
    let (schema, batches) = read(points.features().unwrap(), 300);
    let columns: Vec<_> =
        schema.fields().iter().map(|f| (f.name().as_str(), f.data_type().clone(), f.is_nullable())).collect();
    assert_eq!(
        columns,
        [
            ("fid", DataType::Int64, false),
            ("geom", DataType::Binary, true),
            ("name", DataType::Utf8, true),
            ("population", DataType::Int64, true),
            ("score", DataType::Float64, true),
        ]
    );
    let geom = schema.field_with_name("geom").unwrap().metadata();
    assert_eq!(geom["ARROW:extension:name"], "geoarrow.wkb");
    assert_eq!(geom["ARROW:extension:metadata"], r#"{"crs":"EPSG:4326"}"#);
    assert_eq!(batches.iter().map(RecordBatch::num_rows).collect::<Vec<_>>(), [300, 300, 300, 102]);

    // Every value equals the row's.
    let mut features = points.features().unwrap();
    for batch in &batches {
        batch.column(0).to_data().validate_full().unwrap();
        let fid = batch.column(0).as_primitive::<Int64Type>();
        let geom = batch.column(1).as_binary::<i32>();
        let name = batch.column(2).as_string::<i32>();
        let population = batch.column(3).as_primitive::<Int64Type>();
        let score = batch.column(4).as_primitive::<Float64Type>();
        for column in batch.columns() {
            column.to_data().validate_full().unwrap();
        }
        for i in 0..batch.num_rows() {
            let f = features.next().unwrap().unwrap();
            assert_eq!(fid.value(i), f.id());
            assert_eq!(geom.value(i), f.geometry().unwrap().unwrap().wkb());
            match f.get("name").unwrap() {
                Value::Null => assert!(name.is_null(i)),
                Value::Text(t) => assert_eq!(name.value(i).as_bytes(), t),
                v => panic!("{v:?}"),
            }
            assert_eq!(Value::Integer(population.value(i)), f.get("population").unwrap());
            assert_eq!(Value::Real(score.value(i)), f.get("score").unwrap());
        }
    }
    assert!(features.next().is_none());
}

#[test]
fn a_bbox_result_and_an_empty_one_keep_the_schema() {
    let gpkg = GeoPackage::open(POINTS).unwrap();
    let points = gpkg.layer("points").unwrap();
    let (_, some) = read(points.features_in(Envelope::new(13.0, 52.0, 14.0, 53.0)).unwrap(), 1000);
    assert_eq!(some.iter().map(RecordBatch::num_rows).collect::<Vec<_>>(), [16]);

    let (schema, none) = read(points.features_in(Envelope::new(100.0, 0.0, 101.0, 1.0)).unwrap(), 1000);
    assert_eq!(schema.fields().len(), 5);
    assert_eq!(none.len(), 0);

    let (schema, notes) = read(gpkg.layer("notes").unwrap().features().unwrap(), 0);
    let types: Vec<_> = schema.fields().iter().map(|f| f.data_type().clone()).collect();
    assert_eq!(types, [DataType::Int64, DataType::Utf8, DataType::Boolean]);
    assert!(!notes[0].column(2).as_boolean().value(0));
    assert_eq!(notes[0].column(1).as_string::<i32>().value(0), "check the bridge");
}

#[test]
fn nulls_and_lines_survive() {
    let gpkg = GeoPackage::open(POINTS).unwrap();
    let (schema, roads) = read(gpkg.layer("roads").unwrap().features().unwrap(), 1);
    assert_eq!(
        schema.field_with_name("geom").unwrap().metadata()["ARROW:extension:metadata"],
        r#"{"crs":"EPSG:3857"}"#
    );
    assert_eq!(roads.len(), 2);
    assert_eq!(roads[1].column(2).as_string::<i32>().value(0), "quote \" and\nnewline");
    // Ten names in the first hundred points are NULL.
    let (_, batches) = read(gpkg.layer("points").unwrap().features().unwrap(), 100);
    assert_eq!(batches[0].column(2).null_count(), 10);
    assert_eq!(batches[0].column(2).to_data().validate_full().map(|()| 0).unwrap(), 0);
}
