+++
title = "Reading"
description = "Open a GeoPackage, list its layers, read features in id order or in a bounding box, and export them as GeoJSON or Arrow."
weight = 5
+++

geopkg reads a GeoPackage the way SQLite would, from its own pure-Rust reader: no C, no SQLite library, and
nothing is ever written to the file or beside it.

```toml
[dependencies]
geopkg = "0.2"
```

## Open a file

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let gpkg = geopkg::GeoPackage::open("roads.gpkg")?;
# Ok(()) }
```
{% </rust> %}

`open` reads the header and the schema, and nothing more; pages are read when rows are. It opens the file
read-only and never creates the `-shm` file or takes a lock, so it is safe on a file another program has open.

Without a file system, in WebAssembly or with `default-features = false`, give it the bytes:

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let bytes: Vec<u8> = Vec::new();
let gpkg = geopkg::GeoPackage::from_bytes(bytes)?; // Vec<u8>, Box<[u8]> or Arc<[u8]>: never copied
# Ok(()) }
```
{% </rust> %}

## Layers

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let gpkg = geopkg::GeoPackage::open("roads.gpkg")?;
for layer in gpkg.layers() {
    let layer = layer?;
    println!(
        "{} {:?} {:?} {:?} {} features",
        layer.name(),
        layer.geometry_type(),       // Some("POINT"), None for an attribute table
        layer.srs().map(|s| s.organization_id), // Some(4326)
        layer.extent(),
        layer.count()?,              // counted from the B-tree, no row decoded
    );
}
let roads = gpkg.layer("roads")?; // ASCII case-insensitive, as SQLite names are
# Ok(()) }
```
{% </rust> %}

A layer whose `gpkg_contents` entry is broken (its table missing, no geometry column) is an error in the list
and does not hide the others.

## Features

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let gpkg = geopkg::GeoPackage::open("roads.gpkg")?;
# let roads = gpkg.layer("roads")?;
for feature in roads.features()? {
    let feature = feature?;
    let id = feature.id();
    let name = feature.get("name")?;          // Value::Text, Integer, Real, Blob or Null
    let geometry = feature.geometry()?;       // Option<Geometry>, borrowed from the page
    let envelope = feature.envelope()?;       // from the header, else computed from the coordinates
    for (column, value) in feature.properties() {
        // every column but the id and the geometry
    }
}
let one = roads.feature(42)?; // Option<Feature>, found through the B-tree
# Ok(()) }
```
{% </rust> %}

Features come in id order. Values are decoded when asked for and borrow from the page they lie on; a value is
what SQLite returns: the rowid for the `fid` column, the declared default for a column added after the row was
written, a float for a whole number in a REAL column.

## Coordinates

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let gpkg = geopkg::GeoPackage::open("roads.gpkg")?;
# let feature = gpkg.layer("roads")?.feature(1)?.unwrap();
use geopkg::Shape;

if let Some(geometry) = feature.geometry()? {
    match geometry.shape()? {
        Shape::Point(Some(p)) => println!("{} {}", p.x, p.y),
        Shape::LineString(line) => {
            for c in line {
                println!("{} {} {:?}", c.x, c.y, c.z); // z and m are Some where the geometry has them
            }
        }
        Shape::Polygon(rings) => println!("{} rings, the exterior first", rings.len()),
        _ => {} // the empty point, multi geometries, collections
    }
}
# Ok(()) }
```
{% </rust> %}

`shape()` checks the whole geometry once and returns a typed view borrowed from the page: positions, rings, and
the parts of multi geometries and collections, each with its own byte order and dimensions. Walking it cannot
fail and allocates nothing: summing the coordinates of 100,000 line strings takes 14 ms, against 1.2 s through
GeoJSON text and a JSON parser (Apple M4 Pro, `cargo run --release --example bench_shape`). A curve of the
non-linear extension is `ErrorKind::UnsupportedGeometryType`; `geometry.kind()` and `geometry.bounds()` still
answer for it.

## A bounding box

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let gpkg = geopkg::GeoPackage::open("roads.gpkg")?;
# let roads = gpkg.layer("roads")?;
use geopkg::Envelope;

let berlin = roads.features_in(Envelope::new(13.0, 52.3, 13.8, 52.7))?; // min x, min y, max x, max y
for feature in berlin {
    println!("{}", feature?.id());
}
# Ok(()) }
```
{% </rust> %}

The R-tree finds the candidates; each candidate's own envelope decides. The result is exact at the envelope
level: a feature is returned when its envelope meets the box, edges included, and never because the index
stores rounded boxes. Results come in id order. Without a spatial index the same call scans the layer.

## GeoJSON

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let gpkg = geopkg::GeoPackage::open("roads.gpkg")?;
# let roads = gpkg.layer("roads")?;
# let bbox = geopkg::Envelope::new(13.0, 52.3, 13.8, 52.7);
let collection: String = roads.features_in(bbox)?.to_geojson()?;
# Ok(()) }
```
{% </rust> %}

A `FeatureCollection` (RFC 7946) with the feature id as `id`, the attributes as `properties` and the geometry
decoded, Z kept. Text is a JSON string whatever its bytes; a blob is base64. A geometry geopkg cannot write
(malformed, or a curve GeoJSON has no type for) becomes `null` and the reason goes in `geometry_error`, so one
bad row does not stop the export. For a single feature, `feature.write_geojson(&mut out)` appends it to a
string.

## Arrow

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let gpkg = geopkg::GeoPackage::open("roads.gpkg")?;
# let roads = gpkg.layer("roads")?;
let stream: Vec<u8> = roads.features()?.to_arrow(65_536).to_bytes()?;
# Ok(()) }
```
{% </rust> %}

An Arrow IPC stream of record batches of at most 65 536 rows. Columns are typed from the declared GeoPackage
types (`INTEGER` as Int64, `REAL` as Float64, `TEXT` as Utf8, `BOOLEAN` as Bool, `BLOB` as Binary), and the
geometry is a Binary column of WKB marked `geoarrow.wkb` with its CRS. Iterate the stream instead of
`to_bytes` to write each message as it is made. Any Arrow reader opens it:

```python
import pyarrow as pa
table = pa.ipc.open_stream(stream).read_all()
```

{% <rust> %}
```rust,ignore
let reader = arrow_ipc::reader::StreamReader::try_new(&stream[..], None)?;
```
{% </rust> %}

geopkg itself depends on no Arrow crate, so any version of arrow-rs reads it, and so do Polars and DuckDB.

## A file in use

QGIS keeps a GeoPackage in WAL mode while it is open: recent edits live in the `-wal` file beside it. `open`
reads that file too and sees what QGIS has committed, as SQLite does: frames after the last commit are left
out, and a log whose checksums break is read up to the break. A `-journal` left by a writer that crashed holds
the pages as they were; geopkg reads those instead of the half-written ones, which is what SQLite's rollback
would restore.

If the other program checkpoints and restarts the log while you read, the next read fails with
`ErrorKind::Changed` rather than mixing two versions. Open the file again to read the new state.

## Any SQLite table

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let gpkg = geopkg::GeoPackage::open("roads.gpkg")?;
let db = gpkg.database(); // or geopkg::sqlite::Database::open("any.sqlite")?
for table in db.tables() {
    for row in db.rows(table)? {
        let row = row?;
        println!("{} {:?}", row.rowid(), row.get(0)?);
    }
}
# Ok(()) }
```
{% </rust> %}

Tables, views and virtual tables are all listed; `table.unreadable()` says why rows cannot be read from a
view, a virtual table, a `WITHOUT ROWID` table or one with generated columns.

## The difference between two files

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let base = geopkg::sqlite::Database::open("before.gpkg")?;
let modified = geopkg::sqlite::Database::open("after.gpkg")?;
let changeset: Vec<u8> = geopkg::diff(&base, &modified)?;
# Ok(()) }
```
{% </rust> %}

The bytes geodiff's `create_changeset` writes for the same pair, in the same order, ready for the
[changeset functions](@/docs/changesets.md): inserts, deletes and updates per table, `gpkg_*` and `rtree_*`
tables left out, rows matched on the primary key with SQL's equality. Two files with different tables, or a
table with different columns, are an error, as in geodiff.

## Errors

A damaged file is an `Error` that says where and why, never a panic, a hang or an unbounded allocation:

```text
page 33 (table "points"): invalid B-tree page: a rowid is cut off
```

`error.kind()`, `error.page()`, `error.table()`, `error.row()` and `error.column()` give the parts. Every page
number, pointer and length is checked before use, a tree that loops or nests deeper than 64 levels stops, and
a schema statement nested a hundred thousand deep is read without recursion.

## Limits

Files whose text is UTF-16 (allowed by the GeoPackage standard, rare in practice) are refused with
`UnsupportedEncoding`. Rows of `WITHOUT ROWID` tables, views and generated columns are not read; GeoPackage
feature and attribute tables are none of these. There is no SQL: reading is by table, id and bounding box.

## Speed

On one million points (Apple M4 Pro, GDAL 3.10, `just bench` in the repository), the thousand in a box
come back in 0.2 ms, four times faster than GDAL's own reader through its R-tree. The whole layer reads into
Arrow in about 85 ms, near the time GDAL takes on one thread; GDAL decodes on worker threads by default and is then
about three times faster. geopkg reads on the caller's thread, so a program that reads several layers or files
can read them in parallel itself.
