"""GDAL (through fiona) as the oracle for geopkg's GeoPackage layer.

For a seeded corpus of GeoPackages that GDAL writes (every geometry type, Z, NULL geometries, attributes of
each type, with and without a spatial index) it checks:

- layers: `geopkg info` lists the layers GDAL lists, with their feature counts;
- features: `geopkg features` gives each feature's id, properties and coordinates as GDAL reads them;
- bbox: `geopkg bbox` returns exactly the features whose envelope meets the box, in id order, for random boxes;
- Arrow: `geopkg arrow` is an Arrow IPC stream pyarrow reads, with the values and WKB of GDAL's own Arrow
  export (pyogrio `read_arrow`).

Usage: gdal.py <geopkg-binary> [count] [seed]
"""

import json
import os
import random
import subprocess
import sys
import tempfile

import fiona
import pyarrow as pa
import pyogrio
from fiona.crs import CRS

TYPES = ["Point", "LineString", "Polygon", "MultiPoint", "MultiLineString", "MultiPolygon", "GeometryCollection"]


def coord(rng, z):
    c = [round(rng.uniform(-180, 180), rng.choice([0, 3, 9])), round(rng.uniform(-90, 90), rng.choice([0, 3, 9]))]
    return tuple(c + [rng.uniform(-100, 100)] if z else c)


def ring(rng, z):
    pts = [coord(rng, z) for _ in range(rng.randint(3, 8))]
    return pts + [pts[0]]


def geometry(rng, kind, z):
    if kind == "Point":
        return {"type": kind, "coordinates": coord(rng, z)}
    if kind == "LineString":
        return {"type": kind, "coordinates": [coord(rng, z) for _ in range(rng.randint(2, 20))]}
    if kind == "Polygon":
        return {"type": kind, "coordinates": [ring(rng, z) for _ in range(rng.randint(1, 3))]}
    if kind == "MultiPoint":
        return {"type": kind, "coordinates": [coord(rng, z) for _ in range(rng.randint(1, 5))]}
    if kind == "MultiLineString":
        return {"type": kind, "coordinates": [[coord(rng, z) for _ in range(rng.randint(2, 5))] for _ in range(rng.randint(1, 3))]}
    if kind == "MultiPolygon":
        return {"type": kind, "coordinates": [[ring(rng, z)] for _ in range(rng.randint(1, 3))]}
    parts = [geometry(rng, rng.choice(TYPES[:6]), z) for _ in range(rng.randint(1, 3))]
    return {"type": kind, "geometries": parts}


def write(rng, path):
    layers = {}
    for n in range(rng.randint(1, 3)):
        kind = rng.choice(TYPES)
        z = rng.random() < 0.3
        name = rng.choice(["roads", "Gebäude", "a b", "x"]) + str(n)
        schema = {"geometry": ("3D " if z else "") + kind, "properties": {"name": "str", "n": "int", "v": "float", "ok": "bool"}}
        options = {} if rng.random() < 0.7 else {"SPATIAL_INDEX": "NO"}
        rows = rng.choice([0, 1, 10, 300, 2000])
        with fiona.open(path, "w", driver="GPKG", schema=schema, crs=CRS.from_epsg(rng.choice([4326, 3857, 25832])),
                        layer=name, **options) as c:
            for _ in range(rows):
                c.write({
                    "geometry": None if rng.random() < 0.05 else geometry(rng, kind, z),
                    "properties": {
                        "name": rng.choice([None, "", "plain", 'quote " \\ \n', "ümlaut €"]),
                        "n": rng.choice([None, 0, -1, 2**40]),
                        "v": rng.choice([None, 0.5, -1e300, 3.0]),
                        "ok": rng.choice([None, True, False]),
                    },
                })
        layers[name] = rows
    return layers


def run(binary, *args):
    p = subprocess.run([binary, *args], capture_output=True, text=True)
    if p.returncode != 0:
        raise AssertionError(f"geopkg {args[0]} failed: {p.stderr.strip()}")
    return json.loads(p.stdout)


def flat(c):
    """Every coordinate tuple of a GeoJSON geometry."""
    if c is None:
        return []
    if c["type"] == "GeometryCollection":
        return [p for g in c["geometries"] for p in flat(g)]
    out, stack = [], [c["coordinates"]]
    while stack:
        x = stack.pop()
        if x and isinstance(x[0], (int, float)):
            out.append(tuple(x))
        else:
            stack.extend(x)
    return out


def same_geometry(a, b):
    if a is None or b is None:
        return a is None and b is None
    if a["type"] != b["type"]:
        return False
    return sorted(flat(a)) == sorted(flat(b))


def plain(g):
    """A fiona geometry as plain GeoJSON with lists."""
    if g is None:
        return None
    if g.type == "GeometryCollection":
        return {"type": g.type, "geometries": [plain(p) for p in g.geometries]}
    return {"type": g.type, "coordinates": json.loads(json.dumps(g.coordinates))}


def expected_features(path, layer):
    out = []
    with fiona.open(path, layer=layer) as c:
        for f in c:
            props = {k: (int(v) if isinstance(v, bool) else v) for k, v in f.properties.items()}
            geom = plain(f.geometry)
            out.append((int(f.id), props, geom))
    return out


def bounds(geom):
    pts = flat(geom)
    if not pts:
        return None
    xs, ys = [p[0] for p in pts], [p[1] for p in pts]
    return min(xs), min(ys), max(xs), max(ys)


def check(binary, rng, path, layers, label):
    info = {l["name"]: l["features"] for l in run(binary, "info", path)}
    if info != layers:
        raise AssertionError(f"{label}: layers {info} != {layers}")
    for layer in layers:
        expected = expected_features(path, layer)
        got = run(binary, "features", path, layer)["features"]
        if len(got) != len(expected):
            raise AssertionError(f"{label}/{layer}: {len(got)} features != {len(expected)}")
        for g, (fid, props, geom) in zip(got, expected):
            if g["id"] != fid or g["properties"] != props or not same_geometry(g["geometry"], geom):
                raise AssertionError(f"{label}/{layer}: feature {fid} differs: {g} != {(fid, props, geom)}")
        arrow(binary, path, layer, label)
        boxes = [(fid, bounds(geom)) for fid, _, geom in expected]
        for _ in range(5):
            x, y = rng.uniform(-200, 180), rng.uniform(-100, 90)
            box = (x, y, x + rng.choice([0, 1, 30, 400]), y + rng.choice([0, 1, 20, 200]))
            want = [fid for fid, b in boxes if b and b[0] <= box[2] and b[2] >= box[0] and b[1] <= box[3] and b[3] >= box[1]]
            have = [f["id"] for f in run(binary, "bbox", path, layer, *map(repr, box))["features"]]
            if have != want:
                raise AssertionError(f"{label}/{layer}: bbox {box}: {have[:10]} != {want[:10]} ({len(have)} vs {len(want)})")


def arrow(binary, path, layer, label):
    out = path + ".arrows"
    p = subprocess.run([binary, "arrow", path, layer, out], capture_output=True, text=True)
    if p.returncode != 0:
        raise AssertionError(f"geopkg arrow failed: {p.stderr.strip()}")
    with pa.ipc.open_stream(out) as reader:
        got = reader.read_all()
    got.validate(full=True)
    meta = got.schema.field("geom").metadata or {}
    if meta.get(b"ARROW:extension:name") != b"geoarrow.wkb":
        raise AssertionError(f"{label}/{layer}: geometry metadata {meta}")
    _, want = pyogrio.read_arrow(path, layer=layer, return_fids=True)
    for name in ("name", "n", "v", "ok"):
        a, b = got.column(name).to_pylist(), want.column(name).to_pylist()
        if a != b:
            raise AssertionError(f"{label}/{layer}: Arrow column {name} differs: {a[:5]} != {b[:5]}")
    if got.column("fid").to_pylist() != want.column("fid").to_pylist():
        raise AssertionError(f"{label}/{layer}: Arrow ids differ")
    wkb = want.column("geom").to_pylist()
    if got.column("geom").to_pylist() != wkb:
        bad = next(i for i, (a, b) in enumerate(zip(got.column("geom").to_pylist(), wkb)) if a != b)
        raise AssertionError(f"{label}/{layer}: Arrow WKB differs at row {bad}")


def main():
    binary = os.path.abspath(sys.argv[1])
    count = int(sys.argv[2]) if len(sys.argv) > 2 else 50
    seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
    rng = random.Random(seed)
    failures = 0
    with tempfile.TemporaryDirectory() as work:
        for i in range(count):
            path = os.path.join(work, f"f{i}.gpkg")
            try:
                check(binary, rng, path, write(rng, path), f"file {i}")
            except AssertionError as e:
                failures += 1
                print(f"file {i} (seed {seed}): {e}")
                if failures >= 10:
                    break
    if failures:
        print(f"FAILED {failures} of {count} files")
        sys.exit(1)
    print(f"ok {count} files against GDAL {fiona.__gdal_version__}")


if __name__ == "__main__":
    main()
