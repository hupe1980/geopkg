//! The typed view of a well-known binary body, and GeoJSON written from it.
//!
//! OGC 06-103r4 (Simple Feature Access, Part 1) §8.2 "Well-known Binary Representation for Geometry": a
//! geometry is a byte-order mark, a uint32 type and then its coordinates (`Point`), a uint32 count of positions
//! (`LineString`), a count of rings each with a count of positions (`Polygon`), or a count of whole geometries
//! (the multi types, `GeometryCollection`). Each part carries its own byte order and dimensions. GeoPackage writes an empty point as NaN x and y (OGC 12-128 Requirement 19).
//! GeoJSON (RFC 7946 §3.1) has Point to GeometryCollection and keeps a third coordinate; M is dropped.

use alloc::string::String;
use core::fmt;
use core::slice::ChunksExact;

use super::GeometryType;
use super::wkb::{Header, MAX_DEPTH, Reader};
use crate::error::{Error, ErrorKind, Result};
use crate::json;

/// A position: x and y, and z and m when the geometry has them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Coord {
    /// The first coordinate: easting or longitude.
    pub x: f64,
    /// The second coordinate: northing or latitude.
    pub y: f64,
    /// Height, when the geometry has z.
    pub z: Option<f64>,
    /// The measure, when the geometry has m.
    pub m: Option<f64>,
}

impl Coord {
    /// `[x, y]`, as the constructors take it.
    pub fn xy(self) -> [f64; 2] {
        [self.x, self.y]
    }
}

/// A geometry's body as typed parts, borrowed from the blob: from [`Geometry::shape`](super::Geometry::shape).
///
/// The whole body is checked when the shape is made, so walking it cannot fail and allocates nothing.
///
/// ```
/// # fn main() -> Result<(), geopkg::Error> {
/// use geopkg::{Geometry, Shape};
/// let blob = Geometry::line_string(4326, &[[13.40, 52.52], [13.41, 52.53]])?;
/// if let Shape::LineString(line) = Geometry::parse(&blob)?.shape()? {
///     let length: f64 = line.clone().zip(line.skip(1)).map(|(a, b)| (b.x - a.x).hypot(b.y - a.y)).sum();
///     # assert!(length > 0.0);
/// }
/// # Ok(()) }
/// ```
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Shape<'a> {
    /// A point; `None` when it is empty.
    Point(Option<Coord>),
    /// A line string's positions.
    LineString(Coords<'a>),
    /// A polygon's rings, the exterior first.
    Polygon(Rings<'a>),
    /// Points; `None` for an empty one.
    MultiPoint(Points<'a>),
    /// Line strings.
    MultiLineString(LineStrings<'a>),
    /// Polygons.
    MultiPolygon(Polygons<'a>),
    /// Any geometries of these kinds.
    GeometryCollection(Shapes<'a>),
}

impl Shape<'_> {
    /// The geometry type.
    pub fn geometry_type(&self) -> GeometryType {
        match self {
            Self::Point(_) => GeometryType::Point,
            Self::LineString(_) => GeometryType::LineString,
            Self::Polygon(_) => GeometryType::Polygon,
            Self::MultiPoint(_) => GeometryType::MultiPoint,
            Self::MultiLineString(_) => GeometryType::MultiLineString,
            Self::MultiPolygon(_) => GeometryType::MultiPolygon,
            Self::GeometryCollection(_) => GeometryType::GeometryCollection,
        }
    }
}

/// Byte order and dimensions of one geometry's positions.
#[derive(Clone, Copy)]
struct Dims {
    little: bool,
    z: bool,
    m: bool,
}

impl Dims {
    fn of(h: Header) -> Self {
        Self { little: h.little, z: h.z, m: h.m }
    }

    fn coord(self, b: &[u8]) -> Option<Coord> {
        let value = |i: usize| -> Option<f64> {
            let w = <[u8; 8]>::try_from(b.get(8 * i..8 * i + 8)?).ok()?;
            Some(f64::from_bits(if self.little { u64::from_le_bytes(w) } else { u64::from_be_bytes(w) }))
        };
        Some(Coord {
            x: value(0)?,
            y: value(1)?,
            z: if self.z { Some(value(2)?) } else { None },
            m: if self.m { Some(value(2 + usize::from(self.z))?) } else { None },
        })
    }
}

/// The positions of a line string or ring.
#[derive(Clone)]
pub struct Coords<'a> {
    chunks: ChunksExact<'a, u8>,
    dims: Dims,
}

impl Iterator for Coords<'_> {
    type Item = Coord;

    fn next(&mut self) -> Option<Coord> {
        self.dims.coord(self.chunks.next()?)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.chunks.size_hint()
    }

    fn nth(&mut self, n: usize) -> Option<Coord> {
        self.dims.coord(self.chunks.nth(n)?)
    }
}

impl DoubleEndedIterator for Coords<'_> {
    fn next_back(&mut self) -> Option<Coord> {
        self.dims.coord(self.chunks.next_back()?)
    }
}

impl ExactSizeIterator for Coords<'_> {}

/// The rings of a polygon, the exterior first.
#[derive(Clone)]
pub struct Rings<'a> {
    buf: &'a [u8],
    left: usize,
    dims: Dims,
}

impl<'a> Iterator for Rings<'a> {
    type Item = Coords<'a>;

    fn next(&mut self) -> Option<Coords<'a>> {
        self.left = self.left.checked_sub(1)?;
        let mut r = Reader { buf: self.buf, pos: 0 };
        let coords = coords(&mut r, self.dims).ok()?;
        self.buf = self.buf.get(r.pos..)?;
        Some(coords)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.left, Some(self.left))
    }
}

impl ExactSizeIterator for Rings<'_> {}

/// Whole geometries following each other, as the parts of a multi geometry or collection.
#[derive(Clone)]
struct Parts<'a> {
    buf: &'a [u8],
    left: usize,
    depth: usize,
}

impl<'a> Parts<'a> {
    fn next_shape(&mut self) -> Option<Shape<'a>> {
        self.left = self.left.checked_sub(1)?;
        let mut r = Reader { buf: self.buf, pos: 0 };
        let shape = read(&mut r, self.depth).ok()?;
        self.buf = self.buf.get(r.pos..)?;
        Some(shape)
    }
}

macro_rules! parts {
    ($(#[$doc:meta])* $name:ident, $item:ty, $variant:pat => $out:expr) => {
        $(#[$doc])*
        #[derive(Clone)]
        pub struct $name<'a>(Parts<'a>);

        impl<'a> Iterator for $name<'a> {
            type Item = $item;

            #[allow(unreachable_patterns)] // `Shapes` takes every part
            fn next(&mut self) -> Option<$item> {
                match self.0.next_shape()? {
                    $variant => Some($out),
                    _ => None,
                }
            }

            fn size_hint(&self) -> (usize, Option<usize>) {
                (self.0.left, Some(self.0.left))
            }
        }

        impl ExactSizeIterator for $name<'_> {}

        impl fmt::Debug for $name<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_list().entries(self.clone()).finish()
            }
        }
    };
}

parts!(
    /// The points of a multi point; `None` for an empty one.
    Points, Option<Coord>, Shape::Point(c) => c
);
parts!(
    /// The line strings of a multi line string.
    LineStrings, Coords<'a>, Shape::LineString(c) => c
);
parts!(
    /// The polygons of a multi polygon, each as its rings.
    Polygons, Rings<'a>, Shape::Polygon(r) => r
);
parts!(
    /// The geometries of a collection.
    Shapes, Shape<'a>, s => s
);

impl fmt::Debug for Coords<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.clone()).finish()
    }
}

impl fmt::Debug for Rings<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.clone()).finish()
    }
}

/// A count and that many positions.
fn coords<'a>(r: &mut Reader<'a>, dims: Dims) -> Result<Coords<'a>> {
    let stride = 8 * (2 + usize::from(dims.z) + usize::from(dims.m));
    let n = r.count(dims.little, stride)?;
    let bytes = r.take(n * stride)?;
    Ok(Coords { chunks: bytes.chunks_exact(stride), dims })
}

/// Reads and checks one whole geometry, leaving `r` after it.
#[allow(clippy::many_single_char_names)] // x, y, z, m are the coordinates
pub(super) fn read<'a>(r: &mut Reader<'a>, depth: usize) -> Result<Shape<'a>> {
    if depth > MAX_DEPTH {
        return Err(Error::at(ErrorKind::GeometryTooDeep, r.pos));
    }
    let at = r.pos;
    let h = Header::read(r)?;
    let dims = Dims::of(h);
    Ok(match h.base {
        1 => {
            let x = r.f64(h.little)?;
            let y = r.f64(h.little)?;
            let z = if h.z { Some(r.f64(h.little)?) } else { None };
            let m = if h.m { Some(r.f64(h.little)?) } else { None };
            Shape::Point(if x.is_nan() && y.is_nan() { None } else { Some(Coord { x, y, z, m }) })
        }
        2 => Shape::LineString(coords(r, dims)?),
        3 => {
            let n = r.count(h.little, 4)?;
            let start = r.pos;
            for _ in 0..n {
                coords(r, dims)?;
            }
            Shape::Polygon(Rings { buf: r.buf.get(start..r.pos).unwrap_or_default(), left: n, dims })
        }
        4..=7 => {
            let n = r.count(h.little, 9)?;
            let start = r.pos;
            // Multi parts are of the matching single type (§8.2); collections nest. Every part is one
            // level deeper, as for the envelope reader.
            let (part, depth) = (if h.base == 7 { None } else { Some(h.base - 3) }, depth + 1);
            for _ in 0..n {
                let at = r.pos;
                if let Some(part) = part {
                    let base = Header::read(&mut Reader { buf: r.buf, pos: at })?.base;
                    if base != part {
                        return Err(Error::at(ErrorKind::InvalidGeometryPart(base), at));
                    }
                }
                read(r, depth)?;
            }
            let parts = Parts { buf: r.buf.get(start..r.pos).unwrap_or_default(), left: n, depth };
            match h.base {
                4 => Shape::MultiPoint(Points(parts)),
                5 => Shape::MultiLineString(LineStrings(parts)),
                6 => Shape::MultiPolygon(Polygons(parts)),
                _ => Shape::GeometryCollection(Shapes(parts)),
            }
        }
        _ => return Err(Error::at(ErrorKind::UnsupportedGeometryType(h.base), at + 1)),
    })
}

/// Appends `shape` as a GeoJSON geometry object.
pub(super) fn geojson(shape: Shape<'_>, out: &mut String) {
    out.push_str("{\"type\":\"");
    out.push_str(match shape {
        Shape::Point(_) => "Point",
        Shape::LineString(_) => "LineString",
        Shape::Polygon(_) => "Polygon",
        Shape::MultiPoint(_) => "MultiPoint",
        Shape::MultiLineString(_) => "MultiLineString",
        Shape::MultiPolygon(_) => "MultiPolygon",
        Shape::GeometryCollection(_) => "GeometryCollection",
    });
    if let Shape::GeometryCollection(parts) = shape {
        out.push_str("\",\"geometries\":");
        list(out, parts, geojson);
        out.push('}');
        return;
    }
    out.push_str("\",\"coordinates\":");
    match shape {
        Shape::Point(c) => position(out, c),
        Shape::LineString(c) => line(out, c),
        Shape::Polygon(r) => rings(out, r),
        Shape::MultiPoint(p) => list(out, p, |c, out| position(out, c)),
        Shape::MultiLineString(l) => list(out, l, |c, out| line(out, c)),
        Shape::MultiPolygon(p) => list(out, p, |r, out| rings(out, r)),
        Shape::GeometryCollection(_) => {}
    }
    out.push('}');
}

fn list<T>(out: &mut String, items: impl Iterator<Item = T>, mut each: impl FnMut(T, &mut String)) {
    out.push('[');
    for (i, item) in items.enumerate() {
        if i > 0 {
            out.push(',');
        }
        each(item, out);
    }
    out.push(']');
}

/// A GeoJSON position; `[]` for an empty point (NaN x and y).
fn position(out: &mut String, c: Option<Coord>) {
    let Some(c) = c.filter(|c| !(c.x.is_nan() && c.y.is_nan())) else {
        out.push_str("[]");
        return;
    };
    out.push('[');
    json::real(out, c.x);
    out.push(',');
    json::real(out, c.y);
    if let Some(z) = c.z {
        out.push(',');
        json::real(out, z);
    }
    out.push(']');
}

fn line(out: &mut String, c: Coords<'_>) {
    list(out, c, |c, out| position(out, Some(c)));
}

fn rings(out: &mut String, r: Rings<'_>) {
    list(out, r, |c, out| line(out, c));
}
