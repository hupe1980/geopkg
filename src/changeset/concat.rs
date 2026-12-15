//! Combining changesets.
//!
//! SQLite session documentation, "Add A Changeset To A Changegroup" (`session/sqlite3changegroup_add.html`):
//! two changes to the same row (same table and primary key) become one, as the table there defines; a
//! changeset and a patchset are not combined; a table must keep its columns and key. A row whose combined
//! change leaves it as it was is dropped.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::error::{Error, ErrorKind, Result};
use crate::value::Value;

use super::{Builder, Change, Changeset, Kind, Op, Table};

/// Sets one column's value; positions beyond the row are ignored.
pub(crate) fn set<'a>(row: &mut [Option<Value<'a>>], col: usize, v: Option<Value<'a>>) {
    if let Some(slot) = row.get_mut(col) {
        *slot = v;
    }
}

pub(crate) struct Row<'a> {
    /// `None`: the row's changes cancelled out.
    pub(crate) op: Option<Op>,
    pub(crate) indirect: bool,
    pub(crate) old: Vec<Option<Value<'a>>>,
    pub(crate) new: Vec<Option<Value<'a>>>,
}

impl<'a> Row<'a> {
    pub(crate) fn of(change: &Change<'a>) -> Self {
        Self {
            op: Some(change.op()),
            indirect: change.indirect(),
            old: change.old().iter().collect(),
            new: change.new().iter().collect(),
        }
    }
}

pub(crate) struct Block<'a> {
    pub(crate) table: Table<'a>,
    pub(crate) rows: Vec<Row<'a>>,
    pub(crate) index: BTreeMap<Vec<Value<'a>>, usize>,
}

/// Rows of every table, in first-seen order, indexed by table name and key.
#[derive(Default)]
pub(crate) struct Rows<'a> {
    pub(crate) blocks: Vec<Block<'a>>,
    by_name: BTreeMap<&'a str, usize>,
}

impl<'a> Rows<'a> {
    /// The block for `table`; an error when the name is known with another layout.
    pub(crate) fn block(&mut self, table: Table<'a>) -> Result<&mut Block<'a>> {
        let i = self.by_name.get(table.name()).copied().unwrap_or_else(|| {
            self.blocks.push(Block { table, rows: Vec::new(), index: BTreeMap::new() });
            self.by_name.insert(table.name(), self.blocks.len() - 1);
            self.blocks.len() - 1
        });
        let block = self.blocks.get_mut(i).ok_or_else(|| Error::new(ErrorKind::SchemaMismatch))?;
        if !block.table.same_layout(&table) {
            return Err(Error::new(ErrorKind::SchemaMismatch).in_table(table.name()));
        }
        Ok(block)
    }

    /// Writes every row that still changes something.
    pub(crate) fn write(&self, kind: Kind) -> Result<Vec<u8>> {
        let mut b = match kind {
            Kind::Changeset => Builder::changeset(),
            Kind::Patchset => Builder::patchset(),
        };
        for block in &self.blocks {
            let mut started = false;
            for row in &block.rows {
                let Some(op) = row.op else { continue };
                if !started {
                    b.table_like(&block.table);
                    started = true;
                }
                b.entry(op, row.indirect, &row.old, &row.new)?;
            }
        }
        Ok(b.finish())
    }
}

/// Combines changesets into one with the same effect as applying them in order.
///
/// ```
/// use geopkg::{Builder, Changeset};
/// # fn main() -> Result<(), geopkg::Error> {
/// let a = Builder::changeset().table("t", 2, &[0])?.insert(&[1.into(), "x".into()])?.finish();
/// let b = Builder::changeset().table("t", 2, &[0])?.update(&[Some(1.into()), Some("x".into())], &[None, Some("y".into())])?.finish();
/// let both = geopkg::concat(&[Changeset::parse(&a)?, Changeset::parse(&b)?])?;
/// let both = Changeset::parse(&both)?;
/// assert_eq!(both.len(), 1); // one insert, already with "y"
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// Changesets mixed with patchsets, or a table appearing with different columns or keys.
pub fn concat(parts: &[Changeset<'_>]) -> Result<Vec<u8>> {
    let mut kind = None;
    for part in parts.iter().filter(|p| !p.is_empty()) {
        if *kind.get_or_insert(part.kind()) != part.kind() {
            return Err(Error::new(ErrorKind::MixedKinds));
        }
    }
    let kind = kind.unwrap_or(Kind::Changeset);
    let mut rows = Rows::default();
    for part in parts {
        for change in part.changes() {
            let block = rows.block(change.table())?;
            let key = change.pk();
            match block.index.get(&key) {
                None => {
                    block.index.insert(key, block.rows.len());
                    block.rows.push(Row::of(&change));
                }
                Some(&i) => {
                    let table = block.table;
                    if let Some(row) = block.rows.get_mut(i) {
                        merge(row, &change, &table, kind);
                    }
                }
            }
        }
    }
    rows.write(kind)
}

fn merge<'a>(row: &mut Row<'a>, c: &Change<'a>, table: &Table<'a>, kind: Kind) {
    let indirect = row.indirect && c.indirect();
    let Some(op) = row.op else {
        *row = Row::of(c);
        return;
    };
    let n = table.columns();
    match (op, c.op()) {
        (Op::Insert, Op::Update) => {
            for (slot, v) in row.new.iter_mut().zip(c.new().iter()) {
                if v.is_some() {
                    *slot = v;
                }
            }
        }
        (Op::Insert, Op::Delete) => row.op = None,
        (Op::Update, Op::Update) => {
            for (col, (o, v)) in c.old().iter().zip(c.new().iter()).enumerate() {
                if table.is_pk(col) || v.is_none() {
                    continue;
                }
                if let (Some(old), Some(new)) = (row.old.get_mut(col), row.new.get_mut(col)) {
                    if new.is_none() {
                        *old = o;
                    }
                    *new = v;
                }
            }
            if kind == Kind::Changeset {
                for col in (0..n).filter(|&c| !table.is_pk(c)) {
                    if let (Some(o), Some(v)) = (row.old.get(col), row.new.get(col)) {
                        if o.is_some() && o == v {
                            set(&mut row.old, col, None);
                            set(&mut row.new, col, None);
                        }
                    }
                }
            }
            if (0..n).all(|col| table.is_pk(col) || row.new.get(col).is_none_or(Option::is_none)) {
                row.op = None;
            }
        }
        (Op::Update, Op::Delete) => {
            let mut old: Vec<Option<Value<'a>>> = c.old().iter().collect();
            for (slot, earlier) in old.iter_mut().zip(row.old.iter()) {
                if earlier.is_some() {
                    *slot = *earlier;
                }
            }
            *row = Row { op: Some(Op::Delete), indirect, old, new: alloc::vec![None; n] };
            return;
        }
        (Op::Delete, Op::Insert) => {
            let mut old = alloc::vec![None; n];
            let mut new = alloc::vec![None; n];
            let mut changed = false;
            for (col, v) in c.new().iter().enumerate() {
                let before = row.old.get(col).copied().flatten();
                if table.is_pk(col) {
                    set(&mut old, col, v);
                } else if kind == Kind::Patchset || before != v {
                    set(&mut old, col, before);
                    set(&mut new, col, v);
                    changed = true;
                }
            }
            *row = Row { op: changed.then_some(Op::Update), indirect, old, new };
            return;
        }
        // INSERT+INSERT, UPDATE+INSERT, DELETE+UPDATE, DELETE+DELETE: the second change is ignored.
        _ => return,
    }
    row.indirect = indirect;
}
