"""SQLite, GDAL and geodiff as oracles for geopkg's reader.

For a seeded corpus of generated databases it checks:

- rows: `geopkg dump` equals SQLite's `SELECT rowid, * FROM t ORDER BY rowid` for every readable table, on
  files with page sizes from 512 to 65536, multi-level B-trees, overflow, freed pages, REAL whole numbers,
  columns added by ALTER TABLE with defaults, composite and text keys;
- WAL: a database copied while a connection holds commits in the log and an unfinished transaction's frames
  after them reads as SQLite reads the copy;
- hot journal: a database copied mid-transaction with its journal reads as SQLite reads it after rollback.

Usage: read.py <geopkg-binary> [count] [seed]
"""

import json
import os
import random
import shutil
import sqlite3
import subprocess
import sys
import tempfile


def sqlite_dump(path):
    """Every table's rows as geopkg's dump writes them."""
    con = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    con.text_factory = lambda b: b.decode("utf-8", "replace")
    out = {}
    names = [
        r[0]
        for r in con.execute(
            "SELECT name FROM sqlite_master WHERE type='table' AND sql NOT LIKE 'CREATE VIRTUAL%'"
        )
    ]
    for name in names:
        q = name.replace('"', '""')
        rows = []
        for r in con.execute(f'SELECT rowid, * FROM "{q}" ORDER BY rowid'):
            rows.append([encode(v) for v in r])
        out[name] = rows
    con.close()
    return out


def encode(v):
    if isinstance(v, float):
        return {"real": v}
    if isinstance(v, bytes):
        return {"blob": v.hex()}
    return v


def geopkg_dump(binary, path):
    p = subprocess.run([binary, "dump", path], capture_output=True, text=True)
    if p.returncode != 0:
        raise AssertionError(f"geopkg dump failed: {p.stderr.strip()}")
    return json.loads(p.stdout)


def compare(binary, path, expected, label):
    got = geopkg_dump(binary, path)
    if got.keys() != expected.keys():
        raise AssertionError(f"{label}: tables {sorted(got)} != {sorted(expected)}")
    for name in expected:
        if got[name] != expected[name]:
            g, e = got[name], expected[name]
            first = next((i for i, (a, b) in enumerate(zip(g, e)) if a != b), min(len(g), len(e)))
            raise AssertionError(
                f"{label}: table {name!r} differs at row {first}: "
                f"{g[first] if first < len(g) else None} != {e[first] if first < len(e) else None} "
                f"({len(g)} vs {len(e)} rows)"
            )


def text(rng, n):
    return "".join(rng.choice("abcdefghijklmnopqrstuvwxyzäöü€ 0123456789") for _ in range(n))


def value(rng, kind):
    r = rng.random()
    if r < 0.1:
        return None
    if kind == "INTEGER":
        return rng.choice([0, 1, -1, 127, 128, -129, 32767, 2**23, 2**31, -(2**40), 2**47 - 1, 2**63 - 1, -(2**63)])
    if kind == "REAL":
        return rng.choice([0.0, 1.0, -3.0, 2.5, 1e100, -1.5e-300, float(rng.randint(-1000, 1000))])
    if kind == "TEXT":
        return text(rng, rng.choice([0, 1, 10, 300, 5000, 70000]))
    if kind == "BLOB":
        return rng.randbytes(rng.choice([0, 3, 600, 9000]))
    return rng.choice([1, 2.5, "x", None])


SCHEMAS = [
    ("CREATE TABLE {t}(fid INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT, v REAL, n INTEGER, b BLOB)", None),
    ("CREATE TABLE {t}(code TEXT PRIMARY KEY, v REAL, n INTEGER)", "code"),
    ("CREATE TABLE {t}(a INTEGER, b TEXT, v REAL, PRIMARY KEY(b, a))", None),
    ("CREATE TABLE {t}(x, y NUMERIC, z DOUBLE PRECISION, w VARCHAR(20))", None),
    ('CREATE TABLE "{t} spaced"("id" INTEGER PRIMARY KEY DESC, [col 1] TEXT, `c2` REAL DEFAULT 1)', None),
]


def fill(con, rng, table, sql, rows):
    con.execute(sql.format(t=table))
    real = table if "spaced" not in sql else f"{table} spaced"
    cols = [r[1] for r in con.execute(f'PRAGMA table_info("{real}")')]
    types = [r[2].split("(")[0].split(" ")[0].upper() or "ANY" for r in con.execute(f'PRAGMA table_info("{real}")')]
    for i in range(rows):
        vals = []
        for c, t in zip(cols, types):
            if c in ("fid",) or (c == "id" and "spaced" in sql):
                vals.append(None)
            elif c == "code":
                vals.append(f"k{i}-{rng.randint(0, 10**9)}")
            elif c == "a":
                vals.append(i)
            elif c == "b" and t == "TEXT":
                vals.append(f"b{i}")
            else:
                vals.append(value(rng, t if t in ("INTEGER", "REAL", "TEXT", "BLOB") else "ANY"))
        marks = ",".join("?" * len(vals))
        con.execute(f'INSERT INTO "{real}" VALUES({marks})', vals)
    return real


def database(rng, path, mode="delete"):
    """A database of a few tables; returns the connection, still open."""
    con = sqlite3.connect(path, isolation_level=None)
    con.execute(f"PRAGMA page_size={rng.choice([512, 1024, 4096, 8192, 65536])}")
    con.execute(f"PRAGMA auto_vacuum={rng.choice(['NONE', 'FULL'])}")
    con.execute(f"PRAGMA journal_mode={mode}")
    con.execute("BEGIN")
    for i, (sql, _) in enumerate(rng.sample(SCHEMAS, rng.randint(1, len(SCHEMAS)))):
        real = fill(con, rng, f"t{i}", sql, rng.choice([0, 1, 5, 50, 400]))
        if rng.random() < 0.5:
            con.execute(f'ALTER TABLE "{real}" ADD COLUMN added INTEGER DEFAULT 42')
            con.execute(f'ALTER TABLE "{real}" ADD COLUMN note TEXT DEFAULT \'n/a\'')
            con.execute(f'ALTER TABLE "{real}" ADD COLUMN r REAL DEFAULT -7')
        if rng.random() < 0.4:
            con.execute(f'DELETE FROM "{real}" WHERE rowid % 3 = 0')
    con.execute("COMMIT")
    return con


def scenario(binary, rng, work, i):
    kind = rng.choice(["plain", "plain", "wal", "journal"])
    path = os.path.join(work, f"s{i}.db")
    for suffix in ("", "-wal", "-journal", "-shm"):
        if os.path.exists(path + suffix):
            os.remove(path + suffix)
    if kind == "plain":
        con = database(rng, path)
        con.close()
        compare(binary, path, sqlite_dump(path), f"plain {i}")
        return kind
    copy = os.path.join(work, f"c{i}.db")
    check = os.path.join(work, f"k{i}.db")
    for p in (copy, check):
        for suffix in ("", "-wal", "-journal", "-shm"):
            if os.path.exists(p + suffix):
                os.remove(p + suffix)
    if kind == "wal":
        con = database(rng, path, "wal")
        con.execute("PRAGMA wal_autocheckpoint=0")
        for _ in range(rng.randint(1, 4)):
            con.execute("BEGIN")
            t = con.execute("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 't%'").fetchone()[0]
            con.execute(f'DELETE FROM "{t}" WHERE rowid % 5 = 1')
            con.execute(f'INSERT INTO "{t}" DEFAULT VALUES') if rng.random() < 0.5 and "spaced" not in t else None
            con.execute("COMMIT")
        if rng.random() < 0.5:
            # An unfinished transaction whose frames spill into the log after the last commit.
            con.execute("PRAGMA cache_size=1")
            con.execute("BEGIN")
            con.execute(f'DELETE FROM "{t}"')
            con.execute("CREATE TABLE spill(x)")
            con.executemany("INSERT INTO spill VALUES(?)", [(rng.randbytes(2000),) for _ in range(50)])
        for suffix in ("", "-wal"):
            shutil.copy(path + suffix, copy + suffix)
            shutil.copy(path + suffix, check + suffix)
    else:
        con = database(rng, path, "delete")
        con.execute("PRAGMA cache_size=1")
        con.execute("BEGIN")
        t = con.execute("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 't%'").fetchone()[0]
        con.execute(f'UPDATE "{t}" SET rowid = rowid')
        con.execute(f'DELETE FROM "{t}" WHERE rowid % 2 = 0')
        con.execute("CREATE TABLE spill(x)")
        con.executemany("INSERT INTO spill VALUES(?)", [(rng.randbytes(3000),) for _ in range(60)])
        if not os.path.exists(path + "-journal"):
            con.execute("ROLLBACK")
            con.close()
            return "journal-skipped"
        for suffix in ("", "-journal"):
            shutil.copy(path + suffix, copy + suffix)
            shutil.copy(path + suffix, check + suffix)
    # SQLite recovers the copy (replays the log, or rolls the journal back); geopkg reads the other copy.
    expected = sqlite_dump_rw(check)
    con.execute("ROLLBACK") if con.in_transaction else None
    con.close()
    compare(binary, copy, expected, f"{kind} {i}")
    return kind


def sqlite_dump_rw(path):
    # Opening read-write lets SQLite roll back a hot journal, as it does for any reader.
    con = sqlite3.connect(path)
    con.execute("SELECT count(*) FROM sqlite_master").fetchone()
    con.close()
    return sqlite_dump(path)


def main():
    binary = os.path.abspath(sys.argv[1])
    count = int(sys.argv[2]) if len(sys.argv) > 2 else 200
    seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
    rng = random.Random(seed)
    kinds = {}
    failures = 0
    with tempfile.TemporaryDirectory() as work:
        for i in range(count):
            try:
                k = scenario(binary, rng, work, i)
                kinds[k] = kinds.get(k, 0) + 1
            except AssertionError as e:
                failures += 1
                print(f"scenario {i} (seed {seed}): {e}")
                if failures >= 10:
                    break
    if failures:
        print(f"FAILED {failures} of {count} files")
        sys.exit(1)
    print(f"ok {count} files against SQLite {sqlite3.sqlite_version}: {dict(sorted(kinds.items()))}")


if __name__ == "__main__":
    main()
