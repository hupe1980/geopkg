+++
title = "Writing"
description = "Insert, update and delete features in place, apply changesets, and get back the changeset of every commit, with the spatial index, counts and extents kept and a crash leaving the old file or the new one."
weight = 7
+++

geopkg writes a GeoPackage in place, page by page, the way SQLite would: the file stays a SQLite database
that GDAL, QGIS and SQLite itself open, and every commit returns the changeset geodiff would compute for it.

```toml
[dependencies]
geopkg = "0.2"
```

## Edit a file

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use geopkg::{GeoPackage, Geometry};

let mut gpkg = GeoPackage::open("trees.gpkg")?;
let mut edit = gpkg.edit()?;

let point = Geometry::point(4326, [13.40, 52.52]);
let id = edit.insert("trees", &[("geom", (&point).into()), ("species", "Linde".into())])?;
edit.update("trees", 17, &[("height", 12.5.into())])?;
edit.delete("trees", 23)?;

let changeset = edit.commit()?; // written atomically; the bytes geodiff would write for these changes
# Ok(()) }
```
{% </rust> %}

Editing a file needs a Unix system (Linux, macOS, the BSDs), where geopkg takes the lock SQLite sees; elsewhere
`edit()` on a file is `ErrorKind::Unsupported`, and editing bytes in memory works everywhere.

`edit()` takes the lock SQLite takes before it writes: while an edit is open, SQLite, GDAL and QGIS can
neither read nor write the file, and if one of them has it open, `edit()` fails with `ErrorKind::Busy` and
nothing is written. A second edit of the same file in the same program is refused the same way.

Dropping an edit without `commit()` changes nothing. An edit reads its own changes: it derefs to the
`GeoPackage` as edited, so `edit.layer("trees")?.features_in(bbox)` already finds the new tree.

Without a file system, in WebAssembly or with `default-features = false`, edit bytes in memory and take them
back:

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# use geopkg::GeoPackage;
# let bytes: Vec<u8> = Vec::new();
let mut gpkg = GeoPackage::from_bytes(bytes)?;
let mut edit = gpkg.edit()?;
// ...
edit.commit()?;
let bytes = gpkg.to_bytes()?;
# Ok(()) }
```
{% </rust> %}

## Values

Values are given by column name; columns left out take their default, or `NULL`. Each value is stored as
SQLite stores it under the column's affinity: the text `"42"` in an `INTEGER` column becomes the integer 42,
`2.0` in an `INTEGER` column the integer 2, a number in a `TEXT` column its text. `insert` returns the new
feature's id: one more than the largest, or past the table's `sqlite_sequence` value with `AUTOINCREMENT`.

`NOT NULL`, `UNIQUE` and `PRIMARY KEY` are checked before anything is written. A broken constraint is an
error that names the table, row and column, and the edit goes on as if the call had not been made.

## Geometries

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let mut gpkg = geopkg::GeoPackage::new()?;
# let mut edit = gpkg.edit()?;
use geopkg::Geometry;

let road = Geometry::line_string(4326, &[[13.40, 52.52], [13.41, 52.53]])?;
let park = Geometry::polygon(4326, &[[[13.0, 52.0], [13.1, 52.0], [13.1, 52.1]]])?; // closed for you
let track = Geometry::line_string(4326, &[[13.40, 52.52, 34.0], [13.41, 52.53, 35.5]])?; // with z
edit.insert("roads", &[("geom", (&road).into())])?;
# Ok(()) }
```
{% </rust> %}

`point`, `line_string`, `polygon`, `multi_point`, `multi_line_string` and `multi_polygon` take `[x, y]` or
`[x, y, z]` positions and return the blob a layer stores: the GeoPackage header with the envelope, then
well-known binary. No positions make the empty geometry. A ring whose last position differs from its first is
closed. For curves, collections or m values, `Geometry::encode(srs_id, &wkb)` wraps your own well-known binary.
A geometry that does not fit its layer's type, dimensions or reference system is `ErrorKind::GeometryMismatch`.

## What a commit keeps

Everything the file's own triggers and GDAL would keep, so the file reads the same in every tool:

| Structure | Kept |
|---|---|
| R-tree spatial index | one entry per feature with a non-empty geometry, its box the geometry's envelope, as the `rtree_<table>_<column>_*` triggers do |
| `gpkg_ogr_contents` | the feature count, as GDAL's count triggers do |
| `gpkg_contents` | the layer's extent widened to the new geometries, and `last_change` |
| indexes | every index of the table, including `UNIQUE` and `COLLATE NOCASE` ones |
| `sqlite_sequence` | raised past every id an `AUTOINCREMENT` table hands out |

Freed pages go to the freelist and are reused; deleted values are zeroed, not left behind in the file.

## Apply a changeset

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let mut gpkg = geopkg::GeoPackage::open("trees.gpkg")?;
# let changeset: Vec<u8> = Vec::new();
let mut edit = gpkg.edit()?;
edit.apply(&changeset)?;
edit.commit()?;
# Ok(()) }
```
{% </rust> %}

`apply` carries out a changeset from geodiff, QGIS with Mergin Maps, or geopkg itself, all or nothing: an
insert whose key exists, an update or delete whose old values differ from the row's, or a table that does not
match is a conflict, and if there is any, none of the changeset is applied. Every conflict is named:

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let mut gpkg = geopkg::GeoPackage::open("trees.gpkg")?;
# let mut edit = gpkg.edit()?;
# let changeset: Vec<u8> = Vec::new();
if let Err(err) = edit.apply(&changeset) {
    for conflict in err.conflicts() {
        println!("{conflict}"); // (table "trees", row 17, change 3, column 2): a value of the row to update differs
    }
}
# Ok(()) }
```
{% </rust> %}

To merge concurrent edits, [rebase](@/docs/changesets.md) one changeset onto the other first.

## Crashes

A commit is atomic, as SQLite makes it. In a file in rollback mode, the original pages go to a `-journal`
first, which is synced before the file is touched; deleting the journal is the moment of commit. In WAL mode,
the pages go to the `-wal` log first, and syncing it is the moment of commit. After a crash at any point, the
next `edit()`, or SQLite opening the file, finds the old file or the new one, never a mix. geopkg also
recovers what a crashed SQLite writer left.

geopkg syncs as SQLite does by default, with `fsync`. On macOS that does not flush the drive's own cache:
like SQLite with `PRAGMA fullfsync` off, a power cut can then lose the last commit or the order of its writes.

## What is refused

geopkg writes a table only when it can do everything SQLite would. A table with a trigger it does not know, a
`CHECK` constraint, an `ON CONFLICT` clause, a generated column, a partial index, an index on an expression or
an application-defined collation, a view or a `WITHOUT ROWID` table is `ErrorKind::NotWritable`, with the
reason and the trigger or index it is about. Other tables in the same file stay writable. So is a file with
auto-vacuum, reserved bytes per page (encryption, checksums) or a format newer than SQLite's.

## Speed

On one million points, on an Apple M4 Pro with GDAL 3.10 beside it (`just bench` in the repository):

| | geopkg | GDAL |
|---|---|---|
| open, insert one feature, commit | 0.7 to 1.1 ms | 1.5 ms |
| insert 100,000 features in one commit | 0.31 s | 0.31 s |

An edit collects the changes to the spatial index and writes each changed node once, at commit; a
bounding-box query in the middle of an edit already finds what the edit wrote.
