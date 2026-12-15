//! Any bytes: parsing either fails with an error or yields a changeset every operation accepts without
//! panicking.
#![no_main]

use geopkg::{Changeset, Schema, concat, rebase};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(cs) = Changeset::parse(data) else { return };
    for change in cs.changes() {
        let _ = change.pk();
        for v in change.old().iter().chain(change.new().iter()) {
            let _ = v;
        }
    }
    let _ = cs.to_json();
    let _ = cs.to_geojson(&Schema::new());
    if let Ok(inverted) = cs.invert() {
        let back = Changeset::parse(&inverted).expect("geopkg parses what it writes");
        assert_eq!(back.len(), cs.len());
    }
    if let Ok(both) = concat(&[cs, cs]) {
        Changeset::parse(&both).expect("geopkg parses what it writes");
    }
    if let Ok(r) = rebase(&cs, &cs) {
        let _ = r.conflicts_json();
        if let Ok(out) = r.finish() {
            Changeset::parse(&out).expect("geopkg parses what it writes");
        }
    }
});
