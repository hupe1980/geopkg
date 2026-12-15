"""geopkg's reader and writer beside GDAL's (pyogrio) on one million points.

GDAL's full read is timed twice: with its default worker threads and with one thread, like geopkg.

Writes target/bench/points.gpkg once with GDAL: a 1000 × 1000 grid of cells with one point jittered inside
each, so the box [100, 100, 140, 125] holds exactly 1000 points. Times, best of five, GDAL's `read_arrow` of the
whole layer and of the box (through its R-tree), then runs examples/bench.rs on the same file, and prints both
with the ratios.

The writer: one point appended to the file (open, insert, commit; best of five), 100 000 points appended in
one go (best of three, each on a fresh copy), and a new file with one million points and a spatial index (best
of three), by GDAL and by examples/bench_write.rs, which also times geopkg validating the file.

Usage: bench.py <bench-binary> <bench-write-binary>
"""

import json
import os
import random
import shutil
import subprocess
import sys
import time

import numpy as np
import pyogrio
import pyogrio.raw

PATH = "target/bench/points.gpkg"
BOX = (100.0, 100.0, 140.0, 125.0)


def write():
    os.makedirs(os.path.dirname(PATH), exist_ok=True)
    rng = random.Random(1)
    n = 1_000_000
    wkb = np.empty(n, dtype=object)
    names = np.empty(n, dtype=object)
    values = np.empty(n, dtype=np.float64)
    for i in range(n):
        x = i % 1000 + 0.001 + rng.random() * 0.998
        y = i // 1000 + 0.001 + rng.random() * 0.998
        wkb[i] = b"\x01\x01\x00\x00\x00" + np.array([x, y], dtype="<f8").tobytes()
        names[i] = f"p{i}"
        values[i] = rng.random()
    pyogrio.raw.write(PATH, wkb, [names, values], fields=["name", "value"], driver="GPKG", layer="points",
                      geometry_type="Point", crs="EPSG:4326")


def best(run):
    out, t = None, float("inf")
    for _ in range(5):
        start = time.perf_counter()
        out = run()
        t = min(t, (time.perf_counter() - start) * 1000)
    return t, out


def append(path, n):
    """GDAL appends n points to the layer and commits."""
    wkb = np.empty(n, dtype=object)
    for i in range(n):
        wkb[i] = b"\x01\x01\x00\x00\x00" + np.array([i % 1000 + 0.5, i // 1000 % 1000 + 0.5], dtype="<f8").tobytes()
    names = np.full(n, "new", dtype=object)
    values = np.full(n, 0.5)
    start = time.perf_counter()
    pyogrio.raw.write(path, wkb, [names, values], fields=["name", "value"], driver="GPKG", layer="points",
                      geometry_type="Point", crs="EPSG:4326", append=True)
    return (time.perf_counter() - start) * 1000


def new(path):
    """GDAL writes a new file with one million points, the grid of the geopkg writer, and its spatial index."""
    if os.path.exists(path):
        os.remove(path)
    n = 1_000_000
    wkb = np.empty(n, dtype=object)
    for i in range(n):
        wkb[i] = b"\x01\x01\x00\x00\x00" + np.array([i % 1000 + 0.5, i // 1000 + 0.5], dtype="<f8").tobytes()
    names = np.full(n, "new", dtype=object)
    values = np.full(n, 0.5)
    start = time.perf_counter()
    pyogrio.raw.write(path, wkb, [names, values], fields=["name", "value"], driver="GPKG", layer="points",
                      geometry_type="Point", crs="EPSG:4326")
    return (time.perf_counter() - start) * 1000


def writer(binary):
    copy = "target/bench/gdal-write.gpkg"
    shutil.copy(PATH, copy)
    one = min(append(copy, 1) for _ in range(5))
    bulk = float("inf")
    for _ in range(3):
        shutil.copy(PATH, copy)
        bulk = min(bulk, append(copy, 100_000))
    os.remove(copy)
    created = min(new(copy) for _ in range(3))
    os.remove(copy)
    p = subprocess.run([binary, PATH, "points"], capture_output=True, text=True, check=True)
    ours = json.loads(p.stdout)
    print(f"one insert into a million points: geopkg {ours['one_insert_ms']:.1f} ms, GDAL {one:.1f} ms "
          f"({ours['one_insert_ms'] / one:.2f}×)")
    print(f"100 000 inserts in one commit: geopkg {ours['inserts_100k_ms']:.0f} ms, GDAL {bulk:.0f} ms "
          f"({ours['inserts_100k_ms'] / bulk:.2f}×)")
    print(f"a new file of a million points with its spatial index: geopkg {ours['create_1m_ms']:.0f} ms, "
          f"GDAL {created:.0f} ms ({ours['create_1m_ms'] / created:.2f}×)")
    print(f"validating the million-point file: geopkg {ours['validate_1m_ms']:.0f} ms")


def main():
    binary = os.path.abspath(sys.argv[1])
    if not os.path.exists(PATH):
        write()
    full, table = best(lambda: pyogrio.read_arrow(PATH, layer="points")[1])
    query, hits = best(lambda: pyogrio.read_arrow(PATH, layer="points", bbox=BOX)[1])
    # GDAL decodes GeoPackage Arrow batches on worker threads; geopkg reads on the caller's thread.
    pyogrio.set_gdal_config_options({"OGR_GPKG_NUM_THREADS": "1"})
    single, _ = best(lambda: pyogrio.read_arrow(PATH, layer="points")[1])
    gdal = {"arrow_ms": full, "arrow_one_thread_ms": single, "features": table.num_rows, "bbox_arrow_ms": query,
            "bbox_features": hits.num_rows}
    p = subprocess.run([binary, PATH, "points", *map(str, BOX)], capture_output=True, text=True, check=True)
    ours = json.loads(p.stdout)
    print(f"GDAL {pyogrio.__gdal_version_string__}: {json.dumps(gdal)}")
    print(f"geopkg: {json.dumps(ours)}")
    print(f"full read into Arrow: geopkg {ours['arrow_ms']:.0f} ms; GDAL one thread {single:.0f} ms "
          f"({ours['arrow_ms'] / single:.2f}×), all threads {full:.0f} ms ({ours['arrow_ms'] / full:.2f}×)")
    print(f"bbox into Arrow ({ours['bbox_features']} features): geopkg {ours['bbox_arrow_ms']:.1f} ms, "
          f"GDAL {query:.1f} ms ({ours['bbox_arrow_ms'] / query:.2f}×)")
    assert ours["bbox_features"] == hits.num_rows == 1000, (ours["bbox_features"], hits.num_rows)
    assert ours["features"] == table.num_rows
    writer(os.path.abspath(sys.argv[2]))


if __name__ == "__main__":
    main()
