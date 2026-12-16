//! GeoPackage in pure Rust: read, write, validate, and sync changesets that geodiff and QGIS understand,
//! without SQLite's C code.
//!
//! A GeoPackage (OGC 12-128) is a SQLite database with a standard layout. geopkg reads and writes SQLite's file
//! format itself: it opens a file or bytes in memory as SQLite would see it (the `-wal` of a running QGIS and
//! the `-journal` of a crashed writer included), edits it in place atomically under SQLite's lock, creates new
//! files and layers, checks them against the standard, and makes and applies the changesets geodiff writes.
//!
//! ```
//! # fn main() -> Result<(), geopkg::Error> {
//! # let bytes = std::fs::read("tests/data/points.gpkg").unwrap();
//! let gpkg = geopkg::GeoPackage::from_bytes(bytes)?;
//! let points = gpkg.layer("points")?;
//! let berlin = points.features_in(geopkg::Envelope::new(13.0, 52.0, 14.0, 53.0))?;
//! let geojson = berlin.to_geojson()?;
//! # assert!(geojson.starts_with("{\"type\":\"FeatureCollection\""));
//! # Ok(()) }
//! ```
//!
//! | Need | Use |
//! |---|---|
//! | open a GeoPackage | [`GeoPackage::open`], [`GeoPackage::from_bytes`] |
//! | its layers | [`GeoPackage::layers`], [`GeoPackage::layer`], [`Layer`] |
//! | features | [`Layer::features`], [`Layer::feature`], [`Layer::features_in`], [`Feature`] |
//! | GeoJSON, Arrow | [`Features::to_geojson`], [`Features::to_arrow`] |
//! | edit it | [`GeoPackage::edit`], then [`Edit::insert`], [`Edit::update`], [`Edit::delete`], [`Edit::apply`] and [`Edit::commit`] |
//! | create one | [`GeoPackage::create`], [`GeoPackage::new`], then [`Edit::create_layer`] with a [`NewLayer`] |
//! | check it against the standard | [`GeoPackage::validate`], [`Report`], [`Finding`] |
//! | check it as SQLite would | [`sqlite::Database::integrity_check`], [`sqlite::Database::foreign_key_check`] |
//! | any SQLite table | [`sqlite::Database`] |
//! | the changeset between two files | [`diff()`] |
//! | read a changeset or patchset | [`Changeset::parse`], then [`Changeset::changes`] |
//! | show it to people | [`Changeset::to_json`] (geodiff's shape), [`Changeset::to_geojson`] |
//! | write one | [`Builder`] |
//! | undo, squash | [`Changeset::invert`], [`concat()`] |
//! | merge offline edits | [`rebase`], [`Rebase::resolve`], [`Rebase::finish`] |
//! | geometries | [`Geometry::point`], [`Geometry::line_string`], [`Geometry::polygon`] and the multi types; [`Geometry::parse`], then [`Geometry::shape`] for the coordinates |
//!
//! The crate is `no_std` with `alloc`. The `std` feature, on by default, opens files by path and takes the file
//! lock on Unix through its one dependency, `rustix`. Input never panics: every malformation is an [`Error`]
//! with its page, byte offset, table, row, change and column. Guides: <https://hupe1980.github.io/geopkg/>.
#![no_std]
#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

pub mod changeset;
mod error;
pub mod geometry;
mod gpkg;
mod json;
pub mod sqlite;

/// Entry points for the fuzz targets; only in builds made by cargo-fuzz.
#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzzing {
    /// Runs the schema recogniser on `sql`.
    pub fn schema(sql: &str) {
        let _ = crate::sqlite::schema::parse(sql);
    }
}
mod value;
mod varint;

pub use changeset::{
    Builder, Change, Changeset, Conflict, ConflictKind, Kind, Op, Rebase, Record, Renumbered, Resolution,
    Schema, Table, concat, diff, rebase,
};
pub use error::{Error, ErrorKind, Result};
pub use geometry::{Coord, Envelope, Geometry, GeometryType, Shape};
pub use gpkg::{
    ArrowStream, DataType, Dimension, Edit, Feature, Features, Finding, GeoPackage, Layer, LayerKind,
    NewLayer, Report, Srs, validate,
};
pub use value::Value;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

/// The examples of the site's landing page and guides, compiled so they stay true to the API.
#[cfg(doctest)]
mod guides {
    #[doc = include_str!("../site/content/_index.md")]
    struct Landing;
    #[doc = include_str!("../site/content/docs/reading.md")]
    struct Reading;
    #[doc = include_str!("../site/content/docs/writing.md")]
    struct Writing;
    #[doc = include_str!("../site/content/docs/creating.md")]
    struct Creating;
    #[doc = include_str!("../site/content/docs/validating.md")]
    struct Validating;
    #[doc = include_str!("../site/content/docs/changesets.md")]
    struct Changesets;
}
