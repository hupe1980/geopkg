//! GeoPackage layers and features on top of the SQLite reader.
//!
//! OGC 12-128 (GeoPackage Encoding Standard): `gpkg_contents` lists the layers (§1.1.3.1, Table 5: `table_name`,
//! `data_type` `features` or `attributes`, identifier, description, bounds, `srs_id`), `gpkg_geometry_columns`
//! names each feature table's geometry column and type (§2.1.5, Table 9), and `gpkg_spatial_ref_sys` defines
//! the spatial reference systems (§1.1.2, Table 3). The spatial index is the R-tree `rtree_<t>_<c>` of Annex F.3.

mod arrow;
mod create;
mod edit;
mod geojson;
mod rtree;
mod rtree_write;
mod validate;

pub use arrow::ArrowStream;
pub use create::{DataType, Dimension, NewLayer};
pub use edit::Edit;
pub use validate::{Finding, Report, validate};

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::error::{Error, ErrorKind, Result};
use crate::geometry::{Envelope, Geometry};
use crate::sqlite::{Database, Lookup, Row, Rows, Table};
use crate::value::Value;

/// A GeoPackage: a SQLite database with layers.
///
/// ```
/// # fn main() -> Result<(), geopkg::Error> {
/// # let bytes = std::fs::read("tests/data/points.gpkg").unwrap();
/// let gpkg = geopkg::GeoPackage::from_bytes(bytes)?;
/// let points = gpkg.layer("points")?;
/// for feature in points.features_in(geopkg::Envelope::new(13.0, 52.0, 14.0, 53.0))? {
///     let feature = feature?;
///     println!("{} {:?}", feature.id(), feature.get("name")?);
/// }
/// # Ok(()) }
/// ```
#[derive(Clone, Debug)]
pub struct GeoPackage {
    db: Database,
    layers: Vec<Result<LayerInfo>>,
    /// In an edit, the spatial index entries written at commit: layer (as the schema names it) → (fid, box or
    /// none), the last entry for a fid counting. A bbox read corrects the index's answer with them.
    pending: BTreeMap<String, Vec<(i64, Option<Envelope>)>>,
}

/// What a layer holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerKind {
    /// Features with a geometry column (`data_type` `features`).
    Features,
    /// Rows without geometry (`data_type` `attributes`).
    Attributes,
}

/// A spatial reference system from `gpkg_spatial_ref_sys` (OGC 12-128 §1.1.2).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Srs {
    /// `srs_id`, the id geometries refer to.
    pub id: i64,
    /// `srs_name`.
    pub name: String,
    /// `organization`, such as `EPSG`.
    pub organization: String,
    /// `organization_coordsys_id`, such as 4326.
    pub organization_id: i64,
    /// `definition`: the WKT.
    pub definition: String,
}

#[derive(Clone, Debug)]
struct LayerInfo {
    name: String,
    table: usize,
    kind: LayerKind,
    identifier: Option<String>,
    description: Option<String>,
    geometry: Option<(String, usize)>,
    geometry_type: Option<String>,
    /// `gpkg_geometry_columns.z` and `m`: 0 prohibited, 1 mandatory, 2 optional.
    z: u8,
    m: u8,
    srs: Option<Srs>,
    extent: Option<Envelope>,
    rtree: Option<usize>,
}

fn text(v: Value<'_>) -> Option<String> {
    match v {
        Value::Text(b) => Some(String::from_utf8_lossy(b).into_owned()),
        _ => None,
    }
}

impl GeoPackage {
    /// Opens the GeoPackage at `path` with its `-wal` or `-journal` file, read-only.
    ///
    /// # Errors
    ///
    /// As [`Database::open`]. A broken layer does not fail the open; [`GeoPackage::layers`] reports it.
    #[cfg(feature = "std")]
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Self::from_database(Database::open(path)?)
    }

    /// Reads a GeoPackage from bytes in memory, without copying them.
    ///
    /// # Errors
    ///
    /// As [`Database::from_bytes`].
    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self> {
        Self::from_database(Database::from_bytes(bytes)?)
    }

    /// Reads the layers of an opened database.
    ///
    /// # Errors
    ///
    /// The GeoPackage tables exist but cannot be read.
    pub fn from_database(db: Database) -> Result<Self> {
        let layers = read_layers(&db)?;
        Ok(Self { db, layers, pending: BTreeMap::new() })
    }

    /// The SQLite database underneath.
    pub fn database(&self) -> &Database {
        &self.db
    }

    /// The feature and attribute layers in `gpkg_contents` order; a layer whose entries are broken is an error.
    pub fn layers(&self) -> impl Iterator<Item = Result<Layer<'_>>> {
        self.layers.iter().map(move |l| match l {
            Ok(info) => self.handle(info),
            Err(e) => Err(e.clone()),
        })
    }

    /// The layer called `name` (ASCII case-insensitive).
    ///
    /// # Errors
    ///
    /// No such layer, or its entries are broken.
    pub fn layer(&self, name: &str) -> Result<Layer<'_>> {
        for l in &self.layers {
            match l {
                Ok(info) if info.name.eq_ignore_ascii_case(name) => return self.handle(info),
                Err(e) if e.table().is_some_and(|t| t.eq_ignore_ascii_case(name)) => return Err(e.clone()),
                _ => {}
            }
        }
        Err(Error::new(ErrorKind::NoSuchTable).in_table(name))
    }

    fn handle<'g>(&'g self, info: &'g LayerInfo) -> Result<Layer<'g>> {
        // `read_layers` took the index from this database's tables, so it is always in range.
        let table = self
            .db
            .tables()
            .get(info.table)
            .ok_or_else(|| Error::new(ErrorKind::NoSuchTable).in_table(&info.name))?;
        Ok(Layer { gpkg: self, info, table })
    }
}

/// The rows of a small metadata table, by column name.
fn scan<'d>(db: &'d Database, name: &str) -> Result<Option<(&'d Table, Vec<Row<'d>>)>> {
    let Ok(table) = db.table(name) else { return Ok(None) };
    let rows = db.rows(table)?.collect::<Result<Vec<_>>>()?;
    Ok(Some((table, rows)))
}

fn read_layers(db: &Database) -> Result<Vec<Result<LayerInfo>>> {
    let Some((_, contents)) = scan(db, "gpkg_contents")? else { return Ok(Vec::new()) };
    let columns = scan(db, "gpkg_geometry_columns")?.map(|(_, r)| r).unwrap_or_default();
    let srs = scan(db, "gpkg_spatial_ref_sys")?.map(|(_, r)| r).unwrap_or_default();
    let mut layers = Vec::new();
    for row in &contents {
        let name = text(row.get_by_name("table_name")?).unwrap_or_default();
        let kind = match text(row.get_by_name("data_type")?).as_deref() {
            Some("features") => LayerKind::Features,
            Some("attributes") => LayerKind::Attributes,
            _ => continue, // tiles and coverages are not layers here
        };
        layers.push(layer(db, row, &name, kind, &columns, &srs));
    }
    Ok(layers)
}

fn layer(
    db: &Database,
    row: &Row<'_>,
    name: &str,
    kind: LayerKind,
    columns: &[Row<'_>],
    srs: &[Row<'_>],
) -> Result<LayerInfo> {
    let fail = |why| Error::new(ErrorKind::InvalidSchema(why)).in_table(name);
    let table = db
        .tables()
        .iter()
        .position(|t| t.name().eq_ignore_ascii_case(name))
        .ok_or_else(|| fail("gpkg_contents lists a table that does not exist"))?;
    let found = db.tables().get(table).ok_or_else(|| fail("no such table"))?;
    let number = |c: &str| row.get_by_name(c).ok().and_then(|v| v.as_f64());
    let extent = match (number("min_x"), number("min_y"), number("max_x"), number("max_y")) {
        (Some(min_x), Some(min_y), Some(max_x), Some(max_y)) => {
            Some(Envelope::new(min_x, min_y, max_x, max_y))
        }
        _ => None,
    };
    let mut info = LayerInfo {
        name: name.into(),
        table,
        kind,
        identifier: text(row.get_by_name("identifier")?),
        description: text(row.get_by_name("description")?),
        geometry: None,
        geometry_type: None,
        z: 2,
        m: 2,
        srs: None,
        extent,
        rtree: None,
    };
    let mut srs_id = row.get_by_name("srs_id")?.as_i64();
    if kind == LayerKind::Features {
        let entry = columns
            .iter()
            .find(|c| {
                c.get_by_name("table_name").ok().and_then(text).is_some_and(|n| n.eq_ignore_ascii_case(name))
            })
            .ok_or_else(|| fail("a feature table has no gpkg_geometry_columns entry"))?;
        let column = text(entry.get_by_name("column_name")?).unwrap_or_default();
        let index = found.column(&column).ok_or_else(|| fail("the geometry column does not exist"))?;
        info.geometry_type = text(entry.get_by_name("geometry_type_name")?);
        let flag =
            |c: &str| entry.get_by_name(c).ok().and_then(|v| v.as_i64()).and_then(|v| u8::try_from(v).ok());
        info.z = flag("z").unwrap_or(2);
        info.m = flag("m").unwrap_or(2);
        srs_id = entry.get_by_name("srs_id")?.as_i64().or(srs_id);
        let rtree = alloc::format!("rtree_{}_{}", found.name(), column);
        let is_rtree =
            db.table(&rtree).is_ok_and(|r| r.module().is_some_and(|m| m.eq_ignore_ascii_case("rtree")));
        if is_rtree {
            info.rtree = db
                .tables()
                .iter()
                .position(|n| n.name().eq_ignore_ascii_case(&alloc::format!("{rtree}_node")));
        }
        info.geometry = Some((column, index));
    }
    info.srs = srs_id.and_then(|id| {
        let r = srs.iter().find(|r| r.get_by_name("srs_id").ok().and_then(|v| v.as_i64()) == Some(id))?;
        let s = |c: &str| r.get_by_name(c).ok().and_then(text).unwrap_or_default();
        Some(Srs {
            id,
            name: s("srs_name"),
            organization: s("organization"),
            organization_id: r
                .get_by_name("organization_coordsys_id")
                .ok()
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
            definition: s("definition"),
        })
    });
    Ok(info)
}

/// A feature or attribute layer.
#[derive(Clone, Copy)]
pub struct Layer<'g> {
    gpkg: &'g GeoPackage,
    info: &'g LayerInfo,
    table: &'g Table,
}

impl core::fmt::Debug for Layer<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Layer")
            .field("name", &self.info.name)
            .field("kind", &self.info.kind)
            .finish_non_exhaustive()
    }
}

impl<'g> Layer<'g> {
    /// The table name.
    pub fn name(&self) -> &'g str {
        &self.info.name
    }

    /// Features or attributes.
    pub fn kind(&self) -> LayerKind {
        self.info.kind
    }

    /// The human-readable identifier from `gpkg_contents`.
    pub fn identifier(&self) -> Option<&'g str> {
        self.info.identifier.as_deref()
    }

    /// The description from `gpkg_contents`.
    pub fn description(&self) -> Option<&'g str> {
        self.info.description.as_deref()
    }

    /// The geometry column, for a feature layer.
    pub fn geometry_column(&self) -> Option<&'g str> {
        self.info.geometry.as_ref().map(|(c, _)| c.as_str())
    }

    /// The geometry type name, such as `POINT` or `GEOMETRY`.
    pub fn geometry_type(&self) -> Option<&'g str> {
        self.info.geometry_type.as_deref()
    }

    /// The spatial reference system.
    pub fn srs(&self) -> Option<&'g Srs> {
        self.info.srs.as_ref()
    }

    /// The extent declared in `gpkg_contents` (informative: writers need not keep it exact).
    pub fn extent(&self) -> Option<Envelope> {
        self.info.extent
    }

    /// The table underneath, with its columns.
    pub fn table(&self) -> &'g Table {
        self.table
    }

    /// Whether the layer has an R-tree spatial index.
    pub fn has_spatial_index(&self) -> bool {
        self.info.rtree.is_some()
    }

    /// The number of rows, counted without decoding one.
    ///
    /// # Errors
    ///
    /// The table cannot be read.
    pub fn count(&self) -> Result<u64> {
        self.gpkg.db.count(self.table)
    }

    /// Every feature in id order.
    ///
    /// # Errors
    ///
    /// The table cannot be read.
    pub fn features(&self) -> Result<Features<'g>> {
        Ok(Features {
            layer: *self,
            source: Source::Scan(self.gpkg.db.rows(self.table)?),
            filter: None,
            done: false,
        })
    }

    /// The feature with `id`, if there is one.
    ///
    /// # Errors
    ///
    /// The table cannot be read, or its B-tree is damaged on the way to the row.
    pub fn feature(&self, id: i64) -> Result<Option<Feature<'g>>> {
        Ok(self.gpkg.db.row(self.table, id)?.map(|row| Feature { layer: *self, row }))
    }

    /// The features whose envelope meets `bbox`, in id order.
    ///
    /// The R-tree finds the candidates when the layer has one; each candidate's own envelope (from the geometry
    /// header, or computed from its coordinates) decides, so the result is exact at the envelope level: no
    /// feature is returned because the index rounds outward. Empty and NULL geometries never match.
    ///
    /// # Errors
    ///
    /// An attribute layer, a damaged R-tree, or a table that cannot be read.
    pub fn features_in(&self, bbox: Envelope) -> Result<Features<'g>> {
        if self.info.geometry.is_none() {
            return Err(Error::new(ErrorKind::NoSuchColumn).in_table(&self.info.name));
        }
        let source = match self.info.rtree.and_then(|i| self.gpkg.db.tables().get(i)) {
            Some(nodes) => {
                let mut ids =
                    rtree::search(&self.gpkg.db, nodes, &bbox).map_err(|e| e.in_table(&self.info.name))?;
                if let Some(log) = self.gpkg.pending.get(self.table.name()) {
                    // The index holds what the edit has not written yet: its entries replace the index's.
                    let (boxes, removed) = edit::latest(log.clone());
                    let gone: BTreeSet<i64> = boxes.iter().map(|b| b.0).chain(removed).collect();
                    ids.retain(|id| !gone.contains(id));
                    ids.extend(boxes.iter().filter(|(_, b)| b.intersects(&bbox)).map(|b| b.0));
                    ids.sort_unstable();
                }
                Source::Ids { lookup: self.gpkg.db.lookup(self.table)?, ids: ids.into_iter() }
            }
            None => Source::Scan(self.gpkg.db.rows(self.table)?),
        };
        Ok(Features { layer: *self, source, filter: Some(bbox), done: false })
    }
}

enum Source<'g> {
    Scan(Rows<'g>),
    Ids { lookup: Lookup<'g>, ids: alloc::vec::IntoIter<i64> },
}

/// Features of a layer in id order; see [`Layer::features`] and [`Layer::features_in`].
pub struct Features<'g> {
    layer: Layer<'g>,
    source: Source<'g>,
    filter: Option<Envelope>,
    done: bool,
}

impl<'g> Features<'g> {
    fn next_row(&mut self) -> Option<Result<Row<'g>>> {
        match &mut self.source {
            Source::Scan(rows) => rows.next(),
            Source::Ids { lookup, ids } => loop {
                let id = ids.next()?;
                match lookup.get(id) {
                    Ok(Some(row)) => return Some(Ok(row)),
                    Ok(None) => {} // an index entry without a row: the envelope check could not pass anyway
                    Err(e) => return Some(Err(e)),
                }
            },
        }
    }
}

impl<'g> Iterator for Features<'g> {
    type Item = Result<Feature<'g>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            let row = match self.next_row() {
                Some(Ok(row)) => row,
                Some(Err(e)) => {
                    self.done = true;
                    return Some(Err(e));
                }
                None => {
                    self.done = true;
                    return None;
                }
            };
            let feature = Feature { layer: self.layer, row };
            let Some(bbox) = self.filter else { return Some(Ok(feature)) };
            match feature.envelope() {
                Ok(Some(e)) if e.intersects(&bbox) => return Some(Ok(feature)),
                Ok(_) => {}
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

impl core::iter::FusedIterator for Features<'_> {}

/// One row of a layer: its id, its geometry and its attributes.
#[derive(Clone)]
pub struct Feature<'g> {
    layer: Layer<'g>,
    row: Row<'g>,
}

impl core::fmt::Debug for Feature<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Feature")
            .field("layer", &self.layer.name())
            .field("id", &self.id())
            .finish_non_exhaustive()
    }
}

impl<'g> Feature<'g> {
    /// The feature id: the row's rowid.
    pub fn id(&self) -> i64 {
        self.row.rowid()
    }

    /// The layer this feature belongs to.
    pub fn layer(&self) -> Layer<'g> {
        self.layer
    }

    /// The row with every column.
    pub fn row(&self) -> &Row<'g> {
        &self.row
    }

    /// The geometry, borrowed from the row; `None` for NULL or an attribute layer.
    ///
    /// # Errors
    ///
    /// The geometry column holds something other than a GeoPackage geometry blob.
    pub fn geometry(&self) -> Result<Option<Geometry<'_>>> {
        let Some((_, column)) = &self.layer.info.geometry else { return Ok(None) };
        let fail = |e: Error| e.in_table(self.layer.name()).in_row(self.id()).in_column(*column);
        match self.row.get(*column)? {
            Value::Null => Ok(None),
            Value::Blob(b) => Geometry::parse(b).map(Some).map_err(fail),
            _ => Err(fail(Error::new(ErrorKind::InvalidGeometryMagic))),
        }
    }

    /// The envelope of the geometry: from its header, else from its coordinates; `None` when empty or NULL.
    ///
    /// # Errors
    ///
    /// As [`Feature::geometry`], or coordinates that cannot be read.
    pub fn envelope(&self) -> Result<Option<Envelope>> {
        match self.geometry()? {
            Some(g) => g.bounds().map_err(|e| e.in_table(self.layer.name()).in_row(self.id())),
            None => Ok(None),
        }
    }

    /// The value of the column called `name`.
    ///
    /// # Errors
    ///
    /// No such column, or a value that cannot be read.
    pub fn get(&self, name: &str) -> Result<Value<'_>> {
        self.row.get_by_name(name)
    }

    /// The attribute columns: every column but the id and the geometry, with their names.
    pub fn properties(&self) -> impl Iterator<Item = (&'g str, Result<Value<'_>>)> + '_ {
        let skip_geometry = self.layer.info.geometry.as_ref().map(|(_, i)| *i);
        let skip_id = self.layer.table.rowid_alias();
        self.layer
            .table
            .columns()
            .iter()
            .enumerate()
            .filter(move |(i, _)| Some(*i) != skip_geometry && Some(*i) != skip_id)
            .map(|(i, c)| (c.name(), self.row.get(i)))
    }
}

#[cfg(test)]
mod tests;
