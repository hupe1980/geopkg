"""geodiff as the oracle for `geopkg diff`: the changeset between two databases must be geodiff's, byte for byte.

For a seeded corpus of database pairs it builds a base with read.py's generator plus collation tables, edits a
copy (deletes, updates to new values and to values SQL calls equal, inserts that reuse deleted keys, sometimes a
VACUUM that renumbers rowids, sometimes a schema change), and compares geodiff's `create_changeset` with
`geopkg diff`. Where geodiff refuses the pair, geopkg must refuse it too.

Usage: diff.py <geopkg-binary> [count] [seed]
"""

import os
import random
import shutil
import sqlite3
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import pygeodiff  # noqa: E402
from read import database, text, value  # noqa: E402

COLLATED = [
    "CREATE TABLE nocase(id INTEGER PRIMARY KEY, label TEXT COLLATE NOCASE, pad TEXT COLLATE RTRIM, any)",
    "CREATE TABLE keyed(k TEXT PRIMARY KEY COLLATE NOCASE, v)",
    "CREATE TABLE pair(a INTEGER, b TEXT COLLATE NOCASE, v, PRIMARY KEY(b, a))",
    "CREATE TABLE Upper(id INTEGER PRIMARY KEY, v)",
    "CREATE TABLE gpkg_ignored(id INTEGER PRIMARY KEY, v)",
]


def base(rng, path):
    con = database(rng, path)
    con.execute("BEGIN")
    for sql in rng.sample(COLLATED, rng.randint(0, len(COLLATED))):
        con.execute(sql)
        name = sql.split()[2].split("(")[0]
        for i in range(rng.choice([0, 3, 40])):
            if name == "keyed":
                con.execute("INSERT OR IGNORE INTO keyed VALUES(?, ?)", (rng.choice(["a", "b", "c", "d"]) + str(i), i))
            elif name == "pair":
                con.execute(
                    "INSERT OR IGNORE INTO pair VALUES(?, ?, ?)",
                    (rng.randint(0, 3), rng.choice(["x", "X", "y", None]), value(rng, "ANY")),
                )
            elif name == "nocase":
                con.execute("INSERT INTO nocase VALUES(NULL, ?, ?, ?)", (text(rng, 3), text(rng, 2), value(rng, "ANY")))
            else:
                con.execute(f"INSERT INTO {name} VALUES(NULL, ?)", (value(rng, "ANY"),))
    con.execute("COMMIT")
    con.close()


def tables(con):
    return [
        r[0]
        for r in con.execute("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")
    ]


def columns(con, table):
    return [(r[1], (r[2] or "").upper(), r[5]) for r in con.execute(f'PRAGMA table_info("{table}")')]


def near(v):
    """A value SQL calls equal to `v` but stored differently, when there is one."""
    if isinstance(v, int) and not isinstance(v, bool) and abs(v) < 2**52:
        return float(v)
    if isinstance(v, str):
        return v.swapcase() if v.swapcase() != v else v + "  "
    return v


def edit(rng, path):
    con = sqlite3.connect(path, isolation_level=None)
    con.execute("BEGIN")
    for t in tables(con):
        q = t.replace('"', '""')
        cols = columns(con, t)
        rowids = [r[0] for r in con.execute(f'SELECT rowid FROM "{q}"')]
        for rowid in rng.sample(rowids, len(rowids) // rng.choice([2, 5, 50, 10**9])):
            con.execute(f'DELETE FROM "{q}" WHERE rowid = ?', (rowid,))
        rowids = [r[0] for r in con.execute(f'SELECT rowid FROM "{q}"')]
        for rowid in rng.sample(rowids, len(rowids) // rng.choice([2, 4, 30, 10**9])):
            name, kind, pk = rng.choice(cols)
            if pk:
                continue
            old = con.execute(f'SELECT "{name}" FROM "{q}" WHERE rowid = ?', (rowid,)).fetchone()[0]
            new = near(old) if rng.random() < 0.4 else value(rng, kind if kind in ("INTEGER", "REAL", "TEXT", "BLOB") else "ANY")
            con.execute(f'UPDATE "{q}" SET "{name}" = ? WHERE rowid = ?', (new, rowid))
        for _ in range(rng.choice([0, 0, 1, 5])):
            try:
                con.execute(f'INSERT INTO "{q}" DEFAULT VALUES')
            except sqlite3.DatabaseError:
                pass
    if rng.random() < 0.05:
        con.execute("CREATE TABLE extra(id INTEGER PRIMARY KEY)")
    elif rng.random() < 0.05:
        t = rng.choice(tables(con))
        con.execute(f'ALTER TABLE "{t}" ADD COLUMN late')
    con.execute("COMMIT")
    if rng.random() < 0.3:
        con.execute("VACUUM")
    con.close()


def scenario(binary, geodiff, rng, work, i):
    a, b = os.path.join(work, f"a{i}.db"), os.path.join(work, f"b{i}.db")
    expected, got = os.path.join(work, f"g{i}.diff"), os.path.join(work, f"p{i}.diff")
    for p in (a, b, expected, got):
        if os.path.exists(p):
            os.remove(p)
    base(rng, a)
    shutil.copy(a, b)
    edit(rng, b)
    try:
        geodiff.create_changeset(a, b, expected)
        refused = None
    except pygeodiff.GeoDiffLibError as e:
        refused = str(e).strip().splitlines()[-1]
    p = subprocess.run([binary, "diff", a, b, got], capture_output=True, text=True)
    if refused:
        if p.returncode == 0:
            raise AssertionError(f"geodiff refused ({refused}) but geopkg wrote a changeset")
        return "refused"
    if p.returncode != 0:
        raise AssertionError(f"geopkg diff failed: {p.stderr.strip()}")
    want = open(expected, "rb").read() if os.path.exists(expected) else b""
    have = open(got, "rb").read()
    if want != have:
        at = next((k for k, (x, y) in enumerate(zip(want, have)) if x != y), min(len(want), len(have)))
        raise AssertionError(f"changesets differ at byte {at} ({len(have)} vs geodiff's {len(want)} bytes)")
    return "empty" if not want else "changes"


def main():
    binary = os.path.abspath(sys.argv[1])
    count = int(sys.argv[2]) if len(sys.argv) > 2 else 200
    seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
    rng = random.Random(seed)
    geodiff = pygeodiff.GeoDiff()
    kinds, failures = {}, 0
    try:
        with tempfile.TemporaryDirectory() as work:
            for i in range(count):
                try:
                    k = scenario(binary, geodiff, rng, work, i)
                    kinds[k] = kinds.get(k, 0) + 1
                except AssertionError as e:
                    failures += 1
                    print(f"pair {i} (seed {seed}): {e}")
                    if failures >= 10:
                        break
    finally:
        geodiff.shutdown()
    if failures:
        print(f"FAILED {failures} of {count} pairs")
        sys.exit(1)
    print(f"ok {count} pairs against geodiff {geodiff.version()}: {dict(sorted(kinds.items()))}")


if __name__ == "__main__":
    main()
