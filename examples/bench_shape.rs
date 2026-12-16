//! Times reading coordinates: through `Geometry::shape`, and through GeoJSON text and a JSON parser.
//!
//! ```text
//! cargo run --release --example bench_shape
//! ```
//!
//! Prints one JSON object, in milliseconds, best of five each: summing the coordinates of 100 000 line strings of
//! 50 positions held in memory.

use std::time::Instant;

use geopkg::{Geometry, Shape};

fn best(mut f: impl FnMut() -> f64) -> (f64, f64) {
    let mut sum = 0.0;
    let time = (0..5)
        .map(|_| {
            let start = Instant::now();
            sum = f();
            start.elapsed().as_secs_f64() * 1000.0
        })
        .fold(f64::INFINITY, f64::min);
    (time, sum)
}

fn main() -> geopkg::Result<()> {
    let blobs = (0..100_000)
        .map(|i| {
            let line: Vec<[f64; 2]> =
                (0..50).map(|j| [f64::from(i % 360) + f64::from(j) * 0.01, 52.0]).collect();
            Geometry::line_string(4326, &line)
        })
        .collect::<geopkg::Result<Vec<_>>>()?;

    let (shape, a) = best(|| {
        let mut sum = 0.0;
        for blob in &blobs {
            if let Ok(Shape::LineString(line)) = Geometry::parse(blob).and_then(|g| g.shape()) {
                sum += line.map(|c| c.x + c.y).sum::<f64>();
            }
        }
        sum
    });
    let (geojson, b) = best(|| {
        let mut sum = 0.0;
        let mut text = String::new();
        for blob in &blobs {
            text.clear();
            if Geometry::parse(blob).and_then(|g| g.write_geojson(&mut text)).is_err() {
                continue;
            }
            let json: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            for c in json.get("coordinates").and_then(serde_json::Value::as_array).into_iter().flatten() {
                let value = |i: usize| c.get(i).and_then(serde_json::Value::as_f64).unwrap_or_default();
                sum += value(0) + value(1);
            }
        }
        sum
    });
    assert!((a - b).abs() <= a.abs() * 1e-9, "both read the same coordinates");
    println!("{{\"shape_ms\": {shape:.1}, \"geojson_and_parse_ms\": {geojson:.1}}}");
    Ok(())
}
