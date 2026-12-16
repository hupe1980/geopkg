//! Any bytes as a GeoPackage geometry: an error, or a shape whose walk agrees with the envelope reader and a
//! GeoJSON geometry; never a panic or a stack overflow.
#![no_main]

use geopkg::geometry::{Coord, Coords, Rings, Shape};
use geopkg::Geometry;
use libfuzzer_sys::fuzz_target;

fn add(bounds: &mut Option<[f64; 4]>, c: Coord) {
    if c.x.is_nan() || c.y.is_nan() {
        return;
    }
    let b = bounds.get_or_insert([c.x, c.x, c.y, c.y]);
    *b = [b[0].min(c.x), b[1].max(c.x), b[2].min(c.y), b[3].max(c.y)];
}

fn coords(c: Coords<'_>, bounds: &mut Option<[f64; 4]>) {
    let n = c.len();
    assert_eq!(c.map(|c| add(bounds, c)).count(), n);
}

fn rings(r: Rings<'_>, bounds: &mut Option<[f64; 4]>) {
    let n = r.len();
    assert_eq!(r.map(|c| coords(c, bounds)).count(), n);
}

/// Walks every part, checking that each iterator yields as many items as it said, and collects the bounds of
/// the positions whose x and y are numbers.
fn walk(shape: Shape<'_>, bounds: &mut Option<[f64; 4]>) {
    match shape {
        Shape::Point(c) => c.into_iter().for_each(|c| add(bounds, c)),
        Shape::LineString(c) => coords(c, bounds),
        Shape::Polygon(r) => rings(r, bounds),
        Shape::MultiPoint(p) => {
            let n = p.len();
            assert_eq!(p.map(|c| c.into_iter().for_each(|c| add(bounds, c))).count(), n);
        }
        Shape::MultiLineString(l) => {
            let n = l.len();
            assert_eq!(l.map(|c| coords(c, bounds)).count(), n);
        }
        Shape::MultiPolygon(p) => {
            let n = p.len();
            assert_eq!(p.map(|r| rings(r, bounds)).count(), n);
        }
        Shape::GeometryCollection(s) => {
            let n = s.len();
            assert_eq!(s.map(|s| walk(s, bounds)).count(), n);
        }
        _ => {}
    }
}

fuzz_target!(|data: &[u8]| {
    // Also try the bytes as a body behind a minimal header.
    let mut framed = b"GP\x00\x01\x00\x00\x00\x00".to_vec();
    framed.extend_from_slice(data);
    for blob in [data, &framed] {
        let Ok(g) = Geometry::parse(blob) else { continue };
        let _ = (g.srs_id(), g.envelope(), g.is_empty());
        let mut out = String::new();
        if g.write_geojson(&mut out).is_err() {
            assert!(out.is_empty(), "nothing is written on error");
        }
        let Ok(shape) = g.shape() else {
            assert!(out.is_empty(), "GeoJSON and the shape refuse the same bodies");
            continue;
        };
        assert!(!out.is_empty());
        let mut bounds = None;
        walk(shape, &mut bounds);
        // The envelope reader is a separate walk of the same bytes: encode's header holds what it found.
        let encoded = Geometry::encode(0, g.wkb()).expect("a body the shape accepts has an envelope");
        let e = Geometry::parse(&encoded).unwrap().envelope().map(|e| [e.min_x, e.max_x, e.min_y, e.max_y]);
        assert_eq!(e, bounds, "the walk and the envelope reader see the same positions");
    }
});
