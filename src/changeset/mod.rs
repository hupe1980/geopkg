//! Changesets in SQLite's session format, as QGIS, Mergin Maps and geodiff sync GeoPackages with.
//!
//! [`Changeset::parse`] checks the whole input once and then hands out zero-copy views: [`Table`]s, their
//! [`Change`]s, and each change's old and new [`Record`]. [`Builder`] writes changesets; [`Changeset::invert`],
//! [`concat()`] and [`rebase`] transform them.

mod concat;
mod diff;
mod invert;
mod listing;
pub(crate) mod read;
mod rebase;
mod write;

use alloc::vec::Vec;
use core::fmt;

use crate::error::{Error, Result};
use crate::value::Value;

pub use concat::concat;
pub use diff::diff;
pub(crate) use diff::diff_touched;
pub use listing::Schema;
pub use rebase::{Conflict, ConflictKind, Rebase, Renumbered, Resolution, rebase};
pub use write::Builder;

/// Whether bytes are a changeset (old and new values) or a patchset (new values and keys only).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Records old and new values: invertible, rebasable.
    Changeset,
    /// Records keys and new values only: smaller, but cannot be inverted or rebased.
    Patchset,
}

/// What a change does to its row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Op {
    /// A new row.
    Insert,
    /// Changed columns of an existing row.
    Update,
    /// A removed row.
    Delete,
}

impl Op {
    /// The word geodiff uses in its listings: `insert`, `update`, `delete`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Insert => "insert",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A checked changeset or patchset, borrowed from its bytes.
///
/// ```
/// # fn main() -> Result<(), geopkg::Error> {
/// let bytes = geopkg::Builder::changeset()
///     .table("trees", 3, &[0])?
///     .insert(&[1.into(), "oak".into(), 12.5.into()])?
///     .finish();
/// let changeset = geopkg::Changeset::parse(&bytes)?;
/// for change in changeset.changes() {
///     println!("{} {} {:?}", change.op(), change.table().name(), change.new().get(1));
/// }
/// # Ok(()) }
/// ```
#[derive(Clone, Copy)]
pub struct Changeset<'a> {
    bytes: &'a [u8],
    kind: Kind,
    len: usize,
}

impl<'a> Changeset<'a> {
    /// Checks `bytes` completely and returns the changeset. Iterating it afterwards cannot fail.
    ///
    /// # Errors
    ///
    /// The first malformation, with its byte offset, table, change and column.
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        let mut pos = 0;
        let mut kind = None;
        let mut len = 0usize;
        while pos < bytes.len() {
            let h = read::header(bytes, pos)?;
            if *kind.get_or_insert(h.kind) != h.kind {
                return Err(Error::at(crate::ErrorKind::MixedKinds, pos));
            }
            pos = h.end;
            while !read::at_header(bytes, pos) {
                let raw = read::change(bytes, pos, &h).map_err(|e| e.in_table(h.name).in_change(len))?;
                pos = raw.end;
                len += 1;
            }
        }
        Ok(Self { bytes, kind: kind.unwrap_or(Kind::Changeset), len })
    }

    /// Changeset or patchset. An empty input is a changeset.
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// The number of changes in all tables.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether there is no change at all.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The bytes this changeset was parsed from.
    pub fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// The table blocks in order. A table can appear in more than one block.
    pub fn tables(&self) -> Tables<'a> {
        Tables { bytes: self.bytes, pos: 0, index: 0 }
    }

    /// Every change of every table, in order.
    pub fn changes(&self) -> impl Iterator<Item = Change<'a>> + 'a {
        self.tables().flat_map(|t| t.changes())
    }
}

impl fmt::Debug for Changeset<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Changeset").field("kind", &self.kind).field("len", &self.len).finish_non_exhaustive()
    }
}

/// Iterator over the table blocks of a [`Changeset`].
#[derive(Clone)]
pub struct Tables<'a> {
    bytes: &'a [u8],
    pos: usize,
    index: usize,
}

impl<'a> Iterator for Tables<'a> {
    type Item = Table<'a>;

    fn next(&mut self) -> Option<Table<'a>> {
        if self.pos >= self.bytes.len() {
            return None;
        }
        let h = read::header(self.bytes, self.pos).ok()?;
        let mut end = h.end;
        let mut count = 0;
        while !read::at_header(self.bytes, end) {
            end = read::change(self.bytes, end, &h).ok()?.end;
            count += 1;
        }
        let table = Table {
            bytes: self.bytes,
            header: (self.pos, h.end),
            end,
            kind: h.kind,
            name: h.name,
            columns: h.columns,
            pk: h.pk,
            first: self.index,
        };
        self.pos = end;
        self.index += count;
        Some(table)
    }
}

/// One table block: the table's name, columns and primary key, and its changes.
#[derive(Clone, Copy)]
pub struct Table<'a> {
    bytes: &'a [u8],
    header: (usize, usize),
    end: usize,
    kind: Kind,
    name: &'a str,
    columns: usize,
    pk: &'a [u8],
    first: usize,
}

impl<'a> Table<'a> {
    /// The table's name.
    pub fn name(&self) -> &'a str {
        self.name
    }

    /// The number of columns.
    pub fn columns(&self) -> usize {
        self.columns
    }

    /// Whether column `column` is part of the primary key.
    pub fn is_pk(&self, column: usize) -> bool {
        self.pk.get(column).is_some_and(|&f| f != 0)
    }

    /// The primary-key columns in key order.
    pub fn primary_key(&self) -> Vec<usize> {
        let mut cols: Vec<(u8, usize)> =
            self.pk.iter().enumerate().filter(|(_, f)| **f != 0).map(|(i, f)| (*f, i)).collect();
        cols.sort_unstable();
        cols.into_iter().map(|(_, i)| i).collect()
    }

    /// Changeset or patchset.
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// This table's changes.
    pub fn changes(&self) -> Changes<'a> {
        Changes { table: *self, pos: self.header.1, index: self.first }
    }

    pub(crate) fn pk_flags(&self) -> &'a [u8] {
        self.pk
    }

    pub(crate) fn header_bytes(&self) -> &'a [u8] {
        self.bytes.get(self.header.0..self.header.1).unwrap_or_default()
    }

    pub(crate) fn same_layout(&self, other: &Table<'_>) -> bool {
        self.name == other.name && self.columns == other.columns && self.pk == other.pk
    }

    pub(crate) fn header_of(&self) -> read::Header<'a> {
        read::Header {
            kind: self.kind,
            columns: self.columns,
            pk: self.pk,
            name: self.name,
            end: self.header.1,
        }
    }
}

impl fmt::Debug for Table<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Table")
            .field("name", &self.name)
            .field("columns", &self.columns)
            .field("primary_key", &self.primary_key())
            .finish_non_exhaustive()
    }
}

/// Iterator over the changes of a [`Table`].
#[derive(Clone)]
pub struct Changes<'a> {
    table: Table<'a>,
    pos: usize,
    index: usize,
}

impl<'a> Iterator for Changes<'a> {
    type Item = Change<'a>;

    fn next(&mut self) -> Option<Change<'a>> {
        if self.pos >= self.table.end {
            return None;
        }
        let h = self.table.header_of();
        let raw = read::change(self.table.bytes, self.pos, &h).ok()?;
        let bytes = self.table.bytes;
        let slice = |r: (usize, usize)| bytes.get(r.0..r.1).unwrap_or_default();
        let t = self.table;
        let (old, new) = match (t.kind, raw.op) {
            (Kind::Patchset, Op::Delete) => {
                (Record::with(slice(raw.old), t, Layout::Keys), Record::with(&[], t, Layout::Empty))
            }
            (Kind::Patchset, Op::Update) => (
                Record::with(slice(raw.old), t, Layout::Masked { keys: true }),
                Record::with(slice(raw.new), t, Layout::Masked { keys: false }),
            ),
            (_, Op::Insert) => {
                (Record::with(&[], t, Layout::Empty), Record::with(slice(raw.new), t, Layout::Full))
            }
            (_, Op::Delete) => {
                (Record::with(slice(raw.old), t, Layout::Full), Record::with(&[], t, Layout::Empty))
            }
            (Kind::Changeset, Op::Update) => {
                (Record::with(slice(raw.old), t, Layout::Full), Record::with(slice(raw.new), t, Layout::Full))
            }
        };
        let change = Change {
            table: t,
            op: raw.op,
            indirect: raw.indirect,
            old,
            new,
            raw: bytes.get(self.pos..raw.end).unwrap_or_default(),
            index: self.index,
        };
        self.pos = raw.end;
        self.index += 1;
        Some(change)
    }
}

/// One change to one row.
#[derive(Clone, Copy)]
pub struct Change<'a> {
    table: Table<'a>,
    op: Op,
    indirect: bool,
    old: Record<'a>,
    new: Record<'a>,
    raw: &'a [u8],
    index: usize,
}

impl<'a> Change<'a> {
    /// The table this change belongs to.
    pub fn table(&self) -> Table<'a> {
        self.table
    }

    /// Insert, update or delete.
    pub fn op(&self) -> Op {
        self.op
    }

    /// Whether SQLite recorded the change as indirect (made by a trigger or foreign-key action).
    pub fn indirect(&self) -> bool {
        self.indirect
    }

    /// The values before the change: the whole row for a delete, the key and the changed columns' old
    /// values for an update, nothing for an insert.
    pub fn old(&self) -> Record<'a> {
        self.old
    }

    /// The values after the change: the whole row for an insert, the changed columns' new values for an
    /// update, nothing for a delete.
    #[allow(clippy::new_ret_no_self)] // old() and new() name the two sides of a change
    pub fn new(&self) -> Record<'a> {
        self.new
    }

    /// The primary-key values in key order.
    pub fn pk(&self) -> Vec<Value<'a>> {
        self.table
            .primary_key()
            .into_iter()
            .filter_map(|c| self.old.get(c).or_else(|| self.new.get(c)))
            .collect()
    }

    /// The position of this change in the whole changeset, from 0.
    pub fn index(&self) -> usize {
        self.index
    }

    pub(crate) fn raw(&self) -> &'a [u8] {
        self.raw
    }
}

impl fmt::Debug for Change<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Change")
            .field("table", &self.table.name)
            .field("op", &self.op)
            .field("indirect", &self.indirect)
            .field("old", &self.old)
            .field("new", &self.new)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    /// One value per column.
    Full,
    /// No values.
    Empty,
    /// Only the key columns' values, packed in column order (patchset delete).
    Keys,
    /// One value per column, of which only key (`keys`) or only non-key columns are shown (patchset update).
    Masked { keys: bool },
}

/// The old or new values of a change, one `Option<Value>` per column; `None` means the column is not part
/// of the change.
#[derive(Clone, Copy)]
pub struct Record<'a> {
    bytes: &'a [u8],
    table: Table<'a>,
    layout: Layout,
}

impl<'a> Record<'a> {
    fn with(bytes: &'a [u8], table: Table<'a>, layout: Layout) -> Self {
        Self { bytes, table, layout }
    }

    /// The value of `column`, or `None` when the column is not part of this record.
    pub fn get(&self, column: usize) -> Option<Value<'a>> {
        self.iter().nth(column).flatten()
    }

    /// The number of columns.
    pub fn len(&self) -> usize {
        self.table.columns
    }

    /// Whether the table has no columns; never true for a parsed changeset.
    pub fn is_empty(&self) -> bool {
        self.table.columns == 0
    }

    /// Whether no column has a value in this record.
    pub fn is_unset(&self) -> bool {
        self.iter().all(|v| v.is_none())
    }

    /// One entry per column.
    pub fn iter(&self) -> RecordIter<'a> {
        RecordIter { record: *self, pos: 0, column: 0 }
    }
}

impl<'a> IntoIterator for &Record<'a> {
    type Item = Option<Value<'a>>;
    type IntoIter = RecordIter<'a>;

    fn into_iter(self) -> RecordIter<'a> {
        self.iter()
    }
}

impl<'a> IntoIterator for Record<'a> {
    type Item = Option<Value<'a>>;
    type IntoIter = RecordIter<'a>;

    fn into_iter(self) -> RecordIter<'a> {
        self.iter()
    }
}

impl fmt::Debug for Record<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// Iterator over the columns of a [`Record`].
#[derive(Clone)]
pub struct RecordIter<'a> {
    record: Record<'a>,
    pos: usize,
    column: usize,
}

impl<'a> Iterator for RecordIter<'a> {
    type Item = Option<Value<'a>>;

    fn next(&mut self) -> Option<Option<Value<'a>>> {
        let r = &self.record;
        if self.column >= r.table.columns {
            return None;
        }
        let column = self.column;
        self.column += 1;
        let is_pk = r.table.is_pk(column);
        if r.layout == Layout::Empty || (r.layout == Layout::Keys && !is_pk) {
            return Some(None);
        }
        let (v, next) = read::value(r.bytes, self.pos).ok()?;
        self.pos = next;
        Some(match r.layout {
            Layout::Masked { keys } if keys != is_pk => None,
            _ => v,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.record.table.columns.saturating_sub(self.column);
        (n, Some(n))
    }
}

impl ExactSizeIterator for RecordIter<'_> {}

#[cfg(test)]
mod tests;
