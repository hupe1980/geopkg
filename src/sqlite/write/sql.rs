//! Schema text as SQLite reads it back: quoted identifiers and literals (SQL "SQLite Keywords": a name in
//! double quotes is an identifier, a doubled quote inside stands for one; "Literal Values": text in single
//! quotes, blobs as `X'…'`, numbers as written).

use alloc::string::String;
use core::fmt::Write as _;

use super::store::real_text;
use crate::value::Value;

/// `name` as a quoted identifier.
pub(crate) fn ident(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    out.push('"');
    for c in name.chars() {
        if c == '"' {
            out.push('"');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// `v` as a literal; NaN, which SQLite stores as NULL, is written as NULL.
pub(crate) fn literal(v: Value<'_>) -> String {
    match v {
        Value::Null => String::from("NULL"),
        Value::Integer(i) => alloc::format!("{i}"),
        Value::Real(r) if r.is_nan() => String::from("NULL"),
        Value::Real(r) if r.is_infinite() => String::from(if r > 0.0 { "9e999" } else { "-9e999" }),
        Value::Real(r) => real_text(r),
        Value::Text(t) => {
            let mut out = String::from("'");
            for c in String::from_utf8_lossy(t).chars() {
                if c == '\'' {
                    out.push('\'');
                }
                out.push(c);
            }
            out.push('\'');
            out
        }
        Value::Blob(b) => {
            let mut out = String::from("X'");
            for byte in b {
                let _ = write!(out, "{byte:02X}");
            }
            out.push('\'');
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_literals_read_back() {
        assert_eq!(ident(r#"a "b""#), r#""a ""b""""#);
        assert_eq!(literal(Value::Text(b"it's")), "'it''s'");
        assert_eq!(literal(Value::Blob(&[0, 255])), "X'00FF'");
        assert_eq!(literal(Value::Real(1.5)), "1.5");
        assert_eq!(literal(Value::Integer(-3)), "-3");
        let p = crate::sqlite::schema::parse(&alloc::format!(
            "CREATE TABLE {} ({} TEXT DEFAULT {})",
            ident("t\"x"),
            ident("c"),
            literal(Value::Text(b"q'q"))
        ))
        .unwrap();
        assert_eq!(p.columns[0].name(), "c");
        assert_eq!(
            p.columns[0].default,
            crate::sqlite::schema::Default::Literal(crate::value::OwnedValue::Text(b"q'q".to_vec()))
        );
    }
}
