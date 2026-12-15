//! The order of index records.
//!
//! "Database File Format" §2.5 "Index B-Trees": an index record holds the indexed columns, then the rowid;
//! records compare column by column, each in the order of its collation, DESC columns reversed (schema format 4).
//! "Datatypes In SQLite" §4.1 "Sort Order": NULL first, then integers and reals by value, then text by the
//! collating sequence, then blobs byte-wise. §7.1 "Collating Sequences": BINARY compares bytes, NOCASE folds
//! the 26 ASCII capitals first, RTRIM ignores trailing spaces.

use core::cmp::Ordering;

use crate::error::Result;
use crate::sqlite::record::Layout;
use crate::sqlite::schema::{Collation, KeyPart};
use crate::value::Value;

/// Compares two index records over their common columns: `parts` gives the collation and direction of the
/// indexed columns, later columns (the rowid) are ascending. When one record is a prefix of the other, the
/// shorter sorts first, so a record of only the indexed values comes before every entry that starts with them.
pub(crate) fn compare(left: &[u8], right: &[u8], parts: &[KeyPart]) -> Result<Ordering> {
    let (ll, rl) = (Layout::parse(left)?, Layout::parse(right)?);
    for i in 0..ll.len().min(rl.len()) {
        let part = parts.get(i);
        let order = values(
            ll.value(left, i)?,
            rl.value(right, i)?,
            part.and_then(|p| p.collation).unwrap_or(Collation::Binary),
        );
        let order = if part.is_some_and(|p| p.desc) { order.reverse() } else { order };
        if order != Ordering::Equal {
            return Ok(order);
        }
    }
    Ok(ll.len().cmp(&rl.len()))
}

/// Whether the first `count` values of two records are equal and none is `NULL`: a `UNIQUE` conflict.
pub(crate) fn same_prefix(left: &[u8], right: &[u8], parts: &[KeyPart], count: usize) -> Result<bool> {
    let (ll, rl) = (Layout::parse(left)?, Layout::parse(right)?);
    if ll.len() < count || rl.len() < count {
        return Ok(false);
    }
    for i in 0..count {
        let (lv, rv) = (ll.value(left, i)?, rl.value(right, i)?);
        if lv.is_null() || rv.is_null() {
            return Ok(false);
        }
        let collation = parts.get(i).and_then(|p| p.collation).unwrap_or(Collation::Binary);
        if values(lv, rv, collation) != Ordering::Equal {
            return Ok(false);
        }
    }
    Ok(true)
}

fn class(v: &Value<'_>) -> u8 {
    match v {
        Value::Null => 0,
        Value::Integer(_) | Value::Real(_) => 1,
        Value::Text(_) => 2,
        Value::Blob(_) => 3,
    }
}

/// Two values in sort order under `collation`.
pub(crate) fn values(a: Value<'_>, b: Value<'_>, collation: Collation) -> Ordering {
    match (a, b) {
        (Value::Integer(x), Value::Integer(y)) => x.cmp(&y),
        (Value::Real(x), Value::Real(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
        (Value::Integer(i), Value::Real(r)) => int_real(i, r),
        (Value::Real(r), Value::Integer(i)) => int_real(i, r).reverse(),
        (Value::Text(x), Value::Text(y)) => text(x, y, collation),
        (Value::Blob(x), Value::Blob(y)) => x.cmp(y),
        (x, y) => class(&x).cmp(&class(&y)),
    }
}

/// An integer against a real, exactly.
fn int_real(i: i64, r: f64) -> Ordering {
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    if r.is_nan() {
        return Ordering::Greater;
    }
    if r >= LIMIT {
        return Ordering::Less;
    }
    if r < -LIMIT {
        return Ordering::Greater;
    }
    // The floor of `r`, without `std`: truncate toward zero, then step down below a negative fraction. Every
    // double from 2^53 up is whole, so the conversions back are exact.
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    // within the i64 range, checked above
    let whole = {
        let t = r as i64;
        if t as f64 > r { t.saturating_sub(1) } else { t }
    };
    #[allow(clippy::cast_precision_loss)]
    let fraction = r > whole as f64;
    match i.cmp(&whole) {
        Ordering::Equal if fraction => Ordering::Less,
        o => o,
    }
}

fn text(a: &[u8], b: &[u8], collation: Collation) -> Ordering {
    match collation {
        Collation::NoCase => a.iter().map(u8::to_ascii_lowercase).cmp(b.iter().map(u8::to_ascii_lowercase)),
        Collation::RTrim => {
            let trim = |s: &[u8]| {
                s.get(..s.iter().rposition(|&c| c != b' ').map_or(0, |i| i + 1)).unwrap_or(s).to_vec()
            };
            trim(a).cmp(&trim(b))
        }
        Collation::Binary | Collation::Other => a.cmp(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::write::store::record;

    #[test]
    fn sort_order() {
        assert_eq!(values(Value::Null, Value::Integer(i64::MIN), Collation::Binary), Ordering::Less);
        assert_eq!(values(Value::Integer(2), Value::Real(1.5), Collation::Binary), Ordering::Greater);
        assert_eq!(values(Value::Integer(1), Value::Real(1.0), Collation::Binary), Ordering::Equal);
        assert_eq!(values(Value::Integer(1), Value::Real(1.5), Collation::Binary), Ordering::Less);
        assert_eq!(values(Value::Integer(-2), Value::Real(-1.5), Collation::Binary), Ordering::Less);
        assert_eq!(values(Value::Integer(i64::MAX), Value::Real(1e19), Collation::Binary), Ordering::Less);
        assert_eq!(values(Value::Real(1e300), Value::Text(b""), Collation::Binary), Ordering::Less);
        assert_eq!(values(Value::Text(b"B"), Value::Text(b"a"), Collation::Binary), Ordering::Less);
        assert_eq!(values(Value::Text(b"B"), Value::Text(b"a"), Collation::NoCase), Ordering::Greater);
        assert_eq!(values(Value::Text(b"a "), Value::Text(b"a"), Collation::RTrim), Ordering::Equal);
        assert_eq!(values(Value::Text(b"z"), Value::Blob(b""), Collation::Binary), Ordering::Less);
    }

    #[test]
    fn integers_and_reals_compare_exactly() {
        let cases: [(i64, f64, Ordering); 10] = [
            (-1, -1.5, Ordering::Greater),
            (-2, -1.5, Ordering::Less),
            (-1, -0.5, Ordering::Less),
            (0, -0.5, Ordering::Greater),
            (0, -0.0, Ordering::Equal),
            (-3, -3.0, Ordering::Equal),
            // Past 2^53 a real is whole and an integer may lie between two reals.
            (9_007_199_254_740_993, 9_007_199_254_740_992.0, Ordering::Greater),
            (i64::MIN, -9_223_372_036_854_775_808.0, Ordering::Equal),
            (i64::MIN, f64::NEG_INFINITY, Ordering::Greater),
            (i64::MAX, f64::NAN, Ordering::Greater),
        ];
        for (i, r, want) in cases {
            assert_eq!(int_real(i, r), want, "{i} against {r}");
        }
    }

    #[test]
    fn records_and_prefixes() {
        let desc = [KeyPart { column: 0, collation: Some(Collation::Binary), desc: true }];
        let a = record([Value::Integer(1), Value::Integer(7)], true);
        let b = record([Value::Integer(2), Value::Integer(3)], true);
        assert_eq!(compare(&a, &b, &desc).unwrap(), Ordering::Greater);
        let prefix = record([Value::Integer(1)], true);
        assert_eq!(compare(&prefix, &a, &desc).unwrap(), Ordering::Less);
        assert!(same_prefix(&prefix, &a, &desc, 1).unwrap());
        let null = record([Value::Null, Value::Integer(7)], true);
        assert!(!same_prefix(&null, &null, &desc, 1).unwrap());
    }
}
