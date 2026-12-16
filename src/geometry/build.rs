//! GeoPackage geometry blobs from coordinates.
//!
//! The body is little-endian well-known binary with ISO type codes (OGC 06-103r4 §8.2.3: 1000 added for z), the
//! header little-endian with an XY envelope over the positions whose x and y are numbers, or the empty flag and
//! no envelope when there is none (OGC 12-128 §2.1.3, Table 3; Requirement 19). These are the bytes
//! [`Geometry::encode`](super::Geometry::encode) writes for the same body.

use alloc::vec::Vec;

use crate::error::{Error, ErrorKind, Result};

mod sealed {
    pub trait Sealed {}
    impl Sealed for [f64; 2] {}
    impl Sealed for [f64; 3] {}
}

/// A position the constructors take: `[x, y]`, or `[x, y, z]` for a geometry with z (as GeoJSON writes them).
pub trait Position: Copy + sealed::Sealed {
    #[doc(hidden)]
    const Z: bool;
    #[doc(hidden)]
    fn values(&self) -> &[f64];
}

impl Position for [f64; 2] {
    const Z: bool = false;
    fn values(&self) -> &[f64] {
        self
    }
}

impl Position for [f64; 3] {
    const Z: bool = true;
    fn values(&self) -> &[f64] {
        self
    }
}

/// A blob being written: the 40-byte header first, filled in by `finish`.
pub(super) struct Writer {
    out: Vec<u8>,
    /// min x, max x, min y, max y.
    envelope: Option<[f64; 4]>,
}

impl Writer {
    pub(super) fn new(srs_id: i32, body: usize) -> Self {
        let mut out = Vec::new();
        // A size hint only: without the room, the vector grows as it is written.
        let _ = out.try_reserve_exact(40 + body);
        out.extend_from_slice(b"GP\0\x03");
        out.extend_from_slice(&srs_id.to_le_bytes());
        out.resize(40, 0);
        Self { out, envelope: None }
    }

    /// A geometry's byte order and ISO type code.
    pub(super) fn header<P: Position>(&mut self, code: u32) {
        self.out.push(1);
        let code = if P::Z { code + 1000 } else { code };
        self.out.extend_from_slice(&code.to_le_bytes());
    }

    /// A count of parts or positions (uint32, OGC 06-103r4 §8.2).
    pub(super) fn count(&mut self, n: usize) -> Result<()> {
        self.out.extend_from_slice(&fits(n)?.to_le_bytes());
        Ok(())
    }

    pub(super) fn position<P: Position>(&mut self, position: &P) {
        let values = position.values();
        for value in values {
            self.out.extend_from_slice(&value.to_le_bytes());
        }
        let (Some(&x), Some(&y)) = (values.first(), values.get(1)) else { return };
        if x.is_nan() || y.is_nan() {
            return;
        }
        let e = self.envelope.get_or_insert([x, x, y, y]);
        e[0] = e[0].min(x);
        e[1] = e[1].max(x);
        e[2] = e[2].min(y);
        e[3] = e[3].max(y);
    }

    /// A count and the positions; a ring is closed by repeating its first position when the last differs.
    pub(super) fn positions<P: Position>(&mut self, points: &[P], ring: bool) -> Result<()> {
        let close = match (points.first(), points.last()) {
            (Some(first), Some(last)) if ring => {
                first.values().iter().zip(last.values()).any(|(a, b)| a.to_bits() != b.to_bits())
            }
            _ => false,
        };
        self.count(points.len() + usize::from(close))?;
        for p in points {
            self.position(p);
        }
        if let (true, Some(first)) = (close, points.first()) {
            self.position(first);
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> Vec<u8> {
        if let Some(envelope) = self.envelope {
            if let Some(header) = self.out.get_mut(8..40) {
                for (dst, v) in header.chunks_exact_mut(8).zip(envelope) {
                    dst.copy_from_slice(&v.to_le_bytes());
                }
            }
        } else {
            if let Some(flags) = self.out.get_mut(3) {
                *flags = 0b0001_0001;
            }
            self.out.drain(8..40);
        }
        self.out
    }
}

/// `n` as a well-known binary count, or `LengthTooLarge`.
pub(super) fn fits(n: usize) -> Result<u32> {
    u32::try_from(n).map_err(|_| Error::new(ErrorKind::LengthTooLarge(u64::try_from(n).unwrap_or(u64::MAX))))
}

/// Bytes of one position.
pub(super) fn size<P: Position>() -> usize {
    if P::Z { 24 } else { 16 }
}
