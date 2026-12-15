//! A minimal JSON writer: every listing goes through it, so every listing is valid JSON (RFC 8259) whatever
//! bytes the input holds.

use alloc::string::String;
use core::fmt::Write;

use crate::value::Value;

/// Writes `bytes` as a JSON string. Invalid UTF-8 becomes U+FFFD; quotes, backslashes and control
/// characters are escaped (RFC 8259 §7).
pub(crate) fn string(out: &mut String, bytes: &[u8]) {
    out.push('"');
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if u32::from(c) < 0x20 || c == '\u{7f}' || c == '\u{2028}' || c == '\u{2029}' => {
                    let _ = write!(out, "\\u{:04x}", u32::from(c));
                }
                c => out.push(c),
            }
        }
        if !chunk.invalid().is_empty() {
            out.push('\u{fffd}');
        }
    }
    out.push('"');
}

/// Writes a float as a JSON number in its shortest exact form; not-a-number and infinities, which JSON
/// cannot hold, become `null`.
pub(crate) fn real(out: &mut String, v: f64) {
    if v.is_finite() {
        // Debug gives the shortest representation that reads back to the same bits, with a fraction or an
        // exponent, which JSON accepts.
        let _ = write!(out, "{v:?}");
    } else {
        out.push_str("null");
    }
}

/// Writes a field value: numbers, text as a string, blobs as standard padded base64 (geodiff's listing).
pub(crate) fn value(out: &mut String, v: Value<'_>) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Integer(i) => {
            let _ = write!(out, "{i}");
        }
        Value::Real(r) => real(out, r),
        Value::Text(t) => string(out, t),
        Value::Blob(b) => {
            out.push('"');
            base64(out, b);
            out.push('"');
        }
    }
}

/// RFC 4648 §4, standard alphabet with padding.
pub(crate) fn base64(out: &mut String, bytes: &[u8]) {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let sym = |n: u32| char::from(ALPHABET.get((n & 63) as usize).copied().unwrap_or(b'='));
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk.first().copied().unwrap_or(0));
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(sym(n >> 18));
        out.push(sym(n >> 12));
        out.push(if chunk.len() > 1 { sym(n >> 6) } else { '=' });
        out.push(if chunk.len() > 2 { sym(n) } else { '=' });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(bytes: &[u8]) -> String {
        let mut out = String::new();
        string(&mut out, bytes);
        out
    }

    #[test]
    fn escapes() {
        assert_eq!(s(b"a\"b\\c\nd\x1b\x7f"), r#""a\"b\\c\nd\u001b\u007f""#);
        assert_eq!(s(&[b'a', 0xff, b'b']), "\"a\u{fffd}b\"");
        assert_eq!(s("\u{2028}".as_bytes()), "\"\\u2028\"");
    }

    #[test]
    fn numbers() {
        let mut out = String::new();
        for v in [4.0, -0.0, 1e300, 1e-7, 0.1, f64::NAN, f64::INFINITY] {
            real(&mut out, v);
            out.push(' ');
        }
        assert_eq!(out, "4.0 -0.0 1e300 1e-7 0.1 null null ");
    }

    #[test]
    fn base64_vectors() {
        // RFC 4648 §10.
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("foobar", "Zm9vYmFy"),
        ] {
            let mut out = String::new();
            base64(&mut out, input.as_bytes());
            assert_eq!(out, expected);
        }
    }
}
