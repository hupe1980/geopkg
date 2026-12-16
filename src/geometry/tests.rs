use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::*;

/// A GeoPackage point with an xy envelope, little-endian header and body.
pub(crate) fn point(x: f64, y: f64) -> Vec<u8> {
    let mut b = Vec::from(*b"GP\x00\x03");
    b.extend_from_slice(&4326i32.to_le_bytes());
    for v in [x, x, y, y] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.push(1);
    b.extend_from_slice(&1u32.to_le_bytes());
    b.extend_from_slice(&x.to_le_bytes());
    b.extend_from_slice(&y.to_le_bytes());
    b
}

fn geojson(blob: &[u8]) -> Result<String> {
    let mut s = String::new();
    Geometry::parse(blob)?.write_geojson(&mut s)?;
    Ok(s)
}

/// Well-known binary, big-endian, built from a type and a body.
fn wkb_be(t: u32, body: &[u8]) -> Vec<u8> {
    let mut b = alloc::vec![0u8];
    b.extend_from_slice(&t.to_be_bytes());
    b.extend_from_slice(body);
    b
}

fn header_none(wkb: &[u8]) -> Vec<u8> {
    let mut b = Vec::from(*b"GP\x00\x00");
    b.extend_from_slice(&0i32.to_be_bytes());
    b.extend_from_slice(wkb);
    b
}

fn be(vals: &[f64]) -> Vec<u8> {
    vals.iter().flat_map(|v| v.to_be_bytes()).collect()
}

fn count(n: u32) -> [u8; 4] {
    n.to_be_bytes()
}

#[test]
fn header_and_envelope() {
    let blob = point(4.0, 5.0);
    let g = Geometry::parse(&blob).unwrap();
    assert_eq!(g.srs_id(), 4326);
    assert_eq!(
        g.envelope(),
        Some(Envelope { min_x: 4.0, max_x: 4.0, min_y: 5.0, max_y: 5.0, z: None, m: None })
    );
    assert!(!g.is_empty() && !g.is_extended());
    assert_eq!(g.wkb().len(), 21);
    assert_eq!(geojson(&point(4.0, 5.0)).unwrap(), r#"{"type":"Point","coordinates":[4.0,5.0]}"#);
}

#[test]
fn envelope_variants() {
    for (code, z, m) in [(2u8, true, false), (3, false, true), (4, true, true)] {
        let mut b = Vec::from(*b"GP\x00");
        b.push(code << 1);
        b.extend_from_slice(&7i32.to_be_bytes());
        b.extend_from_slice(&be(&[0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0][..if code == 4 { 8 } else { 6 }]));
        let g = Geometry::parse(&b).unwrap();
        let e = g.envelope().unwrap();
        assert_eq!((g.srs_id(), e.z.is_some(), e.m.is_some()), (7, z, m));
        if code == 4 {
            assert_eq!(e.m, Some((6.0, 7.0)));
        }
    }
    assert!(Geometry::parse(b"GP\x00\x0a\x00\x00\x00\x00").is_err()); // code 5
    assert!(Geometry::parse(b"GP\x00\x40\x00\x00\x00\x00").is_err()); // reserved bit
    assert!(Geometry::parse(b"GP\x01\x00\x00\x00\x00\x00").is_err()); // version
    assert!(Geometry::parse(b"XP\x00\x00\x00\x00\x00\x00").is_err());
    assert!(Geometry::parse(b"GP\x00\x02\x00\x00\x00\x00").is_err()); // envelope missing
}

#[test]
fn every_type_in_both_byte_orders_and_dimensions() {
    let pt = wkb_be(1001, &be(&[1.0, 2.0, 3.0]));
    assert_eq!(geojson(&header_none(&pt)).unwrap(), r#"{"type":"Point","coordinates":[1.0,2.0,3.0]}"#);
    let measured = wkb_be(2001, &be(&[1.0, 2.0, 9.0]));
    assert_eq!(geojson(&header_none(&measured)).unwrap(), r#"{"type":"Point","coordinates":[1.0,2.0]}"#);
    let ptzm = wkb_be(0x8000_0001 | 0x4000_0000, &be(&[1.0, 2.0, 3.0, 9.0]));
    assert_eq!(geojson(&header_none(&ptzm)).unwrap(), r#"{"type":"Point","coordinates":[1.0,2.0,3.0]}"#);
    let empty = wkb_be(1, &be(&[f64::NAN, f64::NAN]));
    assert_eq!(geojson(&header_none(&empty)).unwrap(), r#"{"type":"Point","coordinates":[]}"#);

    let mut line = count(2).to_vec();
    line.extend(be(&[0.0, 0.0, 1.0, 1.0]));
    assert_eq!(
        geojson(&header_none(&wkb_be(2, &line))).unwrap(),
        r#"{"type":"LineString","coordinates":[[0.0,0.0],[1.0,1.0]]}"#
    );
    let mut poly = count(1).to_vec();
    poly.extend(&line);
    assert_eq!(
        geojson(&header_none(&wkb_be(3, &poly))).unwrap(),
        r#"{"type":"Polygon","coordinates":[[[0.0,0.0],[1.0,1.0]]]}"#
    );
    let mut multi = count(2).to_vec();
    multi.extend(wkb_be(3, &poly));
    // A little-endian part inside a big-endian multi-geometry.
    let mut le_poly = alloc::vec![1u8];
    le_poly.extend(3u32.to_le_bytes());
    le_poly.extend(1u32.to_le_bytes());
    le_poly.extend(2u32.to_le_bytes());
    for v in [0.0f64, 0.0, 1.0, 1.0] {
        le_poly.extend(v.to_le_bytes());
    }
    multi.extend(le_poly);
    assert_eq!(
        geojson(&header_none(&wkb_be(6, &multi))).unwrap(),
        r#"{"type":"MultiPolygon","coordinates":[[[[0.0,0.0],[1.0,1.0]]],[[[0.0,0.0],[1.0,1.0]]]]}"#
    );
    let mut mp = count(1).to_vec();
    mp.extend(wkb_be(1, &be(&[5.0, 6.0])));
    assert_eq!(
        geojson(&header_none(&wkb_be(4, &mp))).unwrap(),
        r#"{"type":"MultiPoint","coordinates":[[5.0,6.0]]}"#
    );
    let mut ml = count(1).to_vec();
    ml.extend(wkb_be(2, &line));
    assert_eq!(
        geojson(&header_none(&wkb_be(5, &ml))).unwrap(),
        r#"{"type":"MultiLineString","coordinates":[[[0.0,0.0],[1.0,1.0]]]}"#
    );
    let mut gc = count(2).to_vec();
    gc.extend(wkb_be(1, &be(&[5.0, 6.0])));
    gc.extend(wkb_be(7, &count(0)));
    assert_eq!(
        geojson(&header_none(&wkb_be(7, &gc))).unwrap(),
        r#"{"type":"GeometryCollection","geometries":[{"type":"Point","coordinates":[5.0,6.0]},{"type":"GeometryCollection","geometries":[]}]}"#
    );
}

#[test]
fn refusals() {
    // A curve, a wrong part type, a bad byte order, an extended geometry, a count beyond the input.
    assert_eq!(
        geojson(&header_none(&wkb_be(8, &count(0)))).unwrap_err().kind(),
        &ErrorKind::UnsupportedGeometryType(8)
    );
    let mut bad = count(1).to_vec();
    bad.extend(wkb_be(2, &count(0)));
    assert_eq!(
        geojson(&header_none(&wkb_be(4, &bad))).unwrap_err().kind(),
        &ErrorKind::InvalidGeometryPart(2)
    );
    assert_eq!(geojson(&header_none(&[2, 0, 0, 0, 1])).unwrap_err().kind(), &ErrorKind::InvalidByteOrder(2));
    let mut ext = header_none(&wkb_be(1, &be(&[0.0, 0.0])));
    ext[3] |= 0b10_0000;
    assert_eq!(geojson(&ext).unwrap_err().kind(), &ErrorKind::ExtendedGeometry);
    assert!(matches!(
        geojson(&header_none(&wkb_be(2, &count(u32::MAX)))).unwrap_err().kind(),
        ErrorKind::LengthTooLarge(_)
    ));
}

#[test]
fn deep_nesting_is_refused_without_overflow() {
    let mut wkb = wkb_be(7, &count(0));
    for _ in 0..10_000 {
        let mut outer = wkb_be(7, &count(1));
        outer.extend(&wkb);
        wkb = outer;
    }
    assert_eq!(geojson(&header_none(&wkb)).unwrap_err().kind(), &ErrorKind::GeometryTooDeep);
    let mut ok = wkb_be(7, &count(0));
    for _ in 0..32 {
        let mut outer = wkb_be(7, &count(1));
        outer.extend(&ok);
        ok = outer;
    }
    assert!(geojson(&header_none(&ok)).is_ok());
}

/// Little-endian well-known binary of a type, a count and positions, as written by hand.
fn wkb_le(t: u32, counts: &[u32], values: &[f64]) -> Vec<u8> {
    let mut b = alloc::vec![1u8];
    b.extend(t.to_le_bytes());
    for c in counts {
        b.extend(c.to_le_bytes());
    }
    for v in values {
        b.extend(v.to_le_bytes());
    }
    b
}

fn coords(c: Coords<'_>) -> Vec<[f64; 2]> {
    c.map(Coord::xy).collect()
}

#[test]
fn constructors_write_what_encode_writes() {
    let line = [[1.0, 2.0], [3.0, -4.0], [f64::NAN, 9.0]];
    assert_eq!(
        Geometry::line_string(7, &line).unwrap(),
        Geometry::encode(7, &wkb_le(2, &[3], &[1.0, 2.0, 3.0, -4.0, f64::NAN, 9.0])).unwrap()
    );
    let line_z = [[1.0, 2.0, 3.0], [4.0, 5.0, 6.0]];
    assert_eq!(
        Geometry::line_string(7, &line_z).unwrap(),
        Geometry::encode(7, &wkb_le(1002, &[2], &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0])).unwrap()
    );
    assert_eq!(Geometry::point(7, [1.0, 2.0]), Geometry::encode(7, &wkb_le(1, &[], &[1.0, 2.0])).unwrap());
    assert_eq!(
        Geometry::point(7, [1.0, 2.0, 3.0]),
        Geometry::encode(7, &wkb_le(1001, &[], &[1.0, 2.0, 3.0])).unwrap()
    );
    // Empty: the empty flag and no envelope.
    let empty = Geometry::point(7, [f64::NAN, f64::NAN]);
    assert_eq!(empty, Geometry::encode(7, &wkb_le(1, &[], &[f64::NAN, f64::NAN])).unwrap());
    assert!(Geometry::parse(&empty).unwrap().is_empty());
    let none: [[f64; 2]; 0] = [];
    let empty_line = Geometry::line_string(7, &none).unwrap();
    assert_eq!(empty_line, Geometry::encode(7, &wkb_le(2, &[0], &[])).unwrap());
    assert!(Geometry::parse(&empty_line).unwrap().is_empty());
    let empty_polygon = Geometry::polygon::<[f64; 2], [[f64; 2]; 0]>(7, &[]).unwrap();
    assert_eq!(empty_polygon, Geometry::encode(7, &wkb_le(3, &[0], &[])).unwrap());

    // A polygon's open ring is closed; a closed one is kept; a hole as a Vec.
    let polygon = Geometry::polygon(
        7,
        &[vec![[0.0, 0.0], [4.0, 0.0], [4.0, 4.0]], vec![[1.0, 1.0], [2.0, 1.0], [1.0, 1.0]]],
    )
    .unwrap();
    let mut body = wkb_le(3, &[2, 4], &[0.0, 0.0, 4.0, 0.0, 4.0, 4.0, 0.0, 0.0]);
    body.extend(3u32.to_le_bytes());
    for v in [1.0f64, 1.0, 2.0, 1.0, 1.0, 1.0] {
        body.extend(v.to_le_bytes());
    }
    assert_eq!(polygon, Geometry::encode(7, &body).unwrap());

    let mut mp = wkb_le(4, &[2], &[]);
    mp.extend(wkb_le(1, &[], &[1.0, 2.0]));
    mp.extend(wkb_le(1, &[], &[3.0, 4.0]));
    assert_eq!(
        Geometry::multi_point(7, &[[1.0, 2.0], [3.0, 4.0]]).unwrap(),
        Geometry::encode(7, &mp).unwrap()
    );
    let mut ml = wkb_le(5, &[2], &[]);
    ml.extend(wkb_le(2, &[2], &[0.0, 0.0, 1.0, 1.0]));
    ml.extend(wkb_le(2, &[0], &[]));
    assert_eq!(
        Geometry::multi_line_string(7, &[&[[0.0, 0.0], [1.0, 1.0]][..], &[]]).unwrap(),
        Geometry::encode(7, &ml).unwrap()
    );
    let mut mpoly = wkb_le(1006, &[1], &[]);
    mpoly.extend(wkb_le(1003, &[1, 4], &[0.0, 0.0, 1.0, 1.0, 0.0, 2.0, 1.0, 1.0, 1.0, 0.0, 0.0, 1.0]));
    assert_eq!(
        Geometry::multi_polygon(7, &[[[[0.0, 0.0, 1.0], [1.0, 0.0, 2.0], [1.0, 1.0, 1.0]]]]).unwrap(),
        Geometry::encode(7, &mpoly).unwrap()
    );
}

#[test]
#[cfg(target_pointer_width = "64")]
fn counts_beyond_u32_are_refused() {
    // Zero-sized rings: four billion of them take no memory.
    let rings = alloc::vec![[[0.0f64; 2]; 0]; 1 << 32];
    assert!(matches!(Geometry::polygon(0, &rings).unwrap_err().kind(), ErrorKind::LengthTooLarge(_)));
    assert!(matches!(
        Geometry::multi_line_string(0, &rings).unwrap_err().kind(),
        ErrorKind::LengthTooLarge(_)
    ));
    assert!(matches!(
        Geometry::multi_polygon(0, &[&rings[..]]).unwrap_err().kind(),
        ErrorKind::LengthTooLarge(_)
    ));
}

#[test]
fn shapes_give_the_coordinates() {
    let blob = Geometry::line_string(4326, &[[13.4, 52.5], [13.5, 52.6]]).unwrap();
    let g = Geometry::parse(&blob).unwrap();
    let Shape::LineString(line) = g.shape().unwrap() else { panic!() };
    assert_eq!(line.len(), 2);
    assert_eq!(line.clone().next_back().map(Coord::xy), Some([13.5, 52.6]));
    assert_eq!(coords(line), [[13.4, 52.5], [13.5, 52.6]]);

    // Big-endian XYZM point, XYM line: z and m come through.
    let Shape::Point(Some(p)) =
        Geometry::parse(&header_none(&wkb_be(3001, &be(&[1.0, 2.0, 3.0, 4.0])))).unwrap().shape().unwrap()
    else {
        panic!()
    };
    assert_eq!(p, Coord { x: 1.0, y: 2.0, z: Some(3.0), m: Some(4.0) });
    let mut xym = count(1).to_vec();
    xym.extend(be(&[1.0, 2.0, 9.0]));
    let blob = header_none(&wkb_be(2002, &xym));
    let Shape::LineString(mut line) = Geometry::parse(&blob).unwrap().shape().unwrap() else { panic!() };
    assert_eq!(line.next(), Some(Coord { x: 1.0, y: 2.0, z: None, m: Some(9.0) }));
    let empty = Geometry::point(0, [f64::NAN, f64::NAN]);
    assert!(matches!(Geometry::parse(&empty).unwrap().shape().unwrap(), Shape::Point(None)));

    // Polygons: the exterior first; multi parts typed, each with its own byte order.
    let blob = Geometry::multi_polygon(0, &[vec![vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]]], vec![]]).unwrap();
    let Shape::MultiPolygon(mut polygons) = Geometry::parse(&blob).unwrap().shape().unwrap() else {
        panic!()
    };
    assert_eq!(polygons.len(), 2);
    let mut first = polygons.next().unwrap();
    assert_eq!(coords(first.next().unwrap()), [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 0.0]]);
    assert!(first.next().is_none());
    assert_eq!(polygons.next().unwrap().len(), 0);
    assert!(polygons.next().is_none());

    let mut gc = count(3).to_vec();
    gc.extend(wkb_be(1, &be(&[5.0, 6.0])));
    gc.extend(wkb_le(2, &[1], &[7.0, 8.0]));
    let mut inner = count(1).to_vec();
    inner.extend(wkb_be(1, &be(&[f64::NAN, f64::NAN])));
    gc.extend(wkb_be(4, &inner));
    let blob = header_none(&wkb_be(7, &gc));
    let Shape::GeometryCollection(parts) = Geometry::parse(&blob).unwrap().shape().unwrap() else { panic!() };
    let parts: Vec<Shape<'_>> = parts.collect();
    assert_eq!(
        parts.iter().map(Shape::geometry_type).collect::<Vec<_>>(),
        [GeometryType::Point, GeometryType::LineString, GeometryType::MultiPoint]
    );
    let Shape::MultiPoint(points) = parts[2].clone() else { panic!() };
    assert_eq!(points.collect::<Vec<_>>(), [None]);
    assert_eq!(alloc::format!("{:?}", parts[1]), "LineString([Coord { x: 7.0, y: 8.0, z: None, m: None }])");

    // Trailing bytes after a complete body are ignored, as by the envelope reader.
    let mut trailing = Geometry::point(0, [1.0, 2.0]);
    trailing.extend_from_slice(b"junk");
    assert!(matches!(Geometry::parse(&trailing).unwrap().shape().unwrap(), Shape::Point(Some(_))));
}

#[test]
fn a_shape_built_back_is_the_same_blob() {
    let blob = Geometry::multi_line_string(
        9,
        &[vec![[1.0, 2.0, 3.0], [4.0, 5.0, 6.0]], vec![[7.0, 8.0, 9.0], [1.0, 1.0, 1.0]]],
    )
    .unwrap();
    let Shape::MultiLineString(lines) = Geometry::parse(&blob).unwrap().shape().unwrap() else { panic!() };
    let lines: Vec<Vec<[f64; 3]>> =
        lines.map(|l| l.map(|c| [c.x, c.y, c.z.unwrap_or_default()]).collect()).collect();
    assert_eq!(Geometry::multi_line_string(9, &lines).unwrap(), blob);
}

#[test]
fn malformed_bodies_are_refused_before_any_walk() {
    // A polygon whose second ring claims more positions than there are bytes.
    let mut poly = count(2).to_vec();
    poly.extend(count(1));
    poly.extend(be(&[0.0, 0.0]));
    poly.extend(count(5));
    poly.extend(be(&[0.0, 0.0]));
    let err = Geometry::parse(&header_none(&wkb_be(3, &poly))).unwrap().shape().unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::LengthTooLarge(5)));
    assert_eq!(err.offset(), Some(29));
    // A truncated point names where its bytes end.
    let err = Geometry::parse(&header_none(&wkb_be(1, &be(&[1.0])))).unwrap().shape().unwrap_err();
    assert_eq!((err.kind(), err.offset()), (&ErrorKind::UnexpectedEnd, Some(13)));
    // A collection whose second part is a curve.
    let mut gc = count(2).to_vec();
    gc.extend(wkb_be(1, &be(&[5.0, 6.0])));
    gc.extend(wkb_be(8, &count(0)));
    assert_eq!(
        Geometry::parse(&header_none(&wkb_be(7, &gc))).unwrap().shape().unwrap_err().kind(),
        &ErrorKind::UnsupportedGeometryType(8)
    );
}
