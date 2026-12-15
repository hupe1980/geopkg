//! Values as a column stores them, records, and cells with their overflow chains.
//!
//! "Datatypes In SQLite" §3 "Type Affinity": a column with INTEGER or NUMERIC affinity stores well-formed
//! numeric text as a number and a real that is exactly an integer as an integer; REAL stores numbers as reals;
//! TEXT stores numbers as text; BLOB converts nothing. How SQLite spells a real as text (15 significant
//! digits when they give the value back, else 17; an exponent below −4 or from 17 up in `1.0e+20` form; `Inf`)
//! and that `-0.0` stays a real are observed with SQLite 3.55, as is the numeric-text grammar (surrounding
//! spaces allowed, no hexadecimal). geopkg rounds the 17th digit correctly; SQLite's last digit can differ by
//! one (1/3 is `0.33333333333333332` there). SQL NULL replaces a NaN, as SQLite binds one.
//!
//! "Database File Format" §2.1 "Record Format": a header-size varint counting itself, a serial type per value,
//! then the values; integers in the fewest of 1, 2, 3, 4, 6 or 8 bytes, with serial types 8 and 9 for 0 and 1
//! only in schema format 4 (§1.3.10). §1.6: a table leaf cell is the payload size, the rowid, the local
//! payload and the first overflow page; an index cell the payload size, local payload and overflow page; local
//! payload X = U−35 (table leaf) or ((U−12)·64/255)−23 (index), M = ((U−12)·32/255)−23,
//! K = M + (P−M) mod (U−4). §1.7: an overflow page is the next page number and U−4 bytes of payload.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::error::{Error, ErrorKind, Result};
use crate::sqlite::Database;
use crate::sqlite::record::Affinity;
use crate::value::{OwnedValue, Value, exact_int};
use crate::varint;

/// `value` as a column of `affinity` stores it.
pub(crate) fn store(affinity: Affinity, value: Value<'_>) -> OwnedValue {
    let numeric = matches!(affinity, Affinity::Integer | Affinity::Numeric);
    match value {
        Value::Real(r) if r.is_nan() => OwnedValue::Null,
        Value::Real(r) if numeric => integral(r).map_or(OwnedValue::Real(r), OwnedValue::Integer),
        #[allow(clippy::cast_precision_loss)]
        Value::Integer(i) if affinity == Affinity::Real => OwnedValue::Real(i as f64),
        Value::Integer(i) if affinity == Affinity::Text => OwnedValue::Text(i.to_string().into_bytes()),
        Value::Real(r) if affinity == Affinity::Text => OwnedValue::Text(real_text(r).into_bytes()),
        Value::Text(t) if numeric || affinity == Affinity::Real => match parse_number(t) {
            #[allow(clippy::cast_precision_loss)]
            Some(Number::Int(i)) if affinity == Affinity::Real => OwnedValue::Real(i as f64),
            Some(Number::Int(i)) => OwnedValue::Integer(i),
            Some(Number::Real(r)) if numeric => integral(r).map_or(OwnedValue::Real(r), OwnedValue::Integer),
            Some(Number::Real(r)) => OwnedValue::Real(r),
            None => OwnedValue::Text(t.to_vec()),
        },
        v => OwnedValue::from_value(v),
    }
}

/// The integer a real equals, for a numeric column; `-0.0` stays a real.
fn integral(r: f64) -> Option<i64> {
    if r == 0.0 && r.is_sign_negative() {
        return None;
    }
    exact_int(r)
}

enum Number {
    Int(i64),
    Real(f64),
}

/// A well-formed integer or real literal, with surrounding white space.
fn parse_number(text: &[u8]) -> Option<Number> {
    let s = core::str::from_utf8(text).ok()?.trim_matches(|c: char| c.is_ascii_whitespace());
    let body = s.strip_prefix(['+', '-']).unwrap_or(s);
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(i) => (body.get(..i)?, Some(body.get(i + 1..)?)),
        None => (body, None),
    };
    let (int, frac) = match mantissa.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (mantissa, None),
    };
    let digits = |d: &str| d.bytes().all(|b| b.is_ascii_digit());
    if !digits(int) || !frac.is_none_or(digits) || int.is_empty() && frac.is_none_or(str::is_empty) {
        return None;
    }
    if let Some(e) = exponent {
        let e = e.strip_prefix(['+', '-']).unwrap_or(e);
        if e.is_empty() || !digits(e) {
            return None;
        }
    }
    if frac.is_none() && exponent.is_none() {
        if let Ok(i) = s.trim_start_matches('+').parse::<i64>() {
            return Some(Number::Int(i));
        }
    }
    s.trim_start_matches('+').parse::<f64>().ok().map(Number::Real)
}

/// A real as SQLite writes it into a TEXT column.
pub(crate) fn real_text(r: f64) -> String {
    if r.is_infinite() {
        return String::from(if r > 0.0 { "Inf" } else { "-Inf" });
    }
    if r == 0.0 {
        return String::from("0.0");
    }
    let mut sci = alloc::format!("{r:.14e}");
    if sci.parse::<f64>().ok() != Some(r) {
        sci = alloc::format!("{r:.16e}");
    }
    let negative = sci.starts_with('-');
    let (mantissa, exp) = sci.trim_start_matches('-').split_once('e').unwrap_or(("0", "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let mut digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
    }
    let mut out = String::from(if negative { "-" } else { "" });
    let (first, rest) = digits.split_at(1);
    if !(-4..17).contains(&exp) {
        out.push_str(first);
        out.push('.');
        out.push_str(if rest.is_empty() { "0" } else { rest });
        out.push('e');
        out.push(if exp < 0 { '-' } else { '+' });
        let e = exp.unsigned_abs();
        if e < 10 {
            out.push('0');
        }
        out.push_str(&e.to_string());
    } else if exp >= 0 {
        let point = usize::try_from(exp).unwrap_or(0) + 1;
        let (int, frac) = if digits.len() > point { digits.split_at(point) } else { (digits.as_str(), "") };
        out.push_str(int);
        out.extend(core::iter::repeat_n('0', point.saturating_sub(int.len())));
        out.push('.');
        out.push_str(if frac.is_empty() { "0" } else { frac });
    } else {
        out.push_str("0.");
        out.extend(core::iter::repeat_n('0', usize::try_from(-exp - 1).unwrap_or(0)));
        out.push_str(&digits);
    }
    out
}

/// The serial type of a value and the bytes of its body (§2.1).
fn serial(v: &Value<'_>, format4: bool, body: &mut Vec<u8>) -> u64 {
    match *v {
        Value::Null => 0,
        Value::Integer(0) if format4 => 8,
        Value::Integer(1) if format4 => 9,
        Value::Integer(i) => {
            let (t, n) = match i {
                -0x80..=0x7f => (1, 1),
                -0x8000..=0x7fff => (2, 2),
                -0x80_0000..=0x7f_ffff => (3, 3),
                -0x8000_0000..=0x7fff_ffff => (4, 4),
                -0x8000_0000_0000..=0x7fff_ffff_ffff => (5, 6),
                _ => (6, 8),
            };
            body.extend_from_slice(i.to_be_bytes().get(8 - n..).unwrap_or_default());
            t
        }
        Value::Real(r) => {
            body.extend_from_slice(&r.to_be_bytes());
            7
        }
        Value::Text(t) => {
            body.extend_from_slice(t);
            t.len() as u64 * 2 + 13
        }
        Value::Blob(b) => {
            body.extend_from_slice(b);
            b.len() as u64 * 2 + 12
        }
    }
}

/// A record of `values` (§2.1).
pub(crate) fn record<'v>(values: impl IntoIterator<Item = Value<'v>>, format4: bool) -> Vec<u8> {
    let mut types = Vec::with_capacity(16);
    let mut body = Vec::with_capacity(128);
    for v in values {
        varint::write(&mut types, serial(&v, format4, &mut body));
    }
    // The header size counts its own varint.
    let mut size = types.len() + 1;
    while varint_len(size as u64) + types.len() != size {
        size = varint_len(size as u64) + types.len();
    }
    let mut out = Vec::with_capacity(size + body.len());
    varint::write(&mut out, size as u64);
    out.extend_from_slice(&types);
    out.extend_from_slice(&body);
    out
}

/// The bytes of `v` as a varint (§1.6): seven bits a byte, the ninth byte all eight.
pub(crate) fn varint_len(v: u64) -> usize {
    let bits = 64 - v.leading_zeros() as usize;
    if bits > 56 { 9 } else { bits.div_ceil(7).max(1) }
}

/// How many payload bytes a cell keeps on its page (§1.6).
pub(crate) fn local(usable: usize, payload: usize, index: bool) -> usize {
    let x = if index { ((usable - 12) * 64 / 255) - 23 } else { usable - 35 };
    if payload <= x {
        return payload;
    }
    let m = ((usable - 12) * 32 / 255) - 23;
    let k = m + (payload - m) % (usable - 4);
    if k <= x { k } else { m }
}

impl Database {
    /// A leaf cell for `payload`, writing what does not fit the page to new overflow pages. A table cell
    /// carries `rowid`; an index cell (`rowid` `None`) does not.
    pub(crate) fn make_cell(&mut self, rowid: Option<i64>, payload: &[u8]) -> Result<Vec<u8>> {
        let u = self.usable();
        let local = local(u, payload.len(), rowid.is_none());
        let mut cell = Vec::with_capacity(local + 22);
        varint::write(&mut cell, payload.len() as u64);
        if let Some(r) = rowid {
            #[allow(clippy::cast_sign_loss)] // a rowid is stored as the bits of an i64
            varint::write(&mut cell, r as u64);
        }
        let (here, rest) = payload.split_at(local);
        cell.extend_from_slice(here);
        if rest.is_empty() {
            return Ok(cell);
        }
        let chunks: Vec<&[u8]> = rest.chunks(u - 4).collect();
        let mut pages = Vec::with_capacity(chunks.len());
        for _ in &chunks {
            pages.push(self.allocate()?);
        }
        for (i, chunk) in chunks.iter().enumerate() {
            let next = pages.get(i + 1).copied().unwrap_or(0);
            let mut page = alloc::vec![0u8; self.page_size()];
            page.get_mut(..4).unwrap_or_default().copy_from_slice(&next.to_be_bytes());
            page.get_mut(4..4 + chunk.len()).unwrap_or_default().copy_from_slice(chunk);
            self.put_page(pages.get(i).copied().unwrap_or(0), page)?;
        }
        cell.extend_from_slice(&pages.first().copied().unwrap_or(0).to_be_bytes());
        Ok(cell)
    }

    /// The payload of a leaf cell (as [`Database::make_cell`] writes it), its overflow assembled.
    pub(crate) fn cell_payload(&self, cell: &[u8], table: bool) -> Result<Vec<u8>> {
        let (p, mut at) = varint::read(cell, 0).ok_or_else(|| bad("a payload size is cut off"))?;
        if table {
            at = varint::read(cell, at).ok_or_else(|| bad("a rowid is cut off"))?.1;
        }
        let total = usize::try_from(p).map_err(|_| Error::new(ErrorKind::InvalidOverflow))?;
        let u = self.usable();
        let local = local(u, total, !table);
        let here = cell.get(at..at + local).ok_or_else(|| bad("a payload leaves its cell"))?;
        if local == total {
            return Ok(here.to_vec());
        }
        let chain = self.chain(cell, at + local, total - local)?;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(here);
        for n in chain {
            let page = self.page(n)?;
            let take = (total - out.len()).min(u - 4);
            out.extend_from_slice(
                page.get(4..4 + take).ok_or_else(|| Error::new(ErrorKind::InvalidOverflow))?,
            );
        }
        Ok(out)
    }

    /// The overflow pages of a leaf cell, in order: none when its payload fits the page.
    pub(crate) fn overflow(&self, cell: &[u8], table: bool) -> Result<Vec<u32>> {
        let (p, mut at) = varint::read(cell, 0).ok_or_else(|| bad("a payload size is cut off"))?;
        if table {
            at = varint::read(cell, at).ok_or_else(|| bad("a rowid is cut off"))?.1;
        }
        let total = usize::try_from(p).map_err(|_| Error::new(ErrorKind::InvalidOverflow))?;
        let local = local(self.usable(), total, !table);
        if local == total {
            return Ok(Vec::new());
        }
        self.chain(cell, at + local, total - local)
    }

    /// The overflow chain whose first page number is at `cell[at..]`, long enough for `rest` bytes.
    fn chain(&self, cell: &[u8], at: usize, rest: usize) -> Result<Vec<u32>> {
        let overflow = || Error::new(ErrorKind::InvalidOverflow);
        let count = rest.div_ceil(self.usable() - 4);
        if count > self.page_count() as usize {
            return Err(overflow());
        }
        let mut next = crate::sqlite::btree::be32(cell, at).ok_or_else(overflow)?;
        let mut pages = Vec::with_capacity(count);
        for _ in 0..count {
            if next < 2 || next > self.page_count() || pages.contains(&next) {
                return Err(overflow());
            }
            pages.push(next);
            next = crate::sqlite::btree::be32(&self.page(next)?, 0).ok_or_else(overflow)?;
        }
        if next != 0 {
            return Err(overflow());
        }
        Ok(pages)
    }
}

fn bad(why: &'static str) -> Error {
    Error::new(ErrorKind::InvalidPage(why))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_lengths_match_the_encoding() {
        let mut values = alloc::vec![0u64, u64::MAX];
        for shift in 0..64 {
            let v = 1u64 << shift;
            values.extend([v - 1, v, v + 1]);
        }
        for v in values {
            let mut b = Vec::new();
            varint::write(&mut b, v);
            assert_eq!(varint_len(v), b.len(), "{v:#x}");
        }
    }

    #[test]
    fn reals_are_spelled_as_sqlite_spells_them() {
        for (r, s) in [
            (1e20, "1.0e+20"),
            (0.0001, "0.0001"),
            (1e-5, "1.0e-05"),
            (123_456_789_012_345_680.0, "1.2345678901234568e+17"),
            (0.1, "0.1"),
            (1.0, "1.0"),
            (-0.0, "0.0"),
            (2.5e-300, "2.5e-300"),
            (1.0 / 3.0, "0.33333333333333331"),
            (1e16, "10000000000000000.0"),
            (1e17, "1.0e+17"),
            (123_456_789_012_345.6, "123456789012345.59"),
            (0.1 + 0.2, "0.30000000000000004"),
            (-1.5, "-1.5"),
            (f64::INFINITY, "Inf"),
        ] {
            assert_eq!(real_text(r), s, "{r:?}");
        }
    }

    #[test]
    fn affinity_converts_as_sqlite_does() {
        use OwnedValue as O;
        let int = |v| store(Affinity::Integer, v);
        assert_eq!(int(Value::Text(b" 12 ")), O::Integer(12));
        assert_eq!(int(Value::Text(b"1e3")), O::Integer(1000));
        assert_eq!(int(Value::Text(b"0x10")), O::Text(b"0x10".to_vec()));
        assert_eq!(int(Value::Text(b".5")), O::Real(0.5));
        assert_eq!(int(Value::Text(b"1.")), O::Integer(1));
        assert_eq!(int(Value::Text(b"+3")), O::Integer(3));
        assert_eq!(int(Value::Text(b"")), O::Text(Vec::new()));
        assert_eq!(int(Value::Text(b"12a")), O::Text(b"12a".to_vec()));
        assert_eq!(int(Value::Text(b"9223372036854775808")), O::Real(9_223_372_036_854_775_808.0));
        assert_eq!(int(Value::Real(1e20)), O::Real(1e20));
        assert!(matches!(int(Value::Real(-0.0)), O::Real(r) if r.is_sign_negative()));
        assert_eq!(int(Value::Real(f64::NAN)), O::Null);
        assert_eq!(store(Affinity::Real, Value::Text(b"12")), O::Real(12.0));
        assert_eq!(store(Affinity::Real, Value::Integer(3)), O::Real(3.0));
        assert_eq!(store(Affinity::Text, Value::Integer(-7)), O::Text(b"-7".to_vec()));
        assert_eq!(store(Affinity::Blob, Value::Text(b"5")), O::Text(b"5".to_vec()));
    }

    #[test]
    fn records_read_back() {
        let values = [
            Value::Null,
            Value::Integer(0),
            Value::Integer(1),
            Value::Integer(-129),
            Value::Integer(1 << 40),
            Value::Integer(i64::MIN),
            Value::Real(2.5),
            Value::Text(b"oak"),
            Value::Blob(&[0, 1]),
        ];
        let rec = record(values, true);
        let layout = crate::sqlite::record::Layout::parse(&rec).unwrap();
        for (i, v) in values.iter().enumerate() {
            assert_eq!(layout.value(&rec, i).unwrap(), *v);
        }
        // A header of 200 serial types needs a two-byte size.
        let long = record(core::iter::repeat_n(Value::Null, 200), true);
        assert_eq!(crate::sqlite::record::Layout::parse(&long).unwrap().len(), 200);
    }
}
