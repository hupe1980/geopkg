//! Records: the values of one row.
//!
//! SQLite "Database File Format" §2.1 "Record Format": a header-size varint (counting itself), one serial
//! type varint per column, then the values. Serial types: 0 NULL; 1, 2, 3, 4, 5, 6 big-endian
//! two's-complement integers of 1, 2, 3, 4, 6, 8 bytes; 7 a big-endian IEEE 754 double; 8 and 9 the integers
//! 0 and 1 (schema format 4); 10 and 11 reserved, never in a well-formed file; N ≥ 12 even a blob of
//! (N−12)/2 bytes; N ≥ 13 odd text of (N−13)/2 bytes. "Datatypes In SQLite" §3.1 "Determination Of Column
//! Affinity" and its note on REAL: a whole number stored in a REAL column is written as an integer and read
//! back as a float.

use alloc::vec::Vec;

use crate::error::{Error, ErrorKind, Result};
use crate::value::Value;
use crate::varint;

/// Records of up to this many columns keep their layout inline, without an allocation per row.
const INLINE: usize = 12;

/// Where each value of a record lies: its serial type and the offset of its bytes in the payload. Small
/// records keep 32-bit pairs inline (a row moves through iterators by value); anything larger goes to the heap.
#[derive(Clone, Debug)]
pub(crate) enum Layout {
    Inline { len: u8, fields: [(u32, u32); INLINE] },
    Heap(Vec<(u64, usize)>),
}

impl Default for Layout {
    fn default() -> Self {
        Self::Inline { len: 0, fields: [(0, 0); INLINE] }
    }
}

/// Calls `field` with the serial type and payload offset of each value in the record header, after checking
/// the value lies within the payload; stops early, returning `false`, when `field` does.
#[inline]
fn walk(payload: &[u8], mut field: impl FnMut(u64, usize) -> bool) -> Result<bool> {
    let bad = |why| Error::new(ErrorKind::InvalidRecord(why));
    let (header_len, mut pos) = varint::read(payload, 0).ok_or_else(|| bad("the header size is cut off"))?;
    let header_len = usize::try_from(header_len)
        .ok()
        .filter(|&h| h >= pos && h <= payload.len())
        .ok_or_else(|| bad("the header size leaves the payload"))?;
    let mut body = header_len;
    while pos < header_len {
        // Most serial types fit one byte: a varint byte below 0x80 is the last (§1.6).
        let (t, next) = match payload.get(pos) {
            Some(&b) if b < 0x80 => (u64::from(b), pos + 1),
            _ => varint::read(payload, pos).ok_or_else(|| bad("a serial type is cut off"))?,
        };
        if next > header_len {
            return Err(bad("a serial type crosses the end of the header"));
        }
        pos = next;
        let n = size(t)?;
        if !field(t, body) {
            return Ok(false);
        }
        body = body
            .checked_add(n)
            .filter(|&e| e <= payload.len())
            .ok_or_else(|| bad("a value leaves the payload"))?;
    }
    Ok(true)
}

/// Whether the values the header describes end where the payload does: a record is its header and its values,
/// nothing after them ("Database File Format" §2.1).
pub(crate) fn exact(payload: &[u8]) -> bool {
    let mut end = 0;
    let read = walk(payload, |t, at| {
        end = at + size(t).unwrap_or(0);
        true
    });
    let header = varint::read(payload, 0).and_then(|(h, _)| usize::try_from(h).ok()).unwrap_or(0);
    read.is_ok() && end.max(header) == payload.len()
}

/// The byte length of a value with serial type `t`.
fn size(t: u64) -> Result<usize> {
    Ok(match t {
        0 | 8 | 9 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 4,
        5 => 6,
        6 | 7 => 8,
        10 | 11 => return Err(Error::new(ErrorKind::InvalidRecord("serial types 10 and 11 are reserved"))),
        n => usize::try_from((n - 12) / 2)
            .map_err(|_| Error::new(ErrorKind::InvalidRecord("value too long")))?,
    })
}

impl Layout {
    /// Reads the record header and checks every value lies within the payload.
    pub(crate) fn parse(payload: &[u8]) -> Result<Self> {
        let mut fields = [(0, 0); INLINE];
        let mut len = 0usize;
        let fits = walk(payload, |t, at| {
            let (Some(slot), Ok(t), Ok(at)) = (fields.get_mut(len), u32::try_from(t), u32::try_from(at))
            else {
                return false;
            };
            *slot = (t, at);
            len += 1;
            true
        })?;
        if fits {
            return Ok(Self::Inline { len: u8::try_from(len).unwrap_or(u8::MAX), fields });
        }
        let mut heap = Vec::new();
        walk(payload, |t, at| {
            heap.push((t, at));
            true
        })?;
        Ok(Self::Heap(heap))
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => usize::from(*len),
            Self::Heap(fields) => fields.len(),
        }
    }

    /// The value of field `i`, as stored.
    pub(crate) fn value<'p>(&self, payload: &'p [u8], i: usize) -> Result<Value<'p>> {
        let missing = || Error::new(ErrorKind::InvalidRecord("no such field"));
        let (t, at) = match self {
            Self::Inline { len, fields } => {
                let &(t, at) = fields.get(..usize::from(*len)).and_then(|f| f.get(i)).ok_or_else(missing)?;
                (u64::from(t), at as usize)
            }
            Self::Heap(fields) => *fields.get(i).ok_or_else(missing)?,
        };
        decode(payload, t, at)
    }
}

/// Decodes the value of serial type `t` at `at`; [`Layout::parse`] checked the bounds.
pub(crate) fn decode(payload: &[u8], t: u64, at: usize) -> Result<Value<'_>> {
    let n = size(t)?;
    let bytes = payload
        .get(at..at.saturating_add(n))
        .ok_or_else(|| Error::new(ErrorKind::InvalidRecord("a value leaves the payload")))?;
    Ok(match t {
        0 => Value::Null,
        1..=6 => {
            // Sign-extend a big-endian integer of n bytes.
            let mut v: i64 = if bytes.first().is_some_and(|&b| b & 0x80 != 0) { -1 } else { 0 };
            for &b in bytes {
                v = (v << 8) | i64::from(b);
            }
            Value::Integer(v)
        }
        7 => {
            let b =
                <[u8; 8]>::try_from(bytes).map_err(|_| Error::new(ErrorKind::InvalidRecord("short real")))?;
            Value::Real(f64::from_be_bytes(b))
        }
        8 => Value::Integer(0),
        9 => Value::Integer(1),
        t if t % 2 == 0 => Value::Blob(bytes),
        _ => Value::Text(bytes),
    })
}

/// Column affinity by declared type ("Datatypes In SQLite" §3.1, rules in order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Affinity {
    /// The type contains `INT`.
    Integer,
    /// The type contains `CHAR`, `CLOB` or `TEXT`.
    Text,
    /// The type contains `BLOB`, or there is none.
    Blob,
    /// The type contains `REAL`, `FLOA` or `DOUB`.
    Real,
    /// Any other type.
    Numeric,
}

impl Affinity {
    /// The affinity of a declared type.
    pub fn of(declared: &str) -> Self {
        let t = declared.to_ascii_uppercase();
        if t.contains("INT") {
            Self::Integer
        } else if t.contains("CHAR") || t.contains("CLOB") || t.contains("TEXT") {
            Self::Text
        } else if t.contains("BLOB") || t.trim().is_empty() {
            Self::Blob
        } else if t.contains("REAL") || t.contains("FLOA") || t.contains("DOUB") {
            Self::Real
        } else {
            Self::Numeric
        }
    }
}

/// A stored value as SQLite returns it: an integer in a REAL column reads as a float.
#[allow(clippy::cast_precision_loss)]
pub(crate) fn apply(affinity: Affinity, v: Value<'_>) -> Value<'_> {
    match (affinity, v) {
        (Affinity::Real, Value::Integer(i)) => Value::Real(i as f64),
        _ => v,
    }
}
