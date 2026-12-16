+++
title = "Changesets"
description = "Read, list, write, invert, combine and rebase the changesets QGIS and geodiff sync GeoPackages with."
weight = 10
+++

A changeset is the list of row changes between two versions of a GeoPackage: inserts with their new values,
deletes with their old values, updates with the old and new value of each changed field. QGIS (with Mergin
Maps) and geodiff exchange edits in this form. Its bytes are SQLite's session format, so changesets from the
SQLite session extension read the same way.

```toml
[dependencies]
geopkg = "0.2"
```

## Read one

`Changeset::parse` checks the whole input once and borrows from it; nothing is copied until you ask.

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let bytes = std::fs::read("edits.diff")?;
let changeset = geopkg::Changeset::parse(&bytes)?;
for change in changeset.changes() {
    let table = change.table();
    println!("{} {} {:?}", change.op(), table.name(), change.pk());
    for (column, value) in change.new().iter().enumerate() {
        // `None`: the column did not change. `Some(Value::Null)`: it became NULL.
        if let Some(value) = value {
            println!("  column {column} = {value:?}");
        }
    }
}
# Ok(()) }
```
{% </rust> %}

`change.old()` holds what was there before (deletes and updates), `change.new()` what is there after (inserts
and updates). A patchset, the smaller form without old values, parses the same way; its records simply know
less.

A malformed changeset is an `Error` that says where and why, and never a panic:

```text
byte 41 (table "pts", change 2, column 3): a value type is 0x00 to 0x05, found 0x07
```

## Show it to people

`to_json()` writes geodiff's listing, so tools that read `geodiff list-changes` read it too. `to_geojson`
writes one feature per change with the geometry decoded, ready for a map: give it the column names, which a
changeset does not carry.

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let bytes: Vec<u8> = Vec::new();
# let changeset = geopkg::Changeset::parse(&bytes)?;
let schema = geopkg::Schema::new().table("pts", &["fid", "geom", "name", "value"]);
let geojson = changeset.to_geojson(&schema);
# Ok(()) }
```
{% </rust> %}

Each feature carries `_table`, `_op`, the values by column name, and for updates `_old` with the values before.
The geometry comes from the GeoPackage geometry blob (OGC 12-128 §2.1.3); Z is kept, M dropped (RFC 7946).

## Write one

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use geopkg::Builder;

let bytes = Builder::changeset()
    .table("pts", 3, &[0])?          // three columns, the first is the key
    .insert(&[4.into(), "oak".into(), 4.5.into()])?
    .update(&[Some(1.into()), Some("lime".into()), None],
            &[None,           Some("felled".into()), None])?
    .finish();
# Ok(()) }
```
{% </rust> %}

Every change is checked against the table as it is added. `Builder::patchset()` writes the patchset form, and
`push` copies changes from another changeset, converting a changeset to a patchset on the way.

## Undo and squash

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let bytes: Vec<u8> = Vec::new();
# let changeset = geopkg::Changeset::parse(&bytes)?;
# let (first, second) = (geopkg::Changeset::parse(&bytes)?, geopkg::Changeset::parse(&bytes)?);
let undo = changeset.invert()?;                      // applied after the changeset, restores the base
let both = geopkg::concat(&[first, second])?;        // one changeset with the effect of both in order
# Ok(()) }
```
{% </rust> %}

`concat` follows the SQLite session extension's rules for combining changes to the same row: an insert then a
delete leaves nothing, an update then an update merges into one, and so on.

## Merge offline edits

Two people start from the same file. Theirs reached the server first; ours has to move on top of it.

{% <rust> %}
```rust,no_run
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let (theirs, ours) = (Vec::<u8>::new(), Vec::<u8>::new());
use geopkg::{Changeset, Resolution, rebase};

let mut rebased = rebase(&Changeset::parse(&theirs)?, &Changeset::parse(&ours)?)?;
for (i, conflict) in rebased.conflicts().iter().enumerate() {
    println!("{} {:?} column {}: base {:?}, theirs {:?}, ours {:?}",
             conflict.table, conflict.key, conflict.column, conflict.base, conflict.theirs, conflict.ours);
}
rebased.resolve(0, Resolution::Theirs);
let ours_on_theirs = rebased.finish()?;
# Ok(()) }
```
{% </rust> %}

The rules are geodiff's:

| Both sides | Result |
|---|---|
| changed different fields of a row | both changes survive |
| changed a field to the same value | nothing left to do |
| changed a field to different values | a conflict; ours unless resolved otherwise |
| inserted the same integer key | ours moves to the next free key, listed in `renumbered()` |
| they deleted, we updated | a conflict per field; the row stays deleted unless a field is resolved as ours |
| they updated, we deleted | our delete, with their values as the old ones |

A conflict is data, not an error: resolve each one as `Ours`, `Theirs` or a `Value` of your own, in any order
and as often as you like, then `finish()`. `conflicts_json()` writes them in the shape of geodiff's conflict
file.

## Checked against geodiff

A harness outside the crate builds a thousand random edit sessions on a GeoPackage with geodiff 2.3.2 and asks
both tools the same questions: geopkg must list, invert and concatenate byte for byte as geodiff does, and its
rebase must apply to the same file with the same conflicts.
