//! Well-known binary to GeoJSON.
//!
//! OGC 06-103r4 (Simple Feature Access, Part 1) §8.2 "Well-known Binary Representation for Geometry": a
//! byte-order mark (0 big-endian, 1 little-endian), a uint32 type, then the coordinates; ISO type codes add
//! 1000 for Z, 2000 for M and 3000 for ZM. The EWKB high-bit flags (`0x8000_0000` Z, `0x4000_0000` M) are
//! accepted as well. GeoPackage encodes an empty point as NaN coordinates (OGC 12-128 §2.1.3.1.1).
//! GeoJSON (RFC 7946 §3.1) has Point to GeometryCollection and keeps a third coordinate; M is dropped.

use alloc::string::String;

use crate::error::{Error, ErrorKind, Result};
use crate::json;

/// Deepest nesting of collections accepted.
const MAX_DEPTH: usize = 32;

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn byte(&mut self) -> Result<u8> {
        let b = *self.buf.get(self.pos).ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, self.pos))?;
        self.pos += 1;
        Ok(b)
    }

    fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        let b = self
            .buf
            .get(self.pos..self.pos + N)
            .and_then(|b| <[u8; N]>::try_from(b).ok())
            .ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, self.pos))?;
        self.pos += N;
        Ok(b)
    }

    fn u32(&mut self, little: bool) -> Result<u32> {
        let b = self.bytes::<4>()?;
        Ok(if little { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    }

    fn f64(&mut self, little: bool) -> Result<f64> {
        let b = self.bytes::<8>()?;
        Ok(f64::from_bits(if little { u64::from_le_bytes(b) } else { u64::from_be_bytes(b) }))
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    /// A count of elements of at least `min` bytes each, checked against the rest of the input.
    fn count(&mut self, little: bool, min: usize) -> Result<usize> {
        let at = self.pos;
        let n = self.u32(little)?;
        let n = usize::try_from(n).map_err(|_| Error::at(ErrorKind::LengthTooLarge(u64::from(n)), at))?;
        if n.saturating_mul(min) > self.remaining() {
            return Err(Error::at(ErrorKind::LengthTooLarge(n as u64), at));
        }
        Ok(n)
    }
}

#[derive(Clone, Copy)]
struct Header {
    little: bool,
    base: u32,
    z: bool,
    m: bool,
}

impl Header {
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        let at = r.pos;
        let little = match r.byte()? {
            0 => false,
            1 => true,
            b => return Err(Error::at(ErrorKind::InvalidByteOrder(b), at)),
        };
        let t = r.u32(little)?;
        let (mut z, mut m) = (t & 0x8000_0000 != 0, t & 0x4000_0000 != 0);
        let iso = t & 0x0fff_ffff;
        let base = iso % 1000;
        match iso / 1000 {
            0 => {}
            1 => z = true,
            2 => m = true,
            3 => (z, m) = (true, true),
            _ => return Err(Error::at(ErrorKind::UnsupportedGeometryType(t), at + 1)),
        }
        Ok(Self { little, base, z, m })
    }

    fn dims(self) -> usize {
        2 + usize::from(self.z) + usize::from(self.m)
    }
}

/// The x and y bounds of every coordinate, skipping empty points; `None` when there is none.
///
/// Curves are refused: the control points of a circular arc do not bound the arc.
pub(crate) fn envelope(wkb: &[u8]) -> Result<Option<super::Envelope>> {
    let mut r = Reader { buf: wkb, pos: 0 };
    let mut acc: Option<super::Envelope> = None;
    bounds(&mut r, &mut acc, false, 0)?;
    Ok(acc)
}

/// Reads the whole geometry, the non-linear types of OGC 12-128 Annex G included (codes 8 to 12, encoded as
/// ISO/IEC 13249-3 writes them: a circular string as a line string's points, a compound curve, curve polygon,
/// multi curve and multi surface as a count and their parts), and returns the bounds of its points, control
/// points of curves included; `None` when it has none, which makes it empty.
pub(crate) fn walk(wkb: &[u8]) -> Result<Option<super::Envelope>> {
    let mut r = Reader { buf: wkb, pos: 0 };
    let mut acc: Option<super::Envelope> = None;
    bounds(&mut r, &mut acc, true, 0)?;
    Ok(acc)
}

fn bounds(r: &mut Reader<'_>, acc: &mut Option<super::Envelope>, curves: bool, depth: usize) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(Error::at(ErrorKind::GeometryTooDeep, r.pos));
    }
    let at = r.pos;
    let head = Header::read(r)?;
    let coord = |r: &mut Reader<'_>, acc: &mut Option<super::Envelope>| -> Result<()> {
        let x = r.f64(head.little)?;
        let y = r.f64(head.little)?;
        for _ in 2..head.dims() {
            r.f64(head.little)?;
        }
        if x.is_nan() || y.is_nan() {
            return Ok(());
        }
        let e = acc.get_or_insert(super::Envelope::new(x, y, x, y));
        e.min_x = e.min_x.min(x);
        e.max_x = e.max_x.max(x);
        e.min_y = e.min_y.min(y);
        e.max_y = e.max_y.max(y);
        Ok(())
    };
    let point_bytes = 8 * head.dims();
    match head.base {
        1 => coord(r, acc),
        2 => {
            for _ in 0..r.count(head.little, point_bytes)? {
                coord(r, acc)?;
            }
            Ok(())
        }
        8 if curves => {
            for _ in 0..r.count(head.little, point_bytes)? {
                coord(r, acc)?;
            }
            Ok(())
        }
        3 => {
            for _ in 0..r.count(head.little, 4)? {
                for _ in 0..r.count(head.little, point_bytes)? {
                    coord(r, acc)?;
                }
            }
            Ok(())
        }
        4..=7 => {
            for _ in 0..r.count(head.little, 9)? {
                bounds(r, acc, curves, depth + 1)?;
            }
            Ok(())
        }
        9..=12 if curves => {
            for _ in 0..r.count(head.little, 9)? {
                bounds(r, acc, curves, depth + 1)?;
            }
            Ok(())
        }
        _ => Err(Error::at(ErrorKind::UnsupportedGeometryType(head.base), at + 1)),
    }
}

/// Writes the geometry in `wkb` as a GeoJSON geometry object.
pub(crate) fn geojson(wkb: &[u8], out: &mut String) -> Result<()> {
    let mut r = Reader { buf: wkb, pos: 0 };
    geometry(&mut r, out, 0, None)
}

fn geometry(r: &mut Reader<'_>, out: &mut String, depth: usize, expected: Option<u32>) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(Error::at(ErrorKind::GeometryTooDeep, r.pos));
    }
    let at = r.pos;
    let h = Header::read(r)?;
    if expected.is_some_and(|e| e != h.base) {
        return Err(Error::at(ErrorKind::InvalidGeometryPart(h.base), at));
    }
    let point_bytes = 8 * h.dims();
    let name = match h.base {
        1 => "Point",
        2 => "LineString",
        3 => "Polygon",
        4 => "MultiPoint",
        5 => "MultiLineString",
        6 => "MultiPolygon",
        7 => "GeometryCollection",
        _ => return Err(Error::at(ErrorKind::UnsupportedGeometryType(h.base), at + 1)),
    };
    out.push_str("{\"type\":\"");
    out.push_str(name);
    if h.base == 7 {
        out.push_str("\",\"geometries\":[");
        let n = r.count(h.little, 9)?;
        for i in 0..n {
            if i > 0 {
                out.push(',');
            }
            geometry(r, out, depth + 1, None)?;
        }
        out.push_str("]}");
        return Ok(());
    }
    out.push_str("\",\"coordinates\":");
    match h.base {
        1 => point(r, out, h)?,
        2 => points(r, out, h, point_bytes)?,
        3 => rings(r, out, h, point_bytes)?,
        _ => {
            // Multi-geometries: each part is a whole geometry of the matching single type.
            let part = h.base - 3;
            let n = r.count(h.little, 9)?;
            out.push('[');
            for i in 0..n {
                if i > 0 {
                    out.push(',');
                }
                let at = r.pos;
                let ph = Header::read(r)?;
                if ph.base != part {
                    return Err(Error::at(ErrorKind::InvalidGeometryPart(ph.base), at));
                }
                match part {
                    1 => point(r, out, ph)?,
                    2 => points(r, out, ph, 8 * ph.dims())?,
                    _ => rings(r, out, ph, 8 * ph.dims())?,
                }
            }
            out.push(']');
        }
    }
    out.push('}');
    Ok(())
}

#[allow(clippy::many_single_char_names)] // x, y, z are the coordinates
fn point(r: &mut Reader<'_>, out: &mut String, h: Header) -> Result<()> {
    let x = r.f64(h.little)?;
    let y = r.f64(h.little)?;
    let z = if h.z { Some(r.f64(h.little)?) } else { None };
    if h.m {
        r.f64(h.little)?;
    }
    if x.is_nan() && y.is_nan() {
        out.push_str("[]");
        return Ok(());
    }
    out.push('[');
    json::real(out, x);
    out.push(',');
    json::real(out, y);
    if let Some(z) = z {
        out.push(',');
        json::real(out, z);
    }
    out.push(']');
    Ok(())
}

fn points(r: &mut Reader<'_>, out: &mut String, h: Header, point_bytes: usize) -> Result<()> {
    let n = r.count(h.little, point_bytes)?;
    out.push('[');
    for i in 0..n {
        if i > 0 {
            out.push(',');
        }
        point(r, out, h)?;
    }
    out.push(']');
    Ok(())
}

fn rings(r: &mut Reader<'_>, out: &mut String, h: Header, point_bytes: usize) -> Result<()> {
    let n = r.count(h.little, 4)?;
    out.push('[');
    for i in 0..n {
        if i > 0 {
            out.push(',');
        }
        points(r, out, h, point_bytes)?;
    }
    out.push(']');
    Ok(())
}
