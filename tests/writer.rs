//! Editing GeoPackages: rows, the spatial index, feature counts, extents, the returned changeset, files with
//! their lock and journal, and applying changesets. SQLite, GDAL and geodiff check written files in
//! oracle/write.py.
#![allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_precision_loss)]

use std::collections::BTreeSet;
use std::path::PathBuf;

use geopkg::{Changeset, Envelope, ErrorKind, GeoPackage, Geometry, Value, diff};

fn fixture() -> Vec<u8> {
    std::fs::read("tests/data/points.gpkg").unwrap()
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

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// A fresh directory for one test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("geopkg-writer-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn feature_count(gpkg: &GeoPackage, layer: &str) -> i64 {
    let db = gpkg.database();
    let t = db.table("gpkg_ogr_contents").unwrap();
    db.rows(t)
        .unwrap()
        .map(Result::unwrap)
        .find(|r| r.get(0).unwrap().as_str() == Some(layer))
        .and_then(|r| r.get(1).unwrap().as_i64())
        .unwrap()
}

/// The R-tree's entries, read from its `_rowid` table, against the features with a non-empty geometry.
fn check_spatial_index(gpkg: &GeoPackage, layer: &str) {
    let db = gpkg.database();
    let t = db.table(&format!("rtree_{layer}_geom_rowid")).unwrap();
    let entries: BTreeSet<i64> = db.rows(t).unwrap().map(|r| r.unwrap().rowid()).collect();
    let features: BTreeSet<i64> = gpkg
        .layer(layer)
        .unwrap()
        .features()
        .unwrap()
        .map(Result::unwrap)
        .filter(|f| f.envelope().unwrap().is_some())
        .map(|f| f.id())
        .collect();
    assert_eq!(entries, features, "the spatial index of {layer} is not its features");
}

/// Features in a box through the R-tree against a scan of every feature.
fn check_boxes(gpkg: &GeoPackage, rng: &mut Rng) {
    let layer = gpkg.layer("points").unwrap();
    for _ in 0..20 {
        let (x, y) = (5.0 + rng.unit() * 11.0, 46.0 + rng.unit() * 10.0);
        let b = Envelope::new(x, y, x + rng.unit() * 3.0, y + rng.unit() * 3.0);
        let indexed: Vec<i64> = layer.features_in(b).unwrap().map(|f| f.unwrap().id()).collect();
        let scanned: Vec<i64> = layer
            .features()
            .unwrap()
            .map(Result::unwrap)
            .filter(|f| f.envelope().unwrap().is_some_and(|e| e.intersects(&b)))
            .map(|f| f.id())
            .collect();
        assert_eq!(indexed, scanned);
    }
}

#[test]
fn an_edit_writes_rows_and_returns_their_changeset() {
    let before = GeoPackage::from_bytes(fixture()).unwrap();
    let mut gpkg = before.clone();
    let mut edit = gpkg.edit().unwrap();
    let point = Geometry::point(4326, [20.5, 60.25]);
    let id = edit.insert("points", &[("geom", point.as_slice().into()), ("name", "Linde".into())]).unwrap();
    assert_eq!(id, 1003);
    // The edit reads its own changes.
    let found: Vec<i64> = edit
        .layer("points")
        .unwrap()
        .features_in(Envelope::new(20.0, 60.0, 21.0, 61.0))
        .unwrap()
        .map(|f| f.unwrap().id())
        .collect();
    assert_eq!(found, [1003]);
    edit.update("points", 5, &[("name", "renamed".into()), ("population", "42".into())]).unwrap();
    assert!(edit.delete("points", 7).unwrap());
    assert!(!edit.delete("points", 7).unwrap());
    let changeset = edit.commit().unwrap();

    assert_eq!(changeset, diff(before.database(), gpkg.database()).unwrap());
    let listed = Changeset::parse(&changeset).unwrap();
    assert_eq!(listed.len(), 3);
    let layer = gpkg.layer("points").unwrap();
    let f = layer.feature(5).unwrap().unwrap();
    assert_eq!(f.get("name").unwrap(), Value::Text(b"renamed"));
    // Text "42" in an INTEGER column is stored as the integer 42.
    assert_eq!(f.get("population").unwrap(), Value::Integer(42));
    assert!(layer.feature(7).unwrap().is_none());
    assert_eq!(feature_count(&gpkg, "points"), 1002);
    let extent = layer.extent().unwrap();
    assert_eq!((extent.max_x, extent.max_y), (20.5, 60.25));
    check_spatial_index(&gpkg, "points");

    // The bytes read back as the same GeoPackage.
    let again = GeoPackage::from_bytes(gpkg.to_bytes().unwrap()).unwrap();
    assert_eq!(diff(gpkg.database(), again.database()).unwrap(), b"");
    assert_eq!(again.layer("points").unwrap().extent().unwrap().max_x, 20.5);
}

#[test]
fn sessions_of_random_edits_keep_every_structure() {
    let mut rng = Rng(2026);
    let mut gpkg = GeoPackage::from_bytes(fixture()).unwrap();
    for session in 0..12 {
        let before = gpkg.clone();
        let mut edit = gpkg.edit().unwrap();
        let mut ids: Vec<i64> =
            edit.layer("points").unwrap().features().unwrap().map(|f| f.unwrap().id()).collect();
        for _ in 0..(20 + rng.below(200)) {
            let geom = match rng.below(10) {
                0 => None,
                1 => Some(Geometry::point(4326, [f64::NAN, f64::NAN])),
                _ => Some(Geometry::point(4326, [6.0 + rng.unit() * 9.0, 47.0 + rng.unit() * 8.0])),
            };
            let pick = |rng: &mut Rng, ids: &Vec<i64>| ids[rng.below(ids.len() as u64) as usize];
            match rng.below(6) {
                0 | 1 => {
                    let name = format!("n{}", rng.below(1000));
                    let id = edit
                        .insert("points", &[("geom", geom.as_deref().into()), ("name", name.as_str().into())])
                        .unwrap();
                    ids.push(id);
                }
                2 => {
                    let id = pick(&mut rng, &ids);
                    edit.update("points", id, &[("geom", geom.as_deref().into())]).unwrap();
                }
                3 => {
                    let id = pick(&mut rng, &ids);
                    edit.update("points", id, &[("score", rng.unit().into())]).unwrap();
                }
                4 => {
                    // A new feature id: the row moves.
                    let id = pick(&mut rng, &ids);
                    let to = 5000 + rng.below(100_000) as i64;
                    if !ids.contains(&to) {
                        edit.update("points", id, &[("fid", to.into())]).unwrap();
                        ids.retain(|&i| i != id);
                        ids.push(to);
                    }
                }
                _ => {
                    let id = pick(&mut rng, &ids);
                    assert!(edit.delete("points", id).unwrap());
                    ids.retain(|&i| i != id);
                }
            }
        }
        // Reads through the edit see its changes, the spatial index's too, before the commit writes it.
        check_boxes(&edit, &mut rng);
        let changeset = edit.commit().unwrap();
        assert_eq!(changeset, diff(before.database(), gpkg.database()).unwrap(), "session {session}");
        check_spatial_index(&gpkg, "points");
        check_boxes(&gpkg, &mut rng);
        let layer = gpkg.layer("points").unwrap();
        assert_eq!(feature_count(&gpkg, "points"), layer.count().unwrap() as i64);
        // Applying the changeset to the state before gives the state after.
        let mut replay = before.clone();
        let mut e = replay.edit().unwrap();
        e.apply(&changeset).unwrap();
        let again = e.commit().unwrap();
        assert_eq!(diff(gpkg.database(), replay.database()).unwrap(), b"");
        assert_eq!(Changeset::parse(&again).unwrap().len(), Changeset::parse(&changeset).unwrap().len());
    }
}

#[test]
fn a_dropped_edit_changes_nothing() {
    let mut gpkg = GeoPackage::from_bytes(fixture()).unwrap();
    let before = gpkg.to_bytes().unwrap();
    {
        let mut edit = gpkg.edit().unwrap();
        edit.delete("points", 1).unwrap();
        assert!(edit.layer("points").unwrap().feature(1).unwrap().is_none());
    }
    assert!(gpkg.layer("points").unwrap().feature(1).unwrap().is_some());
    assert_eq!(gpkg.to_bytes().unwrap(), before);
    // An edit without changes commits nothing.
    assert_eq!(gpkg.edit().unwrap().commit().unwrap(), b"");
    assert_eq!(gpkg.to_bytes().unwrap(), before);
}

#[test]
fn a_file_is_edited_in_place_under_a_lock() {
    let dir = scratch("file");
    let path = dir.join("points.gpkg");
    std::fs::write(&path, fixture()).unwrap();
    let mut gpkg = GeoPackage::open(&path).unwrap();
    let mut edit = gpkg.edit().unwrap();
    // A second edit of the same file in this process is refused while the first holds the lock.
    let mut other = GeoPackage::open(&path).unwrap();
    assert_eq!(other.edit().unwrap_err().kind(), &ErrorKind::Busy);
    edit.insert("points", &[("geom", Geometry::point(4326, [1.0, 2.0]).as_slice().into())]).unwrap();
    edit.commit().unwrap();
    assert!(!dir.join("points.gpkg-journal").exists());
    assert_eq!(gpkg.layer("points").unwrap().count().unwrap(), 1003);
    let reopened = GeoPackage::open(&path).unwrap();
    assert_eq!(reopened.layer("points").unwrap().count().unwrap(), 1003);
    // The lock is released: the other handle can edit now, from the committed state.
    let mut e = other.edit().unwrap();
    assert_eq!(e.layer("points").unwrap().count().unwrap(), 1003);
    e.delete("points", 1003).unwrap();
    e.commit().unwrap();
    assert_eq!(GeoPackage::open(&path).unwrap().layer("points").unwrap().count().unwrap(), 1002);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn applying_a_changeset_and_its_inverse_is_the_identity() {
    let base = GeoPackage::from_bytes(fixture()).unwrap();
    let mut changed = base.clone();
    let mut edit = changed.edit().unwrap();
    edit.insert(
        "points",
        &[("geom", Geometry::point(4326, [9.0, 50.0]).as_slice().into()), ("name", "new".into())],
    )
    .unwrap();
    edit.update("points", 3, &[("name", Value::Null)]).unwrap();
    edit.delete("roads", 1).unwrap();
    edit.update("notes", 1, &[("done", 1.into())]).unwrap();
    let changeset = edit.commit().unwrap();

    let mut target = base.clone();
    let mut e = target.edit().unwrap();
    e.apply(&changeset).unwrap();
    e.commit().unwrap();
    assert_eq!(diff(changed.database(), target.database()).unwrap(), b"");

    let inverse = Changeset::parse(&changeset).unwrap().invert().unwrap();
    let mut e = target.edit().unwrap();
    e.apply(&inverse).unwrap();
    e.commit().unwrap();
    assert_eq!(diff(base.database(), target.database()).unwrap(), b"");
    check_spatial_index(&target, "points");
    check_spatial_index(&target, "roads");
}

#[test]
fn a_conflict_names_the_change_and_applies_nothing() {
    let base = GeoPackage::from_bytes(fixture()).unwrap();
    let mut changed = base.clone();
    let mut edit = changed.edit().unwrap();
    edit.update("points", 3, &[("name", "first".into())]).unwrap();
    edit.update("points", 4, &[("name", "second".into())]).unwrap();
    let changeset = edit.commit().unwrap();

    // The target changed row 4 meanwhile: the second change's old value no longer matches.
    let mut target = base.clone();
    let mut e = target.edit().unwrap();
    e.update("points", 4, &[("name", "theirs".into())]).unwrap();
    let err = e.apply(&changeset).unwrap_err();
    assert_eq!(err.kind(), &ErrorKind::ApplyConflict("a value of the row to update differs"));
    assert_eq!(err.change(), Some(1));
    assert_eq!(err.table(), Some("points"));
    // Nothing of the changeset was applied; the edit's own change stays.
    let layer = e.layer("points").unwrap();
    assert_ne!(layer.feature(3).unwrap().unwrap().get("name").unwrap(), Value::Text(b"first"));
    assert_eq!(layer.feature(4).unwrap().unwrap().get("name").unwrap(), Value::Text(b"theirs"));
    e.commit().unwrap();

    // Every conflict is named: here the changeset's second change on row 4, then nothing else.
    assert_eq!(err.conflicts().len(), 1);

    // Two conflicts: both are listed, and still nothing is applied.
    let mut other = base.clone();
    let mut e2 = other.edit().unwrap();
    e2.update("points", 3, &[("name", "x".into())]).unwrap();
    e2.update("points", 4, &[("name", "y".into())]).unwrap();
    let err = e2.apply(&changeset).unwrap_err();
    let rows: Vec<_> = err.conflicts().iter().map(|c| (c.change(), c.row(), c.column().is_some())).collect();
    assert_eq!(rows, [(Some(0), Some(3), true), (Some(1), Some(4), true)]);
    assert!(err.to_string().ends_with("(and 1 more conflict)"), "{err}");

    // Inserting a row whose key exists is a conflict too.
    let mut e = target.edit().unwrap();
    let mut b = geopkg::Builder::changeset();
    let t = base.database().table("notes").unwrap();
    b.table("notes", t.columns().len(), &[0]).unwrap();
    b.insert(&[Value::Integer(1), Value::Text(b"x"), Value::Integer(0)]).unwrap();
    let err = e.apply(&b.finish()).unwrap_err();
    assert_eq!(err.kind(), &ErrorKind::ApplyConflict("the row to insert exists"));
}

#[test]
fn values_follow_sqlite_rules() {
    let mut gpkg = GeoPackage::from_bytes(fixture()).unwrap();
    let mut edit = gpkg.edit().unwrap();
    // Unknown columns, tables and a rowid that is not an integer are errors that change nothing.
    let err = edit.insert("points", &[("nope", 1.into())]).unwrap_err();
    assert_eq!(err.kind(), &ErrorKind::NoSuchColumn);
    assert_eq!(err.object(), Some("nope"));
    assert_eq!(edit.insert("nope", &[]).unwrap_err().kind(), &ErrorKind::NoSuchTable);
    assert_eq!(
        edit.insert("points", &[("fid", "x".into())]).unwrap_err().kind(),
        &ErrorKind::DatatypeMismatch
    );
    assert_eq!(edit.insert("points", &[("fid", 1.into())]).unwrap_err().kind(), &ErrorKind::UniqueViolation);
    assert_eq!(edit.update("points", 99_999, &[]).unwrap_err().kind(), &ErrorKind::NoSuchRow);
    // A geometry that is not a GeoPackage geometry is refused in a layer with a spatial index.
    assert!(edit.insert("points", &[("geom", Value::Blob(b"nope"))]).is_err());
    // The spatial index and SQLite's tables are geopkg's to keep.
    assert!(matches!(edit.insert("rtree_points_geom", &[]).unwrap_err().kind(), ErrorKind::NotWritable(_)));
    assert!(matches!(
        edit.insert("rtree_points_geom_node", &[]).unwrap_err().kind(),
        ErrorKind::NotWritable(_)
    ));
    assert!(matches!(edit.delete("sqlite_sequence", 1).unwrap_err().kind(), ErrorKind::NotWritable(_)));
    // Text "2.5" in a REAL column is a real; an explicit id is kept.
    let id = edit.insert("points", &[("fid", 70_000.into()), ("score", "2.5".into())]).unwrap();
    assert_eq!(id, 70_000);
    assert_eq!(
        edit.layer("points").unwrap().feature(id).unwrap().unwrap().get("score").unwrap(),
        Value::Real(2.5)
    );
    // The next id follows the largest.
    assert_eq!(edit.insert("points", &[]).unwrap(), 70_001);
    edit.commit().unwrap();
}

#[test]
fn deleted_values_leave_no_trace_in_the_file() {
    let mut gpkg = GeoPackage::from_bytes(fixture()).unwrap();
    let small = "SECRET-small-7f3a";
    let large = format!("SECRET-large-{}", "q".repeat(20_000));
    let mut edit = gpkg.edit().unwrap();
    let a = edit.insert("points", &[("name", small.into())]).unwrap();
    let b = edit.insert("points", &[("name", large.as_str().into())]).unwrap();
    edit.commit().unwrap();
    let bytes = gpkg.to_bytes().unwrap();
    let contains = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).any(|w| w == needle);
    assert!(contains(&bytes, b"SECRET-small") && contains(&bytes, b"SECRET-large"));
    let mut edit = gpkg.edit().unwrap();
    edit.delete("points", a).unwrap();
    edit.delete("points", b).unwrap();
    edit.commit().unwrap();
    let bytes = gpkg.to_bytes().unwrap();
    assert!(!contains(&bytes, b"SECRET-"), "a deleted value is still in the file");
    assert!(!contains(&bytes, &[b'q'; 64]), "an overflow page of a deleted value is still in the file");
}

#[test]
fn tables_geopkg_cannot_keep_are_refused_and_the_rest_stays_writable() {
    let bytes = std::fs::read("tests/data/constraints.gpkg").unwrap();
    let mut gpkg = GeoPackage::from_bytes(bytes).unwrap();
    let mut edit = gpkg.edit().unwrap();
    let refused = [
        ("checked", "a CHECK constraint, which geopkg cannot evaluate", None),
        ("conflicted", "an ON CONFLICT clause other than ABORT or FAIL", None),
        ("partial", "a partial index (WHERE) is not kept by geopkg", Some("partial_v")),
        ("expr", "an index on an expression is not kept by geopkg", Some("expr_v")),
        ("generated", "generated columns are not read yet", None),
        ("logged", "a trigger geopkg does not carry out", Some("logged_audit")),
        ("norowid", "WITHOUT ROWID tables are not read yet", None),
        ("points_view", "a view holds no rows", None),
    ];
    for (table, why, object) in refused {
        for err in [
            edit.insert(table, &[]).unwrap_err(),
            edit.update(table, 1, &[]).unwrap_err(),
            edit.delete(table, 1).unwrap_err(),
        ] {
            assert_eq!(err.kind(), &ErrorKind::NotWritable(why), "{table}");
            assert_eq!(err.table(), Some(table), "{table}");
            assert_eq!(err.object(), object, "{table}");
        }
    }
    // A default geopkg cannot evaluate is refused only when the column is left out.
    let err = edit.insert("defaulted", &[]).unwrap_err();
    assert_eq!(err.kind(), &ErrorKind::UnsupportedDefault);
    assert_eq!(err.object(), Some("at"));
    edit.insert("defaulted", &[("at", "2026-12-15".into())]).unwrap();
    edit.insert("plain", &[("v", "kept".into())]).unwrap();
    let changeset = edit.commit().unwrap();
    let db = gpkg.database();
    assert_eq!(db.rows(db.table("plain").unwrap()).unwrap().count(), 1);
    // The changeset holds the two inserts and no more. (`diff` refuses this file: it cannot read every table.)
    let parsed = Changeset::parse(&changeset).unwrap();
    assert_eq!(parsed.len(), 2);
    let tables: Vec<_> = parsed.tables().map(|t| t.name().to_string()).collect();
    assert_eq!(tables, ["defaulted", "plain"]);
}

#[test]
fn a_unique_column_refuses_a_duplicate_under_its_collation() {
    let mut gpkg = GeoPackage::from_bytes(std::fs::read("tests/data/constraints.gpkg").unwrap()).unwrap();
    let mut edit = gpkg.edit().unwrap();
    edit.insert("coded", &[("code", "AB".into())]).unwrap();
    // NOCASE: "ab" is the same code.
    let err = edit.insert("coded", &[("code", "ab".into())]).unwrap_err();
    assert_eq!(err.kind(), &ErrorKind::UniqueViolation);
    assert_eq!(err.table(), Some("coded"));
    // NULLs never collide; the refused insert left no trace.
    edit.insert("coded", &[]).unwrap();
    edit.insert("coded", &[]).unwrap();
    edit.update("coded", 1, &[("code", "Ab".into())]).unwrap();
    assert_eq!(
        edit.update("coded", 2, &[("code", "aB".into())]).unwrap_err().kind(),
        &ErrorKind::UniqueViolation
    );
    let changeset = edit.commit().unwrap();
    assert_eq!(Changeset::parse(&changeset).unwrap().len(), 3);
}

#[test]
fn the_same_session_in_memory_and_on_disk_gives_the_same_file() {
    let session = |edit: &mut geopkg::Edit<'_>| {
        let mut rng = Rng(5);
        for i in 0..300 {
            let point = Geometry::point(4326, [rng.unit() * 40.0, rng.unit() * 70.0]);
            match i % 3 {
                0 => drop(
                    edit.insert("points", &[("geom", point.as_slice().into()), ("name", "x".into())])
                        .unwrap(),
                ),
                1 => drop(edit.update(
                    "points",
                    1 + rng.below(1000) as i64,
                    &[("geom", point.as_slice().into())],
                )),
                _ => drop(edit.delete("points", 1 + rng.below(1000) as i64).unwrap()),
            }
        }
    };
    let mut memory = GeoPackage::from_bytes(fixture()).unwrap();
    let mut edit = memory.edit().unwrap();
    session(&mut edit);
    let in_memory = edit.commit().unwrap();

    let dir = scratch("same");
    let path = dir.join("points.gpkg");
    std::fs::write(&path, fixture()).unwrap();
    let mut file = GeoPackage::open(&path).unwrap();
    let mut edit = file.edit().unwrap();
    session(&mut edit);
    let on_disk = edit.commit().unwrap();

    assert_eq!(in_memory, on_disk);
    let written = std::fs::read(&path).unwrap();
    let reread = GeoPackage::from_bytes(written.clone()).unwrap();
    assert_eq!(diff(memory.database(), reread.database()).unwrap(), b"");
    // Only `last_change`, the time of the commit, may differ.
    assert_eq!(memory.to_bytes().unwrap().len(), written.len());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn edits_of_damaged_files_are_errors_not_panics() {
    let original = fixture();
    let page = 4096;
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let edit_all = |bytes: Vec<u8>, rng: &mut Rng| {
        let Ok(mut gpkg) = GeoPackage::from_bytes(bytes) else { return };
        let Ok(mut edit) = gpkg.edit() else { return };
        for _ in 0..8 {
            let id = 1 + rng.below(1002) as i64;
            let point = Geometry::point(4326, [rng.unit() * 40.0, rng.unit() * 70.0]);
            let _ = edit.insert("points", &[("geom", point.as_slice().into()), ("name", "x".into())]);
            let _ = edit.update("points", id, &[("geom", point.as_slice().into())]);
            let _ = edit.delete("points", id + 1);
            let _ = edit.insert("notes", &[("note", "n".into())]);
        }
        if edit.commit().is_ok() {
            let _ = gpkg.to_bytes().map(GeoPackage::from_bytes);
        }
    };
    for start in (0..original.len()).step_by(page) {
        for _ in 0..3 {
            let mut bytes = original.clone();
            let at = start + (rng.below(page as u64) as usize).min(original.len() - start - 1);
            bytes[at] ^= (rng.next() as u8) | 1;
            edit_all(bytes, &mut rng);
        }
        let header = if start == 0 { 100 } else { start };
        for offset in 0..12 {
            let mut bytes = original.clone();
            bytes[header + offset] = 0xff;
            edit_all(bytes, &mut rng);
        }
    }
}
