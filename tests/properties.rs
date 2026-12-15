//! Generated edits on a small row-store model: invert, concat and rebase keep their promises.
//!
//! `apply` is strict like SQLite's apply without conflict handlers: an insert needs a free key, an update and a
//! delete need the old values to match. So every check also proves the old values geopkg writes are right.

#![allow(
    clippy::many_single_char_names,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss
)]

use std::collections::BTreeMap;

use geopkg::{Builder, Changeset, ConflictKind, Op, Resolution, Value, concat, rebase};

const COLUMNS: usize = 4; // id (key), a, b, c
const WORDS: [&str; 6] = ["oak", "elm", "ash", "yew", "fir", "box"];

type Row = Vec<Value<'static>>;
type Db = BTreeMap<i64, Row>;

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
    fn value(&mut self) -> Value<'static> {
        match self.below(4) {
            0 => Value::Null,
            1 => Value::Integer(self.below(5) as i64),
            2 => Value::Real(self.below(3) as f64 / 2.0),
            _ => Value::Text(WORDS[self.below(WORDS.len() as u64) as usize].as_bytes()),
        }
    }
}

/// A value read from a changeset, re-pointed at static data so the model can keep it.
fn own(v: Value<'_>) -> Value<'static> {
    match v {
        Value::Null => Value::Null,
        Value::Integer(i) => Value::Integer(i),
        Value::Real(r) => Value::Real(r),
        Value::Text(t) => {
            Value::Text(WORDS.iter().find(|w| w.as_bytes() == t).expect("known word").as_bytes())
        }
        Value::Blob(_) => unreachable!("the model has no blobs"),
    }
}

fn base(rng: &mut Rng) -> Db {
    (1..=8).map(|id| (id, row(rng, id))).collect()
}

fn row(rng: &mut Rng, id: i64) -> Row {
    let mut r = vec![Value::Integer(id)];
    r.extend((1..COLUMNS).map(|_| rng.value()));
    r
}

/// Random edits: updates of some fields, deletes, and inserts with ids just above the base.
fn edit(rng: &mut Rng, db: &Db) -> Db {
    let mut out = db.clone();
    for id in db.keys() {
        match rng.below(6) {
            0 => {
                out.remove(id);
            }
            1 | 2 => {
                for field in out.get_mut(id).unwrap().iter_mut().skip(1) {
                    if rng.below(2) == 0 {
                        *field = rng.value();
                    }
                }
            }
            _ => {}
        }
    }
    for _ in 0..rng.below(3) {
        let id = 9 + rng.below(3) as i64;
        out.entry(id).or_insert_with(|| row(rng, id));
    }
    out
}

fn diff(a: &Db, b: &Db) -> Vec<u8> {
    let mut builder = Builder::changeset();
    builder.table("t", COLUMNS, &[0]).unwrap();
    for (id, old) in a {
        match b.get(id) {
            None => {
                builder.delete(old).unwrap();
            }
            Some(new) if new != old => {
                let mut o = vec![Some(Value::Integer(*id))];
                let mut n = vec![None];
                for c in 1..COLUMNS {
                    let changed = old[c] != new[c];
                    o.push(changed.then_some(old[c]));
                    n.push(changed.then_some(new[c]));
                }
                builder.update(&o, &n).unwrap();
            }
            Some(_) => {}
        }
    }
    for (id, new) in b {
        if !a.contains_key(id) {
            builder.insert(new).unwrap();
        }
    }
    builder.finish()
}

fn apply(db: &Db, bytes: &[u8]) -> Result<Db, String> {
    let mut db = db.clone();
    for c in Changeset::parse(bytes).map_err(|e| e.to_string())?.changes() {
        let id = c.pk()[0].as_i64().ok_or("integer key")?;
        match c.op() {
            Op::Insert => {
                let r: Row = c.new().iter().map(|v| own(v.unwrap())).collect();
                if db.insert(id, r).is_some() {
                    return Err(format!("insert of existing {id}"));
                }
            }
            Op::Delete => {
                let r: Row = c.old().iter().map(|v| own(v.unwrap())).collect();
                if db.remove(&id) != Some(r) {
                    return Err(format!("delete of {id} with wrong old values"));
                }
            }
            Op::Update => {
                let r = db.get_mut(&id).ok_or(format!("update of missing {id}"))?;
                for (col, (o, n)) in c.old().iter().zip(c.new().iter()).enumerate().skip(1) {
                    if let Some(o) = o {
                        if r[col] != own(o) {
                            return Err(format!(
                                "update of {id} col {col}: old {o:?} but row has {:?}",
                                r[col]
                            ));
                        }
                    }
                    if let Some(n) = n {
                        r[col] = own(n);
                    }
                }
            }
        }
    }
    Ok(db)
}

fn seeds() -> impl Iterator<Item = u64> {
    (1..=400u64).map(|s| s.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
}

#[test]
fn invert_undoes() {
    for seed in seeds() {
        let mut rng = Rng(seed);
        let b = base(&mut rng);
        let e = edit(&mut rng, &b);
        let c = diff(&b, &e);
        let after = apply(&b, &c).unwrap();
        assert_eq!(after, e, "seed {seed}");
        let inverted = Changeset::parse(&c).unwrap().invert().unwrap();
        assert_eq!(apply(&after, &inverted).unwrap(), b, "seed {seed}");
    }
}

#[test]
fn concat_equals_sequence() {
    for seed in seeds() {
        let mut rng = Rng(seed);
        let b = base(&mut rng);
        let s1 = edit(&mut rng, &b);
        let s2 = edit(&mut rng, &s1);
        let (c1, c2) = (diff(&b, &s1), diff(&s1, &s2));
        let both = concat(&[Changeset::parse(&c1).unwrap(), Changeset::parse(&c2).unwrap()]).unwrap();
        assert_eq!(apply(&b, &both).unwrap(), s2, "seed {seed}");
        // One change per row at most.
        let cs = Changeset::parse(&both).unwrap();
        let mut keys: Vec<_> = cs.changes().map(|c| c.pk()[0].as_i64()).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), cs.len(), "seed {seed}");
    }
}

#[test]
fn rebase_keeps_both_sides() {
    let mut conflicts_seen = 0;
    for seed in seeds() {
        let mut rng = Rng(seed);
        let b = base(&mut rng);
        let theirs = edit(&mut rng, &b);
        let ours = edit(&mut rng, &b);
        let (t, o) = (diff(&b, &theirs), diff(&b, &ours));
        let (tc, oc) = (Changeset::parse(&t).unwrap(), Changeset::parse(&o).unwrap());

        let r = rebase(&tc, &oc).unwrap();
        conflicts_seen += r.conflicts().len();
        let renumbered: BTreeMap<i64, i64> = r.renumbered().iter().map(|n| (n.from, n.to)).collect();
        let conflicts = r
            .conflicts()
            .to_vec()
            .into_iter()
            .map(|c| (c.key[0].as_i64().unwrap(), c.column, c.kind))
            .collect::<Vec<_>>();
        let merged = apply(&theirs, &r.finish().unwrap()).unwrap_or_else(|e| panic!("seed {seed}: {e}"));

        // Every field: ours where only we changed it, theirs where only they did, ours on a conflict.
        for (id, base_row) in &b {
            let (t_row, o_row) = (theirs.get(id), ours.get(id));
            match (t_row, o_row) {
                (None, _) => {
                    // They deleted it: it stays deleted by default.
                    assert!(!merged.contains_key(id), "seed {seed} id {id}");
                }
                (Some(_), None) => assert!(!merged.contains_key(id), "seed {seed} id {id}: our delete"),
                (Some(t_row), Some(o_row)) => {
                    let m = &merged[id];
                    for col in 1..COLUMNS {
                        let (bv, tv, ov) = (base_row[col], t_row[col], o_row[col]);
                        let expected = if ov == bv { tv } else { ov };
                        assert_eq!(m[col], expected, "seed {seed} id {id} col {col}");
                        let conflict = conflicts.contains(&(*id, col, ConflictKind::Modified));
                        assert_eq!(
                            conflict,
                            ov != bv && tv != bv && ov != tv,
                            "seed {seed} id {id} col {col}"
                        );
                    }
                }
            }
            if !theirs.contains_key(id) {
                if let Some(o_row) = ours.get(id) {
                    for col in 1..COLUMNS {
                        let changed = o_row[col] != base_row[col];
                        assert_eq!(
                            conflicts.contains(&(*id, col, ConflictKind::Deleted)),
                            changed,
                            "seed {seed}"
                        );
                    }
                }
            }
        }
        // Every insert of ours is there, under its own or a new key; theirs are untouched.
        for (id, row) in ours.iter().filter(|(id, _)| !b.contains_key(id)) {
            let at = renumbered.get(id).copied().unwrap_or(*id);
            assert_eq!(merged[&at][1..], row[1..], "seed {seed} insert {id} → {at}");
        }
        for (id, row) in theirs.iter().filter(|(id, _)| !b.contains_key(id)) {
            assert_eq!(&merged[id], row, "seed {seed} their insert {id}");
        }
    }
    assert!(conflicts_seen > 50, "the generator must produce conflicts, saw {conflicts_seen}");
}

#[test]
fn rebase_resolutions() {
    for seed in seeds().take(100) {
        let mut rng = Rng(seed);
        let b = base(&mut rng);
        let theirs = edit(&mut rng, &b);
        let ours = edit(&mut rng, &b);
        let (t, o) = (diff(&b, &theirs), diff(&b, &ours));
        let (tc, oc) = (Changeset::parse(&t).unwrap(), Changeset::parse(&o).unwrap());

        // All theirs: every field both changed keeps their value, deleted rows stay deleted.
        let mut r = rebase(&tc, &oc).unwrap();
        r.resolve_all(Resolution::Theirs);
        let keys: Vec<_> =
            r.conflicts().iter().map(|c| (c.key[0].as_i64().unwrap(), c.column, c.kind)).collect();
        let merged = apply(&theirs, &r.finish().unwrap()).unwrap();
        for (id, col, kind) in &keys {
            match kind {
                ConflictKind::Modified => assert_eq!(merged[id][*col], theirs[id][*col], "seed {seed}"),
                _ => assert!(!merged.contains_key(id), "seed {seed}"),
            }
        }

        // All ours: rows they deleted come back with our values.
        let mut r = rebase(&tc, &oc).unwrap();
        r.resolve_all(Resolution::Ours);
        let merged = apply(&theirs, &r.finish().unwrap()).unwrap();
        for (id, col, kind) in &keys {
            if *kind == ConflictKind::Deleted {
                assert_eq!(merged[id][*col], ours[id][*col], "seed {seed}");
            }
        }

        // A value of our own.
        let mut r = rebase(&tc, &oc).unwrap();
        r.resolve_all(Resolution::Value(Value::Text(b"box")));
        let merged = apply(&theirs, &r.finish().unwrap()).unwrap();
        for (id, col, _) in &keys {
            assert_eq!(merged[id][*col], Value::Text(b"box"), "seed {seed}");
        }
    }
}
