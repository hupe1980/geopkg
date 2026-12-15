//! Any text as a `CREATE TABLE` statement: the recogniser returns, in time linear in the input, and never
//! recurses on nesting.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let sql = String::from_utf8_lossy(data);
    geopkg::fuzzing::schema(&sql);
    geopkg::fuzzing::schema(&format!("CREATE TABLE t({sql})"));
});
