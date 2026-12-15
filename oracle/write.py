"""SQLite, GDAL and geodiff as oracles for geopkg's writer.

For a seeded corpus of edit sessions on the GDAL-made tests/data/points.gpkg it checks:

- the same operations run through SQLite (with the file's own triggers, GDAL's ST_* functions supplied from
  OGC 12-128 §2.1.3) give the same rows in every table but gpkg_contents, the same R-tree entries and the same
  sqlite_sequence; gpkg_contents' extent covers every geometry;
- PRAGMA integrity_check and rtreecheck() pass on every file geopkg wrote;
- geodiff's changeset between the file before and after is geopkg's commit changeset, byte for byte;
- GDAL (fiona) reads every feature, and a bounding box finds the same features;
- geodiff's changeset of SQLite's edit, applied by geopkg and by geodiff to the file before, gives the same
  rows in both, and SQLite's rows;
- sessions start from rollback-mode files, WAL-mode files, a WAL holding commits another connection left, and a
  hot journal of a crashed transaction (geopkg recovers each first, as SQLite would);
- the locks: SQLite reading or writing the file makes geopkg's edit fail with Busy, leaving the file and its
  sidecars as they were, and geopkg's edit makes SQLite's access fail with "database is locked".

Usage: write.py <geopkg-binary> [sessions] [seed]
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
import time

import fiona
import pygeodiff

FIXTURE = "tests/data/points.gpkg"


def point_blob(srs, x, y):
    """A GeoPackage point as geopkg's Geometry::point writes it (OGC 12-128 §2.1.3, Table 3)."""
    wkb = struct.pack("<BIdd", 1, 1, x, y)
    if math.isnan(x) or math.isnan(y):
        return b"GP\x00" + bytes([0b10001]) + struct.pack("<i", srs) + wkb
    return b"GP\x00" + bytes([0b11]) + struct.pack("<i", srs) + struct.pack("<4d", x, x, y, y) + wkb


def envelope(blob):
    """minx, maxx, miny, maxy of a GeoPackage geometry, or None when empty (header envelope, else a WKB point)."""
    if blob is None:
        return None
    flags = blob[3]
    if flags & 0b10000:
        return None
    little = "<" if flags & 1 else ">"
    code = (flags >> 1) & 7
    n = {0: 0, 1: 4, 2: 6, 3: 6, 4: 8}[code]
    if n:
        return struct.unpack(little + "4d", blob[8:40])
    wkb = blob[8:]
    order = "<" if wkb[0] == 1 else ">"
    x, y = struct.unpack(order + "dd", wkb[5:21])
    if math.isnan(x):
        return None
    return (x, x, y, y)


def connect(path):
    con = sqlite3.connect(path, timeout=0, isolation_level=None)
    # GDAL's spatial functions, which the file's R-tree triggers call.
    con.create_function("ST_IsEmpty", 1, lambda g: 1 if envelope(g) is None else 0)
    for i, name in enumerate(["ST_MinX", "ST_MaxX", "ST_MinY", "ST_MaxY"]):
        con.create_function(name, 1, lambda g, i=i: None if envelope(g) is None else envelope(g)[i])
    return con


def encode(v):
    if isinstance(v, bytes):
        return {"blob": v.hex()}
    if isinstance(v, float):
        return {"real": v}
    return v


def dump(path):
    con = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    out = {}
    names = [r[0] for r in con.execute("SELECT name FROM sqlite_master WHERE type='table' AND sql NOT LIKE 'CREATE VIRTUAL%'")]
    for name in names:
        if name == "gpkg_contents" or name.startswith("rtree_"):
            continue
        q = name.replace('"', '""')
        out[name] = [[encode(v) for v in r] for r in con.execute(f'SELECT rowid, * FROM "{q}" ORDER BY rowid')]
    # Ids only: how far SQLite rounds a box outward changed between versions (3.50 two steps, 3.55 one);
    # check_file checks geopkg's boxes against the geometries.
    out["rtree"] = [r[0] for r in con.execute("SELECT id FROM rtree_points_geom ORDER BY id")]
    con.close()
    return out


def session(rng, ids):
    """A list of operations for `geopkg edit`, and the SQL SQLite runs for them."""
    ops = []
    for _ in range(rng.randrange(1, 120)):
        r = rng.random()
        geom = None if rng.random() < 0.1 else (
            [4326, None, None] if rng.random() < 0.05 else [4326, round(rng.uniform(6, 15), 6), round(rng.uniform(47, 55), 6)]
        )
        if r < 0.35 or not ids:
            values = {"name": f"n{rng.randrange(1000)}", "population": rng.choice([rng.randrange(10**6), "17", 2.0, None])}
            if geom is not None:
                values["geom"] = {"point": geom}
            if rng.random() < 0.1:
                fid = rng.randrange(5000, 10**6)
                if fid not in ids:
                    values["fid"] = fid
            ops.append({"op": "insert", "table": "points", "values": values})
            ids.append(values.get("fid", None))
        elif r < 0.55:
            ops.append({"op": "update", "table": "points", "id": rng.choice([i for i in ids if i] or [1]),
                        "values": {"geom": {"point": geom} if geom else None}})
        elif r < 0.7:
            ops.append({"op": "update", "table": "points", "id": rng.choice([i for i in ids if i] or [1]),
                        "values": {"score": rng.random(), "name": rng.choice(["x" * rng.randrange(1, 5000), None])}})
        elif r < 0.78:
            old = rng.choice([i for i in ids if i] or [1])
            new = rng.randrange(10**6, 2 * 10**6)
            ops.append({"op": "update", "table": "points", "id": old, "values": {"fid": new}})
            ids[ids.index(old)] = new
        else:
            victim = rng.choice([i for i in ids if i] or [1])
            ops.append({"op": "delete", "table": "points", "id": victim})
            ids.remove(victim)
    return ops


def value_sql(v):
    if isinstance(v, dict) and "point" in v:
        srs, x, y = v["point"]
        return point_blob(srs, float("nan") if x is None else x, float("nan") if y is None else y)
    return v


def run_sqlite(path, ops):
    """The operations through SQLite, recording the ids SQLite assigned."""
    con = connect(path)
    con.execute("BEGIN")
    for op in ops:
        t = op["table"]
        vals = {k: value_sql(v) for k, v in op.get("values", {}).items()}
        if op["op"] == "insert":
            cols = ", ".join(f'"{c}"' for c in vals)
            marks = ", ".join("?" for _ in vals)
            con.execute(f'INSERT INTO "{t}" ({cols}) VALUES ({marks})' if vals else f'INSERT INTO "{t}" DEFAULT VALUES', list(vals.values()))
        elif op["op"] == "update":
            sets = ", ".join(f'"{c}" = ?' for c in vals)
            con.execute(f'UPDATE "{t}" SET {sets} WHERE fid = ?', [*vals.values(), op["id"]])
        else:
            con.execute(f'DELETE FROM "{t}" WHERE fid = ?', [op["id"]])
    con.execute("COMMIT")
    con.close()


def fix_ids(ops):
    """Points updates and deletes at ids that exist: SQLite gives new rows the same ids geopkg does."""
    con = sqlite3.connect(FIXTURE)
    ids = [r[0] for r in con.execute("SELECT fid FROM points")]
    con.close()
    nxt = max(ids) + 1
    seq = nxt - 1
    for op in ops:
        if op["op"] == "insert":
            fid = op["values"].get("fid")
            if fid is None:
                fid = max(max(ids, default=0), seq) + 1
            seq = max(seq, fid)
            ids.append(fid)
        elif op["op"] == "update" and "fid" in op["values"]:
            if op["id"] in ids and op["values"]["fid"] not in ids:
                ids[ids.index(op["id"])] = op["values"]["fid"]
            else:
                op["values"] = {}
        elif op["op"] == "delete":
            if op["id"] in ids:
                ids.remove(op["id"])
    return ops


def check_file(path):
    con = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    ok = con.execute("PRAGMA integrity_check").fetchall()
    assert ok == [("ok",)], ok
    r = con.execute("SELECT rtreecheck('rtree_points_geom')").fetchone()[0]
    assert r == "ok", r
    # Every box holds its geometry's envelope, rounded outward to 32-bit floats (rtree §3.4)
    # by at most two steps: 2.5e-7 relative is just above two ulps (2^-23 each).
    f32 = lambda v: struct.unpack("f", struct.pack("f", v))[0]
    boxes = {r[0]: r[1:] for r in con.execute("SELECT * FROM rtree_points_geom")}
    for fid, g in con.execute("SELECT fid, geom FROM points"):
        e = envelope(g)
        assert (e is None) == (fid not in boxes), fid
        if e:
            b = boxes[fid]
            assert b[0] <= e[0] and b[1] >= e[1] and b[2] <= e[2] and b[3] >= e[3], (fid, b, e)
            assert all(abs(f32(v) - v) == 0 for v in b), (fid, b)
            for v, x in ((b[0], e[0]), (b[2], e[2])):
                assert x - v <= abs(x) * 2.5e-7 + 1e-38, (fid, b, e)
            for v, x in ((b[1], e[1]), (b[3], e[3])):
                assert v - x <= abs(x) * 2.5e-7 + 1e-38, (fid, b, e)
    # The extent covers every geometry.
    minx, miny, maxx, maxy = con.execute("SELECT min_x, min_y, max_x, max_y FROM gpkg_contents WHERE table_name='points'").fetchone()
    for (g,) in con.execute("SELECT geom FROM points"):
        e = envelope(g)
        if e:
            assert minx <= e[0] and e[1] <= maxx and miny <= e[2] and e[3] <= maxy, (e, minx, miny, maxx, maxy)
    con.close()


def check_gdal(path, rng):
    with fiona.open(path, layer="points") as c:
        n = len(list(c))
        con = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
        assert n == con.execute("SELECT count(*) FROM points").fetchone()[0]
        x, y = rng.uniform(6, 14), rng.uniform(47, 54)
        box = (x, y, x + 1, y + 1)
        got = sorted(int(f.id) for f in c.filter(bbox=box))
        want = sorted(
            fid for fid, g in con.execute("SELECT fid, geom FROM points")
            if (e := envelope(g)) and not (e[0] > box[2] or e[1] < box[0] or e[2] > box[3] or e[3] < box[1])
        )
        con.close()
        assert got == want, (got, want)


def prepare(mode, src, dst):
    """A copy of the fixture in `mode`: rollback, wal, wal-pending (commits in the log), hot-journal."""
    shutil.copy(src, dst)
    if mode == "rollback":
        return
    con = sqlite3.connect(dst, isolation_level=None)
    if mode == "hot-journal":
        # Copy the files while a transaction has changed pages: the journal is hot in the copy.
        con.execute("PRAGMA cache_size = 1")
        con.execute("BEGIN")
        for i in range(400):
            con.execute("UPDATE gpkg_ogr_contents SET feature_count = feature_count + 0")
            con.execute("INSERT INTO gpkg_extensions (table_name, column_name, extension_name, definition, scope) VALUES (?, NULL, 'x', 'y', 'read-write')", [f"t{i}"])
        tmp = dst + ".mid"
        shutil.copy(dst, tmp)
        if os.path.exists(dst + "-journal"):
            shutil.copy(dst + "-journal", tmp + "-journal")
        con.execute("ROLLBACK")
        con.close()
        os.replace(tmp, dst)
        if os.path.exists(tmp + "-journal"):
            os.replace(tmp + "-journal", dst + "-journal")
        return
    con.execute("PRAGMA journal_mode = WAL")
    if mode == "wal-pending":
        con.execute("PRAGMA wal_autocheckpoint = 0")
        con.execute("UPDATE gpkg_contents SET description = 'from the log'")
        # Copy while the connection is open: the log holds the commit, nothing checkpointed it.
        tmp = dst + ".mid"
        shutil.copy(dst, tmp)
        shutil.copy(dst + "-wal", tmp + "-wal")
        con.close()
        os.replace(tmp, dst)
        os.replace(tmp + "-wal", dst + "-wal")
        for f in [dst + "-shm"]:
            if os.path.exists(f):
                os.remove(f)
        return
    con.close()


def files(path):
    """A digest of the database and its sidecars, read by a child process: opening and closing the file here
    would drop the POSIX locks this process's SQLite connection holds on it."""
    script = (
        "import hashlib, os, sys\n"
        "for s in ['', '-wal', '-journal', '-shm']:\n"
        "    p = sys.argv[1] + s\n"
        "    print(s, hashlib.sha256(open(p, 'rb').read()).hexdigest() if os.path.exists(p) else '-')\n"
    )
    return subprocess.run([sys.executable, "-I", "-c", script, path], capture_output=True, text=True, check=True).stdout


def check_locks(binary, work):
    path = os.path.join(work, "locks.gpkg")
    shutil.copy(FIXTURE, path)
    busy = 0
    # SQLite holding the file in each lock state keeps geopkg out.
    for how in ["read", "reserved", "exclusive", "wal-attached"]:
        if how == "wal-attached":
            c = sqlite3.connect(path, isolation_level=None)
            c.execute("PRAGMA journal_mode = WAL")
            c.execute("SELECT count(*) FROM points").fetchone()
        else:
            c = sqlite3.connect(path, isolation_level=None)
            c.execute({"read": "BEGIN", "reserved": "BEGIN IMMEDIATE", "exclusive": "BEGIN EXCLUSIVE"}[how])
            c.execute("SELECT count(*) FROM points").fetchone()
        ops = os.path.join(work, "ops.json")
        with open(ops, "w") as f:
            json.dump([{"op": "delete", "table": "points", "id": 1}], f)
        before = files(path)
        r = subprocess.run([binary, "edit", path, ops, os.path.join(work, "cs.bin")], capture_output=True, text=True)
        assert r.returncode != 0 and "lock" in r.stderr.lower(), (how, r.returncode, r.stderr)
        assert files(path) == before, (how, "a refused edit changed the file or its sidecars")
        busy += 1
        c.close()
    # geopkg's lock keeps SQLite out.
    p = subprocess.Popen([binary, "lock", path, "3"], stdout=subprocess.PIPE, text=True)
    assert p.stdout.readline().strip() == "locked"
    c = sqlite3.connect(path, timeout=0)
    try:
        c.execute("SELECT count(*) FROM points").fetchone()
        raise AssertionError("SQLite read a file geopkg had locked")
    except sqlite3.OperationalError as e:
        assert "locked" in str(e), e
    c.close()
    p.wait()
    # Released afterwards.
    c = sqlite3.connect(path, timeout=0)
    c.execute("SELECT count(*) FROM points").fetchone()
    c.close()
    return busy


def main():
    binary = os.path.abspath(sys.argv[1])
    count = int(sys.argv[2]) if len(sys.argv) > 2 else 100
    seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
    rng = random.Random(seed)
    modes = ["rollback", "wal", "wal-pending", "hot-journal"]
    tally = dict.fromkeys(modes, 0)
    with tempfile.TemporaryDirectory() as work:
        for n in range(count):
            mode = modes[n % len(modes)]
            src = os.path.join(work, "src.gpkg")
            for suffix in ["", "-wal", "-journal", "-shm"]:
                if os.path.exists(src + suffix):
                    os.remove(src + suffix)
            prepare(mode, FIXTURE, src)
            # What SQLite sees before: the reference starts there.
            before = os.path.join(work, "before.gpkg")
            ref = os.path.join(work, "ref.gpkg")
            ours = os.path.join(work, "ours.gpkg")
            for p in (before, ref, ours):
                for suffix in ["", "-wal", "-journal", "-shm"]:
                    if os.path.exists(p + suffix):
                        os.remove(p + suffix)
                for suffix in ["", "-wal", "-journal"]:
                    if os.path.exists(src + suffix):
                        shutil.copy(src + suffix, p + suffix)
            settle = sqlite3.connect(before, isolation_level=None)
            settle.execute("SELECT count(*) FROM points").fetchone()
            if mode.startswith("wal"):
                settle.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            settle.close()
            ops = fix_ids(session(rng, [r for r in range(1, 1003)]))
            ops_path = os.path.join(work, "ops.json")
            with open(ops_path, "w") as f:
                json.dump(ops, f)
            cs = os.path.join(work, "cs.bin")
            r = subprocess.run([binary, "edit", ours, ops_path, cs], capture_output=True, text=True)
            assert r.returncode == 0, (n, mode, r.stderr)
            assert not os.path.exists(ours + "-journal"), "a journal was left behind"
            run_sqlite(ref, ops)
            check_file(ours)
            a, b = dump(ours), dump(ref)
            for table in sorted(set(a) | set(b)):
                if a.get(table) != b.get(table):
                    x, y = a.get(table) or [], b.get(table) or []
                    diffs = [(i, p, q) for i, (p, q) in enumerate(zip(x, y)) if p != q][:3]
                    raise AssertionError((n, mode, table, len(x), len(y), diffs))
            # geodiff's changeset between before and after is geopkg's.
            want = os.path.join(work, "want.bin")
            pygeodiff.GeoDiff().create_changeset(before, ours, want)
            with open(cs, "rb") as f1, open(want, "rb") as f2:
                assert f1.read() == f2.read(), (n, mode, "changeset differs from geodiff's")
            check_gdal(ours, rng)
            # A changeset geodiff wrote (of SQLite's edit), applied by geopkg and by geodiff, gives SQLite's rows.
            theirs = os.path.join(work, "theirs.bin")
            pygeodiff.GeoDiff().create_changeset(before, ref, theirs)
            by_geopkg, by_geodiff = os.path.join(work, "by_geopkg.gpkg"), os.path.join(work, "by_geodiff.gpkg")
            for p in (by_geopkg, by_geodiff):
                for suffix in ["-wal", "-journal", "-shm"]:
                    if os.path.exists(p + suffix):
                        os.remove(p + suffix)
                shutil.copy(before, p)
            apply_ops = os.path.join(work, "apply.json")
            with open(apply_ops, "w") as f:
                json.dump([{"op": "apply", "changeset": theirs}], f)
            r = subprocess.run([binary, "edit", by_geopkg, apply_ops, os.path.join(work, "applied.bin")],
                               capture_output=True, text=True)
            assert r.returncode == 0, (n, mode, "apply", r.stderr)
            pygeodiff.GeoDiff().apply_changeset(by_geodiff, theirs)
            check_file(by_geopkg)
            # The changeset holds a row whose id SQLite changed by UPDATE as a delete and an insert, and an
            # insert raises sqlite_sequence where the UPDATE did not: that table is compared with geodiff's.
            g, d = dump(by_geopkg), dump(by_geodiff)
            plain = {t: rows for t, rows in b.items() if t != "sqlite_sequence"}
            for name, other, want_rows in (("geopkg", g, d), ("geopkg", g, plain), ("geodiff", d, plain)):
                if want_rows is plain:
                    other = {t: rows for t, rows in other.items() if t != "sqlite_sequence"}
                for table in sorted(set(other) | set(want_rows)):
                    if other.get(table) != want_rows.get(table):
                        x, y = other.get(table) or [], want_rows.get(table) or []
                        diffs = [(i, p, q) for i, (p, q) in enumerate(zip(x, y)) if p != q][:3]
                        raise AssertionError((n, mode, f"applied by {name}", table, len(x), len(y), diffs))
            tally[mode] += 1
        locks = check_locks(binary, work)
    print(f"write: {count} sessions ok ({', '.join(f'{k} {v}' for k, v in tally.items())}); {locks} SQLite lock states keep geopkg out, geopkg's lock keeps SQLite out; geodiff's changesets applied")


if __name__ == "__main__":
    main()
