# Changelog

## 0.2.0 (2026-12-16)

Geometries without hand-written well-known binary or GeoJSON.

### Breaking

- `Geometry::point(srs_id, [x, y])` takes a position array, like the other constructors; `[x, y, z]` writes z.

### Added

- `Geometry::line_string`, `polygon`, `multi_point`, `multi_line_string` and `multi_polygon` build GeoPackage
  blobs from `[x, y]` or `[x, y, z]` positions; open polygon rings are closed.
- `Geometry::shape()`: the coordinates of any simple feature geometry as a typed view borrowed from the blob
  (`Shape`, `Coord` with z and m, and iterators over positions, rings and parts), checked once and then
  infallible.
- `Value` from `&Vec<u8>`: `("geom", (&blob).into())`.

### Changed

- GeoJSON is written from the shape view, about 20% faster, with unchanged output. A multi geometry's parts
  count as one level of nesting, as in the envelope reader, so both accept and refuse the same geometries.
- The schema is read as SQLite reads it where entries are damaged: a trigger is placed by its `CREATE TRIGGER`
  statement, and the integrity check reports an entry of unknown type.

## 0.1.0 (2026-12-15)

The first release: GeoPackage files read, edited, created and validated, and the changesets QGIS and geodiff
sync them with, in pure Rust.

### Reading

- `GeoPackage::open` and `GeoPackage::from_bytes`; the `-wal` of a running QGIS and the `-journal` of a crashed
  writer read as SQLite would.
- `layers()`, `layer(name)`; `features()`, `feature(id)` and `features_in(Envelope)` through the R-tree, in id
  order, values by column name, zero-copy.
- `to_geojson()`; `to_arrow()`, an Arrow IPC stream with GeoArrow WKB geometry.
- `sqlite::Database`: the rows of any SQLite rowid table.
- `diff(&base, &modified)`: the changeset geodiff writes for two files, byte for byte.

### Writing

- `GeoPackage::edit()`: `insert`, `update`, `delete` and `apply(&changeset)`, then `commit()`, which returns
  the edit's changeset. In place under SQLite's lock, atomic through its journal or WAL, or on bytes in memory.
- SQLite's affinity, `NOT NULL`, `UNIQUE` and `PRIMARY KEY` rules; the R-tree, indexes, feature counts,
  extents and `sqlite_sequence` kept; the spatial index written once per commit.

### Creating and validating

- `GeoPackage::create(path)` and `GeoPackage::new()`: GeoPackage 1.4 files. `create_layer(&NewLayer)`: feature
  and attribute layers with typed columns, constraints, defaults and a packed spatial index; `add_srs(&Srs)`.
- `validate()`: the OGC 12-128 requirements a file breaks, each with where and how to fix it.
- `Database::integrity_check()` and `foreign_key_check()`: what SQLite's pragmas and `rtreecheck()` find.

### Changesets

- `Changeset::parse`, `to_json()`, `to_geojson(&Schema)`, `Builder`, `invert()`, `concat()` and
  `rebase()` with per-field conflicts resolved as data, as geodiff 2.3.2 does.

### Everywhere

- `no_std` + `alloc`, WebAssembly; feature `std` (default) opens files by path and depends on `rustix` for
  the file lock on Unix.
- Malformed input is an `Error` naming its page, byte offset, table, row, change and column; nothing panics.
- The command-line example `examples/geopkg.rs`.
- Checked in CI against SQLite, GDAL and its `validate_gpkg.py`, and geodiff on seeded random corpora, and
  by fuzzing.

## 0.0.1 (2026-12-15)

Reserves the name on crates.io. No API yet.
