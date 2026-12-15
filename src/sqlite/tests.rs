//! Reader tests on a GDAL-written file (tests/data/points.gpkg), with the WAL and rollback journal built here
//! from the SQLite file format document (fileformat2.html §3, §4.1).

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::{Database, schema};
use crate::error::ErrorKind;
use crate::value::Value;

const FILE: &[u8] = include_bytes!("../../tests/data/points.gpkg");
const PAGE: usize = 4096;
const NOTE: &[u8] = b"check the bridge";

fn note(db: &Database) -> String {
    let table = db.table("notes").unwrap();
    let row = db.row(table, 1).unwrap().unwrap();
    let Value::Text(t) = row.get_by_name("note").unwrap() else { panic!("not text") };
    String::from_utf8(t.to_vec()).unwrap()
}

/// The page holding the note, and the same page with the note's text changed to `to`.
fn note_page(to: &[u8]) -> (u32, Vec<u8>) {
    let at = FILE.windows(NOTE.len()).position(|w| w == NOTE).unwrap();
    let number = at / PAGE;
    let mut page = FILE[number * PAGE..(number + 1) * PAGE].to_vec();
    page[at % PAGE..at % PAGE + to.len()].copy_from_slice(to);
    (u32::try_from(number + 1).unwrap(), page)
}

/// §4.1: two 32-bit sums over 8-byte chunks, words in the byte order the magic number names.
fn wal_sum(big: bool, mut s: (u32, u32), data: &[u8]) -> (u32, u32) {
    for c in data.chunks_exact(8) {
        let w = |b: &[u8]| {
            let b: [u8; 4] = b.try_into().unwrap();
            if big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) }
        };
        s.0 = s.0.wrapping_add(w(&c[..4])).wrapping_add(s.1);
        s.1 = s.1.wrapping_add(w(&c[4..])).wrapping_add(s.0);
    }
    s
}

/// A WAL (§4.1) with one frame per `(page, data, commit)`; a commit frame records the database size.
fn wal(frames: &[(u32, &[u8], bool)], salt: u32, big: bool) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(if big { 0x377f_0683_u32 } else { 0x377f_0682 }).to_be_bytes());
    out.extend_from_slice(&3_007_000_u32.to_be_bytes());
    out.extend_from_slice(&u32::try_from(PAGE).unwrap().to_be_bytes());
    out.extend_from_slice(&0_u32.to_be_bytes());
    out.extend_from_slice(&salt.to_be_bytes());
    out.extend_from_slice(&salt.wrapping_mul(7).to_be_bytes());
    let mut sum = wal_sum(big, (0, 0), &out);
    out.extend_from_slice(&sum.0.to_be_bytes());
    out.extend_from_slice(&sum.1.to_be_bytes());
    let pages = u32::try_from(FILE.len() / PAGE).unwrap();
    for (page, data, commit) in frames {
        let mut header = Vec::new();
        header.extend_from_slice(&page.to_be_bytes());
        header.extend_from_slice(&(if *commit { pages } else { 0 }).to_be_bytes());
        header.extend_from_slice(&out[16..24]);
        sum = wal_sum(big, sum, &header[..8]);
        sum = wal_sum(big, sum, data);
        header.extend_from_slice(&sum.0.to_be_bytes());
        header.extend_from_slice(&sum.1.to_be_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(data);
    }
    out
}

/// A WAL-mode copy of the file: bytes 18 and 19 are 2 (§1.3).
fn wal_mode() -> Arc<[u8]> {
    let mut db = FILE.to_vec();
    db[18] = 2;
    db[19] = 2;
    db.into()
}

#[test]
fn committed_wal_frames_overlay_the_file() {
    let (number, page) = note_page(b"check the brIDGE");
    for big in [false, true] {
        let db = Database::from_parts(wal_mode(), Some(wal(&[(number, &page, true)], 1, big).into()), None)
            .unwrap();
        assert!(db.has_overlay());
        assert_eq!(note(&db), "check the brIDGE");
    }
    // Without a WAL, or with a WAL whose only frame is uncommitted, the file is what counts.
    let db = Database::from_parts(wal_mode(), None, None).unwrap();
    assert_eq!(note(&db), "check the bridge");
    let db = Database::from_parts(wal_mode(), Some(wal(&[(number, &page, false)], 1, false).into()), None)
        .unwrap();
    assert_eq!(note(&db), "check the bridge");
}

#[test]
fn the_last_commit_wins_and_a_torn_tail_is_ignored() {
    let (number, first) = note_page(b"first commit....");
    let (_, second) = note_page(b"second commit...");
    let (_, torn) = note_page(b"torn............");
    let mut bytes = wal(&[(number, &first, true), (number, &second, true), (number, &torn, false)], 9, false);
    let db = Database::from_parts(wal_mode(), Some(bytes.clone().into()), None).unwrap();
    assert_eq!(note(&db), "second commit...");
    // A bad checksum in the second frame ends the log there: only the first commit counts.
    let second_frame = 32 + (24 + PAGE) + 24 + 100;
    bytes[second_frame] ^= 1;
    let db = Database::from_parts(wal_mode(), Some(bytes.into()), None).unwrap();
    assert_eq!(note(&db), "first commit....");
}

#[test]
fn a_wal_on_a_rollback_mode_file_is_ignored() {
    let (number, page) = note_page(b"check the brIDGE");
    let db = Database::from_parts(FILE.into(), Some(wal(&[(number, &page, true)], 1, false).into()), None)
        .unwrap();
    assert_eq!(note(&db), "check the bridge");
}

/// A hot rollback journal (§3) holding the original of each page in `pages`.
fn journal(pages: &[(u32, &[u8])], nonce: u32) -> Vec<u8> {
    let sector = 512;
    let mut out = Vec::new();
    out.extend_from_slice(&[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]);
    out.extend_from_slice(&u32::try_from(pages.len()).unwrap().to_be_bytes());
    out.extend_from_slice(&nonce.to_be_bytes());
    out.extend_from_slice(&u32::try_from(FILE.len() / PAGE).unwrap().to_be_bytes());
    out.extend_from_slice(&u32::try_from(sector).unwrap().to_be_bytes());
    out.extend_from_slice(&u32::try_from(PAGE).unwrap().to_be_bytes());
    out.resize(sector, 0);
    for (number, data) in pages {
        out.extend_from_slice(&number.to_be_bytes());
        out.extend_from_slice(data);
        // The nonce plus every 200th byte, from byte N-200 down.
        let mut sum = nonce;
        let mut i = PAGE - 200;
        loop {
            sum = sum.wrapping_add(u32::from(data[i]));
            if i < 200 {
                break;
            }
            i -= 200;
        }
        out.extend_from_slice(&sum.to_be_bytes());
    }
    out
}

#[test]
fn a_hot_journal_rolls_back_an_interrupted_write() {
    let (number, changed) = note_page(b"half written....");
    let at = (number as usize - 1) * PAGE;
    let mut db = FILE.to_vec();
    db[at..at + PAGE].copy_from_slice(&changed);
    let original = &FILE[at..at + PAGE];

    let rolled_back =
        Database::from_parts(db.clone().into(), None, Some(journal(&[(number, original)], 77).into()))
            .unwrap();
    assert!(rolled_back.has_overlay());
    assert_eq!(note(&rolled_back), "check the bridge");
    let as_is = Database::from_parts(db.clone().into(), None, None).unwrap();
    assert_eq!(note(&as_is), "half written....");

    // A record whose checksum fails is not applied.
    let mut bad = journal(&[(number, original)], 77);
    let last = bad.len() - 1;
    bad[last] ^= 1;
    let db = Database::from_parts(db.into(), None, Some(bad.into())).unwrap();
    assert_eq!(note(&db), "half written....");
}

#[test]
fn header_errors_say_what_is_wrong() {
    let kind = |bytes: Vec<u8>| Database::from_bytes(bytes).unwrap_err().kind().clone();
    assert_eq!(kind(b"not a database".to_vec()), ErrorKind::NotADatabase);
    assert_eq!(kind(Vec::new()), ErrorKind::NotADatabase);
    let mut db = FILE.to_vec();
    db[16..18].copy_from_slice(&3000_u16.to_be_bytes());
    assert_eq!(kind(db), ErrorKind::UnsupportedPageSize(3000));
    let mut db = FILE.to_vec();
    db[56..60].copy_from_slice(&2_u32.to_be_bytes());
    assert_eq!(kind(db), ErrorKind::UnsupportedEncoding(2));
    // Truncated in the middle of the schema: an error, not a panic.
    assert!(Database::from_bytes(FILE[..PAGE / 2].to_vec()).is_err());
}

#[test]
fn a_cycle_in_the_tree_is_an_error() {
    let db = Database::from_bytes(FILE).unwrap();
    let table = db.table("points").unwrap();
    let root = table.root as usize;
    let at = (root - 1) * PAGE;
    assert_eq!(FILE[at], 5, "the points table needs an interior root page for this test");
    // Point the right-most child back at the root.
    let mut bytes = FILE.to_vec();
    bytes[at + 8..at + 12].copy_from_slice(&table.root.to_be_bytes());
    let db = Database::from_bytes(bytes).unwrap();
    let table = db.table("points").unwrap();
    let rows: Vec<_> = db.rows(table).unwrap().collect();
    assert!(rows.last().unwrap().is_err());
    assert!(db.count(table).is_err());
}

#[test]
fn a_child_past_the_end_is_an_error() {
    let db = Database::from_bytes(FILE).unwrap();
    let root = db.table("points").unwrap().root as usize;
    let mut bytes = FILE.to_vec();
    let at = (root - 1) * PAGE;
    bytes[at + 8..at + 12].copy_from_slice(&100_000_u32.to_be_bytes());
    let db = Database::from_bytes(bytes).unwrap();
    let table = db.table("points").unwrap();
    let error = db.rows(table).unwrap().find_map(Result::err).unwrap();
    assert_eq!(error.kind(), &ErrorKind::PageOutOfRange(100_000));
    assert!(db.row(table, 1002).is_err());
}

/// A 512-byte-page database holding `CREATE TABLE t(v)` with one row: the cell `cell` on page 2 and
/// `overflow` as pages 3.. (header §1.3, table leaf pages §1.6, the schema table §2.1).
fn tiny(cell: &[u8], overflow: &[Vec<u8>]) -> Vec<u8> {
    const SIZE: usize = 512;
    let leaf = |page: &mut [u8], at: usize, cell: &[u8]| {
        let start = SIZE - cell.len();
        page[start..].copy_from_slice(cell);
        let start = u16::try_from(start).unwrap().to_be_bytes();
        page[at] = 0x0d;
        page[at + 3..at + 5].copy_from_slice(&1_u16.to_be_bytes());
        page[at + 5..at + 7].copy_from_slice(&start);
        page[at + 8..at + 10].copy_from_slice(&start);
    };
    let sql = b"CREATE TABLE t(v)";
    let mut record = alloc::vec![6, 23, 15, 15, 1, u8::try_from(13 + 2 * sql.len()).unwrap()];
    record.extend_from_slice(b"tablett\x02");
    record.extend_from_slice(sql);
    let mut schema = Vec::new();
    crate::varint::write(&mut schema, record.len() as u64);
    crate::varint::write(&mut schema, 1);
    schema.extend_from_slice(&record);

    let pages = u32::try_from(2 + overflow.len()).unwrap();
    let mut file = alloc::vec![0_u8; SIZE * 2];
    file[..16].copy_from_slice(b"SQLite format 3\0");
    file[16..18].copy_from_slice(&512_u16.to_be_bytes());
    file[18..24].copy_from_slice(&[1, 1, 0, 64, 32, 32]);
    file[24..28].copy_from_slice(&1_u32.to_be_bytes());
    file[28..32].copy_from_slice(&pages.to_be_bytes());
    file[44..48].copy_from_slice(&4_u32.to_be_bytes());
    file[56..60].copy_from_slice(&1_u32.to_be_bytes());
    file[92..96].copy_from_slice(&1_u32.to_be_bytes());
    leaf(&mut file[..SIZE], 100, &schema);
    leaf(&mut file[SIZE..], 0, cell);
    for page in overflow {
        let mut page = page.clone();
        page.resize(SIZE, 0);
        file.extend_from_slice(&page);
    }
    file
}

/// A row of one 2000-byte text: 39 bytes on the leaf, the rest on four overflow pages that `next` chains (§1.6:
/// U = 512, X = 477, M = 39, K = 479 > X).
fn long_row(next: impl Fn(u32) -> u32) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut payload = alloc::vec![3, 0x9f, 0x2d];
    payload.extend((0..2000_u32).map(|i| b'a' + u8::try_from(i % 26).unwrap()));
    let mut cell = Vec::new();
    crate::varint::write(&mut cell, payload.len() as u64);
    crate::varint::write(&mut cell, 1);
    cell.extend_from_slice(&payload[..39]);
    cell.extend_from_slice(&3_u32.to_be_bytes());
    let pages = payload[39..]
        .chunks(508)
        .zip(3..)
        .map(|(chunk, number)| [&next(number).to_be_bytes()[..], chunk].concat())
        .collect();
    (cell, pages)
}

fn read_t(file: Vec<u8>) -> crate::Result<Vec<u8>> {
    let db = Database::from_bytes(file)?;
    let table = db.table("t")?;
    let row = db.rows(table)?.next().unwrap()?;
    let Value::Text(t) = row.get(0)? else { panic!("not text") };
    Ok(t.to_vec())
}

#[test]
fn an_overflow_chain_is_read_and_its_cycles_are_errors() {
    let (cell, pages) = long_row(|n| if n == 6 { 0 } else { n + 1 });
    let want: Vec<u8> = (0..2000_u32).map(|i| b'a' + u8::try_from(i % 26).unwrap()).collect();
    assert_eq!(read_t(tiny(&cell, &pages)).unwrap(), want);
    // The last page points back to the first, or a page to itself.
    for next in [|n| if n == 6 { 3 } else { n + 1 }, |n| n] as [fn(u32) -> u32; 2] {
        let (cell, pages) = long_row(next);
        assert!(read_t(tiny(&cell, &pages)).is_err());
    }
}

#[test]
fn a_huge_declared_payload_is_an_error_without_allocating_it() {
    let mut cell = Vec::new();
    crate::varint::write(&mut cell, 1 << 40);
    crate::varint::write(&mut cell, 1);
    cell.extend_from_slice(&[2, 0x0f]);
    cell.extend_from_slice(&[0; 37]);
    cell.extend_from_slice(&3_u32.to_be_bytes());
    let error = read_t(tiny(&cell, &[alloc::vec![0; 512]])).unwrap_err();
    assert_eq!(error.page(), Some(2));
}

#[test]
fn rows_match_a_lookup() {
    let db = Database::from_bytes(FILE).unwrap();
    let table = db.table("points").unwrap();
    assert_eq!(db.count(table).unwrap(), 1002);
    let mut lookup = db.lookup(table).unwrap();
    for row in db.rows(table).unwrap() {
        let row = row.unwrap();
        let found = lookup.get(row.rowid()).unwrap().unwrap();
        assert_eq!(found.rowid(), row.rowid());
        assert_eq!(found.get(1).unwrap(), row.get(1).unwrap());
    }
}

#[test]
fn the_schema_reader_survives_deep_nesting() {
    let deep = alloc::format!(
        "CREATE TABLE t(a INTEGER CHECK({}1{}), b TEXT)",
        "(".repeat(100_000),
        ")".repeat(100_000)
    );
    let parsed = schema::parse(&deep).unwrap();
    assert_eq!(parsed.columns.len(), 2);
    let open = alloc::format!("CREATE TABLE t(a CHECK({}", "(".repeat(100_000));
    let _ = schema::parse(&open);
}

#[cfg(feature = "std")]
#[test]
fn the_schema_reader_is_linear_in_a_10_mb_column_list() {
    let columns: Vec<String> = (0..1_000_000).map(|i| alloc::format!("c{i:07} INT")).collect();
    let sql = alloc::format!("CREATE TABLE t({})", columns.join(","));
    assert!(sql.len() > 10_000_000);
    let start = std::time::Instant::now();
    let parsed = schema::parse(&sql).unwrap();
    assert_eq!(parsed.columns.len(), 1_000_000);
    // One second optimised; an unoptimised build gets ten, still far below what quadratic work would take.
    let limit = std::time::Duration::from_secs(if cfg!(debug_assertions) { 10 } else { 1 });
    assert!(start.elapsed() < limit, "{:?}", start.elapsed());
}

#[test]
fn the_schema_reader_follows_sqlite_rules() {
    let p = schema::parse("CREATE TABLE \"a\"\"b\" ([x y] INTEGER PRIMARY KEY, `z` REAL DEFAULT -1.5, w)")
        .unwrap();
    let names: Vec<_> = p.columns.iter().map(|c| c.name().into()).collect::<Vec<String>>();
    assert_eq!(names, ["x y", "z", "w"]);
    assert_eq!(p.rowid_alias, Some(0));
    let p = schema::parse("CREATE TABLE t(id INTEGER PRIMARY KEY DESC, v)").unwrap();
    assert_eq!(p.rowid_alias, None);
    let p = schema::parse("CREATE TABLE t(id INTEGER, v, PRIMARY KEY(id))").unwrap();
    assert_eq!(p.rowid_alias, Some(0));
    let p = schema::parse("CREATE TABLE t(a, b, PRIMARY KEY(a, b)) WITHOUT ROWID").unwrap();
    assert!(p.without_rowid);
    let p = schema::parse("CREATE VIRTUAL TABLE r USING rtree(id, minx, maxx, miny, maxy)").unwrap();
    assert_eq!(p.virtual_module.as_deref(), Some("rtree"));
}

/// Damaged schema text as SQLite reads it: each case is one SQLite refuses or reads differently (found by
/// oracle/check.py).
#[test]
fn damaged_schema_text_is_read_as_sqlite_reads_it() {
    // A non-ASCII character joins a word: the type is "INTEGER\u{fffd}PRIMARY KEY", and no key is declared.
    let p = schema::parse("CREATE TABLE t(rowid INTEGER\u{fffd}PRIMARY KEY, nodeno)").unwrap();
    assert_eq!(p.rowid_alias, None);
    // A word that is not a keyword ends no type: the type runs into FOREIGN, which no type may hold.
    assert!(
        schema::parse(
            "CREATE TABLE t(a INTEGER, b INTEGER CONSTRAIN\u{fffd} fk FOREIGN KEY (a) REFERENCES u(x))"
        )
        .is_none()
    );
    // A character outside SQL's tokens, a number in a type, words after a type's size.
    for sql in [
        "CREATE TABLE t(a\u{5})",
        "CREATE TABLE t(a INTEGER 5)",
        "CREATE TABLE t(a VARCHAR(5) TEXT)",
        "CREATE VIRTUAL TABLE r USI\u{fffd}G rtree(id, minx, maxx)",
        "CREATE VIRTUAL TABLE r USING rtree(id, minx, maxx",
        "CREATE VIRTUAL TABLE r USING rtree(id, minx, maxx) x",
    ] {
        assert!(schema::parse(sql).is_none(), "{sql}");
    }
    // Unicode white space is a word character to SQLite, not a separator.
    let p = schema::parse("CREATE TABLE t(a\u{a0}b)").unwrap();
    assert_eq!(p.columns.first().map(schema::Column::name), Some("a\u{a0}b"));
}

#[cfg(feature = "std")]
#[test]
fn a_wal_reset_under_an_open_reader_is_reported() {
    let dir = std::env::temp_dir().join(alloc::format!("geopkg-wal-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("live.gpkg");
    let (number, page) = note_page(b"check the brIDGE");
    std::fs::write(&path, &*wal_mode()).unwrap();
    std::fs::write(dir.join("live.gpkg-wal"), wal(&[(number, &page, true)], 1, false)).unwrap();
    let db = Database::open(&path).unwrap();
    assert_eq!(note(&db), "check the brIDGE");
    // A writer checkpoints and restarts the log: new salts, other frames.
    let (_, other) = note_page(b"another writer..");
    std::fs::write(dir.join("live.gpkg-wal"), wal(&[(number, &other, true)], 2, false)).unwrap();
    let table = db.table("notes").unwrap();
    let error = db.row(table, 1).unwrap_err();
    assert_eq!(error.kind(), &ErrorKind::Changed);
    drop(db);
    assert_eq!(note(&Database::open(&path).unwrap()), "another writer..");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn every_fixture_passes_the_integrity_check() {
    for entry in std::fs::read_dir("tests/data").unwrap() {
        let path = entry.unwrap().path();
        let Ok(db) = Database::open(&path) else { continue };
        assert_eq!(db.integrity_check(), Vec::new(), "{}", path.display());
        assert_eq!(db.foreign_key_check(), Vec::new(), "{}", path.display());
    }
}

#[test]
fn foreign_keys_and_module_arguments_are_recognised() {
    let p = schema::parse(
        "CREATE TABLE c (a INTEGER REFERENCES p, b TEXT, CONSTRAINT f FOREIGN KEY (b, a) REFERENCES q (x, y) ON DELETE CASCADE)",
    )
    .unwrap();
    assert_eq!(p.foreign_keys.len(), 2);
    assert_eq!((p.foreign_keys[0].columns.clone(), p.foreign_keys[0].parent.as_str()), (alloc::vec![0], "p"));
    assert_eq!(p.foreign_keys[0].parent_columns, Vec::<String>::new());
    assert_eq!(p.foreign_keys[1].columns, [1, 0]);
    assert_eq!(p.foreign_keys[1].parent_columns, ["x", "y"]);
    let v =
        schema::parse("CREATE VIRTUAL TABLE \"rtree_t_g\" USING rtree(id, minx, maxx, miny, maxy)").unwrap();
    assert_eq!(v.virtual_args, ["id", "minx", "maxx", "miny", "maxy"]);
}

#[test]
fn a_header_claiming_more_pages_than_the_file_holds_is_one_problem() {
    let mut bytes = std::fs::read("tests/data/points.gpkg").unwrap();
    // The in-header size counts when the version-valid-for number equals the change counter (§1.3.7).
    let counter: [u8; 4] = bytes[24..28].try_into().unwrap();
    bytes[92..96].copy_from_slice(&counter);
    bytes[28..32].copy_from_slice(&0x3000_0000u32.to_be_bytes());
    let db = Database::from_bytes(bytes).unwrap();
    let problems = db.integrity_check();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(
        problems[0].kind(),
        &ErrorKind::InvalidPage("the header counts more pages than the file holds")
    );
}

#[test]
fn a_damaged_type_passes_on_an_automatic_index_and_is_refused_on_an_entry_with_sql() {
    // SQLite knows an automatic index (NULL SQL) by its name and passes the file; it refuses an entry with SQL
    // whose type is none of the four as a malformed schema. The entry is still read as what its SQL creates.
    let damage = |kind: &str, name: &str| {
        let key = alloc::format!("{kind}{name}");
        let mut bytes = FILE.to_vec();
        let at = bytes.windows(key.len()).position(|w| w == key.as_bytes()).unwrap();
        bytes[at] = 0xd0;
        Database::from_bytes(bytes).unwrap()
    };
    let db = damage("index", "sqlite_autoindex_gpkg_ogr_contents_1");
    assert_eq!(db.integrity_check(), Vec::new());
    assert!(db.indexes.iter().any(|i| i.name == "sqlite_autoindex_gpkg_ogr_contents_1"));
    let db = damage("table", "points");
    let found = db.integrity_check();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(
        found[0].kind(),
        &ErrorKind::InvalidSchema("an entry's type is not table, index, view or trigger")
    );
    assert!(db.table("points").is_ok());
}

#[test]
fn a_trigger_entry_may_differ_from_its_statement_in_name_but_a_table_may_not() {
    // SQLite names a trigger by its CREATE statement and passes such a file; it refuses the same for a table.
    // An entry's type and name stand side by side in its record; the name's first byte is changed.
    for (kind, name, problems) in
        [("trigger", "rtree_points_geom_update3", 0), ("table", "gpkg_extensions", 1)]
    {
        let key = alloc::format!("{kind}{name}");
        let mut bytes = FILE.to_vec();
        let at = bytes.windows(key.len()).position(|w| w == key.as_bytes()).unwrap();
        bytes[at + kind.len()] = b'x';
        let db = Database::from_bytes(bytes).unwrap();
        let found = db.integrity_check();
        let misnamed = found
            .iter()
            .filter(|e| e.kind() == &ErrorKind::InvalidSchema("the CREATE statement gives another name"))
            .count();
        assert_eq!(misnamed, problems, "{found:?}");
    }
}

#[test]
fn a_trigger_is_named_and_placed_by_its_statement() {
    // SQLite takes a trigger's name and table from its CREATE TRIGGER statement and passes a file whose entry
    // says otherwise.
    for at_name in [true, false] {
        let key = "triggerrtree_points_geom_update3points";
        let mut bytes = FILE.to_vec();
        let at = bytes.windows(key.len()).position(|w| w == key.as_bytes()).unwrap();
        let skip = if at_name { "trigger".len() } else { "triggerrtree_points_geom_update3".len() };
        bytes[at + skip] = b'x';
        let db = Database::from_bytes(bytes).unwrap();
        assert_eq!(db.integrity_check(), Vec::new());
        let t = db.triggers.iter().find(|t| t.name == "rtree_points_geom_update3").unwrap();
        assert_eq!(t.table, "points");
    }
    assert_eq!(
        schema::trigger_table(
            "CREATE TRIGGER \"t\" AFTER UPDATE OF a, b ON main.\"x y\" BEGIN SELECT 1; END"
        ),
        Some("x y".into())
    );
}
