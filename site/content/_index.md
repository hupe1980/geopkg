+++
title = "geopkg"
template = "index.html"

[[extra.faq]]
q = "What is geopkg?"
a = "A Rust library for GeoPackage files: it reads, writes and validates them, and reads and writes the changesets QGIS and geodiff sync with, all without SQLite's C code. It also runs in the browser as WebAssembly."

[[extra.faq]]
q = "Can I use geopkg today?"
a = "Not yet. Version 0.0.1 reserves the name on crates.io; the first release brings changesets. The status page says what exists."

[[extra.faq]]
q = "Why not SQLite itself?"
a = "A GeoPackage needs SQLite's file format, not its SQL engine. Reading and writing the format directly keeps the library pure Rust, small enough for the browser and embedded targets, and free of a C toolchain. SQLite, GDAL and geodiff check every file and changeset geopkg writes, in tests outside the crate."
+++
