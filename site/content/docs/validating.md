+++
title = "Validating"
description = "Check a GeoPackage against OGC 12-128, each finding with where it is and how to fix it, and check any SQLite file as SQLite's integrity_check would."
weight = 9
+++

geopkg checks a file at two levels: against the GeoPackage standard (OGC 12-128), and as SQLite checks a
database. Both read the file only.

## Against the standard

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let report = geopkg::GeoPackage::open("trees.gpkg")?.validate();
if !report.is_conforming() {
    for finding in report.findings() {
        eprintln!("{finding}");
    }
}
# Ok(()) }
```
{% </rust> %}

```text
Requirement 5 (table notes, row 1, column size): the value is not a SMALLINT. Fix: store a value of the declared type
```

Each `Finding` names its `requirement()`, and where it applies, its `table_name()`, `column_name()`, `row_id()`
or `page()`, then its `message()` and a `fix()`. Displayed, a `Report` reads `conforms to GeoPackage 1.4.0`
or lists its findings, one a line.

The report covers the requirements a file can break:

| Part | Requirements |
|---|---|
| The file | application id and version (2), the `.gpkg` extension (3), SQLite's integrity and foreign-key checks (6, 7) |
| Reference systems | the table's definition and the three required rows (10, 11) |
| Contents | the table, its data types, extents and timestamps, each entry naming a table (13 to 16, 18, 118) |
| Features | geometry columns and their types, reference systems, z and m, the geometry blobs themselves (19, 21 to 33, 68, 146, 152) |
| Values | every column of the standard's types holds values of its type and range (5) |
| Attributes | the table and its key (119) |
| Extensions | the table, extension names, the tables and columns they name (58, 61, 62, 64) |
| Spatial index | the R-tree, its triggers for the file's version, and an entry with the right box for every geometry (75 to 77) |

Findings about rows stop at ten per requirement and table; `omitted()` counts the rest. Parts of the file the
report does not cover (tiles, gridded coverages, metadata, schema, related tables, views, other extensions)
are listed by `unchecked()`, so a conforming report says what it left out. Files of GeoPackage 1.0 and 1.1 are checked as 1.2.

## As SQLite would

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let gpkg = geopkg::GeoPackage::open("trees.gpkg")?;
let problems = gpkg.database().integrity_check(); // and foreign_key_check()
# Ok(()) }
```
{% </rust> %}

`integrity_check` finds what SQLite's `PRAGMA integrity_check` finds, in any SQLite file:

- B-tree pages: keys in order, every leaf at one depth, the cell area, free blocks and fragments counted;
- records that end where their values do, `NOT NULL` columns, values their column's affinity would not store;
- indexes that hold exactly their table's entries, an automatic index for every key constraint;
- overflow chains, the freelist, and every page used once;
- a schema SQLite would read: each statement parses, each row names what it creates and what exists;
- R-trees as `rtreecheck()` checks them: node sizes, boxes inside their parents', the `_rowid` and `_parent`
  tables in step with the nodes.

Each problem is an `Error` that names its page, table, row and column. At most 100 are listed, as SQLite does.
CHECK constraints are not evaluated: geopkg has no SQL engine.

The example command checks a file from the shell:

```sh
cargo run --example geopkg -- validate trees.gpkg   # the report; fails when the file does not conform
cargo run --example geopkg -- check trees.gpkg      # SQLite's problems, as JSON
```

## Checked against

geopkg's `integrity_check` is compared with SQLite's on thousands of damaged copies of a GDAL file (bytes
changed, pages swapped, the end cut off). Whenever SQLite reports a problem, geopkg must report one too, and
where SQLite reports none, so must geopkg, except where geopkg is stricter and SQLite versions differ: pages
no tree uses, record headers longer than their record, a trigger whose statement names no table, and a schema
entry of no known type. Faults planted with SQLite into a GDAL file (a wrong application id, a missing reference system, bad
contents, geometry column and extension rows, a dropped trigger, a missing index entry, a dangling foreign key)
must each be reported under their requirement. GDAL's `validate_gpkg.py` must fail them too, except the missing index
entry: it checks an R-tree's columns and triggers, not its entries. It also checks the files geopkg creates.
