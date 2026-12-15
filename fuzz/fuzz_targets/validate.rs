//! A GeoPackage GDAL wrote, damaged at fuzzer-chosen bytes, and the raw input, validated: every validation
//! returns a report, never a panic, a hang or a runaway allocation.
#![no_main]

use geopkg::sqlite::Database;
use libfuzzer_sys::fuzz_target;

const FILE: &[u8] = include_bytes!("../../tests/data/points.gpkg");

fuzz_target!(|data: &[u8]| {
    // Five bytes a patch: a big-endian offset into the file and the byte to put there.
    let mut patched = FILE.to_vec();
    for p in data.chunks_exact(5) {
        let at = u32::from_be_bytes([p[0], p[1], p[2], p[3]]) as usize % patched.len();
        patched[at] = p[4];
    }
    if let Ok(db) = Database::from_bytes(patched) {
        let _ = geopkg::validate(&db).to_string();
    }
    if let Ok(db) = Database::from_bytes(data.to_vec()) {
        let _ = geopkg::validate(&db).to_string();
    }
});
