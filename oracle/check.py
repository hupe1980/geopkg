"""SQLite as the oracle for geopkg's integrity and foreign-key checks.

For a seeded corpus of damaged copies of tests/data/points.gpkg (bytes changed on pages past the header, pages
swapped, the file cut short) it checks that geopkg's `check` finds a problem exactly when SQLite's PRAGMA
integrity_check or foreign_key_check does, or SQLite cannot read the file at all. Two cases are counted
apart: damage to the SQL of a trigger or view, which geopkg has no SQL engine to parse, and the STRICTER
problems, which geopkg reports where the SQLite here does not.

Usage: check.py <geopkg-binary> [files] [seed]
"""

import difflib
import json
import re
import os
import random
import shutil
import sqlite3
import subprocess
import sys
import tempfile

FIXTURE = "tests/data/points.gpkg"
# The triggers and views of FIXTURE, whose SQL geopkg does not parse.
UNPARSED = {
    r[0] for r in sqlite3.connect(f"file:{FIXTURE}?mode=ro", uri=True).execute(
        "SELECT name FROM sqlite_master WHERE type IN ('trigger', 'view')"
    )
}

# Problems geopkg reports where SQLite says "ok", and why SQLite misses them.
STRICTER = {
    # SQLite reports "Page N: never used" for some files and skips the check for others, these among them.
    "a page is used by nothing",
    # SQLite reports "Bad cell header size" from 3.55; 3.50 does not.
    "the header size leaves the payload",
    # A trigger's statement names no table: SQLite 3.50 refuses the schema as malformed, 3.55 parses a trigger
    # only when it runs and passes the file.
    "a trigger names a table that does not exist",
    # An entry with no type, SQL or root page: SQLite 3.50 refuses the schema as malformed, 3.55 skips it.
    "an entry's type is not table, index, view or trigger",
}


def damage(data, rng):
    data = bytearray(data)
    page = 4096
    pages = len(data) // page
    r = rng.random()
    if r < 0.6:
        for _ in range(rng.randint(1, 4)):
            at = rng.randrange(page, len(data))
            data[at] = rng.randrange(256)
    elif r < 0.8:
        a, b = rng.sample(range(1, pages), 2)
        pa = bytes(data[a * page:(a + 1) * page])
        data[a * page:(a + 1) * page] = data[b * page:(b + 1) * page]
        data[b * page:(b + 1) * page] = pa
    else:
        del data[rng.randrange(2, pages) * page:]
    return bytes(data)


def sqlite_problems(path):
    """SQLite's problems, or None when it cannot read the file."""
    try:
        con = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
        con.text_factory = lambda b: b.decode("utf-8", "replace")
        found = [r[0] for r in con.execute("PRAGMA integrity_check")]
        found = [] if found == ["ok"] else found
        found += [str(r) for r in con.execute("PRAGMA foreign_key_check")]
        con.close()
        return found
    except (sqlite3.DatabaseError, UnicodeDecodeError) as e:
        # Python cannot decode a message quoting damaged bytes: decode it with replacements.
        message = e.object.decode("utf-8", "replace") if isinstance(e, UnicodeDecodeError) else str(e)
        # The SQL of a trigger or view does not parse: geopkg has no SQL engine and reads neither, and SQLite
        # versions differ here (3.55 parses a trigger when it runs).
        # The damage may be in the entry's name itself, so a name a few bytes from a trigger's or view's counts.
        named = re.match(r"malformed database schema \((.*?)\)(?: - |$)", message)
        if named and any(difflib.SequenceMatcher(None, named.group(1), u).ratio() >= 0.8 for u in UNPARSED):
            return "schema-sql"
        return None


def main():
    binary = sys.argv[1]
    files = int(sys.argv[2]) if len(sys.argv) > 2 else 500
    seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
    rng = random.Random(seed)
    with open(FIXTURE, "rb") as f:
        original = f.read()
    work = tempfile.mkdtemp(prefix="geopkg-check-")
    agreed = {"sound": 0, "damaged": 0, "unreadable": 0}
    try:
        for n in range(files):
            path = os.path.join(work, f"{n}.gpkg")
            with open(path, "wb") as f:
                f.write(damage(original, rng))
            want = sqlite_problems(path)
            run = subprocess.run([binary, "check", path], capture_output=True, text=True, errors="replace")
            got = json.loads(run.stdout) if run.returncode == 0 else None
            if want == "schema-sql":
                agreed.setdefault("schema-sql", 0)
                agreed["schema-sql"] += 1
                continue
            if want is None:
                # SQLite cannot read the file: geopkg must not call it sound.
                ok = got is None or got != []
                agreed["unreadable"] += ok
            elif want:
                # SQLite finds damage: geopkg finds a problem or refuses to open the file.
                ok = got is None or got != []
                agreed["damaged"] += ok
            elif got and all(any(p.endswith(why) for why in STRICTER) for p in got):
                ok = True
                agreed.setdefault("stricter", 0)
                agreed["stricter"] += 1
            else:
                ok = got == []
                agreed["sound"] += ok
            if not ok:
                keep = os.path.join("target", "check-failure")
                os.makedirs(keep, exist_ok=True)
                shutil.copy(path, keep)
                raise AssertionError(f"file {n} (kept in {keep}): SQLite {want}, geopkg {got or run.stderr}")
        print(f"check: {files} files agree ({agreed})")
    finally:
        shutil.rmtree(work)


if __name__ == "__main__":
    main()
