+++
title = "geopkg"
template = "index.html"

[extra]
lede = "Read, edit, create and validate GeoPackage files, and sync the changesets QGIS and geodiff exchange. One Rust crate, no SQLite C library, no GDAL, no unsafe code: it runs wherever Rust compiles, WebAssembly included."

[[extra.facts]]
k = "no_std"
v = "+ alloc, WebAssembly"
[[extra.facts]]
k = "unsafe"
v = "forbidden"
[[extra.facts]]
k = "1 dependency"
v = "rustix, for the file lock"
[[extra.facts]]
k = "MIT OR Apache-2.0"
v = "throughout"

[[extra.features]]
title = "Read"
text = "Layers, features in id order or in a bounding box through the R-tree, values by column name and coordinates as typed views, zero-copy. Live files QGIS has open, with their WAL, read as SQLite reads them."
link = "@/docs/reading.md"
[[extra.features]]
title = "Export"
text = "GeoJSON (RFC 7946) and Arrow IPC with GeoArrow WKB geometry, for arrow-rs, pyarrow, Polars and DuckDB."
link = "@/docs/reading.md"
[[extra.features]]
title = "Edit"
text = "Insert, update and delete in place under SQLite's lock, atomic through its journal or WAL. The spatial index, counts and extents kept; every commit returns its changeset."
link = "@/docs/writing.md"
[[extra.features]]
title = "Create"
text = "New GeoPackage 1.4 files and layers: every geometry type with z and m, typed columns, constraints, defaults and a packed spatial index. Points, lines and polygons from coordinates in one call."
link = "@/docs/creating.md"
[[extra.features]]
title = "Validate"
text = "Each OGC 12-128 requirement a file breaks, with table, row and column and how to fix it; any SQLite file checked as PRAGMA integrity_check would."
link = "@/docs/validating.md"
[[extra.features]]
title = "Sync"
text = "Diff two files, then read, write, apply, invert, concatenate and rebase changesets, byte for byte as geodiff does, conflicts as data."
link = "@/docs/changesets.md"

[[extra.proofs]]
who = "SQLite"
what = "reads a thousand generated databases (every page size, overflow, live WAL files with torn tails, hot journals), makes the same random edits, recovers commits cut off at every step, and checks every written file with integrity_check and rtreecheck."
[[extra.proofs]]
who = "GDAL"
what = "writes GeoPackages of every geometry type that geopkg must read the same, opens every file geopkg writes, and its validate_gpkg.py checks the files geopkg creates."
[[extra.proofs]]
who = "geodiff"
what = "diffs a thousand edited pairs and lists, inverts, concatenates and rebases a thousand edit sessions; geopkg must give the same bytes and the same conflicts."
[[extra.proofs]]
who = "Fuzzing"
what = "of every decoder, of edits and of validation: malformed input is an error that names its page, table, row and column, never a panic, a hang or an unbounded allocation."

[extra.bench]
machine = "Apple M4 Pro"
gdal = "3.10"
[[extra.bench.rows]]
task = "1,000 features in a bounding box, into Arrow"
geopkg = "0.2 ms"
gdal = "0.8 ms"
[[extra.bench.rows]]
task = "the whole layer into Arrow"
geopkg = "85 ms"
gdal = "77 ms on one thread, 26 ms on all"
[[extra.bench.rows]]
task = "open, insert one feature, commit"
geopkg = "0.7 to 1.1 ms"
gdal = "1.5 ms"
[[extra.bench.rows]]
task = "insert 100,000 features in one commit"
geopkg = "0.31 s"
gdal = "0.31 s"
[[extra.bench.rows]]
task = "a new file of a million points with its spatial index"
geopkg = "1.09 s"
gdal = "1.14 s"
[[extra.bench.rows]]
task = "validate that file against OGC 12-128 and integrity_check"
geopkg = "0.65 s"
gdal = "—"

[[extra.faq]]
q = "What is geopkg?"
a = "A Rust library for GeoPackage files. It reads, edits, creates and validates them, and reads and writes the changesets QGIS (with Mergin Maps) and geodiff sync with. It implements SQLite's file format itself, so it needs no SQLite C library, no GDAL and no C toolchain."
[[extra.faq]]
q = "What is a GeoPackage?"
a = "The OGC standard (OGC 12-128) for geodata in one file: a SQLite database with tables that describe layers, reference systems and extensions, geometries stored as binary blobs, and an R-tree spatial index. QGIS, GDAL, ArcGIS and most GIS tools read and write it."
[[extra.faq]]
q = "Do I need SQLite or GDAL installed?"
a = "No. geopkg is pure Rust with one dependency, rustix, which takes the file lock on Unix. SQLite, GDAL and geodiff are used only as test oracles, outside the published crate."
[[extra.faq]]
q = "How do I write and read line strings and polygons?"
a = "Geometry::line_string(srs_id, &[[x, y], ...]) and Geometry::polygon, multi_point, multi_line_string and multi_polygon build the blob a layer stores, with z when positions are [x, y, z]. Reading, geometry.shape() gives the coordinates as a typed view borrowed from the file: no well-known binary or GeoJSON to parse."
[[extra.faq]]
q = "Can I read a GeoPackage that QGIS has open?"
a = "Yes. QGIS keeps GeoPackages in WAL mode; geopkg reads the -wal file as SQLite does and sees what QGIS has committed. Editing takes SQLite's own lock, so geopkg and QGIS never write the same file at the same time."
[[extra.faq]]
q = "Does geopkg run in the browser?"
a = "The crate is no_std + alloc and builds for WebAssembly: it reads, edits, creates and validates GeoPackages held as bytes in memory."
[[extra.faq]]
q = "How fast is it?"
a = "On one million points (Apple M4 Pro, just bench), a bounding-box query returns a thousand features in 0.2 ms, four times faster than GDAL; opening, inserting one feature and committing takes 0.7 to 1.1 ms against GDAL's 1.5 ms; a hundred thousand inserts take 0.31 s, as in GDAL; a new file of a million points with its spatial index takes 1.1 s, slightly less than GDAL; and validating it takes 0.65 s."
[[extra.faq]]
q = "Are its changesets compatible with geodiff and Mergin Maps?"
a = "Yes. geopkg writes and reads SQLite's session format as geodiff 2.3.2 does, byte for byte, and its rebase follows geodiff's rules, checked on thousands of random edit sessions."
[[extra.faq]]
q = "What does geopkg not do?"
a = "SQL queries, raster tiles and gridded coverages, and coordinate transformation. It reads by table, id and bounding box."
[[extra.faq]]
q = "Is it ready for production?"
a = "Every file it writes passes SQLite's integrity_check and opens in GDAL, and every changeset is accepted by geodiff, checked in CI on thousands of generated files. The API may still change before 1.0."
+++

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use geopkg::{Envelope, GeoPackage, Geometry};

// Read the features in a box, through the R-tree.
let mut gpkg = GeoPackage::open("trees.gpkg")?;
let berlin = Envelope::new(13.0, 52.3, 13.8, 52.7);
for tree in gpkg.layer("trees")?.features_in(berlin)? {
    let tree = tree?;
    println!("{} {:?}", tree.id(), tree.get("species")?);
}

// Edit in place, atomically; get geodiff's changeset.
let mut edit = gpkg.edit()?;
let point = Geometry::point(4326, [13.40, 52.52]);
edit.insert("trees", &[("geom", (&point).into())])?;
let changeset = edit.commit()?;

// Check the file against the standard.
assert!(gpkg.validate().is_conforming());
# Ok(()) }
```
{% </rust> %}
