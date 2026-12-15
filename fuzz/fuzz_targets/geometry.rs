//! Any bytes as a GeoPackage geometry: an error or a GeoJSON geometry, never a panic or a stack overflow.
#![no_main]

use geopkg::Geometry;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Also try the bytes as a body behind a minimal header.
    let mut framed = b"GP\x00\x01\x00\x00\x00\x00".to_vec();
    framed.extend_from_slice(data);
    for blob in [data, &framed] {
        if let Ok(g) = Geometry::parse(blob) {
            let _ = (g.srs_id(), g.envelope(), g.is_empty());
            let mut out = String::new();
            if g.write_geojson(&mut out).is_err() {
                assert!(out.is_empty(), "nothing is written on error");
            }
        }
    }
});
