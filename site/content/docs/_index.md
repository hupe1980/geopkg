+++
title = "Documentation"
description = "Guides for geopkg, GeoPackage in pure Rust: read, edit, create and validate GeoPackage files and sync their changesets."
sort_by = "weight"
template = "section.html"
page_template = "page.html"
+++

```toml
[dependencies]
geopkg = "0.1"
```

The default feature `std` opens files by path and takes SQLite's lock on Unix. Without it
(`default-features = false`), geopkg is `no_std` + `alloc` and works on bytes in memory, in WebAssembly or on
embedded targets. The [API reference](https://docs.rs/geopkg) documents every type.

New to GeoPackage or to how geopkg works without SQLite? Read [how it works](@/docs/how-it-works.md) first.
Then each guide covers one task:
