+++
title = "Features"
description = "Everything geopkg does, how each part is checked against SQLite, GDAL and geodiff, and what is out of scope."
weight = 120
+++

## What it does

| Area | What exists | Guide |
|---|---|---|
| Open | a file read-only, or bytes in memory; the `-wal` of a running QGIS and the `-journal` of a crashed writer read as SQLite would; page sizes 512 to 65,536 | [Reading](@/docs/reading.md) |
| Read | layers with geometry column and type, reference system, extent and count; features in id order, by id, or in a bounding box through the R-tree; values by column name, zero-copy; any SQLite rowid table | [Reading](@/docs/reading.md) |
| Geometries | point, line string, polygon and their multi types from `[x, y]` or `[x, y, z]`; a typed, zero-copy view of any simple feature geometry's coordinates, z and m included | [Writing](@/docs/writing.md#geometries), [Reading](@/docs/reading.md#coordinates) |
| Export | GeoJSON (RFC 7946); Arrow IPC with GeoArrow WKB geometry | [Reading](@/docs/reading.md) |
| Edit | insert, update and delete in place or in memory, under SQLite's lock, atomic through its journal or WAL; affinity, `NOT NULL`, `UNIQUE` and `PRIMARY KEY` as SQLite applies them; the R-tree, indexes, counts, extents and `sqlite_sequence` kept | [Writing](@/docs/writing.md) |
| Create | GeoPackage 1.4 files; feature and attribute layers of every geometry type with z and m, typed columns, constraints, defaults, a packed spatial index | [Creating](@/docs/creating.md) |
| Validate | the OGC 12-128 requirements a file can break, each with where and how to fix it; any SQLite file as `integrity_check`, `foreign_key_check` and `rtreecheck` would | [Validating](@/docs/validating.md) |
| Changesets | diff two files; read, write, apply, invert, concatenate and rebase changesets and patchsets, byte for byte as geodiff | [Changesets](@/docs/changesets.md) |
| Runs on | `no_std` + `alloc` and WebAssembly; files by path with the `std` feature; editing files on Unix | |

## How it is checked

| Oracle | Checks |
|---|---|
| SQLite | reading a thousand generated databases with live WAL files and hot journals; the same random edits in rollback and WAL mode; `integrity_check` and `rtreecheck` on every written file; recovery of a commit cut off at every step; its `integrity_check` against geopkg's on thousands of damaged files |
| GDAL | reading GeoPackages of every geometry type, coordinates, boxes and Arrow; geometries geopkg builds read back; counts and extents after edits; created layers read back; `validate_gpkg.py` on created files and on planted faults |
| geodiff 2.3.2 | diffs of a thousand edited pairs; list, invert, concatenate and rebase on a thousand edit sessions; every commit's changeset |
| Fuzzing | every decoder, edits and validation; every geometry's coordinates against a second reader |

Every file geopkg writes passes SQLite's `PRAGMA integrity_check` and opens in GDAL; every changeset it
writes is accepted by geodiff.

## Not in scope

SQL queries, raster tiles and gridded coverages, and coordinate transformation. geopkg does not write while
another program has the file open.
