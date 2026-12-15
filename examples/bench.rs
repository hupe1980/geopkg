//! Times geopkg's reader on one layer; oracle/bench.py runs it beside GDAL.
//!
//! ```text
//! cargo run --release --example bench -- <gpkg> <layer> <minx> <miny> <maxx> <maxy>
//! ```
//!
//! Prints one JSON object: the best of five runs, in milliseconds, of a full read into an Arrow IPC stream,
//! a full read decoding every geometry's envelope, and the bounding-box query into Arrow, with the counts.

use std::time::Instant;

use geopkg::{Envelope, GeoPackage};

fn best<T>(mut run: impl FnMut() -> T) -> (f64, T) {
    let mut out = None;
    let mut best = f64::MAX;
    for _ in 0..5 {
        let start = Instant::now();
        let value = run();
        best = best.min(start.elapsed().as_secs_f64() * 1000.0);
        out = Some(value);
    }
    (best, out.unwrap_or_else(|| unreachable!()))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [path, layer, b @ ..] = args.as_slice() else {
        return Err("usage: bench <gpkg> <layer> <bbox…>".into());
    };
    let n: Vec<f64> = b.iter().map(|s| s.parse()).collect::<Result<_, _>>()?;
    let [min_x, min_y, max_x, max_y] = n[..] else { return Err("four bbox numbers".into()) };
    let bbox = Envelope::new(min_x, min_y, max_x, max_y);
    let (open, gpkg) = best(|| GeoPackage::open(path));
    let gpkg = gpkg?;
    let layer = gpkg.layer(layer)?;
    let db = gpkg.database();
    let table = layer.table();
    let (rows, row_count) = best(|| db.rows(table).map(Iterator::count));
    let (memory, _) = best(|| -> geopkg::Result<usize> {
        let bytes = std::fs::read(path).map_err(geopkg::Error::from)?;
        let gpkg = GeoPackage::from_bytes(bytes)?;
        let layer = gpkg.layer(layer.name())?;
        Ok(layer.features()?.to_arrow(65_536).to_bytes()?.len())
    });
    let (arrow, bytes) = best(|| layer.features().and_then(|f| f.to_arrow(65_536).to_bytes()));
    let (scan, count) = best(|| -> geopkg::Result<usize> {
        let mut n = 0;
        for f in layer.features()? {
            n += usize::from(f?.envelope()?.is_some());
        }
        Ok(n)
    });
    let (query, found) = best(|| layer.features_in(bbox).and_then(|f| f.to_arrow(65_536).to_bytes()));
    let (query_count, hits) = best(|| layer.features_in(bbox).map(Iterator::count));
    println!(
        "{{\"open_ms\":{open:.3},\"rows_ms\":{rows:.3},\"rows\":{},\"memory_arrow_ms\":{memory:.3},\"arrow_ms\":{arrow:.3},\"arrow_bytes\":{},\"scan_ms\":{scan:.3},\"features\":{},\"bbox_arrow_ms\":{query:.3},\"bbox_bytes\":{},\"bbox_ms\":{query_count:.3},\"bbox_features\":{}}}",
        row_count?,
        bytes?.len(),
        count?,
        found?.len(),
        hits?,
    );
    Ok(())
}
