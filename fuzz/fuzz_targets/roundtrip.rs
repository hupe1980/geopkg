//! Whatever parses, writes back to bytes that parse to the same changes, and writing those again is stable.
#![no_main]

use geopkg::{Builder, Changeset, Kind};
use libfuzzer_sys::fuzz_target;

fn write(cs: &Changeset<'_>) -> Vec<u8> {
    let mut b = if cs.kind() == Kind::Patchset { Builder::patchset() } else { Builder::changeset() };
    for t in cs.tables() {
        b.table_like(&t);
        for c in t.changes() {
            b.push(&c).expect("same kind");
        }
    }
    b.finish()
}

fuzz_target!(|data: &[u8]| {
    let Ok(cs) = Changeset::parse(data) else { return };
    let once = write(&cs);
    let again = Changeset::parse(&once).expect("geopkg parses what it writes");
    assert_eq!(again.len(), cs.len());
    for (a, b) in cs.changes().zip(again.changes()) {
        assert_eq!(a.op(), b.op());
        assert!(a.old().iter().eq(b.old().iter()));
        assert!(a.new().iter().eq(b.new().iter()));
    }
    assert_eq!(write(&again), once);
});
