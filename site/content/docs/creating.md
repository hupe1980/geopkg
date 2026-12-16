+++
title = "Creating"
description = "Create GeoPackages and layers: feature and attribute tables with typed columns, constraints and a spatial index, in files GDAL, QGIS and SQLite open."
weight = 8
+++

geopkg creates GeoPackage 1.4 files: the required tables and reference systems, then layers in an edit. A
created file passes SQLite's `integrity_check`, opens in GDAL and QGIS, and conforms to OGC 12-128.

## A new file

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use geopkg::{DataType, GeoPackage, Geometry, GeometryType, NewLayer};

let mut gpkg = GeoPackage::create("trees.gpkg")?;
let mut edit = gpkg.edit()?;
edit.create_layer(
    &NewLayer::features("trees", GeometryType::Point, 4326)
        .column("species", DataType::Text).not_null()
        .column("height", DataType::Double).default(0.0.into())
        .column("tag", DataType::Integer).unique()
        .description("street trees"),
)?;
let tree = Geometry::point(4326, [13.40, 52.52]);
edit.insert("trees", &[("geom", (&tree).into()), ("species", "Linde".into())])?;
edit.commit()?;
# Ok(()) }
```
{% </rust> %}

`create` refuses a path that exists (`ErrorKind::Io` with `AlreadyExists`) and writes the file beside it
first, so the file appears complete or not at all. `GeoPackage::new()` makes the same file in memory, for
WebAssembly or tests; `to_bytes()` returns it.

A new file holds the reference systems the standard requires: 4326 (WGS 84), -1 and 0 for undefined
coordinates. Add others before the layers that use them:

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let mut gpkg = geopkg::GeoPackage::new()?;
# let mut edit = gpkg.edit()?;
# let wkt = "";
edit.add_srs(&geopkg::Srs::new(25832, "ETRS89 / UTM zone 32N", "EPSG", 25832, wkt))?;
# Ok(()) }
```
{% </rust> %}

## Layers

`NewLayer::features(name, geometry_type, srs_id)` makes a feature table: an `fid` key, a geometry column
(`geom`, or `geometry_column(name)`), and a spatial index unless `spatial_index(false)`. `z(Dimension)` and
`m(Dimension)` say whether coordinates carry them (`Prohibited`, `Mandatory` or `Optional`). Every
`GeometryType` can be the layer's, the curves of Annex G included. [Writing](@/docs/writing.md#geometries)
shows how to make the geometries. `NewLayer::attributes(name)` makes a table
without geometry.

Columns take the types of the standard's Table 1, `DataType::ALL`: `BOOLEAN`, `TINYINT`, `SMALLINT`,
`MEDIUMINT`, `INTEGER`, `FLOAT`, `DOUBLE`, `TEXT`, `BLOB`, `DATE` and `DATETIME` (`DataType::from_name` reads
them, any case). `not_null()`, `unique()` and `default(value)` apply to the column before them.

The layer is created in the edit, with its rows; `commit()` writes all of it at once. Its table is new, so
geodiff has nothing to diff it against: the changeset `commit()` returns leaves it out, and holds the edit's
changes to tables that existed before.

## Refusals

A layer geopkg cannot create is an error before anything is written, and the edit goes on:

| Error | When |
|---|---|
| `InvalidLayer` | the name is empty, taken by a table, view, index or trigger, or starts with `sqlite_`, `gpkg_` or `rtree_`; two columns share a name; a column takes `fid` or the geometry column's name; `not_null`, `unique` or `default` comes before any column |
| `NoSuchSrs` | the srs id is not in `gpkg_spatial_ref_sys` |
| `GeometryMismatch` | a geometry written to any layer does not fit it: neither the layer's type nor a subtype of it, z or m where the layer prohibits them or missing where it requires them, another srs id |

An `InvalidLayer` error's `object()` names what it is about.

## Speed

A new file with a layer of one million points and its spatial index is written in 1.1 s on an Apple M4 Pro,
slightly less than GDAL 3.10 takes for the same file (`just bench` in the repository). The index is packed at commit:
features sorted along a Hilbert curve, every node full, so it is smaller and faster to search than one grown
by single inserts.

## Checked against

Random layers of every column and geometry type are created by the example command `geopkg create` and then
checked by SQLite (`integrity_check`, `foreign_key_check` and `rtreecheck`), by GDAL (layers, counts, types,
fields and values) and by GDAL's `validate_gpkg.py`. SQLite then writes to them and must find their
constraints in force and their spatial index kept by their triggers (`just oracle`).
