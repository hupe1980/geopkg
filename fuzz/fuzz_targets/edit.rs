//! Edits of a GeoPackage GDAL wrote, driven by the input: inserts, updates and deletes with fuzzer-chosen
//! values, or the raw input applied as a changeset. Every write is done or an error, never a panic; what is
//! committed reopens, and its changeset is what a diff of the two files gives.
#![no_main]

use geopkg::{GeoPackage, Geometry, Value, diff};
use libfuzzer_sys::fuzz_target;

const FILE: &[u8] = include_bytes!("../../tests/data/points.gpkg");
const TABLES: [&str; 3] = ["points", "roads", "notes"];

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn byte(&mut self) -> Option<u8> {
        let (&b, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(b)
    }

    fn bytes(&mut self, n: usize) -> &'a [u8] {
        let (a, b) = self.0.split_at(n.min(self.0.len()));
        self.0 = b;
        a
    }

    fn int(&mut self) -> i64 {
        let mut b = [0; 8];
        b.copy_from_slice(&{
            let mut v = self.bytes(8).to_vec();
            v.resize(8, 0);
            v
        });
        i64::from_le_bytes(b)
    }
}

/// A value of each storage class, a point geometry, or a small rowid.
fn value(input: &mut Input<'_>, owned: &mut Vec<Vec<u8>>) -> Option<usize> {
    let kind = input.byte()?;
    let bytes = match kind % 7 {
        0 => return None,
        1 => input.int().to_le_bytes().to_vec(),
        2 => f64::from_bits(input.int() as u64).to_le_bytes().to_vec(),
        3 | 4 => {
            let n = input.byte().unwrap_or(0) as usize;
            input.bytes(n).to_vec()
        }
        5 => {
            let (x, y) = (f64::from_bits(input.int() as u64), f64::from_bits(input.int() as u64));
            Geometry::point(4326, [x, y])
        }
        _ => i64::from(input.byte().unwrap_or(0) % 40).to_le_bytes().to_vec(),
    };
    owned.push([&[kind % 7], bytes.as_slice()].concat());
    Some(owned.len() - 1)
}

fn as_value(v: &[u8]) -> Value<'_> {
    let (&kind, rest) = v.split_first().unwrap_or((&0, &[]));
    let int = || i64::from_le_bytes(rest.try_into().unwrap_or([0; 8]));
    match kind {
        1 | 6 => Value::Integer(int()),
        2 => Value::Real(f64::from_bits(int() as u64)),
        3 => Value::Text(rest),
        _ => Value::Blob(rest),
    }
}

fuzz_target!(|data: &[u8]| {
    let mut gpkg = GeoPackage::from_bytes(FILE.to_vec()).expect("the fixture opens");
    let base = gpkg.clone();
    let mut edit = gpkg.edit().expect("the fixture is writable");
    let mut input = Input(data);
    if input.byte().is_some_and(|b| b == 0) {
        if edit.apply(input.0).is_err() {
            return;
        }
    } else {
        while let Some(op) = input.byte() {
            let table = TABLES[usize::from(op / 3) % TABLES.len()];
            let columns: Vec<String> = edit.database().table(table).expect("a fixture table").columns().iter().map(|c| c.name().to_string()).collect();
            let id = i64::from(input.byte().unwrap_or(0) % 40);
            let mut owned = Vec::new();
            let mut named = Vec::new();
            for _ in 0..input.byte().unwrap_or(0) % 4 {
                let column = columns[usize::from(input.byte().unwrap_or(0)) % columns.len()].clone();
                named.push((column, value(&mut input, &mut owned)));
            }
            let values: Vec<(&str, Value<'_>)> =
                named.iter().map(|(c, v)| (c.as_str(), v.map_or(Value::Null, |i| as_value(&owned[i])))).collect();
            let _ = match op % 3 {
                0 => edit.insert(table, &values).map(drop),
                1 => edit.update(table, id, &values),
                _ => edit.delete(table, id).map(drop),
            };
        }
    }
    let changeset = edit.commit().expect("a commit in memory succeeds");
    let bytes = gpkg.to_bytes().expect("the written file is whole");
    let reopened = GeoPackage::from_bytes(bytes).expect("the written file opens");
    assert_eq!(diff(base.database(), reopened.database()).expect("both files are read"), changeset);
});
