//! A field value as SQLite stores it.

use core::cmp::Ordering;
use core::fmt;

/// One field value, borrowed from the changeset it was read from.
///
/// A value that is *not part of a change* (an unchanged column of an update) is `None` where a
/// `Option<Value>` appears; `Value::Null` is SQL NULL.
///
/// Text stays bytes, because SQLite stores whatever bytes it was given; [`Value::as_str`] checks UTF-8.
/// Equality and ordering compare the stored value exactly: reals by their bits (so `NaN` equals the same
/// `NaN`, and `-0.0` differs from `0.0`), and integers never equal reals.
#[derive(Clone, Copy)]
pub enum Value<'a> {
    /// SQL NULL.
    Null,
    /// A 64-bit signed integer.
    Integer(i64),
    /// A 64-bit IEEE 754 float.
    Real(f64),
    /// Text, normally UTF-8.
    Text(&'a [u8]),
    /// A blob; GeoPackage geometries are blobs.
    Blob(&'a [u8]),
}

/// Text as a string (invalid UTF-8 as U+FFFD), a blob as an SQL hex literal: `Text("oak")`, `Blob(x'4750')`.
impl fmt::Debug for Value<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("Null"),
            Self::Integer(i) => write!(f, "Integer({i})"),
            Self::Real(r) => write!(f, "Real({r:?})"),
            Self::Text(t) => write!(f, "Text({:?})", alloc::string::String::from_utf8_lossy(t)),
            Self::Blob(b) => {
                f.write_str("Blob(x'")?;
                for byte in *b {
                    write!(f, "{byte:02x}")?;
                }
                f.write_str("')")
            }
        }
    }
}

impl<'a> Value<'a> {
    /// The text, when this is valid UTF-8 text.
    pub fn as_str(&self) -> Option<&'a str> {
        match *self {
            Self::Text(t) => core::str::from_utf8(t).ok(),
            _ => None,
        }
    }

    /// The integer, when this is an integer.
    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            Self::Integer(i) => Some(i),
            _ => None,
        }
    }

    /// The number, when this is a real or an integer.
    #[allow(clippy::cast_precision_loss)]
    pub fn as_f64(&self) -> Option<f64> {
        match *self {
            Self::Real(r) => Some(r),
            Self::Integer(i) => Some(i as f64),
            _ => None,
        }
    }

    /// The bytes of text or a blob.
    pub fn as_bytes(&self) -> Option<&'a [u8]> {
        match *self {
            Self::Text(b) | Self::Blob(b) => Some(b),
            _ => None,
        }
    }

    /// Whether this is SQL NULL.
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    fn rank(&self) -> u8 {
        match self {
            Self::Null => 0,
            Self::Integer(_) => 1,
            Self::Real(_) => 2,
            Self::Text(_) => 3,
            Self::Blob(_) => 4,
        }
    }
}

impl PartialEq for Value<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Value<'_> {}

impl PartialOrd for Value<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Value<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Integer(a), Self::Integer(b)) => a.cmp(b),
            (Self::Real(a), Self::Real(b)) => a.total_cmp(b),
            (Self::Text(a), Self::Text(b)) | (Self::Blob(a), Self::Blob(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

impl From<i64> for Value<'_> {
    fn from(v: i64) -> Self {
        Self::Integer(v)
    }
}

impl From<i32> for Value<'_> {
    fn from(v: i32) -> Self {
        Self::Integer(i64::from(v))
    }
}

impl From<f64> for Value<'_> {
    fn from(v: f64) -> Self {
        Self::Real(v)
    }
}

impl<'a> From<&'a str> for Value<'a> {
    fn from(v: &'a str) -> Self {
        Self::Text(v.as_bytes())
    }
}

impl<'a> From<&'a [u8]> for Value<'a> {
    fn from(v: &'a [u8]) -> Self {
        Self::Blob(v)
    }
}

impl<'a> From<&'a alloc::vec::Vec<u8>> for Value<'a> {
    /// A blob, such as a geometry from [`Geometry::point`](crate::Geometry::point).
    fn from(v: &'a alloc::vec::Vec<u8>) -> Self {
        Value::Blob(v)
    }
}

impl<'a, T: Into<Value<'a>>> From<Option<T>> for Value<'a> {
    fn from(v: Option<T>) -> Self {
        v.map_or(Self::Null, Into::into)
    }
}

/// An owned copy of a [`Value`], for values a caller supplies after reading.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum OwnedValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(alloc::vec::Vec<u8>),
    Blob(alloc::vec::Vec<u8>),
}

impl OwnedValue {
    pub(crate) fn from_value(v: Value<'_>) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Integer(i) => Self::Integer(i),
            Value::Real(r) => Self::Real(r),
            Value::Text(t) => Self::Text(t.to_vec()),
            Value::Blob(b) => Self::Blob(b.to_vec()),
        }
    }

    pub(crate) fn as_value(&self) -> Value<'_> {
        match self {
            Self::Null => Value::Null,
            Self::Integer(i) => Value::Integer(*i),
            Self::Real(r) => Value::Real(*r),
            Self::Text(t) => Value::Text(t),
            Self::Blob(b) => Value::Blob(b),
        }
    }
}

/// The integer a real equals exactly, when there is one: SQLite compares integers and reals by value
/// (`lang_datatype3` §4.2).
pub(crate) fn exact_int(r: f64) -> Option<i64> {
    // 2^63, the first double past `i64::MAX`.
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    if !(-LIMIT..LIMIT).contains(&r) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    let i = r as i64;
    #[allow(clippy::cast_precision_loss, clippy::float_cmp)]
    (i as f64 == r).then_some(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_equality() {
        assert_eq!(Value::Real(f64::NAN), Value::Real(f64::NAN));
        assert_ne!(Value::Real(0.0), Value::Real(-0.0));
        assert_ne!(Value::Integer(1), Value::Real(1.0));
        assert_ne!(Value::Text(b"a"), Value::Blob(b"a"));
        assert!(Value::Null < Value::Integer(i64::MIN));
    }

    #[test]
    fn conversions() {
        assert_eq!(Value::from("x").as_str(), Some("x"));
        assert_eq!(Value::from(Some(3)).as_i64(), Some(3));
        assert!(Value::from(None::<i64>).is_null());
        assert_eq!(Value::from(2i64).as_f64(), Some(2.0));
        assert_eq!(Value::Text(&[0xff]).as_str(), None);
    }
}
