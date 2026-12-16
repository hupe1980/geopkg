//! GeoPackage geometries: the binary header with its envelope, and the well-known binary body.
//!
//! OGC 12-128 (GeoPackage Encoding Standard) §2.1.3 "Geometry Encoding", Table 3 "GeoPackageBinary":
//! the magic `GP`, a version byte (0 for version 1), a flags byte, the `srs_id` as int32, an envelope of
//! 0, 4, 6, 6 or 8 doubles, then the geometry as well-known binary. Flags: bits 7–6 reserved (0), bit 5
//! extended type, bit 4 empty geometry, bits 3–1 envelope contents indicator (0 none, 1 xy, 2 xyz, 3 xym,
//! 4 xyzm), bit 0 byte order of the header (1 little-endian).

mod build;
mod shape;
mod wkb;

use alloc::string::String;
use alloc::vec::Vec;

pub use build::Position;
use build::{Writer, fits, size};
pub use shape::{Coord, Coords, LineStrings, Points, Polygons, Rings, Shape, Shapes};

/// A geometry type of OGC 12-128 Annex G: the core types (codes 0–7) and the non-linear extension types (8–14).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GeometryType {
    /// Any geometry.
    Geometry,
    /// A point.
    Point,
    /// A line string.
    LineString,
    /// A polygon.
    Polygon,
    /// Points.
    MultiPoint,
    /// Line strings.
    MultiLineString,
    /// Polygons.
    MultiPolygon,
    /// Any geometries.
    GeometryCollection,
    /// A circular arc string (non-linear extension, Annex F.1).
    CircularString,
    /// A curve of line and arc strings.
    CompoundCurve,
    /// A polygon with curved rings.
    CurvePolygon,
    /// Curves.
    MultiCurve,
    /// Surfaces.
    MultiSurface,
    /// Any curve.
    Curve,
    /// Any surface.
    Surface,
}

const TYPES: [GeometryType; 15] = [
    GeometryType::Geometry,
    GeometryType::Point,
    GeometryType::LineString,
    GeometryType::Polygon,
    GeometryType::MultiPoint,
    GeometryType::MultiLineString,
    GeometryType::MultiPolygon,
    GeometryType::GeometryCollection,
    GeometryType::CircularString,
    GeometryType::CompoundCurve,
    GeometryType::CurvePolygon,
    GeometryType::MultiCurve,
    GeometryType::MultiSurface,
    GeometryType::Curve,
    GeometryType::Surface,
];

impl GeometryType {
    /// The type code of Annex G (the well-known binary type without Z and M).
    pub fn code(self) -> u32 {
        // TYPES lists the types in code order.
        TYPES.iter().position(|&t| t == self).and_then(|i| u32::try_from(i).ok()).unwrap_or(0)
    }

    /// The type with Annex G code `code`.
    pub fn from_code(code: u32) -> Option<Self> {
        TYPES.get(usize::try_from(code).ok()?).copied()
    }

    /// The uppercase name `gpkg_geometry_columns.geometry_type_name` uses (Annex G).
    pub fn name(self) -> &'static str {
        match self {
            Self::Geometry => "GEOMETRY",
            Self::Point => "POINT",
            Self::LineString => "LINESTRING",
            Self::Polygon => "POLYGON",
            Self::MultiPoint => "MULTIPOINT",
            Self::MultiLineString => "MULTILINESTRING",
            Self::MultiPolygon => "MULTIPOLYGON",
            Self::GeometryCollection => "GEOMETRYCOLLECTION",
            Self::CircularString => "CIRCULARSTRING",
            Self::CompoundCurve => "COMPOUNDCURVE",
            Self::CurvePolygon => "CURVEPOLYGON",
            Self::MultiCurve => "MULTICURVE",
            Self::MultiSurface => "MULTISURFACE",
            Self::Curve => "CURVE",
            Self::Surface => "SURFACE",
        }
    }

    /// The type named `name` exactly as Annex G writes it (uppercase; Requirement 25).
    pub fn from_name(name: &str) -> Option<Self> {
        TYPES.iter().copied().find(|t| t.name() == name)
    }

    /// Whether this is one of the non-linear extension types, which need a `gpkg_geom_<NAME>` row in
    /// `gpkg_extensions` (Requirements 67, 68).
    pub fn is_extension(self) -> bool {
        self.code() >= 8
    }

    /// Whether a column of this type may hold a geometry of type `other` (Requirement 32): the same type or a
    /// subtype. Annex G: GEOMETRY's subtypes are POINT, CURVE, SURFACE and GEOMETRYCOLLECTION; CURVE's
    /// LINESTRING, CIRCULARSTRING and COMPOUNDCURVE; SURFACE's CURVEPOLYGON; CURVEPOLYGON's POLYGON;
    /// GEOMETRYCOLLECTION's MULTIPOINT, MULTICURVE and MULTISURFACE; MULTICURVE's MULTILINESTRING;
    /// MULTISURFACE's MULTIPOLYGON.
    pub fn accepts(self, other: Self) -> bool {
        let mut t = Some(other);
        // Up the chain of supertypes; at most four steps.
        for _ in 0..6 {
            match t {
                Some(x) if x == self => return true,
                Some(x) => t = x.parent(),
                None => return false,
            }
        }
        false
    }

    fn parent(self) -> Option<Self> {
        Some(match self {
            Self::Geometry => return None,
            Self::Point | Self::Curve | Self::Surface | Self::GeometryCollection => Self::Geometry,
            Self::LineString | Self::CircularString | Self::CompoundCurve => Self::Curve,
            Self::CurvePolygon => Self::Surface,
            Self::Polygon => Self::CurvePolygon,
            Self::MultiPoint | Self::MultiCurve | Self::MultiSurface => Self::GeometryCollection,
            Self::MultiLineString => Self::MultiCurve,
            Self::MultiPolygon => Self::MultiSurface,
        })
    }
}

impl core::fmt::Display for GeometryType {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.name())
    }
}

use crate::error::{Error, ErrorKind, Result};

/// A bounding box from a geometry header: x and y always, z and m when the header has them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Envelope {
    /// Smallest x.
    pub min_x: f64,
    /// Largest x.
    pub max_x: f64,
    /// Smallest y.
    pub min_y: f64,
    /// Largest y.
    pub max_y: f64,
    /// Smallest and largest z.
    pub z: Option<(f64, f64)>,
    /// Smallest and largest m.
    pub m: Option<(f64, f64)>,
}

impl Envelope {
    /// A two-dimensional box from its corners, in the order GeoJSON's `bbox` uses.
    pub fn new(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> Self {
        Self { min_x, max_x, min_y, max_y, z: None, m: None }
    }

    /// Whether the two boxes share at least one point in x and y (edges count).
    pub fn intersects(&self, other: &Envelope) -> bool {
        self.min_x <= other.max_x
            && other.min_x <= self.max_x
            && self.min_y <= other.max_y
            && other.min_y <= self.max_y
    }
}

/// A GeoPackage geometry blob, borrowed: the header is decoded, the body stays well-known binary.
///
/// The envelope and spatial reference come without decoding the body, which is what bounding-box filters
/// need.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geometry<'a> {
    srs_id: i32,
    envelope: Option<Envelope>,
    empty: bool,
    extended: bool,
    wkb: &'a [u8],
}

impl<'a> Geometry<'a> {
    /// Decodes the header of a GeoPackage geometry blob.
    ///
    /// # Errors
    ///
    /// No `GP` magic, a version other than 0, reserved flag bits, an envelope code above 4, or a blob shorter
    /// than its header.
    pub fn parse(blob: &'a [u8]) -> Result<Self> {
        if blob.get(..2) != Some(b"GP") {
            return Err(Error::at(ErrorKind::InvalidGeometryMagic, 0));
        }
        let version = *blob.get(2).ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, 2))?;
        if version != 0 {
            return Err(Error::at(ErrorKind::UnsupportedGeometryVersion(version), 2));
        }
        let flags = *blob.get(3).ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, 3))?;
        let doubles = match (flags >> 1) & 0b111 {
            0 => 0,
            1 => 4,
            2 | 3 => 6,
            4 => 8,
            _ => return Err(Error::at(ErrorKind::InvalidGeometryFlags(flags), 3)),
        };
        if flags & 0b1100_0000 != 0 {
            return Err(Error::at(ErrorKind::InvalidGeometryFlags(flags), 3));
        }
        let little = flags & 1 == 1;
        let word = |at: usize| -> Result<[u8; 8]> {
            blob.get(at..at + 8)
                .and_then(|b| <[u8; 8]>::try_from(b).ok())
                .ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, at))
        };
        let srs = blob
            .get(4..8)
            .and_then(|b| <[u8; 4]>::try_from(b).ok())
            .ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, 4))?;
        let srs_id = if little { i32::from_le_bytes(srs) } else { i32::from_be_bytes(srs) };
        let double = |i: usize| -> Result<f64> {
            let b = word(8 + 8 * i)?;
            Ok(f64::from_bits(if little { u64::from_le_bytes(b) } else { u64::from_be_bytes(b) }))
        };
        let envelope = if doubles == 0 {
            None
        } else {
            let code = (flags >> 1) & 0b111;
            let pair = |i: usize| -> Result<(f64, f64)> { Ok((double(i)?, double(i + 1)?)) };
            Some(Envelope {
                min_x: double(0)?,
                max_x: double(1)?,
                min_y: double(2)?,
                max_y: double(3)?,
                z: if code == 2 || code == 4 { Some(pair(4)?) } else { None },
                m: match code {
                    3 => Some(pair(4)?),
                    4 => Some(pair(6)?),
                    _ => None,
                },
            })
        };
        let wkb = blob.get(8 + 8 * doubles..).unwrap_or_default();
        Ok(Self { srs_id, envelope, empty: flags & 0b1_0000 != 0, extended: flags & 0b10_0000 != 0, wkb })
    }

    /// A GeoPackage geometry blob from well-known binary: a little-endian header with the XY envelope computed
    /// from the coordinates, or the empty flag for an empty geometry (OGC 12-128 §2.1.3, Table 3; Requirement 19
    /// writes empty points with NaN coordinates).
    ///
    /// ```
    /// # fn main() -> Result<(), geopkg::Error> {
    /// // POINT(13.4 52.5), little-endian well-known binary.
    /// let mut wkb = vec![1, 1, 0, 0, 0];
    /// wkb.extend_from_slice(&13.4f64.to_le_bytes());
    /// wkb.extend_from_slice(&52.5f64.to_le_bytes());
    /// let blob = geopkg::Geometry::encode(4326, &wkb)?;
    /// let g = geopkg::Geometry::parse(&blob)?;
    /// assert_eq!(g.envelope().map(|e| e.min_x), Some(13.4));
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Malformed or unsupported well-known binary.
    pub fn encode(srs_id: i32, wkb: &[u8]) -> Result<Vec<u8>> {
        let envelope =
            wkb::envelope(wkb)?.filter(|e| ![e.min_x, e.max_x, e.min_y, e.max_y].iter().any(|v| v.is_nan()));
        let mut out = Vec::with_capacity(40 + wkb.len());
        out.extend_from_slice(b"GP\0");
        if let Some(e) = envelope {
            out.push(0b0000_0011);
            out.extend_from_slice(&srs_id.to_le_bytes());
            for v in [e.min_x, e.max_x, e.min_y, e.max_y] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        } else {
            out.push(0b0001_0001);
            out.extend_from_slice(&srs_id.to_le_bytes());
        }
        out.extend_from_slice(wkb);
        Ok(out)
    }

    /// A point: `[x, y]`, or `[x, y, z]`. NaN x and y make the empty point (OGC 12-128 Requirement 19).
    ///
    /// ```
    /// let blob = geopkg::Geometry::point(4326, [13.40, 52.52]);
    /// # assert_eq!(geopkg::Geometry::parse(&blob).unwrap().envelope().map(|e| e.max_y), Some(52.52));
    /// ```
    pub fn point<P: Position>(srs_id: i32, position: P) -> Vec<u8> {
        let mut w = Writer::new(srs_id, 5 + size::<P>());
        w.header::<P>(1);
        w.position(&position);
        w.finish()
    }

    /// A line string through `positions`; none makes the empty line string.
    ///
    /// ```
    /// # fn main() -> Result<(), geopkg::Error> {
    /// let blob = geopkg::Geometry::line_string(4326, &[[13.40, 52.52], [13.38, 52.51]])?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// `LengthTooLarge` for more than 2³²−1 positions, which well-known binary cannot count.
    pub fn line_string<P: Position>(srs_id: i32, positions: &[P]) -> Result<Vec<u8>> {
        let mut w = Writer::new(srs_id, 9 + positions.len().saturating_mul(size::<P>()));
        w.header::<P>(2);
        w.positions(positions, false)?;
        Ok(w.finish())
    }

    /// A polygon of `rings`, the exterior first, then the holes. A ring whose last position differs from its
    /// first is closed by repeating the first (OGC 06-103r4 §6.1.7.1); none makes the empty polygon.
    ///
    /// ```
    /// # fn main() -> Result<(), geopkg::Error> {
    /// let square = geopkg::Geometry::polygon(4326, &[[[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]])?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// `LengthTooLarge` for more than 2³²−1 rings or positions in a ring.
    pub fn polygon<P: Position, R: AsRef<[P]>>(srs_id: i32, rings: &[R]) -> Result<Vec<u8>> {
        fits(rings.len())?;
        let mut w = Writer::new(srs_id, 9 + rings_size(rings));
        w.header::<P>(3);
        w.count(rings.len())?;
        for ring in rings {
            w.positions(ring.as_ref(), true)?;
        }
        Ok(w.finish())
    }

    /// A multi point of `positions`.
    ///
    /// # Errors
    ///
    /// `LengthTooLarge` for more than 2³²−1 points.
    pub fn multi_point<P: Position>(srs_id: i32, positions: &[P]) -> Result<Vec<u8>> {
        let mut w = Writer::new(srs_id, 9 + positions.len().saturating_mul(5 + size::<P>()));
        w.header::<P>(4);
        w.count(positions.len())?;
        for p in positions {
            w.header::<P>(1);
            w.position(p);
        }
        Ok(w.finish())
    }

    /// A multi line string of `lines`, each a list of positions.
    ///
    /// # Errors
    ///
    /// `LengthTooLarge` for more than 2³²−1 lines or positions in a line.
    pub fn multi_line_string<P: Position, L: AsRef<[P]>>(srs_id: i32, lines: &[L]) -> Result<Vec<u8>> {
        fits(lines.len())?;
        let body = lines
            .iter()
            .fold(9_usize, |n, l| n.saturating_add(9 + l.as_ref().len().saturating_mul(size::<P>())));
        let mut w = Writer::new(srs_id, body);
        w.header::<P>(5);
        w.count(lines.len())?;
        for line in lines {
            w.header::<P>(2);
            w.positions(line.as_ref(), false)?;
        }
        Ok(w.finish())
    }

    /// A multi polygon of `polygons`, each a list of rings as [`Geometry::polygon`] takes them.
    ///
    /// # Errors
    ///
    /// `LengthTooLarge` for more than 2³²−1 polygons, rings in a polygon or positions in a ring.
    pub fn multi_polygon<P: Position, R: AsRef<[P]>, G: AsRef<[R]>>(
        srs_id: i32,
        polygons: &[G],
    ) -> Result<Vec<u8>> {
        fits(polygons.len())?;
        let mut body = 9_usize;
        for polygon in polygons {
            let rings = polygon.as_ref();
            fits(rings.len())?;
            body = body.saturating_add(9 + rings_size(rings));
        }
        let mut w = Writer::new(srs_id, body);
        w.header::<P>(6);
        w.count(polygons.len())?;
        for polygon in polygons {
            w.header::<P>(3);
            w.count(polygon.as_ref().len())?;
            for ring in polygon.as_ref() {
                w.positions(ring.as_ref(), true)?;
            }
        }
        Ok(w.finish())
    }

    /// The spatial reference system id (`gpkg_spatial_ref_sys.srs_id`).
    pub fn srs_id(&self) -> i32 {
        self.srs_id
    }

    /// The envelope stored in the header, if the writer stored one.
    pub fn envelope(&self) -> Option<Envelope> {
        self.envelope
    }

    /// Whether the header marks the geometry as empty.
    pub fn is_empty(&self) -> bool {
        self.empty
    }

    /// Whether the body uses an extension's encoding (the GeoPackage "extended" type).
    pub fn is_extended(&self) -> bool {
        self.extended
    }

    /// The envelope in x and y: the header's when it has one, else computed from the coordinates; `None` for an
    /// empty geometry.
    ///
    /// # Errors
    ///
    /// An extended geometry without a header envelope, or malformed well-known binary.
    pub fn bounds(&self) -> Result<Option<Envelope>> {
        if self.empty {
            return Ok(None);
        }
        if let Some(e) = self.envelope {
            return Ok(Some(Envelope { z: None, m: None, ..e }));
        }
        if self.extended {
            return Err(Error::new(ErrorKind::ExtendedGeometry));
        }
        wkb::envelope(self.wkb)
    }

    /// The well-known binary type of the body and whether it has Z and M values (OGC 06-103r4 §8.2.3: ISO
    /// codes add 1000 for Z, 2000 for M, 3000 for both; the EWKB flags `0x8000_0000` Z and `0x4000_0000` M are
    /// read too).
    ///
    /// # Errors
    ///
    /// An extended geometry, a body shorter than its type, a byte-order mark other than 0 or 1, or a type code
    /// that is not one of Annex G.
    pub fn kind(&self) -> Result<(GeometryType, bool, bool)> {
        if self.extended {
            return Err(Error::new(ErrorKind::ExtendedGeometry));
        }
        let little = match self.wkb.first() {
            Some(0) => false,
            Some(1) => true,
            Some(&b) => return Err(Error::at(ErrorKind::InvalidByteOrder(b), 0)),
            None => return Err(Error::at(ErrorKind::UnexpectedEnd, 0)),
        };
        let raw = self
            .wkb
            .get(1..5)
            .and_then(|b| <[u8; 4]>::try_from(b).ok())
            .map(|b| if little { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
            .ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, 1))?;
        let (mut z, mut m) = (raw & 0x8000_0000 != 0, raw & 0x4000_0000 != 0);
        let code = raw & 0x0FFF_FFFF;
        let base = match code / 1000 {
            0 => code,
            1 => {
                z = true;
                code - 1000
            }
            2 => {
                m = true;
                code - 2000
            }
            3 => {
                (z, m) = (true, true);
                code - 3000
            }
            _ => return Err(Error::at(ErrorKind::UnsupportedGeometryType(raw), 1)),
        };
        let t = GeometryType::from_code(base)
            .ok_or_else(|| Error::at(ErrorKind::UnsupportedGeometryType(raw), 1))?;
        Ok((t, z, m))
    }

    /// Reads the whole body and returns the bounds of its points (control points of curves included), `None`
    /// when it has none.
    pub(crate) fn points(&self) -> Result<Option<Envelope>> {
        if self.extended {
            return Err(Error::new(ErrorKind::ExtendedGeometry));
        }
        wkb::walk(self.wkb)
    }

    /// The body: well-known binary for a standard geometry.
    pub fn wkb(&self) -> &'a [u8] {
        self.wkb
    }

    /// The body as typed parts with their coordinates, borrowed: see [`Shape`].
    ///
    /// ```
    /// # fn main() -> Result<(), geopkg::Error> {
    /// use geopkg::{Geometry, Shape};
    /// let blob = Geometry::line_string(4326, &[[13.40, 52.52], [13.38, 52.51]])?;
    /// if let Shape::LineString(line) = Geometry::parse(&blob)?.shape()? {
    ///     for c in line {
    ///         println!("{} {}", c.x, c.y);
    ///     }
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// An extended geometry; a curve of the non-linear extension or an unknown type
    /// (`UnsupportedGeometryType`; [`Geometry::kind`] and [`Geometry::bounds`] still answer); malformed
    /// well-known binary, with its byte offset: a count beyond the bytes there are, a multi geometry's part of
    /// another type, nesting deeper than 32 levels.
    pub fn shape(&self) -> Result<Shape<'a>> {
        if self.extended {
            return Err(Error::new(ErrorKind::ExtendedGeometry));
        }
        shape::read(&mut wkb::Reader { buf: self.wkb, pos: 0 }, 0)
    }

    /// Appends the geometry as a GeoJSON geometry object (RFC 7946 §3.1). Z is kept, M is dropped.
    ///
    /// # Errors
    ///
    /// Those of [`Geometry::shape`]; nothing is appended on error.
    pub fn write_geojson(&self, out: &mut String) -> Result<()> {
        shape::geojson(self.shape()?, out);
        Ok(())
    }
}

/// Bytes of a polygon's rings, each closed: a size hint.
fn rings_size<P: Position, R: AsRef<[P]>>(rings: &[R]) -> usize {
    rings
        .iter()
        .fold(4_usize, |n, r| n.saturating_add(4 + (r.as_ref().len() + 1).saturating_mul(size::<P>())))
}

#[cfg(test)]
mod tests;
