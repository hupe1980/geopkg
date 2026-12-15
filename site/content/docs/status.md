+++
title = "Status"
description = "What geopkg implements today, and what the first releases bring."
weight = 120
+++

geopkg is **reserved**: version 0.0.1 holds the name on crates.io and the project setup, and has no API yet.

## Planned

| Layer | In the first releases |
|---|---|
| Changesets | changesets in the format geodiff and QGIS sync with (SQLite's session format): read, write, list as GeoJSON, invert, concatenate, rebase with conflicts per field |
| Read | pages, B-trees and the `-wal` file a running QGIS keeps open; layers, features and attributes; bounding-box search over the R-tree; GeoJSON and Arrow out; the difference between two files |
| Write | insert, update and delete features behind a crash-safe journal, keeping the R-tree and `gpkg_ogr_contents` as the file's own triggers would; create layers and files |
| Validate | the requirement classes of OGC 12-128, each failure with a reason a person can act on |
| Everywhere | a `no_std` + `alloc` core for formats and changesets; WebAssembly with browser storage (OPFS) |
| Checked against | SQLite's `PRAGMA integrity_check`, GDAL's `ogrinfo` and geodiff on every written file and changeset, in a harness outside the crate; every decoder fuzzed |

The releases come in this order, each useful on its own: changesets first, then the reader, then the writer, then
creating and validating files and the WebAssembly build.

## Not in scope

SQL queries, tiles and coverages, and coordinate transformation. Version 1 does not write while another program
holds the file.
