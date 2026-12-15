"""Writes the GeoPackages under tests/data: points.gpkg with GDAL (through fiona), so the tests read files a real
writer made, hostile.gpkg with SQLite, for names GDAL would not write, and btree.db, an empty SQLite file for the writer.

Usage: uv run --python 3.12 --with fiona python oracle/fixtures.py [out_dir]

The files are deterministic for a given GDAL version; the tests check what they contain, not their bytes.
"""

import os
import random
import shutil
import sqlite3
import struct
import sys

import fiona
from fiona.crs import CRS


def points(path):
    rng = random.Random(7)
    schema = {"geometry": "Point", "properties": {"name": "str", "population": "int", "score": "float"}}
    with fiona.open(path, "w", driver="GPKG", schema=schema, crs=CRS.from_epsg(4326), layer="points") as c:
        for i in range(1000):
            x = round(rng.uniform(6.0, 15.0), 6)
            y = round(rng.uniform(47.0, 55.0), 6)
            c.write({
                "geometry": {"type": "Point", "coordinates": (x, y)},
                "properties": {
                    "name": f"place {i}" if i % 10 else None,
                    "population": rng.randrange(0, 4_000_000),
                    "score": rng.random(),
                },
            })
        # A point exactly on the edge of the test box, and one just outside it that only the R-tree's
        # outward rounding would let in.
        c.write({"geometry": {"type": "Point", "coordinates": (13.0, 52.0)},
                 "properties": {"name": "edge", "population": 1, "score": 0.5}})
        c.write({"geometry": {"type": "Point", "coordinates": (12.999999, 52.5)},
                 "properties": {"name": "outside", "population": 2, "score": 0.5}})
    schema = {"geometry": "LineString", "properties": {"ref": "str"}}
    with fiona.open(path, "w", driver="GPKG", schema=schema, crs=CRS.from_epsg(3857), layer="roads") as c:
        c.write({"geometry": {"type": "LineString", "coordinates": [(0, 0), (10, 10), (20, 5)]},
                 "properties": {"ref": "A1"}})
        c.write({"geometry": {"type": "LineString", "coordinates": [(-5, 3), (5, -3)]},
                 "properties": {"ref": 'quote " and\nnewline'}})
    schema = {"geometry": "None", "properties": {"note": "str", "done": "bool"}}
    with fiona.open(path, "w", driver="GPKG", schema=schema, layer="notes") as c:
        c.write({"geometry": None, "properties": {"note": "check the bridge", "done": False}})


# Names with a quote, a newline and an ANSI escape, written with SQLite since GDAL would launder them.
HOSTILE_TABLE = 'odd "layer"\n\x1b[31mred'
HOSTILE_COLUMN = 'say "hi"\n\x1b[0m'


def hostile(path):
    """One features layer whose table, geometry column and attribute names are hostile, and whose text value is
    not UTF-8 (OGC 12-128 §1.1.2, §1.1.3, §2.1.5; the geometry blob per §2.1.3)."""
    con = sqlite3.connect(path)
    q = lambda name: '"' + name.replace('"', '""') + '"'  # noqa: E731
    con.executescript("""
PRAGMA application_id = 1196444487;
CREATE TABLE gpkg_spatial_ref_sys(srs_name TEXT NOT NULL, srs_id INTEGER PRIMARY KEY, organization TEXT NOT NULL,
  organization_coordsys_id INTEGER NOT NULL, definition TEXT NOT NULL, description TEXT);
INSERT INTO gpkg_spatial_ref_sys VALUES('WGS 84', 4326, 'EPSG', 4326, 'GEOGCS["WGS 84"]', NULL);
CREATE TABLE gpkg_contents(table_name TEXT NOT NULL PRIMARY KEY, data_type TEXT NOT NULL, identifier TEXT UNIQUE,
  description TEXT DEFAULT '', last_change DATETIME, min_x DOUBLE, min_y DOUBLE, max_x DOUBLE, max_y DOUBLE,
  srs_id INTEGER);
CREATE TABLE gpkg_geometry_columns(table_name TEXT NOT NULL, column_name TEXT NOT NULL,
  geometry_type_name TEXT NOT NULL, srs_id INTEGER NOT NULL, z TINYINT NOT NULL, m TINYINT NOT NULL,
  CONSTRAINT pk_geom_cols PRIMARY KEY (table_name, column_name));
""")
    geom = 'g"eom'
    con.execute(f"CREATE TABLE {q(HOSTILE_TABLE)}(fid INTEGER PRIMARY KEY, {q(geom)} POINT, {q(HOSTILE_COLUMN)} TEXT)")
    con.execute("INSERT INTO gpkg_contents(table_name, data_type, identifier, srs_id) VALUES(?, 'features', ?, 4326)",
                (HOSTILE_TABLE, HOSTILE_TABLE))
    con.execute("INSERT INTO gpkg_geometry_columns VALUES(?, ?, 'POINT', 4326, 0, 0)", (HOSTILE_TABLE, geom))
    point = b"GP\x00\x01" + struct.pack("<i", 4326) + struct.pack("<BIdd", 1, 1, 13.0, 52.0)
    con.execute(f"INSERT INTO {q(HOSTILE_TABLE)} VALUES(1, ?, CAST(x'ff41' AS TEXT))", (point,))
    con.commit()
    con.close()


def btree(path):
    """An empty plain SQLite file with 512-byte pages for the B-tree writer's tests: a rowid table with a
    plain, a unique, a NOCASE and a DESC index, an AUTOINCREMENT table, and a table keyed by text (an automatic
    index) (fileformat2 §1.3.2, §2.5)."""
    con = sqlite3.connect(path)
    con.execute("PRAGMA page_size = 512")
    con.executescript("""
        CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT, n INTEGER, w TEXT COLLATE NOCASE, big BLOB);
        CREATE INDEX t_v ON t(v);
        CREATE UNIQUE INDEX t_n ON t(n);
        CREATE INDEX t_w ON t(w DESC, n);
        CREATE TABLE seq(id INTEGER PRIMARY KEY AUTOINCREMENT, v);
        CREATE TABLE keyed(code TEXT PRIMARY KEY, v REAL);
    """)
    con.commit()
    con.close()


def constraints(path, points_path):
    """points.gpkg with one table for each construct geopkg refuses to write (a CHECK constraint, ON CONFLICT
    REPLACE, a partial index, an index on an expression, a generated column, a trigger of the user's, WITHOUT
    ROWID, a view, a default it cannot evaluate), a plain table it writes and one with a NOCASE unique column (lang_createtable,
    lang_createindex, lang_createtrigger, gencol, withoutrowid)."""
    shutil.copy(points_path, path)
    con = sqlite3.connect(path)
    con.executescript("""
        CREATE TABLE checked(id INTEGER PRIMARY KEY, v INTEGER CHECK (v > 0));
        CREATE TABLE conflicted(id INTEGER PRIMARY KEY, v TEXT UNIQUE ON CONFLICT REPLACE);
        CREATE TABLE partial(id INTEGER PRIMARY KEY, v TEXT);
        CREATE INDEX partial_v ON partial(v) WHERE v IS NOT NULL;
        CREATE TABLE expr(id INTEGER PRIMARY KEY, v TEXT);
        CREATE INDEX expr_v ON expr(lower(v));
        CREATE TABLE generated(id INTEGER PRIMARY KEY, v INTEGER, w INTEGER AS (v * 2));
        CREATE TABLE logged(id INTEGER PRIMARY KEY, v TEXT);
        CREATE TABLE log(at INTEGER);
        CREATE TRIGGER logged_audit AFTER INSERT ON logged BEGIN INSERT INTO log VALUES (new.id); END;
        CREATE TABLE norowid(k TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID;
        CREATE VIEW points_view AS SELECT * FROM points;
        CREATE TABLE defaulted(id INTEGER PRIMARY KEY, at TEXT DEFAULT CURRENT_TIMESTAMP);
        CREATE TABLE plain(id INTEGER PRIMARY KEY, v TEXT);
        CREATE TABLE coded(id INTEGER PRIMARY KEY, code TEXT COLLATE NOCASE UNIQUE);
    """)
    con.commit()
    con.close()


def main():
    out = sys.argv[1] if len(sys.argv) > 1 else "tests/data"
    path = os.path.join(out, "points.gpkg")
    if os.path.exists(path):
        os.remove(path)
    points(path)
    print(path, os.path.getsize(path), "bytes")
    path = os.path.join(out, "hostile.gpkg")
    if os.path.exists(path):
        os.remove(path)
    hostile(path)
    print(path, os.path.getsize(path), "bytes")
    path = os.path.join(out, "constraints.gpkg")
    if os.path.exists(path):
        os.remove(path)
    constraints(path, os.path.join(out, "points.gpkg"))
    print(path, os.path.getsize(path), "bytes")
    path = os.path.join(out, "btree.db")
    if os.path.exists(path):
        os.remove(path)
    btree(path)
    print(path, os.path.getsize(path), "bytes")


if __name__ == "__main__":
    main()
