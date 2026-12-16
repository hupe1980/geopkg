# geopkg

**GeoPackage in pure Rust: read, write, validate, and sync changesets that geodiff and QGIS understand, without SQLite's C code.**

[![crates.io](https://img.shields.io/crates/v/geopkg)](https://crates.io/crates/geopkg)
[![docs.rs](https://img.shields.io/docsrs/geopkg)](https://docs.rs/geopkg)
[![CI](https://github.com/hupe1980/geopkg/actions/workflows/ci.yml/badge.svg)](https://github.com/hupe1980/geopkg/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)
[![unsafe](https://img.shields.io/badge/unsafe-forbidden-success)](https://github.com/hupe1980/geopkg/blob/main/src/lib.rs)

**[Documentation](https://hupe1980.github.io/geopkg/) · [API reference](https://docs.rs/geopkg)**

A [GeoPackage](https://www.geopackage.org/) is the OGC standard for geodata in one file: a SQLite database
that QGIS, GDAL, ArcGIS and most GIS tools read and write. geopkg reads and writes SQLite's file format itself,
so it needs no SQLite C library, no GDAL and no C toolchain, and builds for WebAssembly
([how it works](https://hupe1980.github.io/geopkg/docs/how-it-works/)).

```sh
cargo add geopkg
```

Open a GeoPackage and read the features in a box:

```rust
# fn main() -> Result<(), geopkg::Error> {
let gpkg = geopkg::GeoPackage::open("tests/data/points.gpkg")?;
for feature in gpkg.layer("points")?.features_in(geopkg::Envelope::new(13.0, 52.0, 14.0, 53.0))? {
    let feature = feature?;
    println!("{} {:?}", feature.id(), feature.get("name")?);
}
# Ok(()) }
```

```text
13 Text("place 12")
152 Text("place 151")
...
```

GeoJSON and Arrow are one call away: `features.to_geojson()`, `features.to_arrow(65_536)`.

Edit it in place, and get back the changeset geodiff would write for the edit:

```rust
# fn main() -> Result<(), geopkg::Error> {
# let path = std::env::temp_dir().join(format!("geopkg-readme-{}.gpkg", std::process::id()));
# std::fs::copy("tests/data/points.gpkg", &path).unwrap();
let mut gpkg = geopkg::GeoPackage::open(&path)?;
let mut edit = gpkg.edit()?; // locked as SQLite locks it
let point = geopkg::Geometry::point(4326, [13.40, 52.52]);
edit.insert("points", &[("geom", (&point).into()), ("name", "Linde".into())])?;
edit.update("points", 5, &[("name", "renamed".into())])?;
let changeset = edit.commit()?; // atomic, the spatial index and counts kept
# assert!(!changeset.is_empty());
# std::fs::remove_file(&path).unwrap();
# Ok(()) }
```

Create a GeoPackage with a layer, and check it against the standard:

```rust
# fn main() -> Result<(), geopkg::Error> {
# let path = std::env::temp_dir().join(format!("geopkg-readme-new-{}.gpkg", std::process::id()));
use geopkg::{DataType, GeoPackage, Geometry, GeometryType, NewLayer};
let mut gpkg = GeoPackage::create(&path)?; // GeoPackage 1.4, complete or not there at all
let mut edit = gpkg.edit()?;
edit.create_layer(&NewLayer::features("trees", GeometryType::Point, 4326).column("species", DataType::Text))?;
let tree = Geometry::point(4326, [13.40, 52.52]);
edit.insert("trees", &[("geom", (&tree).into())])?;
edit.commit()?;
println!("{}", gpkg.validate()); // conforms to GeoPackage 1.4.0
# assert!(gpkg.validate().is_conforming());
# std::fs::remove_file(&path).unwrap();
# Ok(()) }
```

## What it does

| Need | Use |
|---|---|
| open a file, or bytes in memory | `GeoPackage::open(path)`, `GeoPackage::from_bytes(bytes)`; a running QGIS's `-wal` and a crashed writer's `-journal` read as SQLite would |
| layers | `layers()`, `layer(name)`: geometry column and type, reference system, extent, feature count |
| features | `features()` in id order, `feature(id)`, `features_in(bbox)` through the R-tree; values by column name, zero-copy |
| geometries | `Geometry::point`, `line_string`, `polygon` and the multi types from `[x, y]` or `[x, y, z]`; `geometry.shape()`: the coordinates as a typed view, zero-copy |
| GeoJSON, Arrow | `to_geojson()`; `to_arrow(rows)`, an Arrow IPC stream with GeoArrow WKB for arrow-rs, pyarrow, Polars and DuckDB |
| edit | `gpkg.edit()`, then `insert`, `update`, `delete` or `apply(&changeset)`, and `commit()`: in place under SQLite's lock, atomic, the R-tree, indexes, counts and extents kept; returns the changeset |
| create | `GeoPackage::create(path)` or `GeoPackage::new()`, then `create_layer(&NewLayer)`: any geometry type with z and m, typed columns, constraints, a spatial index |
| validate | `validate()`: each OGC 12-128 requirement the file breaks, where, and how to fix it; `database().integrity_check()` as SQLite's pragma |
| diff and sync | `diff(&base, &modified)`; `Changeset::parse`, `to_json()`, `Builder`, `invert()`, `concat()`, `rebase()` with conflicts as data, byte for byte as geodiff |
| any SQLite table | `sqlite::Database`: rows with SQLite's rules for types, defaults and rowids |

Every malformation is an error that names its page, byte offset, table, row and column; nothing on the input
panics, loops or allocates without bound. The crate is `no_std` + `alloc` and builds for WebAssembly; its one
dependency, `rustix`, takes the file lock on Unix.

On one million points (Apple M4 Pro, GDAL 3.10, `just bench`):

| | geopkg | GDAL |
|---|---|---|
| 1,000 features in a bounding box, into Arrow | 0.2 ms | 0.8 ms |
| the whole layer into Arrow | 85 ms | 77 ms on one thread, 26 ms on all |
| open, insert one feature, commit | 0.7 to 1.1 ms | 1.5 ms |
| insert 100,000 features in one commit | 0.31 s | 0.31 s |
| a new file of a million points with its spatial index | 1.09 s | 1.14 s |
| validate that file | 0.65 s | — |

## Checked against

A harness outside the crate runs seeded random corpora through the reference tools in every CI run:

- **SQLite** reads a thousand generated databases (every page size, live WAL files, hot journals), makes the
  same random edits, recovers commits cut off at every step, and checks every written file with
  `integrity_check` and `rtreecheck`; its `integrity_check` and geopkg's agree on thousands of damaged files.
- **GDAL** writes GeoPackages of every geometry type that geopkg must read the same, down to the Arrow values,
  opens every file geopkg writes, and its `validate_gpkg.py` checks the files geopkg creates.
- **geodiff** 2.3.2 diffs a thousand edited pairs and lists, inverts, concatenates and rebases a thousand
  edit sessions; geopkg must give the same bytes and the same conflicts.
- **Fuzzing** covers every decoder, edits and validation.

## Scope

Not included: SQL queries, raster tiles and gridded coverages, coordinate transformation.

Pure Rust, no C toolchain, MIT OR Apache-2.0 throughout.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
