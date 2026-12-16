"""SQLite and GDAL as oracles for the GeoPackages geopkg creates.

For a seeded corpus of layer specifications (every column type of OGC 12-128 Table 1, nine geometry types, names
with quotes, spaces and letters beyond ASCII, NOT NULL, UNIQUE and DEFAULT, a reference system added on the way)
geopkg's `create` writes a new file, and it checks:

- PRAGMA integrity_check, foreign_key_check and rtreecheck() pass;
- SQLite reads every row geopkg wrote, defaults filled in, and sqlite_sequence holds the last fid;
- each R-tree holds exactly the non-empty geometries, each box enclosing its geometry's envelope as tightly as
  32-bit floats allow;
- writes through SQLite (GDAL's ST_* functions supplied from OGC 12-128 §2.1.3) keep the R-tree in step through
  the file's triggers, and SQLite enforces the declared UNIQUE and NOT NULL constraints;
- GDAL (pyogrio) lists the layers and reads every feature with its fid, geometry type and fields;
- with a validator given, GDAL's validate_gpkg.py finds no requirement broken. It is skipped for a layer whose
  name holds an apostrophe: validate_gpkg.py 3.13.4 escapes the quote for its LIKE pattern and then cuts trigger
  names at the escaped length, so it fails on any such file, GDAL's own included.

Usage: create.py <geopkg-binary> [files] [seed] [validate_gpkg.py]
"""

import json
import math
import os
import random
import shutil
import sqlite3
import struct
import subprocess
import sys
import tempfile

import pyogrio
import pyogrio.raw

TYPES = ["BOOLEAN", "TINYINT", "SMALLINT", "MEDIUMINT", "INTEGER", "FLOAT", "DOUBLE", "TEXT", "BLOB", "DATE", "DATETIME"]
GEOMETRIES = ["POINT", "LINESTRING", "POLYGON", "MULTIPOINT", "MULTILINESTRING", "MULTIPOLYGON",
              "GEOMETRYCOLLECTION", "GEOMETRY", "CIRCULARSTRING"]
CODES = {"POINT": 1, "LINESTRING": 2, "POLYGON": 3, "MULTIPOINT": 4, "MULTILINESTRING": 5, "MULTIPOLYGON": 6,
         "GEOMETRYCOLLECTION": 7, "CIRCULARSTRING": 8}
NAMES = ["roads", "Straßen", 'with "quote"', "with space", "a'b", "ünïcödé", "MixedCase", "x1", "lakes", "名前"]
WEB_MERCATOR = ('PROJCS["WGS 84 / Pseudo-Mercator",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,'
                '298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],'
                'PROJECTION["Mercator_1SP"],PARAMETER["central_meridian",0],PARAMETER["scale_factor",1],'
                'PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1],'
                'AUTHORITY["EPSG","3857"]]')


# Geometries: WKB (OGC 06-103r4 §8.2) in a GeoPackage blob with an xy envelope (OGC 12-128 §2.1.3, Table 3).

def coords(rng, n):
    return [(round(rng.uniform(-170, 170), 4), round(rng.uniform(-80, 80), 4)) for _ in range(n)]


def wkb(code, rng):
    """WKB of a geometry of type `code` and its points."""
    if code == 1:
        (p,) = coords(rng, 1)
        return struct.pack("<BIdd", 1, 1, *p), [p]
    if code in (2, 8):
        pts = coords(rng, 3 if code == 8 else rng.randint(2, 6))
        return struct.pack("<BII", 1, code, len(pts)) + b"".join(struct.pack("<dd", *p) for p in pts), pts
    if code == 3:
        x, y = coords(rng, 1)[0]
        d = rng.uniform(0.1, 5)
        ring = [(x, y), (x + d, y), (x + d, y + d), (x, y + d), (x, y)]
        return struct.pack("<BIII", 1, 3, 1, len(ring)) + b"".join(struct.pack("<dd", *p) for p in ring), ring
    parts = rng.randint(1, 3)
    child = {4: [1], 5: [2], 6: [3], 7: [1, 2, 3]}[code]
    body, pts = b"", []
    for _ in range(parts):
        b, p = wkb(rng.choice(child), rng)
        body += b
        pts += p
    return struct.pack("<BII", 1, code, parts) + body, pts


def blob(srs, kind, rng):
    """A geometry fitting a layer of type `kind`; sometimes an empty one."""
    if kind == "GEOMETRY":
        kind = rng.choice(["POINT", "LINESTRING", "POLYGON", "MULTIPOINT", "GEOMETRYCOLLECTION"])
    code = CODES[kind]
    if rng.random() < 0.05:
        if code == 1:
            body = struct.pack("<BIdd", 1, 1, math.nan, math.nan)
        else:
            body = struct.pack("<BII", 1, code, 0)
        return b"GP\x00" + bytes([0b10001]) + struct.pack("<i", srs) + body
    body, pts = wkb(code, rng)
    xs, ys = [p[0] for p in pts], [p[1] for p in pts]
    return b"GP\x00" + bytes([0b11]) + struct.pack("<i4d", srs, min(xs), max(xs), min(ys), max(ys)) + body


def shape(srs, code, rng):
    """Coordinates for geopkg's constructors (CLI value `shape`, codes 1 to 6) and the blob OGC 12-128 Table 3
    makes of them: little-endian ISO WKB, rings closed, an xy envelope or the empty flag."""
    def line(n):
        return [list(p) for p in coords(rng, n)]

    def ring():
        r = line(rng.randint(3, 6))
        return r + [r[0]] if rng.random() < 0.5 else r  # open rings are closed by the constructor

    def closed(r):
        return r if r[0] == r[-1] else r + [r[0]]

    def positions(pts):
        return struct.pack("<I", len(pts)) + b"".join(struct.pack("<dd", *p) for p in pts)

    if code == 1:
        c = line(1)[0]
        body, pts = struct.pack("<BIdd", 1, 1, *c), [c]
    elif code == 2:
        c = line(rng.choice([0, 2, 5]))
        body, pts = struct.pack("<BI", 1, 2) + positions(c), c
    elif code == 3:
        c = [ring() for _ in range(rng.randint(0, 2))]
        rings = [closed(r) for r in c]
        body = struct.pack("<BII", 1, 3, len(rings)) + b"".join(positions(r) for r in rings)
        pts = [p for r in rings for p in r]
    elif code == 4:
        c = line(rng.randint(0, 4))
        body, pts = struct.pack("<BII", 1, 4, len(c)) + b"".join(struct.pack("<BIdd", 1, 1, *p) for p in c), c
    elif code == 5:
        c = [line(rng.choice([0, 2, 3])) for _ in range(rng.randint(0, 3))]
        body = struct.pack("<BII", 1, 5, len(c)) + b"".join(struct.pack("<BI", 1, 2) + positions(l) for l in c)
        pts = [p for l in c for p in l]
    else:
        c = [[ring()] for _ in range(rng.randint(0, 3))]
        body = struct.pack("<BII", 1, 6, len(c)) + b"".join(
            struct.pack("<BII", 1, 3, 1) + positions(closed(r[0])) for r in c)
        pts = [p for poly in c for p in closed(poly[0])]
    if not pts:
        return c, b"GP\x00" + bytes([0b10001]) + struct.pack("<i", srs) + body
    xs, ys = [p[0] for p in pts], [p[1] for p in pts]
    return c, b"GP\x00" + bytes([0b11]) + struct.pack("<i4d", srs, min(xs), max(xs), min(ys), max(ys)) + body


def geometry_value(srs, kind, rng):
    """A row's geometry: half of those the constructors can make go through them (`shape`), checked against
    this module's encoder; the rest as blobs."""
    if kind == "GEOMETRY":
        kind = rng.choice(["POINT", "LINESTRING", "POLYGON", "MULTIPOINT", "GEOMETRYCOLLECTION"])
    code = CODES[kind]
    if code <= 6 and rng.random() < 0.5:
        c, want = shape(srs, code, rng)
        return {"shape": {"srs": srs, "type": code, "coordinates": c}, "blob": want.hex()}
    return {"blob": blob(srs, kind, rng).hex()}


def envelope(g):
    """minx, maxx, miny, maxy from a blob's header, or None when empty."""
    if g is None or g[3] & 0b10000:
        return None
    return struct.unpack("<4d", g[8:40])


# Layer specifications for `geopkg create`.

def value(kind, rng, i):
    """A value of column type `kind`; `i` makes it unique within the column."""
    if kind == "BOOLEAN":
        return i % 2
    if kind in ("TINYINT", "SMALLINT", "MEDIUMINT"):
        bits = {"TINYINT": 8, "SMALLINT": 16, "MEDIUMINT": 32}[kind]
        return 2 ** (bits - 1) - 1 - i % 2**bits
    if kind == "INTEGER":
        return rng.randrange(-(2**62), 2**62) // 1000 * 1000 + i
    if kind == "FLOAT":
        return struct.unpack("<f", struct.pack("<f", rng.uniform(-1e6, 1e6)))[0] + i
    if kind == "DOUBLE":
        return rng.uniform(-1e9, 1e9) + i
    if kind == "TEXT":
        return rng.choice(["", "plain", "quote ' and \"", "ünïcödé ✓", "x" * 3000]) + str(i)
    if kind == "BLOB":
        return bytes(rng.randrange(256) for _ in range(rng.randrange(0, 40))) + i.to_bytes(4, "little")
    if kind == "DATE":
        return f"{2000 + i % 30:04}-{1 + i % 12:02}-{1 + i % 28:02}"
    return f"{2000 + i % 30:04}-{1 + i % 12:02}-{1 + i % 28:02}T{i % 24:02}:{i % 60:02}:{i % 60:02}.{i % 1000:03}Z"


def encode(v):
    if isinstance(v, bytes):
        return {"blob": v.hex()}
    if isinstance(v, float):
        return {"real": v}
    return v


def make_spec(rng):
    names = rng.sample(NAMES, rng.randint(1, 4))
    layers = []
    for name in names:
        kind = rng.choice(GEOMETRIES + [None])
        srs = rng.choice([4326, 4326, 3857, 0, -1])
        columns = []
        taken = {"fid", "geom"}
        for _ in range(rng.randint(0, 6)):
            col = rng.choice(NAMES + ["c" + str(rng.randrange(100))])
            if col.lower() in taken:
                continue
            taken.add(col.lower())
            c = {"name": col, "type": rng.choice(TYPES)}
            if rng.random() < 0.2:
                c["not_null"] = True
            if rng.random() < 0.15 and c["type"] in ("INTEGER", "TEXT", "BLOB"):
                c["unique"] = True
            if rng.random() < 0.2:
                c["default"] = encode(value(c["type"], rng, 10**6))
            columns.append(c)
        rows = []
        for i in range(rng.choice([0, 1, 5, 60, 300])):
            row = {}
            if kind is not None and rng.random() < 0.95:
                row["geom"] = geometry_value(srs, kind, rng)
            for c in columns:
                if c.get("unique") or c.get("not_null") and "default" not in c or rng.random() < 0.8:
                    row[c["name"]] = encode(value(c["type"], rng, i))
                elif not c.get("not_null") and rng.random() < 0.5:
                    row[c["name"]] = None
            rows.append(row)
        layer = {"name": name, "columns": columns, "rows": rows, "description": f"layer {name}"}
        if kind is not None:
            layer.update({"geometry": kind, "srs": srs, "spatial_index": rng.random() < 0.9})
        layers.append(layer)
    srs = [{"id": 3857, "name": "WGS 84 / Pseudo-Mercator", "organization": "EPSG", "organization_id": 3857,
            "definition": WEB_MERCATOR}]
    return {"srs": srs, "layers": layers}


def decode(v):
    if isinstance(v, dict):
        if "blob" in v:
            return bytes.fromhex(v["blob"])
        return v["real"]
    return v


def q(name):
    return '"' + name.replace('"', '""') + '"'


def connect(path):
    con = sqlite3.connect(path, isolation_level=None)
    con.create_function("ST_IsEmpty", 1, lambda g: 1 if envelope(g) is None else 0)
    for i, name in enumerate(["ST_MinX", "ST_MaxX", "ST_MinY", "ST_MaxY"]):
        con.create_function(name, 1, lambda g, i=i: None if envelope(g) is None else envelope(g)[i])
    return con


def check_structure(con, spec):
    assert con.execute("PRAGMA integrity_check").fetchall() == [("ok",)], "integrity_check"
    assert con.execute("PRAGMA foreign_key_check").fetchall() == [], "foreign_key_check"
    for (name,) in con.execute("SELECT name FROM sqlite_master WHERE sql LIKE 'CREATE VIRTUAL TABLE%'").fetchall():
        assert con.execute("SELECT rtreecheck(?)", (name,)).fetchone() == ("ok",), f"rtreecheck {name}"


def check_rows(con, spec):
    for layer in spec["layers"]:
        name = layer["name"]
        cols = layer["columns"]
        names = (["geom"] if "geometry" in layer else []) + [c["name"] for c in cols]
        got = con.execute(f"SELECT fid{''.join(', ' + q(n) for n in names)} FROM {q(name)} ORDER BY fid").fetchall()
        assert [r[0] for r in got] == list(range(1, len(layer["rows"]) + 1)), f"{name}: fids"
        for row, r in zip(layer["rows"], got):
            want = [decode(row["geom"]) if "geom" in row else None] if "geometry" in layer else []
            for c in cols:
                want.append(decode(row[c["name"]]) if c["name"] in row else decode(c.get("default")))
            assert list(r[1:]) == want, f"{name}: row {r[0]}: {r[1:]} != {want}"
        seq = con.execute("SELECT seq FROM sqlite_sequence WHERE name = ?", (name,)).fetchone()
        assert (seq[0] if seq else 0) == len(layer["rows"]), f"{name}: sqlite_sequence {seq}"
        if layer.get("spatial_index") and "geometry" in layer:
            rtree = {r[0]: r[1:] for r in con.execute(f"SELECT * FROM {q('rtree_' + name + '_geom')}")}
            boxes = {r[0]: envelope(r[1]) for r in got if envelope(r[1]) is not None}
            assert rtree.keys() == boxes.keys(), f"{name}: R-tree ids"
            for fid, (x0, x1, y0, y1) in boxes.items():
                a, b, c, d = rtree[fid]
                assert a <= x0 and b >= x1 and c <= y0 and d >= y1, f"{name}: box of {fid} does not enclose it"
                for got_v, v in ((a, x0), (b, x1), (c, y0), (d, y1)):
                    assert abs(got_v - v) <= abs(v) * 2.4e-7 + 1e-38, f"{name}: box of {fid} too wide"


def check_sqlite_writes(path, spec, rng):
    con = connect(path)
    for layer in spec["layers"]:
        name = layer["name"]
        for c in layer["columns"]:
            existing = con.execute(f"SELECT {q(c['name'])} FROM {q(name)} WHERE {q(c['name'])} IS NOT NULL LIMIT 1").fetchone()
            if c.get("unique") and existing:
                try:
                    con.execute(f"INSERT INTO {q(name)} ({q(c['name'])}) VALUES (?)", existing)
                    con.execute("ROLLBACK") if con.in_transaction else None
                    raise AssertionError(f"{name}.{c['name']}: UNIQUE not enforced")
                except sqlite3.IntegrityError:
                    pass
            if c.get("not_null"):
                try:
                    con.execute(f"INSERT INTO {q(name)} ({q(c['name'])}) VALUES (NULL)")
                    raise AssertionError(f"{name}.{c['name']}: NOT NULL not enforced")
                except sqlite3.IntegrityError:
                    pass
        # A row of only a geometry: possible when no column needs a value and no default can repeat in a
        # UNIQUE column.
        if "geometry" not in layer or any(
            c.get("not_null") and "default" not in c or c.get("unique") and "default" in c for c in layer["columns"]
        ):
            continue
        g = blob(layer["srs"], layer["geometry"], rng)
        fid = con.execute(f"INSERT INTO {q(name)} (geom) VALUES (?)", (g,)).lastrowid
        assert fid == len(layer["rows"]) + 1, f"{name}: SQLite's fid {fid} after AUTOINCREMENT"
        con.execute(f"UPDATE {q(name)} SET geom = ? WHERE fid = 1", (blob(layer["srs"], layer["geometry"], rng),))
        con.execute(f"DELETE FROM {q(name)} WHERE fid = ?", (fid,))
        if layer.get("spatial_index"):
            ids = {r[0] for r in con.execute(f"SELECT id FROM {q('rtree_' + name + '_geom')}")}
            want = {r[0] for r in con.execute(f"SELECT fid FROM {q(name)} WHERE geom IS NOT NULL AND NOT ST_IsEmpty(geom)")}
            assert ids == want, f"{name}: the R-tree after SQLite's writes"
    check_structure(con, spec)
    con.close()


GDAL = {"POINT": "Point", "LINESTRING": "LineString", "POLYGON": "Polygon", "MULTIPOINT": "MultiPoint",
        "MULTILINESTRING": "MultiLineString", "MULTIPOLYGON": "MultiPolygon",
        "GEOMETRYCOLLECTION": "GeometryCollection", "GEOMETRY": "Unknown",
        # pyogrio reports curve types as their linear counterparts.
        "CIRCULARSTRING": "LineString"}


def check_gdal(path, spec):
    layers = sorted(str(name) for name, _ in pyogrio.list_layers(path))
    assert layers == sorted(l["name"] for l in spec["layers"]), f"GDAL's layers {layers}"
    for layer in spec["layers"]:
        name = layer["name"]
        info = pyogrio.read_info(path, layer=name)
        assert info["features"] == len(layer["rows"]), f"{name}: GDAL counts {info['features']}"
        if "geometry" in layer:
            assert info["geometry_type"] == GDAL[layer["geometry"]], f"{name}: {info['geometry_type']}"
        assert list(info["fields"]) == [c["name"] for c in layer["columns"]], f"{name}: {info['fields']}"
        _, fids, geometry, fields = pyogrio.raw.read(path, layer=name, return_fids=True)
        assert list(fids) == list(range(1, len(layer["rows"]) + 1)), f"{name}: GDAL's fids"
        for i, c in enumerate(layer["columns"]):
            if c["type"] != "TEXT":
                continue
            for row, got in zip(layer["rows"], fields[i]):
                want = decode(row[c["name"]]) if c["name"] in row else decode(c.get("default"))
                assert got == want, f"{name}.{c['name']}: GDAL reads {got!r}, not {want!r}"


def main():
    binary = sys.argv[1]
    files = int(sys.argv[2]) if len(sys.argv) > 2 else 50
    seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
    validator = sys.argv[4] if len(sys.argv) > 4 else None
    rng = random.Random(seed)
    work = tempfile.mkdtemp(prefix="geopkg-create-")
    unvalidated = 0
    try:
        for n in range(files):
            spec = make_spec(rng)
            path = os.path.join(work, f"{n}.gpkg")
            spec_path = os.path.join(work, f"{n}.json")
            with open(spec_path, "w") as f:
                json.dump(spec, f)
            run = subprocess.run([binary, "create", path, spec_path], capture_output=True, text=True)
            assert run.returncode == 0, f"file {n}: {run.stderr}"
            try:
                con = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
                check_structure(con, spec)
                check_rows(con, spec)
                con.close()
                check_gdal(path, spec)
                quoted = any("'" in layer["name"] for layer in spec["layers"])
                unvalidated += bool(validator and quoted)
                if validator and not quoted:
                    v = subprocess.run([sys.executable, "-I", validator, "-k", path], capture_output=True, text=True)
                    assert v.returncode == 0, f"validate_gpkg.py: {v.stdout}{v.stderr}"
                check_sqlite_writes(path, spec, rng)
            except AssertionError as e:
                keep = os.path.join("target", "create-failure")
                os.makedirs(keep, exist_ok=True)
                shutil.copy(path, keep)
                shutil.copy(spec_path, keep)
                raise AssertionError(f"file {n} (kept in {keep}): {e}") from e
        skipped = f", {unvalidated} with an apostrophe in a layer name not given to validate_gpkg.py" if unvalidated else ""
        print(f"create: {files} files ok{skipped}")
    finally:
        shutil.rmtree(work)


if __name__ == "__main__":
    main()
