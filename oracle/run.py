"""geodiff as the oracle for geopkg's changesets.

For a seeded corpus of edit scenarios on generated GeoPackages it checks, against geodiff (pygeodiff):

- listing: geopkg's JSON equals geodiff's `list_changes` as a JSON value;
- round trip: geopkg writes back every changeset geodiff wrote byte for byte;
- invert: geodiff applies geopkg's inverse to the edited file and gets the base back;
- concat: geodiff applies geopkg's concatenation of two steps to the base and gets the final state;
- rebase: geodiff applies geopkg's rebased changeset to their file and gets the same database as geodiff's
  own rebase, and geopkg's conflicts equal geodiff's conflict file.

Usage: python run.py <geopkg-example-binary> [scenarios] [seed]
"""

import json
import os
import random
import shutil
import sqlite3
import struct
import subprocess
import sys
import tempfile

import pygeodiff

GEODIFF = pygeodiff.GeoDiff()


def geometry(rng):
    """A GeoPackage geometry: a point, a line or a polygon, random byte order, xy envelope."""
    little = rng.random() < 0.8
    e = "<" if little else ">"
    kind = rng.choice([1, 2, 3])
    pts = [(round(rng.uniform(-10, 10), 3), round(rng.uniform(-10, 10), 3)) for _ in range(rng.randint(2, 5))]
    if kind == 1:
        pts = pts[:1]
        body = struct.pack(e + "BIdd", 1 if little else 0, 1, *pts[0])
    elif kind == 2:
        body = struct.pack(e + "BII", 1 if little else 0, 2, len(pts)) + b"".join(struct.pack(e + "dd", *p) for p in pts)
    else:
        ring = pts + [pts[0]]
        body = struct.pack(e + "BIII", 1 if little else 0, 3, 1, len(ring)) + b"".join(struct.pack(e + "dd", *p) for p in ring)
    xs, ys = [p[0] for p in pts], [p[1] for p in pts]
    header = b"GP" + bytes([0, 0b10 | (1 if little else 0)]) + struct.pack(e + "i", 4326)
    header += struct.pack(e + "4d", min(xs), max(xs), min(ys), max(ys))
    return header + body


def value(rng):
    return rng.choice([None, rng.randint(-5, 5), rng.choice([0.5, 1.5, -2.25]), rng.choice(["oak", "elm", "ash", "Größe", ""])])


SCHEMA = """
PRAGMA application_id=1196444487; PRAGMA user_version=10400;
CREATE TABLE gpkg_spatial_ref_sys(srs_name TEXT NOT NULL, srs_id INTEGER PRIMARY KEY, organization TEXT NOT NULL,
  organization_coordsys_id INTEGER NOT NULL, definition TEXT NOT NULL, description TEXT);
INSERT INTO gpkg_spatial_ref_sys VALUES('WGS 84',4326,'EPSG',4326,'GEOGCS[]',NULL),('undefined cartesian',-1,'NONE',-1,'undefined',NULL),('undefined geographic',0,'NONE',0,'undefined',NULL);
CREATE TABLE gpkg_contents(table_name TEXT NOT NULL PRIMARY KEY, data_type TEXT NOT NULL, identifier TEXT UNIQUE,
  description TEXT DEFAULT '', last_change DATETIME NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
  min_x DOUBLE, min_y DOUBLE, max_x DOUBLE, max_y DOUBLE, srs_id INTEGER);
INSERT INTO gpkg_contents(table_name,data_type,identifier,srs_id) VALUES('pts','features','pts',4326),('notes','attributes','notes',NULL);
CREATE TABLE gpkg_geometry_columns(table_name TEXT NOT NULL, column_name TEXT NOT NULL, geometry_type_name TEXT NOT NULL,
  srs_id INTEGER NOT NULL, z TINYINT NOT NULL, m TINYINT NOT NULL, CONSTRAINT pk_geom_cols PRIMARY KEY (table_name, column_name));
INSERT INTO gpkg_geometry_columns VALUES('pts','geom','GEOMETRY',4326,0,0);
CREATE TABLE pts(fid INTEGER PRIMARY KEY AUTOINCREMENT, geom GEOMETRY, name TEXT, value REAL, cnt INTEGER);
CREATE TABLE notes(fid INTEGER PRIMARY KEY AUTOINCREMENT, text TEXT, n INTEGER);
"""


def make_base(path, rng):
    c = sqlite3.connect(path)
    c.executescript(SCHEMA)
    for fid in range(1, rng.randint(3, 10)):
        c.execute("INSERT INTO pts VALUES(?,?,?,?,?)", (fid, geometry(rng), value(rng), value(rng), value(rng)))
    for fid in range(1, rng.randint(2, 5)):
        c.execute("INSERT INTO notes VALUES(?,?,?)", (fid, value(rng), value(rng)))
    c.commit()
    c.close()


def edit(path, rng):
    c = sqlite3.connect(path)
    for table, cols in (("pts", ["geom", "name", "value", "cnt"]), ("notes", ["text", "n"])):
        fids = [r[0] for r in c.execute(f"SELECT fid FROM {table}")]
        for fid in fids:
            roll = rng.random()
            if roll < 0.12:
                c.execute(f"DELETE FROM {table} WHERE fid=?", (fid,))
            elif roll < 0.45:
                for col in rng.sample(cols, rng.randint(1, len(cols))):
                    v = geometry(rng) if col == "geom" else value(rng)
                    c.execute(f"UPDATE {table} SET {col}=? WHERE fid=?", (v, fid))
        top = max(fids, default=0)
        for _ in range(rng.randint(0, 2)):
            fid = top + rng.randint(1, 3)
            vals = [geometry(rng) if col == "geom" else value(rng) for col in cols]
            c.execute(f"INSERT OR IGNORE INTO {table} VALUES(?,{','.join('?' * len(cols))})", (fid, *vals))
    c.commit()
    c.close()


def geopkg(binary, *args):
    r = subprocess.run([binary, *args], capture_output=True, text=True)
    if r.returncode != 0:
        raise AssertionError(f"geopkg {' '.join(args)}: {r.stderr.strip()}")
    return r.stdout


def same_db(a, b, work):
    """Whether two GeoPackages hold the same rows (geodiff finds no change between them)."""
    out = os.path.join(work, "same.diff")
    if os.path.exists(out):
        os.remove(out)
    GEODIFF.create_changeset(a, b, out)
    return not GEODIFF.has_changes(out)


def changeset(a, b, out):
    if os.path.exists(out):
        os.remove(out)
    GEODIFF.create_changeset(a, b, out)
    return out


def listing(path, work):
    out = os.path.join(work, "list.json")
    GEODIFF.list_changes(path, out)
    with open(out) as f:
        return json.load(f)


def conflicts_of(path):
    if not os.path.exists(path):
        return []
    with open(path) as f:
        entries = json.load(f)["geodiff"]
    return sorted(json.dumps(e, sort_keys=True) for e in entries)


def scenario(binary, rng, work):
    p = lambda name: os.path.join(work, name)
    for f in os.listdir(work):
        os.remove(p(f))
    make_base(p("base.gpkg"), rng)
    for name in ("theirs", "ours", "next"):
        shutil.copy(p("base.gpkg"), p(f"{name}.gpkg"))
    edit(p("theirs.gpkg"), rng)
    edit(p("ours.gpkg"), rng)
    shutil.copy(p("ours.gpkg"), p("next.gpkg"))
    edit(p("next.gpkg"), rng)

    ours = changeset(p("base.gpkg"), p("ours.gpkg"), p("ours.diff"))
    theirs = changeset(p("base.gpkg"), p("theirs.gpkg"), p("theirs.diff"))
    step = changeset(p("ours.gpkg"), p("next.gpkg"), p("step.diff"))

    # Listing and round trip.
    for diff in (ours, theirs, step):
        assert json.loads(geopkg(binary, "json", diff)) == listing(diff, work), f"listing of {diff}"
        geopkg(binary, "roundtrip", diff, p("rt.diff"))
        assert open(p("rt.diff"), "rb").read() == open(diff, "rb").read(), f"round trip of {diff}"
        json.loads(geopkg(binary, "geojson", diff))

    # Invert.
    geopkg(binary, "invert", ours, p("inv.diff"))
    shutil.copy(p("ours.gpkg"), p("undo.gpkg"))
    GEODIFF.apply_changeset(p("undo.gpkg"), p("inv.diff"))
    assert same_db(p("undo.gpkg"), p("base.gpkg"), work), "invert"

    # Concat.
    geopkg(binary, "concat", p("cat.diff"), ours, step)
    shutil.copy(p("base.gpkg"), p("cat.gpkg"))
    GEODIFF.apply_changeset(p("cat.gpkg"), p("cat.diff"))
    assert same_db(p("cat.gpkg"), p("next.gpkg"), work), "concat"

    # Rebase: geodiff's file rebase is the reference.
    shutil.copy(p("ours.gpkg"), p("ref.gpkg"))
    GEODIFF.rebase(p("base.gpkg"), p("theirs.gpkg"), p("ref.gpkg"), p("ref-conflicts.json"))
    geopkg(binary, "rebase", theirs, ours, p("rebased.diff"), p("our-conflicts.json"))
    shutil.copy(p("theirs.gpkg"), p("mine.gpkg"))
    GEODIFF.apply_changeset(p("mine.gpkg"), p("rebased.diff"))
    assert same_db(p("mine.gpkg"), p("ref.gpkg"), work), "rebase result"
    assert conflicts_of(p("our-conflicts.json")) == conflicts_of(p("ref-conflicts.json")), "rebase conflicts"


def main():
    binary = os.path.abspath(sys.argv[1])
    count = int(sys.argv[2]) if len(sys.argv) > 2 else 1000
    seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
    failures = 0
    with tempfile.TemporaryDirectory() as work:
        for i in range(count):
            rng = random.Random(seed * 1_000_003 + i)
            try:
                scenario(binary, rng, work)
            except AssertionError as e:
                failures += 1
                print(f"scenario {i} (seed {seed}): {e}")
                if failures >= 10:
                    break
    if failures:
        print(f"FAILED {failures} of {count} scenarios")
        sys.exit(1)
    print(f"ok {count} scenarios against geodiff {GEODIFF.version()}")


if __name__ == "__main__":
    try:
        main()
    finally:
        # pygeodiff 2.3.2 imports inside GeoDiff.__del__, which fails once the interpreter is shutting down.
        GEODIFF.shutdown()
