use alloc::string::String;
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
