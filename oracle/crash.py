"""SQLite recovers what a crash in the middle of a geopkg commit leaves.

`cargo test` with GEOPKG_CRASH_DIR set writes, for a commit stopped after every possible step and crashed in
three ways (unsynced data lost; everything kept; data kept but not the directory), the database with its
journal or write-ahead log, and the images before and after the commit, for many generated commits. SQLite opens each one: a hot journal is
rolled back, a log checkpointed when the connection closes. The database file must then hold the old image or
the new one, as geopkg's own recovery leaves it.

Usage: python -I oracle/crash.py <dir>
"""

import os
import shutil
import sqlite3
import sys
import tempfile


def main() -> None:
    src = sys.argv[1]
    images = {}
    for n in os.listdir(src):
        if n.endswith(".old"):
            commit = n[:-4]
            images[commit] = (open(os.path.join(src, n), "rb").read(),
                              open(os.path.join(src, commit + ".new"), "rb").read())
    names = sorted(n for n in os.listdir(src) if n.endswith(".db"))
    assert names, "no crash files: run the crash tests with GEOPKG_CRASH_DIR"
    counts = {"old": 0, "new": 0}
    with tempfile.TemporaryDirectory() as tmp:
        for name in names:
            for f in os.listdir(tmp):
                os.remove(os.path.join(tmp, f))
            for suffix in ("", "-journal", "-wal"):
                if os.path.exists(os.path.join(src, name + suffix)):
                    shutil.copy(os.path.join(src, name + suffix), os.path.join(tmp, "x.db" + suffix))
            path = os.path.join(tmp, "x.db")
            con = sqlite3.connect(path)
            # Reading page 1 is enough: SQLite rolls a hot journal back, or reads through the log.
            con.execute("PRAGMA schema_version").fetchone()
            con.close()
            for suffix in ("-journal", "-wal"):
                assert not os.path.exists(path + suffix) or os.path.getsize(path + suffix) == 0, f"{name}: {suffix} left"
            got = open(path, "rb").read()
            old, new = images["-".join(name.split("-")[:2])]
            if got == old:
                counts["old"] += 1
            elif got == new:
                counts["new"] += 1
            else:
                sys.exit(f"{name}: SQLite recovered neither the old nor the new database")
    print(f"crash: SQLite recovered {len(names)} crashed commits ({counts['old']} old, {counts['new']} new)")


if __name__ == "__main__":
    main()
