# geopkg

**GeoPackage in pure Rust: read, write, validate, and sync changesets that geodiff and QGIS understand, without SQLite's C code.**

[![CI](https://github.com/hupe1980/geopkg/actions/workflows/ci.yml/badge.svg)](https://github.com/hupe1980/geopkg/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)
[![unsafe](https://img.shields.io/badge/unsafe-forbidden-success)](https://github.com/hupe1980/geopkg/blob/main/src/lib.rs)

**[Documentation](https://hupe1980.github.io/geopkg/) · [API reference](https://docs.rs/geopkg)**

> 🚧 **Reserved.** Version 0.0.1 holds the name and the project setup; it has no API yet.

## What it will do

A GeoPackage needs SQLite's file format, not its SQL engine. geopkg reads and writes that format directly:
tables, features by id, and bounding-box search over the R-tree.

| Layer | In the first releases |
|---|---|
| Changesets | changesets in the format geodiff and QGIS sync with (SQLite's session format): read, write, list as GeoJSON, invert, concatenate, rebase with conflicts per field |
| Read | pages, B-trees and the `-wal` file a running QGIS keeps open; layers, features and attributes; bounding-box search over the R-tree; GeoJSON and Arrow out; the difference between two files |
| Write | insert, update and delete features behind a crash-safe journal, keeping the R-tree and `gpkg_ogr_contents` as the file's own triggers would; create layers and files |
| Validate | the requirement classes of OGC 12-128, each failure with a reason a person can act on |
| Everywhere | a `no_std` + `alloc` core for formats and changesets; WebAssembly with browser storage (OPFS) |
| Checked against | SQLite's `PRAGMA integrity_check`, GDAL's `ogrinfo` and geodiff on every written file and changeset, in a harness outside the crate; every decoder fuzzed |

Not included: SQL queries, tiles and coverages, coordinate transformation. Version 1 takes an exclusive lock and
does not write while another program holds the file.

Pure Rust, no C toolchain, MIT OR Apache-2.0 throughout.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
