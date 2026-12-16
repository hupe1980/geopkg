//! Times geopkg's writer on a copy of a layer; oracle/bench.py runs it beside GDAL.
//!
//! ```text
//! cargo run --release --example bench_write -- <gpkg> <layer>
//! ```
//!
//! Prints one JSON object, in milliseconds: one point inserted and committed into the file (open, edit,
//! insert, commit; best of five); 100 000 points in one edit (best of three, each on a fresh copy); a new file
//! with a layer of one million points and its spatial index (best of three); the file validated (best of three).

use std::path::Path;
use std::time::Instant;

use geopkg::{DataType, GeoPackage, Geometry, GeometryType, NewLayer, Value};

/// The points GDAL writes too: built before the clock starts, as GDAL's are in oracle/bench.py.
fn points(n: u32) -> Vec<Vec<u8>> {
    (0..n)
        .map(|i| Geometry::point(4326, [f64::from(i % 1000) + 0.5, f64::from(i / 1000 % 1000) + 0.5]))
        .collect()
}

fn insert(path: &Path, layer: &str, n: u32) -> geopkg::Result<f64> {
    let points = points(n);
    let start = Instant::now();
    let mut gpkg = GeoPackage::open(path)?;
    let mut edit = gpkg.edit()?;
    for geom in &points {
        edit.insert(
            layer,
            &[("geom", Value::Blob(geom)), ("name", Value::Text(b"new")), ("value", Value::Real(0.5))],
        )?;
    }
    edit.commit()?;
    Ok(start.elapsed().as_secs_f64() * 1000.0)
}

/// A new file with one million points: the grid of `insert`, one point a cell.
fn create(path: &Path) -> geopkg::Result<f64> {
    let _ = std::fs::remove_file(path);
    let points = points(1_000_000);
    let start = Instant::now();
    let mut gpkg = GeoPackage::create(path)?;
    let mut edit = gpkg.edit()?;
    edit.create_layer(
        &NewLayer::features("points", GeometryType::Point, 4326)
            .column("name", DataType::Text)
            .column("value", DataType::Double),
    )?;
    for geom in &points {
        edit.insert(
            "points",
            &[("geom", Value::Blob(geom)), ("name", Value::Text(b"new")), ("value", Value::Real(0.5))],
        )?;
    }
    edit.commit()?;
    Ok(start.elapsed().as_secs_f64() * 1000.0)
}

fn validate(path: &Path) -> geopkg::Result<f64> {
    let start = Instant::now();
    let report = GeoPackage::open(path)?.validate();
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    assert!(report.is_conforming(), "{report}");
    Ok(ms)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [path, layer] = args.as_slice() else {
        return Err("usage: bench_write <gpkg> <layer>".into());
    };
    let copy = Path::new(path).with_extension("write.gpkg");
    std::fs::copy(path, &copy)?;
    let mut one = f64::MAX;
    for _ in 0..5 {
        one = one.min(insert(&copy, layer, 1)?);
    }
    let mut bulk = f64::MAX;
    for _ in 0..3 {
        std::fs::copy(path, &copy)?;
        bulk = bulk.min(insert(&copy, layer, 100_000)?);
    }
    std::fs::remove_file(&copy)?;
    let new = Path::new(path).with_extension("new.gpkg");
    let mut created = f64::MAX;
    for _ in 0..3 {
        created = created.min(create(&new)?);
    }
    std::fs::remove_file(&new)?;
    let mut validated = f64::MAX;
    for _ in 0..3 {
        validated = validated.min(validate(Path::new(path))?);
    }
    println!(
        "{{\"one_insert_ms\":{one:.3},\"inserts_100k_ms\":{bulk:.3},\"create_1m_ms\":{created:.3},\"validate_1m_ms\":{validated:.3}}}"
    );
    Ok(())
}
