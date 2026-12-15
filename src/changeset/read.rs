//! Decoding the session format.
//!
//! What each operation carries comes from SQLite's session extension documentation (sessionintro.html §2.1
//! "Changesets and Patchsets"); the byte layout is not documented there and was established by observing
//! `sqlite3` and geodiff output (research R1):
//!
//! - table header: `'T'` or `'P'`, varint column count, one primary-key byte per column (0, or the column's
//!   1-based position in the key), the table name terminated by a zero byte;
//! - change: operation (`0x12` INSERT, `0x17` UPDATE, `0x09` DELETE), indirect flag, then records;
//! - value: type byte `0x00` undefined, `0x01` integer and `0x02` real (8 bytes big-endian), `0x03` text and
//!   `0x04` blob (varint length, bytes), `0x05` NULL.
//!
//! Every length and count is checked against the rest of the input before it is used, and nothing is
//! allocated from a count read from the input.

use crate::error::{Error, ErrorKind, Result};
use crate::value::Value;
use crate::varint;

use super::{Kind, Op};

pub(crate) const MAX_COLUMNS: u64 = 32_767;

/// A decoded table header.
pub(crate) struct Header<'a> {
    pub(crate) kind: Kind,
    pub(crate) columns: usize,
    pub(crate) pk: &'a [u8],
    pub(crate) name: &'a str,
    pub(crate) end: usize,
}

pub(crate) fn header(buf: &[u8], pos: usize) -> Result<Header<'_>> {
    let marker = *buf.get(pos).ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, pos))?;
    let kind = match marker {
        b'T' => Kind::Changeset,
        b'P' => Kind::Patchset,
        b => return Err(Error::at(ErrorKind::InvalidTableMarker(b), pos)),
    };
    let (columns, at) =
        varint::read(buf, pos + 1).ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, pos + 1))?;
    if columns == 0 || columns > MAX_COLUMNS {
        return Err(Error::at(ErrorKind::InvalidColumnCount(columns), pos + 1));
    }
    #[allow(clippy::cast_possible_truncation)] // at most MAX_COLUMNS
    let columns = columns as usize;
    let pk = buf.get(at..at + columns).ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, buf.len()))?;
    for (i, &flag) in pk.iter().enumerate() {
        if usize::from(flag) > columns {
            return Err(Error::at(ErrorKind::InvalidPrimaryKeyFlag(flag), at + i));
        }
    }
    if pk.iter().all(|&f| f == 0) {
        return Err(Error::at(ErrorKind::NoPrimaryKey, at));
    }
    let name_at = at + columns;
    let rest = buf.get(name_at..).unwrap_or_default();
    let len = rest
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| Error::at(ErrorKind::UnterminatedTableName, name_at))?;
    let name = rest
        .get(..len)
        .and_then(|n| core::str::from_utf8(n).ok())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| Error::at(ErrorKind::InvalidTableName, name_at))?;
    Ok(Header { kind, columns, pk, name, end: name_at + len + 1 })
}

/// Decodes one value; `None` is the undefined marker.
pub(crate) fn value(buf: &[u8], pos: usize) -> Result<(Option<Value<'_>>, usize)> {
    let t = *buf.get(pos).ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, pos))?;
    let fixed = |pos: usize| -> Result<[u8; 8]> {
        buf.get(pos + 1..pos + 9)
            .and_then(|b| <[u8; 8]>::try_from(b).ok())
            .ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, pos + 1))
    };
    Ok(match t {
        0x00 => (None, pos + 1),
        0x01 => (Some(Value::Integer(i64::from_be_bytes(fixed(pos)?))), pos + 9),
        0x02 => (Some(Value::Real(f64::from_bits(u64::from_be_bytes(fixed(pos)?)))), pos + 9),
        0x03 | 0x04 => {
            let (len, at) =
                varint::read(buf, pos + 1).ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, pos + 1))?;
            let bytes = usize::try_from(len)
                .ok()
                .and_then(|l| buf.get(at..at.checked_add(l)?))
                .ok_or_else(|| Error::at(ErrorKind::LengthTooLarge(len), pos + 1))?;
            let v = if t == 0x03 { Value::Text(bytes) } else { Value::Blob(bytes) };
            (Some(v), at + bytes.len())
        }
        0x05 => (Some(Value::Null), pos + 1),
        b => return Err(Error::at(ErrorKind::InvalidValueType(b), pos)),
    })
}

/// Skips a record of `n` values; `required(i)` says whether value `i` must be defined.
pub(crate) fn record(
    buf: &[u8],
    mut pos: usize,
    n: usize,
    required: impl Fn(usize) -> bool,
) -> Result<usize> {
    for i in 0..n {
        let (v, next) = value(buf, pos).map_err(|e| e.in_column(i))?;
        if v.is_none() && required(i) {
            return Err(Error::at(ErrorKind::UndefinedValue, pos).in_column(i));
        }
        pos = next;
    }
    Ok(pos)
}

/// The byte ranges of one change.
pub(crate) struct Raw {
    pub(crate) op: Op,
    pub(crate) indirect: bool,
    /// Old record (or the single patchset record), start and end.
    pub(crate) old: (usize, usize),
    /// New record, start and end.
    pub(crate) new: (usize, usize),
    pub(crate) end: usize,
}

pub(crate) fn change(buf: &[u8], pos: usize, h: &Header<'_>) -> Result<Raw> {
    let op_byte = *buf.get(pos).ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, pos))?;
    let op = match op_byte {
        0x12 => Op::Insert,
        0x17 => Op::Update,
        0x09 => Op::Delete,
        b => return Err(Error::at(ErrorKind::InvalidOperation(b), pos)),
    };
    let indirect = match *buf.get(pos + 1).ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, pos + 1))? {
        0 => false,
        1 => true,
        b => return Err(Error::at(ErrorKind::InvalidIndirectFlag(b), pos + 1)),
    };
    let start = pos + 2;
    let n = h.columns;
    let is_pk = |i: usize| h.pk.get(i).is_some_and(|&f| f != 0);
    let (old, new) = match (h.kind, op) {
        (_, Op::Insert) => {
            let end = record(buf, start, n, |_| true)?;
            ((start, start), (start, end))
        }
        (Kind::Changeset, Op::Delete) => {
            let end = record(buf, start, n, |_| true)?;
            ((start, end), (end, end))
        }
        (Kind::Patchset, Op::Delete) => {
            let keys = h.pk.iter().filter(|&&f| f != 0).count();
            let end = record(buf, start, keys, |_| true)?;
            ((start, end), (end, end))
        }
        (Kind::Changeset, Op::Update) => {
            let mid = record(buf, start, n, is_pk)?;
            let end = record(buf, mid, n, |_| false)?;
            ((start, mid), (mid, end))
        }
        (Kind::Patchset, Op::Update) => {
            let end = record(buf, start, n, is_pk)?;
            ((start, end), (start, end))
        }
    };
    Ok(Raw { op, indirect, old, new, end: new.1.max(old.1) })
}

/// Whether the byte at `pos` starts a table header, i.e. the current table's changes end there.
pub(crate) fn at_header(buf: &[u8], pos: usize) -> bool {
    matches!(buf.get(pos), None | Some(b'T' | b'P'))
}
