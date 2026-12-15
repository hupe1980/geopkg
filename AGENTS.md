# AGENTS.md — geopkg

GeoPackage in pure Rust: read, write, validate, and sync changesets that geodiff and QGIS understand, without SQLite's C code. `README.md` describes the product and `site/content/docs/` the guides; this file holds the standing rules
for an agent.

## Ground rules

- **Breaking changes are fine** until 1.0: hard cuts, a note in `CHANGELOG.md`.
- **Some working directories are gitignored** (design notes, specifications, feedback files). Nothing published
  may point into them.
- **Docs and comments state current truth only.** History goes in `CHANGELOG.md`.
- **Clean room.** The formats come from their public documents, cited: the SQLite file format and session
  extension documentation, OGC 12-128 (GeoPackage), and geodiff's documented changeset format. SQLite, GDAL and
  geodiff run as test oracles outside the published crate; no code is copied or translated.
- **Cite the source** of every format rule in doc comments (document, section).

## Invariants

- `unsafe_code` forbidden, MSRV 1.85, MIT OR Apache-2.0 for every dependency.
- The core is `no_std` + `alloc`; file and browser storage sit behind features.
- Every file geopkg writes passes `PRAGMA integrity_check` and opens in GDAL; every changeset it writes is
  accepted by geodiff. A write is either complete after a crash or not there at all.
- Malformed input is an error that says where and why, never a panic.

## Build and test

```bash
just ci     # test, lint, deny: the gate
just site   # the documentation site
```
