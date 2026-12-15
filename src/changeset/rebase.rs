//! Rebasing one changeset onto another that starts from the same state.
//!
//! The outcomes follow geodiff's rebase, observed as a black box on generated edits (research R3); geodiff
//! documents the operation but not its rules. Where both sides changed the same field, geopkg reports a
//! [`Conflict`] and lets the caller choose before [`Rebase::finish`]; the defaults are geodiff's.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::error::{Error, ErrorKind, Result};
use crate::json;
use crate::value::{OwnedValue, Value};

use super::concat::{Row, set};
use super::{Builder, Change, Changeset, Kind, Op, Table};

/// Why two changes to one row conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    /// Both sides changed the field to different values. Default: ours.
    Modified,
    /// They deleted the row whose field we changed. Default: theirs (the row stays deleted); choosing ours
    /// for any field restores the row with our values.
    Deleted,
    /// Both inserted a row with the same non-integer key, with different values in this field. Default: ours.
    Inserted,
}

/// A field both sides changed: base, their and our value, per row and column.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Conflict<'a> {
    /// The table.
    pub table: &'a str,
    /// The row's primary-key values in key order.
    pub key: Vec<Value<'a>>,
    /// The column.
    pub column: usize,
    /// What happened on both sides.
    pub kind: ConflictKind,
    /// The value before either change, when known.
    pub base: Option<Value<'a>>,
    /// Their value; `None` when they deleted the row.
    pub theirs: Option<Value<'a>>,
    /// Our value.
    pub ours: Option<Value<'a>>,
}

/// How to settle a [`Conflict`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Resolution<'v> {
    /// Keep our value.
    Ours,
    /// Keep their value: our change to this field is dropped.
    Theirs,
    /// Use this value instead.
    Value(Value<'v>),
}

/// An insert of ours whose integer key they had taken, moved to a free key as geodiff does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Renumbered<'a> {
    /// The table.
    pub table: &'a str,
    /// Our key.
    pub from: i64,
    /// The key in the rebased changeset.
    pub to: i64,
}

#[derive(Clone, Debug, PartialEq)]
enum Res {
    Ours,
    Theirs,
    Value(OwnedValue),
}

struct Entry<'a> {
    table: Table<'a>,
    row: Row<'a>,
    /// For a row they deleted: the whole row as it was, to restore it if any field is resolved as ours.
    base: Option<Vec<Option<Value<'a>>>>,
}

/// The result of [`rebase`]: our changes moved onto theirs, with every conflict and renumbered key listed.
///
/// Resolve conflicts with [`Rebase::resolve`], then write the changeset with [`Rebase::finish`].
pub struct Rebase<'a> {
    entries: Vec<Entry<'a>>,
    conflicts: Vec<Conflict<'a>>,
    links: Vec<usize>,
    res: Vec<Res>,
    renumbered: Vec<Renumbered<'a>>,
}

/// Rebases `ours` onto `theirs`; both start from the same state, and theirs is applied already.
///
/// The result, applied after theirs, carries every change of ours that still makes sense:
///
/// - different fields of one row: both changes survive;
/// - the same field to different values: a [`Conflict`], ours by default;
/// - the same field to the same value: nothing left to do;
/// - an insert whose integer key they inserted too: ours moves to the next free key, listed in
///   [`Rebase::renumbered`];
/// - a row they deleted and we updated: a conflict per field, the row stays deleted by default;
/// - a row they updated and we deleted: our delete, with their values as the old ones.
///
/// ```
/// use geopkg::{Builder, Changeset, Resolution, rebase};
/// # fn main() -> Result<(), geopkg::Error> {
/// let edit = |name: &'static str| -> Result<Vec<u8>, geopkg::Error> {
///     Ok(Builder::changeset().table("t", 2, &[0])?
///         .update(&[Some(1.into()), Some("base".into())], &[None, Some(name.into())])?
///         .finish())
/// };
/// let (theirs, ours) = (edit("theirs")?, edit("ours")?);
/// let mut rebased = rebase(&Changeset::parse(&theirs)?, &Changeset::parse(&ours)?)?;
/// assert_eq!(rebased.conflicts().len(), 1);
/// rebased.resolve(0, Resolution::Theirs);
/// assert!(Changeset::parse(&rebased.finish()?)?.is_empty());
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// A patchset on either side, a table with different columns or keys on the two sides, or a row one side
/// inserts and the other updates or deletes (the two did not start from the same state).
/// An insert to renumber when no integer key is left above the ones taken.
pub fn rebase<'a>(theirs: &Changeset<'a>, ours: &Changeset<'a>) -> Result<Rebase<'a>> {
    if theirs.kind() == Kind::Patchset || ours.kind() == Kind::Patchset {
        return Err(Error::new(ErrorKind::Patchset));
    }
    let (their_rows, mut ids) = index(theirs, ours)?;
    let mut r = Rebase {
        entries: Vec::new(),
        conflicts: Vec::new(),
        links: Vec::new(),
        res: Vec::new(),
        renumbered: Vec::new(),
    };
    for o in ours.changes() {
        let table = o.table();
        let key = o.pk();
        let t = their_rows.get(table.name()).and_then(|(_, rows)| rows.get(&key));
        match (o.op(), t) {
            (Op::Insert, _) if int_key(&o).is_some() => r.insert(&o, ids.entry(table.name()).or_default())?,
            (_, None) => {
                r.push(table, Row::of(&o), None);
            }
            (Op::Insert, Some(t)) if t.op() == Op::Insert => r.both_inserted(table, &o, t, &key),
            (Op::Update, Some(t)) if t.op() == Op::Update => r.both_updated(table, &o, t, &key),
            (Op::Update, Some(t)) if t.op() == Op::Delete => r.deleted_updated(table, &o, t, &key),
            (Op::Delete, Some(t)) if t.op() == Op::Update => {
                // Their new values are what our delete removes.
                let mut row = Row::of(&o);
                for (slot, v) in row.old.iter_mut().zip(t.new().iter()) {
                    if v.is_some() {
                        *slot = v;
                    }
                }
                r.push(table, row, None);
            }
            (Op::Delete, Some(t)) if t.op() == Op::Delete => {}
            _ => {
                return Err(Error::new(ErrorKind::InconsistentRow)
                    .in_table(table.name())
                    .in_change(o.index()));
            }
        }
    }
    Ok(r)
}

type TheirRows<'a> = BTreeMap<&'a str, (Table<'a>, BTreeMap<Vec<Value<'a>>, Change<'a>>)>;

/// Their changes by table and key, and the integer keys each table already uses.
fn index<'a>(
    theirs: &Changeset<'a>,
    ours: &Changeset<'a>,
) -> Result<(TheirRows<'a>, BTreeMap<&'a str, Ids>)> {
    let mut their_rows: TheirRows<'a> = BTreeMap::new();
    let mut ids: BTreeMap<&'a str, Ids> = BTreeMap::new();
    for c in theirs.changes() {
        let t = c.table();
        let (table, rows) = their_rows.entry(t.name()).or_insert_with(|| (t, BTreeMap::new()));
        if !table.same_layout(&t) {
            return Err(Error::new(ErrorKind::SchemaMismatch).in_table(t.name()));
        }
        if let Some(id) = int_key(&c) {
            let ids = ids.entry(t.name()).or_default();
            ids.base.insert(id);
            if c.op() == Op::Insert {
                ids.taken.insert(id);
                ids.next = ids.next.max(id.saturating_add(1));
            }
        }
        rows.insert(c.pk(), c);
    }
    for c in ours.changes() {
        if let Some((table, _)) = their_rows.get(c.table().name()) {
            if !table.same_layout(&c.table()) {
                return Err(Error::new(ErrorKind::SchemaMismatch).in_table(table.name()));
            }
        }
        if let (Some(id), true) = (int_key(&c), c.op() != Op::Insert) {
            ids.entry(c.table().name()).or_default().base.insert(id);
        }
    }
    Ok((their_rows, ids))
}

/// Integer keys per table: those that exist in the base (mentioned by an update or delete), those taken by
/// inserts, and where free keys start.
#[derive(Default)]
struct Ids {
    base: BTreeSet<i64>,
    taken: BTreeSet<i64>,
    next: i64,
}

impl Ids {
    /// The next key above every one taken, or `None` when none is left up to `i64::MAX`. Each key is looked
    /// at once over all calls: `next` only grows.
    fn free(&mut self) -> Option<i64> {
        let mut id = self.next.max(1);
        while self.taken.contains(&id) || self.base.contains(&id) {
            id = id.checked_add(1)?;
        }
        // At `i64::MAX` the caller marks `id` taken, so the next call ends in `None`.
        self.next = id.saturating_add(1);
        Some(id)
    }
}

/// The key of a change whose table has a single integer primary-key column.
fn int_key(c: &Change<'_>) -> Option<i64> {
    match c.pk().as_slice() {
        [Value::Integer(id)] => Some(*id),
        _ => None,
    }
}

impl<'a> Rebase<'a> {
    /// An insert with an integer key: kept, or moved to a free key when theirs or an earlier one of ours took it.
    fn insert(&mut self, o: &Change<'a>, ids: &mut Ids) -> Result<()> {
        let table = o.table();
        let mut row = Row::of(o);
        if let Some(id) = int_key(o) {
            if ids.taken.contains(&id) {
                let to = ids.free().ok_or_else(|| {
                    Error::new(ErrorKind::NoFreeKey).in_table(table.name()).in_change(o.index())
                })?;
                if let Some(&col) = table.primary_key().first() {
                    set(&mut row.new, col, Some(Value::Integer(to)));
                }
                self.renumbered.push(Renumbered { table: table.name(), from: id, to });
                ids.taken.insert(to);
            } else {
                ids.taken.insert(id);
            }
        }
        self.push(table, row, None);
        Ok(())
    }

    fn push(&mut self, table: Table<'a>, row: Row<'a>, base: Option<Vec<Option<Value<'a>>>>) -> usize {
        self.entries.push(Entry { table, row, base });
        self.entries.len() - 1
    }

    fn conflict(&mut self, entry: usize, c: Conflict<'a>) {
        let res = if c.kind == ConflictKind::Deleted { Res::Theirs } else { Res::Ours };
        self.conflicts.push(c);
        self.links.push(entry);
        self.res.push(res);
    }

    fn both_updated(&mut self, table: Table<'a>, o: &Change<'a>, t: &Change<'a>, key: &[Value<'a>]) {
        let mut row = Row::of(o);
        let mut fields = Vec::new();
        for col in (0..table.columns()).filter(|&c| !table.is_pk(c)) {
            let (Some(ours), Some(theirs)) = (o.new().get(col), t.new().get(col)) else { continue };
            if ours == theirs {
                set(&mut row.old, col, None);
                set(&mut row.new, col, None);
            } else {
                set(&mut row.old, col, Some(theirs));
                fields.push((col, o.old().get(col), theirs, ours));
            }
        }
        if fields.is_empty() && row.new.iter().enumerate().all(|(c, v)| table.is_pk(c) || v.is_none()) {
            return;
        }
        let entry = self.push(table, row, None);
        for (column, base, theirs, ours) in fields {
            let kind = ConflictKind::Modified;
            self.conflict(
                entry,
                Conflict {
                    table: table.name(),
                    key: key.to_vec(),
                    column,
                    kind,
                    base,
                    theirs: Some(theirs),
                    ours: Some(ours),
                },
            );
        }
    }

    fn both_inserted(&mut self, table: Table<'a>, o: &Change<'a>, t: &Change<'a>, key: &[Value<'a>]) {
        let n = table.columns();
        let mut row = Row {
            op: Some(Op::Update),
            indirect: o.indirect(),
            old: alloc::vec![None; n],
            new: alloc::vec![None; n],
        };
        let mut fields = Vec::new();
        for col in 0..n {
            let (ours, theirs) = (o.new().get(col), t.new().get(col));
            if table.is_pk(col) {
                set(&mut row.old, col, theirs);
            } else if ours != theirs {
                set(&mut row.old, col, theirs);
                set(&mut row.new, col, ours);
                fields.push((col, theirs, ours));
            }
        }
        if fields.is_empty() {
            return;
        }
        let entry = self.push(table, row, None);
        for (column, theirs, ours) in fields {
            let kind = ConflictKind::Inserted;
            self.conflict(
                entry,
                Conflict { table: table.name(), key: key.to_vec(), column, kind, base: None, theirs, ours },
            );
        }
    }

    fn deleted_updated(&mut self, table: Table<'a>, o: &Change<'a>, t: &Change<'a>, key: &[Value<'a>]) {
        let mut row = Row::of(o);
        row.op = None;
        let base: Vec<Option<Value<'a>>> = t.old().iter().collect();
        let entry = self.push(table, row, Some(base));
        for col in (0..table.columns()).filter(|&c| !table.is_pk(c)) {
            if let Some(ours) = o.new().get(col) {
                let kind = ConflictKind::Deleted;
                let base = o.old().get(col);
                self.conflict(
                    entry,
                    Conflict {
                        table: table.name(),
                        key: key.to_vec(),
                        column: col,
                        kind,
                        base,
                        theirs: None,
                        ours: Some(ours),
                    },
                );
            }
        }
    }

    /// Every conflict, per row and field, in the order of our changes.
    pub fn conflicts(&self) -> &[Conflict<'a>] {
        &self.conflicts
    }

    /// Every insert of ours that moved to another key.
    pub fn renumbered(&self) -> &[Renumbered<'a>] {
        &self.renumbered
    }

    /// The current resolution of conflict `index`.
    pub fn resolution(&self, index: usize) -> Option<Resolution<'_>> {
        self.res.get(index).map(|r| match r {
            Res::Ours => Resolution::Ours,
            Res::Theirs => Resolution::Theirs,
            Res::Value(v) => Resolution::Value(v.as_value()),
        })
    }

    /// Settles conflict `index` (an index past the end changes nothing).
    pub fn resolve(&mut self, index: usize, resolution: Resolution<'_>) -> &mut Self {
        if let Some(slot) = self.res.get_mut(index) {
            *slot = match resolution {
                Resolution::Ours => Res::Ours,
                Resolution::Theirs => Res::Theirs,
                Resolution::Value(v) => Res::Value(OwnedValue::from_value(v)),
            };
        }
        self
    }

    /// Settles every conflict the same way.
    pub fn resolve_all(&mut self, resolution: Resolution<'_>) -> &mut Self {
        for i in 0..self.res.len() {
            self.resolve(i, resolution);
        }
        self
    }

    /// The conflicts in the shape of geodiff's conflict file: one entry per row, `old` their value, `new`
    /// ours.
    pub fn conflicts_json(&self) -> String {
        let mut out = String::from("{\"geodiff\":[");
        let mut i = 0;
        while let Some(first) = self.conflicts.get(i) {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"table\":");
            json::string(&mut out, first.table.as_bytes());
            out.push_str(",\"type\":\"conflict\",\"fid\":");
            let mut fid = String::new();
            for (k, v) in first.key.iter().enumerate() {
                if k > 0 {
                    fid.push(',');
                }
                key_text(&mut fid, *v);
            }
            json::string(&mut out, fid.as_bytes());
            out.push_str(",\"changes\":[");
            let mut j = i;
            while let Some(c) = self.conflicts.get(j).filter(|c| c.table == first.table && c.key == first.key)
            {
                if j > i {
                    out.push(',');
                }
                let _ = write!(out, "{{\"column\":{}", c.column);
                for (name, v) in [("base", c.base), ("old", c.theirs), ("new", c.ours)] {
                    if let Some(v) = v {
                        let _ = write!(out, ",\"{name}\":");
                        json::value(&mut out, v);
                    }
                }
                out.push('}');
                j += 1;
            }
            out.push_str("]}");
            i = j;
        }
        out.push_str("]}");
        out
    }

    /// Writes the rebased changeset with the chosen resolutions.
    ///
    /// # Errors
    ///
    /// None for rebases geopkg built; the result is checked like any [`Builder`] output.
    pub fn finish(self) -> Result<Vec<u8>> {
        let Self { entries, conflicts, links, res, .. } = self;
        let mut by_entry: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (i, &e) in links.iter().enumerate() {
            by_entry.entry(e).or_default().push(i);
        }
        let mut b = Builder::changeset();
        let mut current: Option<Table<'a>> = None;
        for (e, entry) in entries.iter().enumerate() {
            let mut op = entry.row.op;
            let mut old: Vec<Option<Value<'_>>> = entry.row.old.clone();
            let mut new: Vec<Option<Value<'_>>> = entry.row.new.clone();
            for &i in by_entry.get(&e).map(Vec::as_slice).unwrap_or_default() {
                let (Some(c), Some(r)) = (conflicts.get(i), res.get(i)) else { continue };
                let col = c.column;
                let chosen: Option<Value<'_>> = match r {
                    Res::Ours => c.ours,
                    Res::Theirs => None,
                    Res::Value(v) => Some(v.as_value()),
                };
                if let Some(base) = &entry.base {
                    // A row they deleted: any field we keep restores the whole row.
                    if let Some(v) = chosen {
                        if op.is_none() {
                            op = Some(Op::Insert);
                            old = alloc::vec![None; base.len()];
                            new.clone_from(base);
                        }
                        if let Some(slot) = new.get_mut(col) {
                            *slot = Some(v);
                        }
                    }
                } else if let (Some(o), Some(n)) = (old.get_mut(col), new.get_mut(col)) {
                    match chosen {
                        Some(v) if Some(v) != c.theirs => {
                            *o = c.theirs;
                            *n = Some(v);
                        }
                        _ => {
                            *o = None;
                            *n = None;
                        }
                    }
                }
            }
            let Some(op) = op else { continue };
            if op == Op::Update && new.iter().enumerate().all(|(c, v)| entry.table.is_pk(c) || v.is_none()) {
                continue;
            }
            if !current.is_some_and(|t| t.same_layout(&entry.table)) {
                b.table_like(&entry.table);
                current = Some(entry.table);
            }
            b.entry(op, entry.row.indirect, &old, &new)?;
        }
        Ok(b.finish())
    }
}

fn key_text(out: &mut String, v: Value<'_>) {
    match v {
        Value::Integer(i) => {
            let _ = write!(out, "{i}");
        }
        Value::Real(r) => {
            let _ = write!(out, "{r:?}");
        }
        Value::Text(t) => {
            for chunk in t.utf8_chunks() {
                out.push_str(chunk.valid());
                if !chunk.invalid().is_empty() {
                    out.push('\u{fffd}');
                }
            }
        }
        Value::Blob(b) => json::base64(out, b),
        Value::Null => out.push_str("null"),
    }
}
