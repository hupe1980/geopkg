//! Writing the session format (layout in [`super::read`], research R1).

use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, ErrorKind, Result};
use crate::value::Value;
use crate::varint;

use super::read::MAX_COLUMNS;
use super::{Change, Kind, Op, Table};

struct Current {
    name: String,
    columns: usize,
    pk: Vec<u8>,
}

/// Writes changesets and patchsets, checking every change against its table.
///
/// Values are given in column order. A change refers to the most recent [`Builder::table`]; a new call starts
/// the next table block.
///
/// ```
/// use geopkg::{Builder, Value};
/// # fn main() -> Result<(), geopkg::Error> {
/// let bytes = Builder::changeset()
///     .table("roads", 3, &[0])? // columns fid, name, lanes; key: fid
///     .insert(&[7.into(), "Ring".into(), 2.into()])?
///     .update(&[Some(3.into()), None, Some(1.into())], &[None, None, Some(2.into())])?
///     .delete(&[4.into(), "Old lane".into(), Value::Null])?
///     .finish();
/// assert_eq!(geopkg::Changeset::parse(&bytes)?.len(), 3);
/// # Ok(()) }
/// ```
pub struct Builder {
    kind: Kind,
    out: Vec<u8>,
    table: Option<Current>,
    count: usize,
}

impl Builder {
    /// A builder for a changeset (old and new values).
    pub fn changeset() -> Self {
        Self { kind: Kind::Changeset, out: Vec::new(), table: None, count: 0 }
    }

    /// A builder for a patchset (keys and new values; old values given to it are dropped).
    pub fn patchset() -> Self {
        Self { kind: Kind::Patchset, ..Self::changeset() }
    }

    /// Changeset or patchset.
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Starts a table block: its name, number of columns, and its primary-key columns in key order.
    ///
    /// # Errors
    ///
    /// An empty name or one containing a zero byte, a column count outside 1..=32767, an empty key, or a key
    /// column out of range or repeated.
    pub fn table(&mut self, name: &str, columns: usize, primary_key: &[usize]) -> Result<&mut Self> {
        let err = |k| Err(Error::new(k).in_table(name));
        if name.is_empty() || name.contains('\0') {
            return err(ErrorKind::InvalidTableName);
        }
        if columns == 0 || columns as u64 > MAX_COLUMNS {
            return err(ErrorKind::InvalidColumnCount(columns as u64));
        }
        if primary_key.is_empty() {
            return err(ErrorKind::NoPrimaryKey);
        }
        let mut pk = alloc::vec![0u8; columns];
        for (position, &column) in primary_key.iter().enumerate() {
            let flag = u8::try_from(position + 1);
            match (pk.get_mut(column), flag) {
                (Some(slot @ 0), Ok(flag)) => *slot = flag,
                _ => return err(ErrorKind::InvalidPrimaryKey).map_err(|e: Error| e.in_column(column)),
            }
        }
        self.start(name, columns, pk);
        Ok(self)
    }

    /// Starts a table block with exactly the header of `table` (its key positions included).
    pub fn table_like(&mut self, table: &Table<'_>) -> &mut Self {
        self.start(table.name(), table.columns(), table.pk_flags().to_vec());
        self
    }

    fn start(&mut self, name: &str, columns: usize, pk: Vec<u8>) {
        self.out.push(match self.kind {
            Kind::Changeset => b'T',
            Kind::Patchset => b'P',
        });
        varint::write(&mut self.out, columns as u64);
        self.out.extend_from_slice(&pk);
        self.out.extend_from_slice(name.as_bytes());
        self.out.push(0);
        self.table = Some(Current { name: String::from(name), columns, pk });
    }

    /// Adds an insert with every column's value.
    ///
    /// # Errors
    ///
    /// No table, or a value count other than the table's column count.
    pub fn insert(&mut self, new: &[Value<'_>]) -> Result<&mut Self> {
        let new: Vec<Option<Value<'_>>> = new.iter().copied().map(Some).collect();
        self.entry(Op::Insert, false, &[], &new)
    }

    /// Adds a delete with every column's old value (a patchset keeps only the key).
    ///
    /// # Errors
    ///
    /// No table, or a value count other than the table's column count.
    pub fn delete(&mut self, old: &[Value<'_>]) -> Result<&mut Self> {
        let old: Vec<Option<Value<'_>>> = old.iter().copied().map(Some).collect();
        self.entry(Op::Delete, false, &old, &[])
    }

    /// Adds an update: `old` holds the key and the old value of each changed column, `new` the new value of
    /// each changed column; every other entry is `None`.
    ///
    /// # Errors
    ///
    /// No table, a wrong value count, a missing key value, a changed key column, no changed column, or (in a
    /// changeset) a column with an old but no new value or the reverse.
    pub fn update(&mut self, old: &[Option<Value<'_>>], new: &[Option<Value<'_>>]) -> Result<&mut Self> {
        self.entry(Op::Update, false, old, new)
    }

    /// Copies a change, starting a block for its table when the current one differs.
    ///
    /// # Errors
    ///
    /// A patchset change copied into a changeset builder.
    pub fn push(&mut self, change: &Change<'_>) -> Result<&mut Self> {
        let table = change.table();
        let same = self.table.as_ref().is_some_and(|c| {
            c.name == table.name() && c.columns == table.columns() && c.pk == table.pk_flags()
        });
        if !same {
            self.table_like(&table);
        }
        match (self.kind, table.kind()) {
            (a, b) if a == b => {
                self.out.extend_from_slice(change.raw());
                self.count += 1;
                Ok(self)
            }
            (Kind::Changeset, Kind::Patchset) => {
                Err(Error::new(ErrorKind::Patchset).in_table(table.name()).in_change(self.count))
            }
            _ => {
                let old: Vec<_> = change.old().iter().collect();
                let new: Vec<_> = change.new().iter().collect();
                self.entry(change.op(), change.indirect(), &old, &new)
            }
        }
    }

    /// The finished bytes; the builder is empty afterwards.
    pub fn finish(&mut self) -> Vec<u8> {
        self.table = None;
        self.count = 0;
        core::mem::take(&mut self.out)
    }

    /// Adds one change after checking it against the current table.
    pub(crate) fn entry(
        &mut self,
        op: Op,
        indirect: bool,
        old: &[Option<Value<'_>>],
        new: &[Option<Value<'_>>],
    ) -> Result<&mut Self> {
        let t = check(self.kind, self.table.as_ref(), self.count, op, old, new)?;
        let is_pk = |c: usize| t.pk.get(c).is_some_and(|&f| f != 0);
        let out = &mut self.out;
        out.push(match op {
            Op::Insert => 0x12,
            Op::Update => 0x17,
            Op::Delete => 0x09,
        });
        out.push(u8::from(indirect));
        match (self.kind, op) {
            (_, Op::Insert) => put_all(out, new.iter().copied()),
            (Kind::Changeset, Op::Delete) => put_all(out, old.iter().copied()),
            (Kind::Patchset, Op::Delete) => {
                put_all(out, old.iter().enumerate().filter(|(c, _)| is_pk(*c)).map(|(_, v)| *v));
            }
            (Kind::Changeset, Op::Update) => {
                put_all(out, old.iter().copied());
                put_all(out, new.iter().enumerate().map(|(c, v)| if is_pk(c) { None } else { *v }));
            }
            (Kind::Patchset, Op::Update) => put_all(
                out,
                (0..t.columns).map(|c| if is_pk(c) { old.get(c) } else { new.get(c) }.copied().flatten()),
            ),
        }
        self.count += 1;
        Ok(self)
    }
}

/// Checks change number `index` against the current table and returns the table.
fn check<'t>(
    kind: Kind,
    table: Option<&'t Current>,
    index: usize,
    op: Op,
    old: &[Option<Value<'_>>],
    new: &[Option<Value<'_>>],
) -> Result<&'t Current> {
    let t = table.ok_or_else(|| Error::new(ErrorKind::NoTable).in_change(index))?;
    let fail = |k: ErrorKind, column: Option<usize>| -> Error {
        let e = Error::new(k).in_table(&t.name).in_change(index);
        match column {
            Some(c) => e.in_column(c),
            None => e,
        }
    };
    let n = t.columns;
    let is_pk = |c: usize| t.pk.get(c).is_some_and(|&f| f != 0);
    let len_check = |r: &[Option<Value<'_>>]| {
        if r.len() == n {
            Ok(())
        } else {
            Err(fail(ErrorKind::WrongValueCount { expected: n, found: r.len() }, None))
        }
    };
    let all_defined = |r: &[Option<Value<'_>>], keys_only: bool| match r
        .iter()
        .enumerate()
        .find(|(c, v)| v.is_none() && (!keys_only || is_pk(*c)))
    {
        Some((c, _)) => Err(fail(ErrorKind::UndefinedValue, Some(c))),
        None => Ok(()),
    };
    match op {
        Op::Insert => {
            len_check(new)?;
            all_defined(new, false)?;
        }
        Op::Delete => {
            len_check(old)?;
            all_defined(old, kind == Kind::Patchset)?;
        }
        Op::Update => {
            len_check(old)?;
            len_check(new)?;
            let mut changed = false;
            for c in 0..n {
                let (o, v) = (old.get(c).copied().flatten(), new.get(c).copied().flatten());
                if is_pk(c) {
                    if o.is_none() {
                        return Err(fail(ErrorKind::UndefinedValue, Some(c)));
                    }
                    if v.is_some_and(|v| Some(v) != o) {
                        return Err(fail(ErrorKind::InvalidUpdate, Some(c)));
                    }
                } else {
                    if kind == Kind::Changeset && o.is_some() != v.is_some() {
                        return Err(fail(ErrorKind::UndefinedValue, Some(c)));
                    }
                    changed |= v.is_some();
                }
            }
            if !changed {
                return Err(fail(ErrorKind::InvalidUpdate, None));
            }
        }
    }
    Ok(t)
}

impl core::fmt::Debug for Builder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Builder")
            .field("kind", &self.kind)
            .field("table", &self.table.as_ref().map(|t| t.name.as_str()))
            .field("changes", &self.count)
            .finish_non_exhaustive()
    }
}

/// Writes values in order.
fn put_all<'v>(out: &mut Vec<u8>, values: impl Iterator<Item = Option<Value<'v>>>) {
    for v in values {
        put(out, v);
    }
}

/// Writes one value: `None` is the undefined marker.
pub(crate) fn put(out: &mut Vec<u8>, v: Option<Value<'_>>) {
    match v {
        None => out.push(0x00),
        Some(Value::Integer(i)) => {
            out.push(0x01);
            out.extend_from_slice(&i.to_be_bytes());
        }
        Some(Value::Real(r)) => {
            out.push(0x02);
            out.extend_from_slice(&r.to_bits().to_be_bytes());
        }
        Some(Value::Text(t)) => {
            out.push(0x03);
            varint::write(out, t.len() as u64);
            out.extend_from_slice(t);
        }
        Some(Value::Blob(b)) => {
            out.push(0x04);
            varint::write(out, b.len() as u64);
            out.extend_from_slice(b);
        }
        Some(Value::Null) => out.push(0x05),
    }
}
