//! Features as GeoJSON (RFC 7946).
//!
//! A feature is a `Feature` object (§3.2) with the feature id as `id`, the attribute columns as `properties`
//! and the decoded geometry. A geometry that cannot be written (malformed, extended, or a curve GeoJSON has no
//! type for) becomes `null`, and the reason goes in the foreign member `geometry_error` (§6.1), so one bad row
//! does not stop an export. Text is written as JSON strings whatever its bytes; blobs as base64.

use alloc::string::{String, ToString};
use core::fmt::Write;

use super::{Feature, Features};
use crate::error::Result;
use crate::json;

impl Feature<'_> {
    /// Appends the feature as a GeoJSON `Feature` object.
    ///
    /// # Errors
    ///
    /// An attribute that cannot be read; a bad geometry is not an error (see the module documentation).
    pub fn write_geojson(&self, out: &mut String) -> Result<()> {
        let mut s = String::from("{\"type\":\"Feature\",\"id\":");
        let _ = write!(s, "{}", self.id());
        s.push_str(",\"geometry\":");
        let mut error = None;
        match self.geometry() {
            Ok(Some(g)) => {
                if let Err(e) = g.write_geojson(&mut s) {
                    s.push_str("null");
                    error = Some(e);
                }
            }
            Ok(None) => s.push_str("null"),
            Err(e) => {
                s.push_str("null");
                error = Some(e);
            }
        }
        if let Some(e) = error {
            s.push_str(",\"geometry_error\":");
            json::string(&mut s, e.to_string().as_bytes());
        }
        s.push_str(",\"properties\":{");
        for (i, (name, value)) in self.properties().enumerate() {
            if i > 0 {
                s.push(',');
            }
            json::string(&mut s, name.as_bytes());
            s.push(':');
            json::value(&mut s, value?);
        }
        s.push_str("}}");
        out.push_str(&s);
        Ok(())
    }
}

impl Features<'_> {
    /// Writes every feature as one GeoJSON `FeatureCollection`.
    ///
    /// # Errors
    ///
    /// The first error reading a row or an attribute.
    pub fn to_geojson(self) -> Result<String> {
        let mut out = String::from("{\"type\":\"FeatureCollection\",\"features\":[");
        for (i, feature) in self.enumerate() {
            if i > 0 {
                out.push(',');
            }
            feature?.write_geojson(&mut out)?;
        }
        out.push_str("]}");
        Ok(out)
    }
}
