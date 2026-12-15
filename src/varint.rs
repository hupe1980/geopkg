//! SQLite's variable-length integer.
//!
//! SQLite database file format, §1.6 "B-tree Pages": a varint is 1 to 9 bytes; each of the first eight
//! bytes contributes its low seven bits, most significant group first, and has its high bit set when another
//! byte follows; a ninth byte contributes all eight bits. The session extension's changesets use the same
//! encoding for counts and lengths (observed, research R1).

#![allow(clippy::cast_possible_truncation)] // every cast below is masked to the bits it keeps

use alloc::vec::Vec;

/// Decodes the varint at `pos`; `None` when the input ends first.
#[inline]
pub(crate) fn read(buf: &[u8], pos: usize) -> Option<(u64, usize)> {
    // One byte, the common case for serial types, small sizes and rowids.
    let first = *buf.get(pos)?;
    if first < 0x80 {
        return Some((u64::from(first), pos + 1));
    }
    read_long(buf, pos)
}

fn read_long(buf: &[u8], pos: usize) -> Option<(u64, usize)> {
    let mut value: u64 = 0;
    for i in 0..8 {
        let b = *buf.get(pos + i)?;
        value = (value << 7) | u64::from(b & 0x7f);
        if b & 0x80 == 0 {
            return Some((value, pos + i + 1));
        }
    }
    let b = *buf.get(pos + 8)?;
    Some(((value << 8) | u64::from(b), pos + 9))
}

/// Appends the shortest encoding of `value`.
pub(crate) fn write(out: &mut Vec<u8>, value: u64) {
    if value >> 56 != 0 {
        // Nine bytes: eight 7-bit groups, then the low byte whole.
        let high = value >> 8;
        for i in (0..8).rev() {
            out.push((((high >> (7 * i)) & 0x7f) as u8) | 0x80);
        }
        out.push((value & 0xff) as u8);
        return;
    }
    let mut groups = 1;
    while groups < 8 && value >> (7 * groups) != 0 {
        groups += 1;
    }
    for i in (0..groups).rev() {
        let mut b = ((value >> (7 * i)) & 0x7f) as u8;
        if i != 0 {
            b |= 0x80;
        }
        out.push(b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn known_encodings() {
        for (value, bytes) in [
            (0u64, vec![0x00]),
            (127, vec![0x7f]),
            (128, vec![0x81, 0x00]),
            (200, vec![0x81, 0x48]),
            (16383, vec![0xff, 0x7f]),
            (u64::MAX, vec![0xff; 9]),
        ] {
            let mut out = Vec::new();
            write(&mut out, value);
            assert_eq!(out, bytes, "{value}");
            assert_eq!(read(&out, 0), Some((value, out.len())));
        }
    }

    #[test]
    fn round_trip_boundaries() {
        for shift in 0..64 {
            for delta in [0u64, 1] {
                let v = (1u64 << shift).wrapping_sub(delta);
                let mut out = Vec::new();
                write(&mut out, v);
                assert_eq!(read(&out, 0), Some((v, out.len())), "{v}");
            }
        }
    }

    #[test]
    fn truncated() {
        assert_eq!(read(&[0x81], 0), None);
        assert_eq!(read(&[], 0), None);
        assert_eq!(read(&[0xff; 8], 0), None);
    }
}
