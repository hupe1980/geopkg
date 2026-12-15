//! Reading, writing and inverting, against bytes observed from `sqlite3` 3.54 and geodiff 2.3.2.

#![allow(clippy::cast_possible_truncation)]

use alloc::vec::Vec;

use super::*;
use crate::ErrorKind;

pub(crate) fn hex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

/// geodiff: insert fid 4, delete fid 3, update fid 1 name 'a' → 'a-ours' in `pts(fid, geom, name, value, cnt, data)`.
pub(crate) const GEODIFF: &str = "5406010000000000707473001200010000000000000004043d47500003e61000000000000000001040000000000000104000000000000010400000000000001040010100000000000000000010400000000000001040030164024010000000000000010000000000000004050900010000000000000003043d47500003e61000000000000000000840000000000000084000000000000008400000000000000840010100000000000000000008400000000000000840030163050100000000000000030517000100000000000000010003016100000000000306612d6f757273000000";

/// sqlite3: `t(a TEXT, b INTEGER, c REAL, d BLOB, PRIMARY KEY(b, a))`, insert, delete, update, insert.
const SQLITE: &str = concat!(
    "5404020100007400120003017a01ffffffffffffffff027fe1ccf385ebc8a0048148",
    "0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
    "0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
    "0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
    "0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
    "09000301790100000000000000020200000000000000000401001700030178010000000000000001023ff800000000000000",
    "00000240040000000000000012000303626967017fffffffffffffff0505"
);

/// The same edits as a patchset.
const SQLITE_PATCH: &str = concat!(
    "5004020100007400120003017a01ffffffffffffffff027fe1ccf385ebc8a0048148",
    "0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
    "0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
    "0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
    "0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
    "0900030179010000000000000002170003017801000000000000000102400400000000000000",
    "12000303626967017fffffffffffffff0505"
);

/// geodiff: an update of fid 1, and geodiff's inverse of it.
const UPDATE: &str = "540601000000000070747300170001000000000000000100030161000000000003016f000000";
const UPDATE_INVERTED: &str = "54060100000000007074730017000100000000000000010003016f0000000000030161000000";

fn round_trip(bytes: &[u8]) -> Vec<u8> {
    let cs = Changeset::parse(bytes).unwrap();
    let mut b = match cs.kind() {
        Kind::Changeset => Builder::changeset(),
        Kind::Patchset => Builder::patchset(),
    };
    for t in cs.tables() {
        b.table_like(&t);
        for c in t.changes() {
            b.push(&c).unwrap();
        }
    }
    b.finish()
}

#[test]
fn reads_geodiff() {
    let bytes = hex(GEODIFF);
    let cs = Changeset::parse(&bytes).unwrap();
    assert_eq!(cs.kind(), Kind::Changeset);
    assert_eq!(cs.len(), 3);
    let t = cs.tables().next().unwrap();
    assert_eq!((t.name(), t.columns(), t.primary_key()), ("pts", 6, alloc::vec![0]));
    let ops: Vec<Op> = cs.changes().map(|c| c.op()).collect();
    assert_eq!(ops, [Op::Insert, Op::Delete, Op::Update]);
    let [ins, del, upd]: [Change<'_>; 3] = cs.changes().collect::<Vec<_>>().try_into().unwrap();
    assert_eq!(ins.pk(), [Value::Integer(4)]);
    assert_eq!(ins.new().get(2), Some(Value::Text(b"d")));
    assert_eq!(ins.new().get(3), Some(Value::Real(4.0)));
    assert_eq!(ins.new().get(5), Some(Value::Null));
    assert!(ins.old().is_unset());
    assert_eq!(del.old().get(3), Some(Value::Null));
    assert_eq!(del.new().iter().collect::<Vec<_>>(), [None; 6]);
    assert_eq!(ins.old().iter().collect::<Vec<_>>(), [None; 6]);
    assert_eq!(del.old().iter().flatten().count(), 6);
    assert_eq!(upd.pk(), [Value::Integer(1)]);
    assert_eq!(upd.old().get(2), Some(Value::Text(b"a")));
    assert_eq!(upd.new().get(2), Some(Value::Text(b"a-ours")));
    assert_eq!(upd.new().get(0), None);
    assert_eq!(upd.old().get(1), None);
    assert_eq!(upd.index(), 2);
}

#[test]
fn reads_composite_keys_and_patchsets() {
    let bytes = hex(SQLITE);
    let cs = Changeset::parse(&bytes).unwrap();
    let t = cs.tables().next().unwrap();
    assert_eq!(t.primary_key(), [1, 0]);
    let changes: Vec<_> = cs.changes().collect();
    assert_eq!(changes.len(), 4);
    assert_eq!(changes[0].pk(), [Value::Integer(-1), Value::Text(b"z")]);
    assert_eq!(changes[0].new().get(3).and_then(|v| v.as_bytes()).map(<[u8]>::len), Some(200));
    assert_eq!(changes[3].new().get(1), Some(Value::Integer(i64::MAX)));

    let bytes = hex(SQLITE_PATCH);
    let ps = Changeset::parse(&bytes).unwrap();
    assert_eq!(ps.kind(), Kind::Patchset);
    let changes: Vec<_> = ps.changes().collect();
    let del = changes[1];
    assert_eq!(del.op(), Op::Delete);
    assert_eq!(
        del.old().iter().collect::<Vec<_>>(),
        [Some(Value::Text(b"y")), Some(Value::Integer(2)), None, None]
    );
    let upd = changes[2];
    assert_eq!(
        upd.old().iter().collect::<Vec<_>>(),
        [Some(Value::Text(b"x")), Some(Value::Integer(1)), None, None]
    );
    assert_eq!(upd.new().iter().collect::<Vec<_>>(), [None, None, Some(Value::Real(2.5)), None]);
    assert_eq!(upd.pk(), [Value::Integer(1), Value::Text(b"x")]);
}

#[test]
fn writes_back_identical_bytes() {
    for fixture in [GEODIFF, SQLITE, SQLITE_PATCH, UPDATE, UPDATE_INVERTED] {
        let bytes = hex(fixture);
        assert_eq!(round_trip(&bytes), bytes);
    }
}

#[test]
fn builder_writes_what_sqlite_writes() {
    let mut b = Builder::changeset();
    b.table("t", 4, &[1, 0]).unwrap();
    b.insert(&["big".into(), i64::MAX.into(), Value::Null, Value::Null]).unwrap();
    let ours = b.finish();
    let theirs = hex("540402010000740012000303626967017fffffffffffffff0505");
    assert_eq!(ours, theirs);
}

#[test]
fn builder_patchset_from_changeset() {
    let bytes = hex(SQLITE);
    let cs = Changeset::parse(&bytes).unwrap();
    let mut b = Builder::patchset();
    for c in cs.changes() {
        b.push(&c).unwrap();
    }
    assert_eq!(b.finish(), hex(SQLITE_PATCH));
}

#[test]
fn builder_refuses_inconsistent_changes() {
    let mut b = Builder::changeset();
    assert_eq!(b.insert(&[1.into()]).unwrap_err().kind(), &ErrorKind::NoTable);
    b.table("t", 3, &[0]).unwrap();
    let e = b.insert(&[1.into(), 2.into()]).unwrap_err();
    assert_eq!(e.kind(), &ErrorKind::WrongValueCount { expected: 3, found: 2 });
    assert_eq!(e.table(), Some("t"));
    assert_eq!(
        b.update(&[None, Some(1.into()), None], &[None, Some(2.into()), None]).unwrap_err().column(),
        Some(0)
    );
    assert_eq!(
        b.update(&[Some(1.into()), None, None], &[None, None, None]).unwrap_err().kind(),
        &ErrorKind::InvalidUpdate
    );
    assert_eq!(
        b.update(&[Some(1.into()), Some(1.into()), None], &[None, None, None]).unwrap_err().kind(),
        &ErrorKind::UndefinedValue
    );
    assert_eq!(
        b.update(&[Some(1.into()), None, None], &[Some(2.into()), Some(3.into()), None]).unwrap_err().kind(),
        &ErrorKind::InvalidUpdate
    );
    assert!(Builder::changeset().table("", 1, &[0]).is_err());
    assert!(Builder::changeset().table("a\0b", 1, &[0]).is_err());
    assert!(Builder::changeset().table("t", 0, &[0]).is_err());
    assert!(Builder::changeset().table("t", 2, &[]).is_err());
    assert!(Builder::changeset().table("t", 2, &[2]).is_err());
    assert!(Builder::changeset().table("t", 2, &[1, 1]).is_err());
    let bytes = hex(SQLITE_PATCH);
    let ps = Changeset::parse(&bytes).unwrap();
    let c = ps.changes().next().unwrap();
    assert_eq!(Builder::changeset().push(&c).unwrap_err().kind(), &ErrorKind::Patchset);
}

#[test]
fn inverts_as_geodiff() {
    let bytes = hex(UPDATE);
    let inverted = Changeset::parse(&bytes).unwrap().invert().unwrap();
    assert_eq!(inverted, hex(UPDATE_INVERTED));
    for fixture in [GEODIFF, SQLITE] {
        let bytes = hex(fixture);
        let once = Changeset::parse(&bytes).unwrap().invert().unwrap();
        let twice = Changeset::parse(&once).unwrap().invert().unwrap();
        assert_eq!(twice, bytes);
    }
    let bytes = hex(SQLITE_PATCH);
    assert_eq!(Changeset::parse(&bytes).unwrap().invert().unwrap_err().kind(), &ErrorKind::Patchset);
}

#[test]
fn empty_input_is_an_empty_changeset() {
    let cs = Changeset::parse(&[]).unwrap();
    assert!(cs.is_empty());
    assert_eq!(cs.kind(), Kind::Changeset);
    assert_eq!(cs.to_json(), "{\"geodiff\":[]}");
}

#[test]
fn malformations_name_their_place() {
    let cases: &[(&str, ErrorKind, usize)] = &[
        ("58", ErrorKind::InvalidTableMarker(0x58), 0),
        ("54", ErrorKind::UnexpectedEnd, 1),
        ("5400", ErrorKind::InvalidColumnCount(0), 1),
        ("5482800001", ErrorKind::InvalidColumnCount(32768), 1),
        ("540100", ErrorKind::NoPrimaryKey, 2),
        ("54010274", ErrorKind::InvalidPrimaryKeyFlag(2), 2),
        ("54010174", ErrorKind::UnterminatedTableName, 3),
        ("54010100", ErrorKind::InvalidTableName, 3),
        ("5401017400ff", ErrorKind::InvalidOperation(0xff), 5),
        ("540101740012", ErrorKind::UnexpectedEnd, 6),
        ("54010174001202", ErrorKind::InvalidIndirectFlag(2), 6),
        ("5401017400120007", ErrorKind::InvalidValueType(7), 7),
        ("5401017400120000", ErrorKind::UndefinedValue, 7),
        ("5401017400120004", ErrorKind::UnexpectedEnd, 8),
        ("5401017400120004ffffffffffffffffff", ErrorKind::LengthTooLarge(u64::MAX), 8),
        ("54010174001200040501", ErrorKind::LengthTooLarge(5), 8),
        ("5401017400120005", ErrorKind::MixedKinds, 8),
    ];
    for (input, kind, offset) in cases {
        let mut bytes = hex(input);
        if *kind == ErrorKind::MixedKinds {
            bytes.extend_from_slice(&hex("5001017400"));
        }
        let e = Changeset::parse(&bytes).unwrap_err();
        assert_eq!((e.kind(), e.offset()), (kind, Some(*offset)), "{input}");
    }
    let e = Changeset::parse(&hex("5401017400120005" /* insert */)).map(|c| c.len());
    assert_eq!(e, Ok(1));
}

#[test]
fn error_carries_table_change_and_column() {
    let mut bytes = hex(GEODIFF);
    // Corrupt the type byte of column 2 ('c' text) of the delete, the second change.
    let pos = bytes.windows(3).position(|w| w == [0x03, 0x01, b'c']).unwrap();
    bytes[pos] = 0x09;
    let e = Changeset::parse(&bytes).unwrap_err();
    assert_eq!((e.table(), e.change(), e.column(), e.offset()), (Some("pts"), Some(1), Some(2), Some(pos)));
}

#[test]
fn hostile_prefixes_and_mutations_never_panic() {
    for fixture in [GEODIFF, SQLITE, SQLITE_PATCH] {
        let bytes = hex(fixture);
        for end in 0..bytes.len() {
            if let Ok(cs) = Changeset::parse(&bytes[..end]) {
                exercise(&cs);
            }
        }
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..5000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let mut m = bytes.clone();
            let i = (seed as usize) % m.len();
            m[i] = (seed >> 32) as u8;
            if let Ok(cs) = Changeset::parse(&m) {
                exercise(&cs);
            }
        }
    }
}

fn exercise(cs: &Changeset<'_>) {
    let _ = cs.to_json();
    let _ = cs.to_geojson(&Schema::new());
    let _ = cs.invert();
    let _ = round_trip(cs.as_bytes());
    let _ = crate::concat(&[*cs, *cs]);
    if let Ok(r) = crate::rebase(cs, cs) {
        let _ = r.conflicts_json();
        let _ = r.finish();
    }
    for c in cs.changes() {
        let _ = c.pk();
        let _ = c.old().iter().count() + c.new().iter().count();
    }
}

#[test]
fn rebase_without_a_free_key_is_an_error() {
    // Found by fuzzing: both sides insert i64::MAX, so ours needs a key above the largest one.
    let insert =
        |key: i64| Builder::changeset().table("t", 1, &[0]).unwrap().insert(&[key.into()]).unwrap().finish();
    let bytes = insert(i64::MAX);
    let cs = Changeset::parse(&bytes).unwrap();
    let e = crate::rebase(&cs, &cs).err().unwrap();
    assert_eq!(e.kind(), &ErrorKind::NoFreeKey);
    assert_eq!(e.table(), Some("t"));

    let (theirs, ours) = (insert(i64::MAX - 1), insert(i64::MAX - 1));
    let r = crate::rebase(&Changeset::parse(&theirs).unwrap(), &Changeset::parse(&ours).unwrap()).unwrap();
    assert_eq!(r.renumbered().first().map(|n| n.to), Some(i64::MAX));
}

#[test]
fn rebase_follows_each_rule() {
    fn cs(build: impl FnOnce(&mut Builder) -> Result<&mut Builder, Error>) -> Vec<u8> {
        let mut b = Builder::changeset();
        build(b.table("t", 3, &[0]).unwrap()).unwrap();
        b.finish()
    }
    fn rebase<'a>(theirs: &'a [u8], ours: &'a [u8]) -> crate::Rebase<'a> {
        crate::rebase(&Changeset::parse(theirs).unwrap(), &Changeset::parse(ours).unwrap()).unwrap()
    }
    fn ops(bytes: &[u8]) -> Vec<Op> {
        Changeset::parse(bytes).unwrap().changes().map(|c| c.op()).collect()
    }
    let upd = |col: usize, old: &'static str, new: &'static str| {
        cs(move |b| {
            let mut o = [Some(1.into()), None, None];
            let mut n = [None, None, None];
            o[col] = Some(old.into());
            n[col] = Some(new.into());
            b.update(&o, &n)
        })
    };

    // Different fields: both survive, no conflict.
    let (theirs, ours) = (upd(1, "a", "x"), upd(2, "b", "y"));
    let r = rebase(&theirs, &ours);
    assert_eq!(r.conflicts(), []);
    assert_eq!(ops(&r.finish().unwrap()), [Op::Update]);

    // Same field, same value: nothing left.
    let (theirs, ours) = (upd(1, "a", "x"), upd(1, "a", "x"));
    let r = rebase(&theirs, &ours);
    assert_eq!(r.conflicts(), []);
    assert_eq!(ops(&r.finish().unwrap()), []);

    // Same field, different values: a conflict, ours by default.
    let (theirs, ours) = (upd(1, "a", "x"), upd(1, "a", "y"));
    let r = rebase(&theirs, &ours);
    let c = r.conflicts().first().unwrap();
    assert_eq!(
        (c.kind, c.base, c.theirs, c.ours),
        (crate::ConflictKind::Modified, Some("a".into()), Some("x".into()), Some("y".into()))
    );
    let out = r.finish().unwrap();
    let change = Changeset::parse(&out).unwrap().changes().next().unwrap();
    assert_eq!(change.old().get(1), Some("x".into()), "the old value is theirs now");
    assert_eq!(change.new().get(1), Some("y".into()));

    // Integer keys they inserted too: ours move above theirs, in order ({6,7} on {6} gives {7,8}).
    let ins = |keys: &'static [i64]| {
        cs(move |b| {
            for &k in keys {
                b.insert(&[k.into(), "n".into(), Value::Null])?;
            }
            Ok(b)
        })
    };
    let (theirs, ours) = (ins(&[6]), ins(&[6, 7]));
    let r = rebase(&theirs, &ours);
    let moved: Vec<_> = r.renumbered().iter().map(|n| (n.from, n.to)).collect();
    assert_eq!(moved, [(6, 7), (7, 8)]);

    // They deleted, we updated: a Deleted conflict, the row stays deleted by default.
    let del = cs(|b| b.delete(&[1.into(), "a".into(), "b".into()]));
    let ours = upd(1, "a", "y");
    let r = rebase(&del, &ours);
    assert_eq!(r.conflicts().first().map(|c| (c.kind, c.theirs)), Some((crate::ConflictKind::Deleted, None)));
    assert_eq!(ops(&r.finish().unwrap()), []);
    let mut r = rebase(&del, &ours);
    r.resolve_all(crate::Resolution::Ours);
    assert_eq!(ops(&r.finish().unwrap()), [Op::Insert], "resolved as ours, the row comes back");

    // They updated, we deleted: our delete carries their values as old.
    let theirs = upd(1, "a", "x");
    let r = rebase(&theirs, &del);
    assert_eq!(r.conflicts(), []);
    let out = r.finish().unwrap();
    let change = Changeset::parse(&out).unwrap().changes().next().unwrap();
    assert_eq!((change.op(), change.old().get(1)), (Op::Delete, Some("x".into())));

    // Both deleted: nothing left.
    assert_eq!(ops(&rebase(&del, &del).finish().unwrap()), []);
}

#[test]
fn a_too_deep_geometry_lists_as_a_feature_with_an_error() {
    // GeoPackage header: magic, version 0, flags little-endian without envelope, srs 4326 (OGC 12-128 §2.1.3).
    let mut blob = alloc::vec![b'G', b'P', 0, 0b0000_0001, 0xe6, 0x10, 0, 0];
    let collection = |parts: u32| {
        let mut w = alloc::vec![1u8];
        w.extend(7u32.to_le_bytes());
        w.extend(parts.to_le_bytes());
        w
    };
    for _ in 0..10_000 {
        blob.extend(collection(1));
    }
    blob.extend(collection(0));
    let bytes = Builder::changeset()
        .table("pts", 2, &[0])
        .unwrap()
        .insert(&[1.into(), Value::Blob(&blob)])
        .unwrap()
        .finish();
    let schema = Schema::new().table("pts", &["fid", "geom"]);
    let geojson = Changeset::parse(&bytes).unwrap().to_geojson(&schema);
    assert!(geojson.contains("\"geometry\":null"), "{geojson}");
    assert!(geojson.contains("\"_geometry_error\":"), "{geojson}");
}

#[test]
fn rebase_reports_every_change_it_drops_or_overrides() {
    let mut b = Builder::changeset();
    b.table("t", 3, &[0]).unwrap();
    b.delete(&[1.into(), "a".into(), "b".into()]).unwrap();
    b.update(&[Some(2.into()), Some("a".into()), None], &[None, Some("x".into()), None]).unwrap();
    let theirs = b.finish();
    b.table("t", 3, &[0]).unwrap();
    b.update(&[Some(1.into()), Some("a".into()), None], &[None, Some("ours".into()), None]).unwrap();
    b.update(
        &[Some(2.into()), Some("a".into()), Some("b".into())],
        &[None, Some("y".into()), Some("z".into())],
    )
    .unwrap();
    let ours = b.finish();
    let (theirs, ours) = (Changeset::parse(&theirs).unwrap(), Changeset::parse(&ours).unwrap());

    let mut r = crate::rebase(&theirs, &ours).unwrap();
    let kinds: Vec<_> = r.conflicts().iter().map(|c| (c.key.clone(), c.column, c.kind)).collect();
    assert_eq!(
        kinds,
        [
            (alloc::vec![Value::Integer(1)], 1, crate::ConflictKind::Deleted),
            (alloc::vec![Value::Integer(2)], 1, crate::ConflictKind::Modified),
        ]
    );
    // Their side wins both: only our update of the other field is left.
    r.resolve_all(crate::Resolution::Theirs);
    let out = r.finish().unwrap();
    let rebased = Changeset::parse(&out).unwrap();
    assert_eq!(rebased.len(), 1);
    let change = rebased.changes().next().unwrap();
    assert_eq!(change.pk(), [Value::Integer(2)]);
    let new: Vec<_> = change.new().iter().collect();
    assert_eq!(new, [None, None, Some("z".into())]);
}
