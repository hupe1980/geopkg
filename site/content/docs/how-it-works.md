+++
title = "How it works"
description = "What a GeoPackage is, how geopkg reads and writes SQLite's file format without SQLite, and how the spatial index, commits, locks and changesets work."
weight = 4
+++

A GeoPackage is a SQLite database with a standard layout. geopkg reads and writes that database itself,
from the published file format, instead of calling SQLite. This page explains the parts the guides rely on.

## A GeoPackage

The OGC GeoPackage standard ([OGC 12-128](https://www.geopackage.org/spec/)) defines one file holding vector
features, attributes and raster tiles. Inside, a few tables describe the rest:

| Table | Holds |
|---|---|
| `gpkg_spatial_ref_sys` | the coordinate reference systems, by `srs_id` (§1.1.2) |
| `gpkg_contents` | one row per layer: its table, kind (`features`, `attributes`, `tiles`), extent and last change (§1.1.3) |
| `gpkg_geometry_columns` | for each feature table, its geometry column, geometry type, reference system, z and m (§2.1.5) |
| `gpkg_extensions` | the extensions a table uses, such as the R-tree spatial index (§2.3) |

A feature table is an ordinary table: an integer primary key (the feature id), a geometry column, and any
other columns. Each geometry is a blob: a small header with the reference system and, usually, the envelope,
followed by the geometry as well-known binary (§2.1.3). geopkg reads the envelope from the header when it is
there, and computes it from the coordinates when it is not. `Geometry::shape` reads the well-known binary in
place, and the constructors write header and body in one pass.

geopkg writes GeoPackage 1.4 and reads 1.0 to 1.4. [Validating](@/docs/validating.md) lists the requirements
it checks.

## SQLite's file format, without SQLite

A SQLite database is a sequence of fixed-size pages, 512 to 65,536 bytes
([fileformat2.html](https://www.sqlite.org/fileformat2.html)). Page 1 starts with a 100-byte header. Every
table and index is a B-tree of pages: interior pages point to children, leaf pages hold the rows. A row too
large for its page continues on overflow pages. `sqlite_schema` is the table of tables: it holds the
`CREATE` statement of each table, index, trigger and view.

geopkg reads the schema statements with SQLite's grammar, finds each table's B-tree from its root page, and
decodes rows as SQLite does: the declared type decides a column's affinity (a number in a `TEXT` column is
stored as text, and the text `"42"` in an `INTEGER` column as the integer 42), a column added later takes its
declared default, and an `INTEGER PRIMARY KEY` is the rowid itself. Every page number, pointer and length is
checked before it is used, so a damaged file is an error and never a crash.

There is no SQL engine. Reading is by table, by id and by bounding box, which is what a GeoPackage needs.
Without the engine and its C code, the crate is small, `no_std`, and builds for WebAssembly.

## The spatial index

A feature table usually has an R-tree beside it, `rtree_<table>_<geometry column>`
([rtree.html](https://www.sqlite.org/rtree.html), OGC 12-128 Annex F.3). The R-tree stores each feature's box
as 32-bit floats rounded outward, in nodes of a fixed size, grouped so that nearby boxes share a node. A
bounding-box query visits only the nodes whose boxes meet it.

When geopkg searches, the R-tree gives the candidates and each candidate's own envelope decides, so a result
never depends on the index's rounding. When it writes, it keeps the R-tree as the file's triggers would: one
entry per feature with a non-empty geometry. An edit collects the changes to the index and writes each
changed node once at commit; reads through the open edit see them already. A layer created in an edit gets a
packed tree: features sorted along a Hilbert curve, every node full, built bottom-up.

## Commits, crashes and locks

geopkg commits the way SQLite does ([atomiccommit.html](https://www.sqlite.org/atomiccommit.html),
[wal.html](https://www.sqlite.org/wal.html)):

- **Rollback mode**: the original pages go to a `-journal` file, which is synced; then the database is
  written and synced; deleting the journal is the moment of commit. After a crash, the journal holds the
  pages to restore.
- **WAL mode**, which QGIS uses: changed pages are appended to the `-wal` log with a commit marker and synced;
  that is the moment of commit. Readers combine the database with the log up to its last commit.

Either way, a crash at any point leaves the old file or the new one. geopkg recovers what a crashed writer
left, its own or SQLite's, before it edits.

To read, geopkg opens the file read-only and takes no lock, so reading a file another program has open is
safe; if that program restarts its log mid-read, the read fails with `ErrorKind::Changed` rather than mixing
versions. To write, geopkg takes the lock SQLite takes ([lockingv3.html](https://www.sqlite.org/lockingv3.html)),
so SQLite, GDAL and QGIS cannot touch the file during an edit, and `edit()` returns `ErrorKind::Busy` while
one of them has it open.

## Changesets

A changeset lists row changes between two versions of a database: inserts with their values, deletes with
their old values, updates with the old and new value of each changed column. Its bytes are the format of
SQLite's session extension ([sessionintro.html](https://www.sqlite.org/sessionintro.html)), which geodiff
uses, and through geodiff QGIS with Mergin Maps. A patchset is the smaller form without old values.

geopkg makes a changeset by diffing two files table by table, or by returning one from every commit; both are
byte for byte what geodiff writes. Applying one checks each change against the row it finds, and applies all
of it or none. To merge two people's edits made from the same file, one changeset is rebased onto the other:
changes to different fields both survive, and changes to the same field are conflicts to resolve.
[Changesets](@/docs/changesets.md) shows how.

## How it is tested

Every format rule cites its public document, and the reference tools are the test oracles. A harness outside
the crate runs seeded random corpora through SQLite, GDAL and geodiff: geopkg must read what SQLite reads,
write what SQLite accepts, and diff, combine and rebase what geodiff does, byte for byte. Fuzzing covers every
decoder, edits and validation. All of it runs in CI.
