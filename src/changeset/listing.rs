//! Listing changesets for people: geodiff's JSON shape and GeoJSON (RFC 7946).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::geometry::Geometry;
use crate::json;
use crate::value::Value;

use super::{Change, Changeset, Op};

/// Column names per table, for listings. The session format stores column positions only.
///
/// ```
/// let schema = geopkg::Schema::new().table("trees", &["fid", "geom", "species"]);
/// # let _ = schema;
/// ```
#[derive(Clone, Debug, Default)]
pub struct Schema {
    tables: BTreeMap<String, Vec<String>>,
}

impl Schema {
    /// No names: listings use `column_0`, `column_1`, …
    pub fn new() -> Self {
        Self::default()
    }

    /// Names the columns of `table` in order.
    #[must_use]
    pub fn table(mut self, table: &str, columns: &[&str]) -> Self {
        self.tables.insert(String::from(table), columns.iter().map(|c| String::from(*c)).collect());
        self
    }

    fn column(&self, out: &mut String, table: &str, column: usize) {
        match self.tables.get(table).and_then(|cols| cols.get(column)) {
            Some(name) => json::string(out, name.as_bytes()),
            None => {
                let _ = write!(out, "\"column_{column}\"");
            }
        }
    }
}

impl Changeset<'_> {
    /// The changes as JSON in the shape of geodiff's listing (`geodiff list` / `list_changes`):
    /// `{"geodiff":[{"table":…,"type":"insert|update|delete","changes":[{"column":0,"old":…,"new":…}]}]}`.
    /// Blobs are base64; columns not part of a change are left out.
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\"geodiff\":[");
        for (i, change) in self.changes().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"table\":");
            json::string(&mut out, change.table().name().as_bytes());
            let _ = write!(out, ",\"type\":\"{}\",\"changes\":[", change.op());
            let mut first = true;
            for (column, (old, new)) in change.old().iter().zip(change.new().iter()).enumerate() {
                if old.is_none() && new.is_none() {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                let _ = write!(out, "{{\"column\":{column}");
                for (name, v) in [("old", old), ("new", new)] {
                    if let Some(v) = v {
                        let _ = write!(out, ",\"{name}\":");
                        json::value(&mut out, v);
                    }
                }
                out.push('}');
            }
            out.push_str("]}");
        }
        out.push_str("]}");
        out
    }

    /// The changes as a GeoJSON FeatureCollection, one feature per change.
    ///
    /// Each feature's geometry is the change's GeoPackage geometry (the new one, or the old one for a
    /// delete), or `null` when the change does not carry one. Its properties are `_table`, `_op`, the values
    /// the change knows by column name (the key, and the new values, or the old ones for a delete), and for an
    /// update `_old` with the changed columns' old values. A geometry GeoJSON cannot express gives `null` and
    /// a `_geometry_error`.
    pub fn to_geojson(&self, schema: &Schema) -> String {
        let mut out = String::from("{\"type\":\"FeatureCollection\",\"features\":[");
        for (i, change) in self.changes().enumerate() {
            if i > 0 {
                out.push(',');
            }
            feature(&mut out, &change, schema);
        }
        out.push_str("]}");
        out
    }
}

fn feature(out: &mut String, change: &Change<'_>, schema: &Schema) {
    let table = change.table();
    let shown = if change.op() == Op::Delete { change.old() } else { change.new() };
    let value_of = |c: usize| shown.get(c).or_else(|| change.old().get(c).filter(|_| table.is_pk(c)));

    // The first column holding a GeoPackage geometry is the feature's geometry.
    let mut geometry_column = None;
    let mut geometry = String::from("null");
    let mut geometry_error = None;
    for (c, v) in shown.iter().enumerate() {
        if let Some(Value::Blob(b)) = v {
            if let Ok(g) = Geometry::parse(b) {
                geometry_column = Some(c);
                let mut s = String::new();
                match g.write_geojson(&mut s) {
                    Ok(()) => geometry = s,
                    Err(e) => geometry_error = Some(e),
                }
                break;
            }
        }
    }

    out.push_str("{\"type\":\"Feature\",\"geometry\":");
    out.push_str(&geometry);
    out.push_str(",\"properties\":{\"_table\":");
    json::string(out, table.name().as_bytes());
    let _ = write!(out, ",\"_op\":\"{}\"", change.op());
    for c in (0..table.columns()).filter(|&c| Some(c) != geometry_column) {
        if let Some(v) = value_of(c) {
            out.push(',');
            schema.column(out, table.name(), c);
            out.push(':');
            json::value(out, v);
        }
    }
    if change.op() == Op::Update {
        out.push_str(",\"_old\":{");
        let mut first = true;
        for (c, v) in change.old().iter().enumerate() {
            let Some(v) = v.filter(|_| !table.is_pk(c) && Some(c) != geometry_column) else { continue };
            if !first {
                out.push(',');
            }
            first = false;
            schema.column(out, table.name(), c);
            out.push(':');
            json::value(out, v);
        }
        out.push('}');
    }
    if let Some(e) = geometry_error {
        out.push_str(",\"_geometry_error\":");
        json::string(out, alloc::string::ToString::to_string(e.kind()).as_bytes());
    }
    out.push_str("}}");
}
