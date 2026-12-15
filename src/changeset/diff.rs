//! The changeset between two databases, byte for byte as geodiff writes it.
//!
//! The changeset format is SQLite's session extension format (sessionintro.html, "Changeset Format" in
//! sqlite3session.h). Which tables and rows geodiff diffs, and in which order, is geodiff's behaviour as
//! observed with geodiff 2.3 and checked by oracle/read.py:
//!
//! - Tables: every ordinary table except `sqlite_*`, `gpkg_*` and `rtree_*` (prefixes matched with case), in
//!   byte order of the name. Both databases must have the same tables, and each table the same columns (names
//!   with case, order, declared types without case, NOT NULL, primary key). Tables without a primary key are
//!   left out; defaults may differ.
//! - Rows are matched on the primary key with SQL equality (`=` under each column's collating sequence, NULL
//!   matching nothing). Within a table come the inserts in the new file's row order, then the deletes in the old
//!   file's row order, then the updates in the new file's row order.
//! - A matched row is an update when a non-key column differs under SQL `IS NOT` (so 1 and 1.0, or 'a' and
//!   'A' in a NOCASE column, are no change). An update records every column whose stored value differs exactly
//!   (storage class and bytes; reals by value), key columns included, with the key's old values.
//! - Each table header flags every key column with 1.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, ErrorKind, Result};
use crate::sqlite::schema::Collation;
use crate::sqlite::{Database, Row, Table, TableKind};
use crate::value::{Value, exact_int};
use crate::varint;

use super::write::put;

const INSERT: u8 = 0x12;
const DELETE: u8 = 0x09;
const UPDATE: u8 = 0x17;

/// Whether geodiff diffs a schema entry.
fn diffed(table: &Table) -> bool {
    let name = table.name();
    table.kind() == TableKind::Table
        && !name.starts_with("sqlite_")
        && !name.starts_with("gpkg_")
        && !name.starts_with("rtree_")
}

fn tables(db: &Database) -> Vec<&Table> {
    let mut tables: Vec<&Table> = db.tables().iter().filter(|t| diffed(t)).collect();
    tables.sort_by(|a, b| a.name().as_bytes().cmp(b.name().as_bytes()));
    tables
}

/// The changeset that turns `base` into `modified`, as geodiff's `create_changeset` writes it.
///
/// ```
/// # fn main() -> Result<(), geopkg::Error> {
/// # let bytes = std::fs::read("tests/data/points.gpkg").unwrap();
/// let base = geopkg::sqlite::Database::from_bytes(bytes)?;
/// let same = geopkg::diff(&base, &base)?;
/// assert!(same.is_empty());
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// The databases have different tables or a table differs in its columns, a table to diff cannot be read
/// (`WITHOUT ROWID`, a column default geopkg cannot evaluate), or a page is damaged.
pub fn diff(base: &Database, modified: &Database) -> Result<Vec<u8>> {
    diff_rows(base, modified, None)
}

/// The changeset of the rows in `touched` (rowids per table name) only: equal to [`diff`] when every other row
/// is the same in both databases, since an untouched row matches itself and is no change.
pub(crate) fn diff_touched(
    base: &Database,
    modified: &Database,
    touched: &BTreeMap<String, BTreeSet<i64>>,
) -> Result<Vec<u8>> {
    diff_rows(base, modified, Some(touched))
}

fn diff_rows(
    base: &Database,
    modified: &Database,
    touched: Option<&BTreeMap<String, BTreeSet<i64>>>,
) -> Result<Vec<u8>> {
    let old = tables(base);
    let mut new = tables(modified);
    if touched.is_some() {
        // An edit may create tables; their rows are not part of the changeset (geodiff refuses to diff
        // databases whose tables differ), so only the tables of `base` are diffed.
        new.retain(|b| old.iter().any(|a| a.name() == b.name()));
    }
    if old.len() != new.len() || old.iter().zip(&new).any(|(a, b)| a.name() != b.name()) {
        return Err(Error::new(ErrorKind::DifferentTables));
    }
    let mut out = Vec::new();
    for (a, b) in old.into_iter().zip(new) {
        if !same_schema(a, b) {
            return Err(Error::new(ErrorKind::DifferentSchema).in_table(a.name()));
        }
        let only = match touched {
            Some(t) => match t.get(a.name()) {
                Some(ids) => Some(ids),
                None => continue,
            },
            None => None,
        };
        if a.primary_key().is_empty() {
            continue;
        }
        for t in [a, b] {
            if let Some(why) = t.unreadable() {
                return Err(Error::new(ErrorKind::NotReadable(why)).in_table(t.name()));
            }
        }
        table(base, a, modified, b, only, &mut out).map_err(|e| e.in_table(a.name()))?;
    }
    Ok(out)
}

fn same_schema(a: &Table, b: &Table) -> bool {
    a.primary_key() == b.primary_key()
        && a.columns().len() == b.columns().len()
        && a.columns().iter().zip(b.columns()).all(|(x, y)| {
            x.name() == y.name()
                && x.declared_type().eq_ignore_ascii_case(y.declared_type())
                && x.not_null == y.not_null
        })
}

type RowIter<'d> = Box<dyn Iterator<Item = Result<Row<'d>>> + 'd>;

/// The rows of `t` in rowid order: all, or those of `only` that exist.
fn scan<'d>(db: &'d Database, t: &'d Table, only: Option<&'d BTreeSet<i64>>) -> Result<RowIter<'d>> {
    match only {
        None => Ok(Box::new(db.rows(t)?)),
        Some(ids) => {
            let mut lookup = db.lookup(t)?;
            Ok(Box::new(ids.iter().filter_map(move |&id| lookup.get(id).transpose())))
        }
    }
}

/// The changes of one table, after its header; nothing when there are none.
fn table(
    base: &Database,
    a: &Table,
    modified: &Database,
    b: &Table,
    only: Option<&BTreeSet<i64>>,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut changes = Changes { columns: b.columns().len(), ..Changes::default() };
    let key = a.primary_key();
    let collations: Vec<Collation> = a.columns().iter().map(|c| c.collation).collect();
    let is_key: Vec<bool> = (0..changes.columns).map(|i| key.contains(&i)).collect();

    if a.rowid_alias().is_some() && b.rowid_alias().is_some() {
        // The key is the rowid: walk both tables in rowid order together.
        let mut olds = scan(base, a, only)?;
        let mut news = scan(modified, b, only)?;
        let mut o = olds.next().transpose()?;
        let mut n = news.next().transpose()?;
        let mut deletes = Vec::new();
        loop {
            let order = match (&o, &n) {
                (None, None) => break,
                (Some(old), Some(new)) => old.rowid().cmp(&new.rowid()),
                (Some(_), None) => core::cmp::Ordering::Less,
                (None, Some(_)) => core::cmp::Ordering::Greater,
            };
            match (order, o.take(), n.take()) {
                (core::cmp::Ordering::Equal, Some(old), Some(new)) => {
                    changes.update(&old, &new, &is_key, &collations)?;
                    o = olds.next().transpose()?;
                    n = news.next().transpose()?;
                }
                (core::cmp::Ordering::Less, Some(old), new) => {
                    deletes.push(old);
                    o = olds.next().transpose()?;
                    n = new;
                }
                (_, old, new) => {
                    if let Some(new) = &new {
                        changes.insert(new)?;
                    }
                    o = old;
                    n = news.next().transpose()?;
                }
            }
        }
        for old in &deletes {
            changes.delete(old)?;
        }
    } else {
        // Index the old rows by key, then match each new row against it.
        let mut index: BTreeMap<Vec<Key>, i64> = BTreeMap::new();
        for row in scan(base, a, only)? {
            let row = row?;
            // A row with a NULL key matches nothing: it is deleted below.
            if let Some(k) = key_of(&row, key, &collations)? {
                index.insert(k, row.rowid());
            }
        }
        let mut lookup = base.lookup(a)?;
        let mut matched = alloc::collections::BTreeSet::new();
        let mut updates = Vec::new();
        for row in scan(modified, b, only)? {
            let new = row?;
            let found = match key_of(&new, key, &collations)? {
                Some(k) => index.get(&k).copied(),
                None => None,
            };
            match found {
                Some(rowid) if matched.insert(rowid) => updates.push((rowid, new)),
                _ => changes.insert(&new)?,
            }
        }
        for row in scan(base, a, only)? {
            let old = row?;
            if !matched.contains(&old.rowid()) {
                changes.delete(&old)?;
            }
        }
        for (rowid, new) in updates {
            let old = lookup.get(rowid)?.ok_or_else(|| Error::new(ErrorKind::Changed))?;
            changes.update(&old, &new, &is_key, &collations)?;
        }
    }
    changes.write(a.name(), &is_key, out);
    Ok(())
}

/// One key column, normalised so that values SQL calls equal under the column's collation are equal.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Int(i64),
    Real(u64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}

fn collate(bytes: &[u8], collation: Collation) -> Vec<u8> {
    match collation {
        Collation::Binary | Collation::Other => bytes.to_vec(),
        Collation::NoCase => bytes.to_ascii_lowercase(),
        Collation::RTrim => {
            let end = bytes.iter().rposition(|&b| b != b' ').map_or(0, |i| i + 1);
            bytes.get(..end).unwrap_or_default().to_vec()
        }
    }
}

/// The row's key, or `None` when a key column is NULL (NULL equals nothing).
fn key_of(row: &Row<'_>, key: &[usize], collations: &[Collation]) -> Result<Option<Vec<Key>>> {
    let mut out = Vec::with_capacity(key.len());
    for &i in key {
        let collation = collations.get(i).copied().unwrap_or(Collation::Binary);
        out.push(match row.get(i)? {
            Value::Null => return Ok(None),
            Value::Integer(v) => Key::Int(v),
            Value::Real(r) => exact_int(r).map_or(Key::Real(r.to_bits()), Key::Int),
            Value::Text(t) => Key::Text(collate(t, collation)),
            Value::Blob(b) => Key::Blob(b.to_vec()),
        });
    }
    Ok(Some(out))
}

/// SQL `IS` under a collation: NULL is NULL, numbers compare by value, text by the collation.
fn sql_is(a: Value<'_>, b: Value<'_>, collation: Collation) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Integer(x), Value::Integer(y)) => x == y,
        #[allow(clippy::float_cmp)]
        (Value::Real(x), Value::Real(y)) => x == y,
        (Value::Integer(i), Value::Real(r)) | (Value::Real(r), Value::Integer(i)) => exact_int(r) == Some(i),
        (Value::Text(x), Value::Text(y)) => collate(x, collation) == collate(y, collation),
        (Value::Blob(x), Value::Blob(y)) => x == y,
        _ => false,
    }
}

/// Whether two stored values are the same: storage class and bytes, reals by value.
fn same(a: Value<'_>, b: Value<'_>) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Integer(x), Value::Integer(y)) => x == y,
        #[allow(clippy::float_cmp)]
        (Value::Real(x), Value::Real(y)) => x == y,
        (Value::Text(x), Value::Text(y)) | (Value::Blob(x), Value::Blob(y)) => x == y,
        _ => false,
    }
}

#[derive(Default)]
struct Changes {
    columns: usize,
    inserts: Vec<u8>,
    deletes: Vec<u8>,
    updates: Vec<u8>,
}

impl Changes {
    fn insert(&mut self, new: &Row<'_>) -> Result<()> {
        self.inserts.extend_from_slice(&[INSERT, 0]);
        for i in 0..self.columns {
            put(&mut self.inserts, Some(new.get(i)?));
        }
        Ok(())
    }

    fn delete(&mut self, old: &Row<'_>) -> Result<()> {
        self.deletes.extend_from_slice(&[DELETE, 0]);
        for i in 0..self.columns {
            put(&mut self.deletes, Some(old.get(i)?));
        }
        Ok(())
    }

    fn update(
        &mut self,
        old: &Row<'_>,
        new: &Row<'_>,
        is_key: &[bool],
        collations: &[Collation],
    ) -> Result<()> {
        let mut values = Vec::with_capacity(self.columns);
        let mut changed = false;
        for i in 0..self.columns {
            let (a, b) = (old.get(i)?, new.get(i)?);
            let key = is_key.get(i).copied().unwrap_or(false);
            if !key && !sql_is(a, b, collations.get(i).copied().unwrap_or(Collation::Binary)) {
                changed = true;
            }
            values.push((key, a, b));
        }
        if !changed {
            return Ok(());
        }
        let mut new_record = Vec::new();
        self.updates.extend_from_slice(&[UPDATE, 0]);
        for &(key, a, b) in &values {
            let differs = !same(a, b);
            put(&mut self.updates, (key || differs).then_some(a));
            put(&mut new_record, differs.then_some(b));
        }
        self.updates.extend_from_slice(&new_record);
        Ok(())
    }

    fn write(self, name: &str, is_key: &[bool], out: &mut Vec<u8>) {
        if self.inserts.is_empty() && self.deletes.is_empty() && self.updates.is_empty() {
            return;
        }
        out.push(b'T');
        varint::write(out, self.columns as u64);
        out.extend(is_key.iter().map(|&k| u8::from(k)));
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        out.extend_from_slice(&self.inserts);
        out.extend_from_slice(&self.deletes);
        out.extend_from_slice(&self.updates);
    }
}
