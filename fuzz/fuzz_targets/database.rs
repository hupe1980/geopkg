//! A GeoPackage GDAL wrote, damaged at fuzzer-chosen bytes, and the raw input as a database and as a WAL:
//! every read is an error or a value, never a panic, a hang or a runaway allocation.
#![no_main]

use geopkg::sqlite::Database;
use geopkg::{Envelope, GeoPackage, diff};
use libfuzzer_sys::fuzz_target;

const FILE: &[u8] = include_bytes!("../../tests/data/points.gpkg");

fn read_all(db: Database, diff_too: bool) {
    for table in db.tables() {
        if let Ok(rows) = db.rows(table) {
            for row in rows.take(300) {
                let Ok(row) = row else { break };
                for i in 0..row.len() {
                    let _ = row.get(i);
                }
            }
        }
        let _ = db.count(table);
        let _ = db.row(table, 7);
    }
    if diff_too {
        let _ = diff(&db, &db);
    }
    let Ok(gpkg) = GeoPackage::from_database(db) else { return };
    for layer in gpkg.layers() {
        let Ok(layer) = layer else { continue };
        if let Ok(features) = layer.features() {
            for feature in features.take(300) {
                let Ok(f) = feature else { break };
                let _ = f.write_geojson(&mut String::new());
                let _ = f.envelope();
            }
        }
        if let Ok(features) = layer.features_in(Envelope::new(8.0, 48.0, 12.0, 52.0)) {
            let _ = features.take(300).count();
        }
        if let Ok(features) = layer.features() {
            let _ = features.to_arrow(100).take(4).count();
        }
    }
}

fuzz_target!(|data: &[u8]| {
    // Five bytes a patch: a big-endian offset into the file and the byte to put there.
    let mut patched = FILE.to_vec();
    for p in data.chunks_exact(5) {
        let at = u32::from_be_bytes([p[0], p[1], p[2], p[3]]) as usize % patched.len();
        patched[at] = p[4];
    }
    if let Some(&cut) = data.first() {
        if cut == 0xff && data.len() > 2 {
            patched.truncate(usize::from(u16::from_be_bytes([data[1], data[2]])) * 64);
        }
    }
    if let Ok(db) = Database::from_bytes(patched) {
        read_all(db, false);
    }
    if let Ok(db) = Database::from_bytes(data.to_vec()) {
        read_all(db, true);
    }
    let mut wal_mode = FILE.to_vec();
    wal_mode[18] = 2;
    wal_mode[19] = 2;
    if let Ok(db) = Database::from_parts(wal_mode.into(), Some(data.to_vec().into()), Some(data.to_vec().into())) {
        read_all(db, false);
    }
});
