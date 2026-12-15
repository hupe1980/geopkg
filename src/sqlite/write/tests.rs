//! The B-tree writer against the format's rules: every page used once (a tree, an overflow chain, the
//! freelist, the lock-byte page), keys ascending and unique, leaves at one depth, no non-root page without
//! cells, every index entry matching its row. SQLite's own `PRAGMA integrity_check` runs on written files in
//! oracle/write.py.
#![allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss)]

use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::cmp::Ordering;

use super::key;
use crate::sqlite::Database;
use crate::sqlite::btree::be32;
use crate::value::OwnedValue;

fn open() -> Database {
    Database::from_bytes(std::fs::read("tests/data/btree.db").unwrap()).unwrap()
}

/// A small deterministic generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Checks every rule above; returns the rowids of `table` in order.
fn verify(db: &Database) -> Vec<i64> {
    assert_eq!(db.integrity_check(), Vec::new(), "integrity_check");
    let mut used = BTreeSet::new();
    let mut claim = |n: u32, what: &str| assert!(used.insert(n), "page {n} used twice ({what})");
    claim(1, "schema");
    walk(db, 1, true, &mut claim, &mut Vec::new(), None);
    let mut first_rowids = Vec::new();
    for table in db.tables().iter().filter(|t| t.root >= 1) {
        let mut keys = Vec::new();
        walk(db, table.root, true, &mut claim, &mut keys, None);
        let rowids: Vec<i64> = keys.iter().map(|k| k.0).collect();
        assert!(rowids.windows(2).all(|w| w[0] < w[1]), "rowids out of order in {}", table.name);
        if table.name == "t" {
            first_rowids = rowids.clone();
        }
        for index in db.indexes.iter().filter(|i| i.table == table.name) {
            let mut entries = Vec::new();
            walk(db, index.root, false, &mut claim, &mut entries, Some(&index.parts));
            assert_eq!(
                entries.len(),
                rowids.len(),
                "index {} has {} entries for {} rows",
                index.name,
                entries.len(),
                rowids.len()
            );
            for w in entries.windows(2) {
                assert_eq!(
                    key::compare(&w[0].1, &w[1].1, &index.parts).unwrap(),
                    Ordering::Less,
                    "index {} out of order",
                    index.name
                );
            }
            // Each entry is the row's values.
            let keys = db.index_keys(&table.name).unwrap();
            let k = keys.iter().find(|k| k.name == index.name).unwrap();
            let mut expected: Vec<Vec<u8>> = rowids
                .iter()
                .map(|&r| {
                    db.index_record(k, r, &db.read_values(table, r).unwrap().unwrap(), table.rowid_alias)
                })
                .collect();
            expected.sort_by(|a, b| key::compare(a, b, &index.parts).unwrap());
            let got: Vec<Vec<u8>> = entries.into_iter().map(|e| e.1).collect();
            assert_eq!(got, expected, "index {} does not match its rows", index.name);
        }
    }
    // The freelist.
    let page1 = db.page(1).unwrap();
    let mut trunk = be32(&page1, 32).unwrap();
    let mut free = 0;
    while trunk != 0 {
        claim(trunk, "freelist trunk");
        free += 1;
        let t = db.page(trunk).unwrap();
        let leaves = be32(&t, 4).unwrap() as usize;
        assert!(leaves <= db.usable() / 4 - 8);
        for i in 0..leaves {
            let leaf = be32(&t, 8 + 4 * i).unwrap();
            claim(leaf, "freelist leaf");
            assert!(db.page(leaf).unwrap().iter().all(|&b| b == 0), "free page {leaf} is not zeroed");
            free += 1;
        }
        trunk = be32(&t, 0).unwrap();
    }
    assert_eq!(be32(&page1, 36).unwrap(), free, "free page count");
    let lock = db.lock_byte_page();
    for n in 1..=db.page_count() {
        assert!(used.contains(&n) || n == lock, "page {n} is used by nothing");
    }
    first_rowids
}

/// Walks a tree: (rowid, index payload) of every entry in order. Checks depths, cells and overflow.
fn walk(
    db: &Database,
    root: u32,
    table: bool,
    claim: &mut impl FnMut(u32, &str),
    out: &mut Vec<(i64, Vec<u8>)>,
    parts: Option<&[crate::sqlite::schema::KeyPart]>,
) {
    let mut depth = None;
    descend(db, root, table, claim, out, 0, &mut depth, true, parts);
}

#[allow(clippy::too_many_arguments)]
fn descend(
    db: &Database,
    n: u32,
    table: bool,
    claim: &mut impl FnMut(u32, &str),
    out: &mut Vec<(i64, Vec<u8>)>,
    level: usize,
    depth: &mut Option<usize>,
    root: bool,
    parts: Option<&[crate::sqlite::schema::KeyPart]>,
) {
    if n != 1 {
        claim(n, "tree");
    }
    let node = db.read_node(n).unwrap();
    assert!(root || node.len() > 0, "page {n} has no cells");
    let entry = |db: &Database, cell: &[u8], leaf: bool| -> (i64, Vec<u8>) {
        if table {
            let (_, a) = crate::varint::read(cell, 0).unwrap();
            let (r, _) = crate::varint::read(cell, a).unwrap();
            (r as i64, Vec::new())
        } else {
            let c = if leaf { cell } else { &cell[4..] };
            (0, db.cell_payload(c, false).unwrap())
        }
    };
    if node.leaf() {
        match depth {
            Some(d) => assert_eq!(*d, level, "leaves at different depths"),
            None => *depth = Some(level),
        }
        for i in 0..node.len() {
            let cell = node.cell(i);
            for page in db.overflow(cell, table).unwrap() {
                claim(page, "overflow");
            }
            out.push(entry(db, cell, true));
        }
        return;
    }
    for i in 0..=node.len() {
        let before = out.len();
        descend(db, node.child(i), table, claim, out, level + 1, depth, false, parts);
        if i < node.len() {
            let cell = node.cell(i);
            if table {
                let (k, _) = crate::varint::read(cell, 4).unwrap();
                assert!(out[before..].iter().all(|e| e.0 <= k as i64), "a child holds a rowid above its key");
            } else {
                for page in db.overflow(&cell[4..], false).unwrap() {
                    claim(page, "overflow");
                }
                out.push(entry(db, cell, false));
            }
        }
        let _ = parts;
    }
}

fn row(rng: &mut Rng, id: i64) -> Vec<OwnedValue> {
    let big = if rng.below(10) == 0 {
        OwnedValue::Blob(alloc::vec![id as u8; 600 + rng.below(3000) as usize])
    } else {
        OwnedValue::Null
    };
    let w = match rng.below(4) {
        0 => OwnedValue::Null,
        1 => OwnedValue::Text(alloc::format!("W{}", rng.below(50)).into_bytes()),
        _ => OwnedValue::Text(alloc::format!("w{}", rng.below(50)).into_bytes()),
    };
    let v = if rng.below(20) == 0 {
        OwnedValue::Text(alloc::vec![b'x'; 300 + rng.below(400) as usize])
    } else {
        OwnedValue::Text(alloc::format!("value {}", rng.below(1000)).into_bytes())
    };
    alloc::vec![OwnedValue::Integer(id), v, OwnedValue::Integer(id * 7), w, big]
}

fn put(db: &mut Database, id: i64, values: &[OwnedValue]) {
    let table = db.table("t").unwrap().clone();
    let keys = db.index_keys("t").unwrap();
    let old = db.read_values(&table, id).unwrap();
    db.check_unique(&keys, &[id], values, table.rowid_alias).unwrap();
    db.put_row(table.root, &keys, table.rowid_alias, id, values, old.as_deref()).unwrap();
}

fn delete(db: &mut Database, id: i64) -> bool {
    let table = db.table("t").unwrap().clone();
    let keys = db.index_keys("t").unwrap();
    let Some(old) = db.read_values(&table, id).unwrap() else { return false };
    db.remove_row(table.root, &keys, table.rowid_alias, id, &old).unwrap();
    true
}

#[test]
fn appends_fill_pages_and_read_back() {
    let mut db = open();
    let mut rng = Rng(1);
    let mut rows = Vec::new();
    for id in 1..=3000 {
        let r = row(&mut rng, id);
        put(&mut db, id, &r);
        rows.push(r);
    }
    assert_eq!(verify(&db), (1..=3000).collect::<Vec<_>>());
    let table = db.table("t").unwrap();
    for (i, r) in db.rows(table).unwrap().enumerate() {
        let r = r.unwrap();
        for (c, v) in rows[i].iter().enumerate() {
            assert_eq!(r.get(c).unwrap(), v.as_value(), "row {} column {c}", i + 1);
        }
    }
    // Rising rowids fill leaves: the table's leaves are mostly full.
    let leaves = db.page_count();
    assert!(leaves < 2600, "{leaves} pages for 3000 rows");
    // The image reads back as the same database.
    db.seal().unwrap();
    let again = Database::from_bytes(db.image().unwrap()).unwrap();
    assert_eq!(again.page_count(), db.page_count());
    assert_eq!(verify(&again).len(), 3000);
}

#[test]
fn random_inserts_updates_and_deletes_keep_every_rule() {
    let mut db = open();
    let mut rng = Rng(42);
    let mut live = BTreeSet::new();
    for step in 0..4000 {
        let id = rng.below(1500) as i64 + 1;
        match rng.below(3) {
            0 | 1 => {
                let r = row(&mut rng, id);
                put(&mut db, id, &r);
                live.insert(id);
            }
            _ => assert_eq!(delete(&mut db, id), live.remove(&id)),
        }
        if step % 500 == 0 {
            assert_eq!(verify(&db), live.iter().copied().collect::<Vec<_>>());
        }
    }
    assert_eq!(verify(&db), live.iter().copied().collect::<Vec<_>>());
    // Deleting everything leaves empty trees and every page on the freelist.
    for id in live.clone() {
        assert!(delete(&mut db, id));
    }
    assert_eq!(verify(&db), Vec::<i64>::new());
    let pages = db.page_count();
    // Freed pages are reused before the file grows.
    for id in 1..=500 {
        let r = row(&mut rng, id);
        put(&mut db, id, &r);
    }
    verify(&db);
    assert_eq!(db.page_count(), pages, "the file grew although pages were free");
}

#[test]
fn unique_indexes_refuse_a_duplicate_and_ignore_nulls() {
    let mut db = open();
    let mut rng = Rng(3);
    for id in 1..=400 {
        let r = row(&mut rng, id);
        put(&mut db, id, &r);
    }
    let table = db.table("t").unwrap().clone();
    let keys = db.index_keys("t").unwrap();
    let mut dup = row(&mut rng, 1000);
    dup[2] = OwnedValue::Integer(7 * 200);
    let err = db.check_unique(&keys, &[1000], &dup, table.rowid_alias).unwrap_err();
    assert_eq!(err.kind(), &crate::ErrorKind::UniqueViolation);
    assert_eq!(err.object(), Some("t_n"));
    // The row itself does not conflict with its own entry.
    db.check_unique(&keys, &[200], &dup, table.rowid_alias).unwrap();
    dup[2] = OwnedValue::Null;
    db.check_unique(&keys, &[1000], &dup, table.rowid_alias).unwrap();
    put(&mut db, 1000, &dup);
    let mut other = dup.clone();
    other[0] = OwnedValue::Integer(1001);
    put(&mut db, 1001, &other);
    verify(&db);
}

#[test]
fn index_entries_on_interior_pages_are_deleted() {
    // Long index values make interior index pages hold entries that get deleted.
    let mut db = open();
    let mut rng = Rng(9);
    for id in 1..=600 {
        let mut r = row(&mut rng, id);
        r[1] = OwnedValue::Text(alloc::format!("{:0>80}", rng.below(100_000)).into_bytes());
        put(&mut db, id, &r);
    }
    verify(&db);
    let mut ids: Vec<i64> = (1..=600).collect();
    // Delete in a scrambled order.
    for i in (1..ids.len()).rev() {
        ids.swap(i, rng.below(i as u64 + 1) as usize);
    }
    for (k, id) in ids.iter().enumerate() {
        assert!(delete(&mut db, *id));
        if k % 100 == 0 {
            verify(&db);
        }
    }
    assert_eq!(verify(&db), Vec::<i64>::new());
}

#[test]
fn a_probe_finds_rows_after_writes() {
    let mut db = open();
    let mut rng = Rng(5);
    for id in (1..=900).rev() {
        let r = row(&mut rng, id * 3);
        put(&mut db, id * 3, &r);
    }
    let root = db.table("t").unwrap().root;
    assert_eq!(db.max_rowid(root).unwrap(), Some(2700));
    assert_eq!(verify(&db).len(), 900);
    let empty = open();
    assert_eq!(empty.max_rowid(empty.table("t").unwrap().root).unwrap(), None);
}

#[test]
fn a_bulk_load_builds_full_leaves_under_interior_levels() {
    use crate::value::Value;
    let mut db = open();
    let root = db.table("seq").unwrap().root;
    let format4 = db.header().schema_format >= 4;
    let text: Vec<Vec<u8>> = (0..40_000).map(|i| alloc::format!("v{i}").into_bytes()).collect();
    let cells: Vec<(i64, Vec<u8>)> = (1..=40_000_i64)
        .zip(&text)
        .map(|(id, t)| {
            let record = super::store::record([Value::Null, Value::Text(t)], format4);
            (id, db.make_cell(Some(id), &record).unwrap())
        })
        .collect();
    // Out of order, or into a table that already has rows: refused, nothing written.
    let mut shuffled = cells.clone();
    shuffled.swap(0, 1);
    let before = db.page_count();
    assert!(!db.bulk_load(root, &shuffled).unwrap());
    assert_eq!(db.page_count(), before);
    assert!(db.bulk_load(root, &cells).unwrap());
    assert!(!db.bulk_load(root, &cells).unwrap());
    // Two levels above the leaves for 40,000 rows, and the leaves are packed.
    let mut depth = 0;
    let mut page = root;
    loop {
        let node = db.read_node(page).unwrap();
        if node.leaf() {
            break;
        }
        assert!(node.len() >= 1, "an interior page with one child");
        page = node.child(node.len());
        depth += 1;
    }
    assert!(depth >= 2, "depth {depth}");
    let pages = db.page_count() - before;
    let bytes: usize = cells.iter().map(|c| c.1.len() + 2).sum();
    let fewest = bytes.div_ceil(db.usable() - 8) as u32;
    assert!(pages <= fewest + fewest / 20, "{pages} pages where {fewest} leaves hold the cells");
    assert_eq!(verify(&db).len(), 0);
    let table = db.table("seq").unwrap();
    for (i, r) in db.rows(table).unwrap().enumerate() {
        let r = r.unwrap();
        assert_eq!(r.rowid(), i as i64 + 1);
        assert_eq!(r.get(1).unwrap(), Value::Text(&text[i]));
    }
    db.seal().unwrap();
    let again = Database::from_bytes(db.image().unwrap()).unwrap();
    assert_eq!(again.rows(again.table("seq").unwrap()).unwrap().count(), 40_000);
}
