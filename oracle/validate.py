"""Planted faults: geopkg's validator against SQLite-made faults, and GDAL's validate_gpkg.py when given.

Each fault is planted with SQLite into a copy of tests/data/points.gpkg, a file GDAL wrote that conforms: geopkg's
`validate` must fail the copy and name the fault's requirement of OGC 12-128, and, with a validator given, GDAL's
validate_gpkg.py must fail it too, except where it does not look: it checks an R-tree's columns and triggers, not
its entries, so a missing index entry is geopkg's alone. The untouched file must pass both.

Usage: validate.py <geopkg-binary> [validate_gpkg.py]
"""

import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile

FIXTURE = "tests/data/points.gpkg"

# (name, requirement geopkg must report, SQL that plants the fault)
# Faults validate_gpkg.py does not check, so it passes them.
GDAL_BLIND = {"spatial index entry"}

FAULTS = [
    ("application id", 2, ["PRAGMA application_id = 0"]),
    ("required srs row", 11, ["DELETE FROM gpkg_spatial_ref_sys WHERE srs_id = 0"]),
    ("contents names no table", 14, [
        "INSERT INTO gpkg_contents (table_name, data_type, identifier) VALUES ('ghost', 'attributes', 'ghost')"]),
    ("contents data type", 18, ["UPDATE gpkg_contents SET data_type = 'Features' WHERE table_name = 'points'"]),
    ("geometry type name", 25, [
        "UPDATE gpkg_geometry_columns SET geometry_type_name = 'SPOT' WHERE table_name = 'points'"]),
    ("z flag", 27, ["UPDATE gpkg_geometry_columns SET z = 7 WHERE table_name = 'points'"]),
    ("extension scope", 64, ["UPDATE gpkg_extensions SET scope = 'read' WHERE table_name = 'points'"]),
    ("spatial index trigger", 77, ["DROP TRIGGER rtree_points_geom_insert"]),
    ("spatial index entry", 77, ["DELETE FROM rtree_points_geom WHERE id = (SELECT min(id) FROM rtree_points_geom)"]),
    ("foreign key", 7, [
        "PRAGMA foreign_keys = OFF",
        "UPDATE gpkg_geometry_columns SET srs_id = 9999 WHERE table_name = 'points'"]),
]


def geopkg(binary, path):
    """The requirements geopkg reports, and whether it calls the file conforming."""
    run = subprocess.run([binary, "validate", path], capture_output=True, text=True, errors="replace")
    found = {int(n) for n in re.findall(r"^Requirement (\d+)", run.stdout, re.M)}
    return found, run.returncode == 0


def gdal(validator, path):
    """Whether GDAL's validate_gpkg.py passes the file."""
    run = subprocess.run([sys.executable, "-I", validator, "-k", path], capture_output=True, text=True)
    return run.returncode == 0, run.stdout + run.stderr


def main():
    binary = sys.argv[1]
    validator = sys.argv[2] if len(sys.argv) > 2 else None
    work = tempfile.mkdtemp(prefix="geopkg-validate-")
    try:
        found, conforming = geopkg(binary, FIXTURE)
        assert conforming and not found, f"the fixture: {found}"
        if validator:
            ok, out = gdal(validator, FIXTURE)
            assert ok, f"validate_gpkg.py on the fixture: {out}"
        for name, requirement, sql in FAULTS:
            path = os.path.join(work, re.sub(r"\W", "-", name) + ".gpkg")
            shutil.copy(FIXTURE, path)
            con = sqlite3.connect(path, isolation_level=None)
            for statement in sql:
                con.execute(statement)
            con.close()
            found, conforming = geopkg(binary, path)
            assert not conforming and requirement in found, f"{name}: geopkg found {sorted(found)}"
            if validator and name not in GDAL_BLIND:
                ok, out = gdal(validator, path)
                assert not ok, f"{name}: validate_gpkg.py passes the file: {out}"
        both = f", {len(FAULTS) - len(GDAL_BLIND)} also by GDAL" if validator else ""
        print(f"validate: {len(FAULTS)} planted faults found by geopkg{both}")
    finally:
        shutil.rmtree(work)


if __name__ == "__main__":
    main()
