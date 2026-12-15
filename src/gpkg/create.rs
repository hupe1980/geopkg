//! Creating GeoPackages and layers.
//!
//! OGC 12-128 1.4.0: a GeoPackage has `application_id` 0x47504B47 and `user_version` 10400 (Requirement 2), the
//! tables `gpkg_spatial_ref_sys` with the records for srs ids 4326, -1 and 0 (Requirements 10, 11, Table 3) and
//! `gpkg_contents` (Requirement 13), with the definitions of Annex C. A feature layer is a table with an
//! INTEGER PRIMARY KEY that aliases the rowid and one geometry column whose declared type is the geometry type
//! name (Requirements 29–31), a `gpkg_contents` row with `data_type` "features" (Requirement 18) and a
//! `gpkg_geometry_columns` row (Requirements 21–28, 146); an attribute layer is a table with such a key and a
//! `gpkg_contents` row with `data_type` "attributes" (Requirements 118, 119). Columns use the data types of
//! Table 1 (Requirement 5). A spatial index is the R-tree `rtree_<t>_<c>` with the triggers of Annex F.3 for
//! version 1.4 and a `gpkg_extensions` row `gpkg_rtree_index`, scope `write-only` (Requirements 58, 75–77); a
//! non-linear geometry type adds a `gpkg_geom_<NAME>` row (Requirements 67, 68).
//!
//! Feature ids are `INTEGER PRIMARY KEY AUTOINCREMENT`, as Annex C's sample tables declare them: ids of deleted
//! features are not reused, so changesets name rows without ambiguity.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use super::edit::Edit;
use super::{GeoPackage, Srs, read_layers};
use crate::error::{Error, ErrorKind, Result};
use crate::geometry::GeometryType;
use crate::sqlite::Database;
use crate::sqlite::write::sql::{ident, literal};
use crate::value::{OwnedValue, Value};

/// "GPKG" (Requirement 2).
const APPLICATION_ID: u32 = 0x4750_4B47;
/// GeoPackage 1.4.0 (Requirement 2).
const USER_VERSION: u32 = 10_400;
const PAGE_SIZE: u16 = 4096;

pub(super) const SPATIAL_REF_SYS: &str = "CREATE TABLE gpkg_spatial_ref_sys (srs_name TEXT NOT NULL, srs_id INTEGER PRIMARY KEY, \
     organization TEXT NOT NULL, organization_coordsys_id INTEGER NOT NULL, definition TEXT NOT NULL, \
     description TEXT)";
pub(super) const CONTENTS: &str = "CREATE TABLE gpkg_contents (table_name TEXT NOT NULL PRIMARY KEY, data_type TEXT NOT NULL, \
     identifier TEXT UNIQUE, description TEXT DEFAULT '', last_change DATETIME NOT NULL DEFAULT \
     (strftime('%Y-%m-%dT%H:%M:%fZ','now')), min_x DOUBLE, min_y DOUBLE, max_x DOUBLE, max_y DOUBLE, \
     srs_id INTEGER, CONSTRAINT fk_gc_r_srs_id FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys(srs_id))";
pub(super) const GEOMETRY_COLUMNS: &str = "CREATE TABLE gpkg_geometry_columns (table_name TEXT NOT NULL, column_name TEXT NOT NULL, \
     geometry_type_name TEXT NOT NULL, srs_id INTEGER NOT NULL, z TINYINT NOT NULL, m TINYINT NOT NULL, \
     CONSTRAINT pk_geom_cols PRIMARY KEY (table_name, column_name), CONSTRAINT uk_gc_table_name UNIQUE \
     (table_name), CONSTRAINT fk_gc_tn FOREIGN KEY (table_name) REFERENCES gpkg_contents(table_name), \
     CONSTRAINT fk_gc_srs FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys (srs_id))";
pub(super) const EXTENSIONS: &str = "CREATE TABLE gpkg_extensions (table_name TEXT, column_name TEXT, extension_name TEXT NOT NULL, \
     definition TEXT NOT NULL, scope TEXT NOT NULL, CONSTRAINT ge_tce UNIQUE (table_name, column_name, \
     extension_name))";

/// WGS 84 in OGC well-known text, as EPSG defines code 4326 (Requirement 11).
const WGS84: &str = "GEOGCS[\"WGS 84\",DATUM[\"WGS_1984\",SPHEROID[\"WGS 84\",6378137,298.257223563,\
     AUTHORITY[\"EPSG\",\"7030\"]],AUTHORITY[\"EPSG\",\"6326\"]],PRIMEM[\"Greenwich\",0,AUTHORITY[\"EPSG\",\"8901\"]],\
     UNIT[\"degree\",0.0174532925199433,AUTHORITY[\"EPSG\",\"9122\"]],AXIS[\"Latitude\",NORTH],\
     AXIS[\"Longitude\",EAST],AUTHORITY[\"EPSG\",\"4326\"]]";

/// The node size SQLite gives a new R-tree in a file of 4096-byte pages (observed with SQLite 3.50 and 3.55).
const RTREE_NODE: usize = 1228;

/// A column type of OGC 12-128 Table 1 (Requirement 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DataType {
    /// 0 or 1, stored as an integer.
    Boolean,
    /// An 8-bit integer.
    TinyInt,
    /// A 16-bit integer.
    SmallInt,
    /// A 32-bit integer.
    MediumInt,
    /// A 64-bit integer.
    Integer,
    /// A 32-bit float, stored as a real.
    Float,
    /// A 64-bit float.
    Double,
    /// Text.
    Text,
    /// Bytes.
    Blob,
    /// `YYYY-MM-DD` text.
    Date,
    /// `YYYY-MM-DDTHH:MM:SS.SSSZ` text.
    DateTime,
}

impl DataType {
    /// The declared type as Table 1 names it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Boolean => "BOOLEAN",
            Self::TinyInt => "TINYINT",
            Self::SmallInt => "SMALLINT",
            Self::MediumInt => "MEDIUMINT",
            Self::Integer => "INTEGER",
            Self::Float => "FLOAT",
            Self::Double => "DOUBLE",
            Self::Text => "TEXT",
            Self::Blob => "BLOB",
            Self::Date => "DATE",
            Self::DateTime => "DATETIME",
        }
    }

    /// Every type of Table 1, in its order.
    pub const ALL: [Self; 11] = [
        Self::Boolean,
        Self::TinyInt,
        Self::SmallInt,
        Self::MediumInt,
        Self::Integer,
        Self::Float,
        Self::Double,
        Self::Text,
        Self::Blob,
        Self::Date,
        Self::DateTime,
    ];

    /// The type `name` declares, as [`DataType::name`] writes it, case ignored.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.name().eq_ignore_ascii_case(name))
    }
}

/// Whether a layer's geometries have z or m values (`gpkg_geometry_columns.z` and `m`, OGC 12-128 Table 6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Dimension {
    /// Never (0).
    #[default]
    Prohibited,
    /// Always (1).
    Mandatory,
    /// Either (2).
    Optional,
}

impl Dimension {
    fn code(self) -> i64 {
        match self {
            Self::Prohibited => 0,
            Self::Mandatory => 1,
            Self::Optional => 2,
        }
    }
}

#[derive(Clone, Debug)]
struct NewColumn {
    name: String,
    data_type: DataType,
    not_null: bool,
    unique: bool,
    default: Option<OwnedValue>,
}

#[derive(Clone, Debug)]
struct NewGeometry {
    column: String,
    kind: GeometryType,
    srs_id: i64,
    z: Dimension,
    m: Dimension,
}

/// A layer to create with [`Edit::create_layer`]: a feature layer with a geometry column, or an attribute
/// layer; columns are added in order, and `not_null`, `unique` and `default` apply to the column added last.
///
/// ```
/// # fn main() -> Result<(), geopkg::Error> {
/// use geopkg::{DataType, GeometryType, NewLayer};
/// let mut gpkg = geopkg::GeoPackage::new()?;
/// let mut edit = gpkg.edit()?;
/// edit.create_layer(
///     &NewLayer::features("parks", GeometryType::Polygon, 4326)
///         .column("name", DataType::Text)
///         .not_null()
///         .column("area", DataType::Double),
/// )?;
/// edit.commit()?;
/// assert_eq!(gpkg.layer("parks")?.geometry_type(), Some("POLYGON"));
/// # Ok(()) }
/// ```
#[derive(Clone, Debug)]
pub struct NewLayer {
    name: String,
    geometry: Option<NewGeometry>,
    columns: Vec<NewColumn>,
    spatial_index: bool,
    identifier: Option<String>,
    description: String,
    /// `not_null`, `unique` or `default` before any column.
    misplaced: bool,
}

impl NewLayer {
    /// A feature layer of `geometry_type` in spatial reference system `srs_id`, with the geometry column `geom`
    /// and a spatial index.
    pub fn features(name: &str, geometry_type: GeometryType, srs_id: i64) -> Self {
        Self {
            geometry: Some(NewGeometry {
                column: String::from("geom"),
                kind: geometry_type,
                srs_id,
                z: Dimension::Prohibited,
                m: Dimension::Prohibited,
            }),
            ..Self::attributes(name)
        }
    }

    /// An attribute layer: rows without geometry.
    pub fn attributes(name: &str) -> Self {
        Self {
            name: String::from(name),
            geometry: None,
            columns: Vec::new(),
            spatial_index: true,
            identifier: None,
            description: String::new(),
            misplaced: false,
        }
    }

    /// Adds a column.
    #[must_use]
    pub fn column(mut self, name: &str, data_type: DataType) -> Self {
        self.columns.push(NewColumn {
            name: String::from(name),
            data_type,
            not_null: false,
            unique: false,
            default: None,
        });
        self
    }

    fn last(&mut self) -> Option<&mut NewColumn> {
        let last = self.columns.last_mut();
        self.misplaced |= last.is_none();
        last
    }

    /// The column added last may not hold NULL.
    #[must_use]
    pub fn not_null(mut self) -> Self {
        if let Some(c) = self.last() {
            c.not_null = true;
        }
        self
    }

    /// No two rows may hold the same non-NULL value in the column added last.
    #[must_use]
    pub fn unique(mut self) -> Self {
        if let Some(c) = self.last() {
            c.unique = true;
        }
        self
    }

    /// The value the column added last takes when an insert leaves it out.
    #[must_use]
    pub fn default(mut self, value: Value<'_>) -> Self {
        if let Some(c) = self.last() {
            c.default = Some(OwnedValue::from_value(value));
        }
        self
    }

    /// Names the geometry column (`geom` by default).
    #[must_use]
    pub fn geometry_column(mut self, name: &str) -> Self {
        if let Some(g) = &mut self.geometry {
            g.column = String::from(name);
        }
        self
    }

    /// Whether geometries have z values (prohibited by default).
    #[must_use]
    pub fn z(mut self, z: Dimension) -> Self {
        if let Some(g) = &mut self.geometry {
            g.z = z;
        }
        self
    }

    /// Whether geometries have m values (prohibited by default).
    #[must_use]
    pub fn m(mut self, m: Dimension) -> Self {
        if let Some(g) = &mut self.geometry {
            g.m = m;
        }
        self
    }

    /// Whether a feature layer gets a spatial index (it does by default).
    #[must_use]
    pub fn spatial_index(mut self, on: bool) -> Self {
        self.spatial_index = on;
        self
    }

    /// The short name in `gpkg_contents.identifier` (the layer name by default).
    #[must_use]
    pub fn identifier(mut self, identifier: &str) -> Self {
        self.identifier = Some(String::from(identifier));
        self
    }

    /// The description in `gpkg_contents.description`.
    #[must_use]
    pub fn description(mut self, description: &str) -> Self {
        self.description = String::from(description);
        self
    }
}

impl Srs {
    /// A spatial reference system to add with [`Edit::add_srs`]: its id in this GeoPackage, name, defining
    /// organization (such as `EPSG`), the organization's code and the well-known text definition.
    pub fn new(id: i64, name: &str, organization: &str, organization_id: i64, definition: &str) -> Self {
        Self {
            id,
            name: String::from(name),
            organization: String::from(organization),
            organization_id,
            definition: String::from(definition),
        }
    }
}

impl GeoPackage {
    /// An empty GeoPackage 1.4 in memory: the required tables and spatial reference systems, no layers. Save it
    /// with [`GeoPackage::to_bytes`] after editing.
    ///
    /// # Errors
    ///
    /// None in practice; the error type is the crate's.
    pub fn new() -> Result<Self> {
        let db = Database::empty(PAGE_SIZE, USER_VERSION, APPLICATION_ID)?;
        let mut gpkg = Self::from_database(db)?;
        let mut edit = gpkg.edit()?;
        edit.create_core()?;
        edit.commit()?;
        Self::from_bytes(gpkg.to_bytes()?)
    }

    /// Creates a new GeoPackage file at `path` (see [`GeoPackage::new`]) and opens it. The file appears
    /// complete or not at all: it is written beside `path`, synced, then linked into place.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Io`] with `AlreadyExists` when `path` exists; other I/O errors.
    #[cfg(feature = "std")]
    pub fn create(path: impl AsRef<std::path::Path>) -> Result<Self> {
        use std::io::Write;
        let path = path.as_ref();
        let io = |e: std::io::Error| Error::new(ErrorKind::Io(e.kind()));
        if path.exists() {
            return Err(Error::new(ErrorKind::Io(std::io::ErrorKind::AlreadyExists)));
        }
        let bytes = Self::new()?.to_bytes()?;
        let mut name = path.file_name().map(std::ffi::OsString::from).unwrap_or_default();
        name.push(alloc::format!(".{}.tmp", std::process::id()));
        let temp = path.with_file_name(name);
        let written = (|| {
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
            // A hard link fails when the target exists: nothing is replaced.
            std::fs::hard_link(&temp, path)
        })();
        let _ = std::fs::remove_file(&temp);
        written.map_err(io)?;
        #[cfg(unix)]
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::File::open(dir).and_then(|d| d.sync_all()).map_err(io)?;
        }
        Self::open(path)
    }
}

/// Whether `name` is taken by a schema object (ASCII case-insensitive).
fn taken(db: &Database, name: &str) -> bool {
    db.tables().iter().any(|t| t.name().eq_ignore_ascii_case(name))
        || db.indexes.iter().any(|i| i.name.eq_ignore_ascii_case(name))
        || db.triggers.iter().any(|t| t.name.eq_ignore_ascii_case(name))
}

impl Edit<'_> {
    fn db_mut(&mut self) -> &mut Database {
        &mut self.work.db
    }

    /// Inserts a row into a table geopkg keeps itself.
    fn insert_row(&mut self, table: &str, values: &[(&str, Value<'_>)]) -> Result<i64> {
        let plan = self.plan(table, true)?;
        let given = Self::by_name(&plan, values).map_err(|e| e.in_table(table))?;
        self.insert_values(&plan, given).map_err(|e| e.in_table(table))
    }

    /// Adds a table to the schema with an automatic index per `PRIMARY KEY` (but an INTEGER one) and `UNIQUE`
    /// constraint, as SQLite does ("CREATE TABLE" §3.5, `lang_createtable.html`); with `AUTOINCREMENT`,
    /// `sqlite_sequence` too when missing.
    fn add_table(&mut self, name: &str, sql: &str, autoincrement: bool) -> Result<()> {
        let uniques = crate::sqlite::schema::parse(sql).map_or(0, |p| p.uniques.len());
        self.db_mut().add_schema("table", name, name, Some(false), Some(sql))?;
        for n in 1..=uniques {
            let index = alloc::format!("sqlite_autoindex_{name}_{n}");
            self.db_mut().add_schema("index", &index, name, Some(true), None)?;
        }
        if autoincrement && !taken(&self.work.db, "sqlite_sequence") {
            self.db_mut().add_schema(
                "table",
                "sqlite_sequence",
                "sqlite_sequence",
                Some(false),
                Some("CREATE TABLE sqlite_sequence(name,seq)"),
            )?;
        }
        self.reload()
    }

    /// Reads the schema and layers again after a schema change.
    fn reload(&mut self) -> Result<()> {
        self.work.db.reload_schema()?;
        self.work.layers = read_layers(&self.work.db)?;
        // A created layer's spatial index is written at commit: until then its reads scan.
        let created = &self.created;
        for info in self.work.layers.iter_mut().flatten() {
            if created.contains(&info.name.to_ascii_lowercase()) {
                info.rtree = None;
            }
        }
        self.plans.clear();
        Ok(())
    }

    /// The tables and spatial reference systems of an empty GeoPackage.
    pub(super) fn create_core(&mut self) -> Result<()> {
        self.write(|e| {
            e.add_table("gpkg_spatial_ref_sys", SPATIAL_REF_SYS, false)?;
            e.add_table("gpkg_contents", CONTENTS, false)?;
            e.add_table("gpkg_geometry_columns", GEOMETRY_COLUMNS, false)?;
            let rows: [(&str, i64, &str, i64, &str, &str); 3] = [
                (
                    "Undefined Cartesian SRS",
                    -1,
                    "NONE",
                    -1,
                    "undefined",
                    "undefined Cartesian coordinate reference system",
                ),
                (
                    "Undefined geographic SRS",
                    0,
                    "NONE",
                    0,
                    "undefined",
                    "undefined geographic coordinate reference system",
                ),
                (
                    "WGS 84 geodetic",
                    4326,
                    "EPSG",
                    4326,
                    WGS84,
                    "longitude/latitude coordinates in decimal degrees on the WGS 84 spheroid",
                ),
            ];
            for (name, id, org, code, definition, description) in rows {
                e.insert_row(
                    "gpkg_spatial_ref_sys",
                    &[
                        ("srs_name", name.into()),
                        ("srs_id", id.into()),
                        ("organization", org.into()),
                        ("organization_coordsys_id", code.into()),
                        ("definition", definition.into()),
                        ("description", description.into()),
                    ],
                )?;
            }
            Ok(())
        })
    }

    /// The `gpkg_spatial_ref_sys` row of `id`: (name, organization, code, definition).
    fn srs(&self, id: i64) -> Result<Option<Srs>> {
        let db = &self.work.db;
        let Ok(t) = db.table("gpkg_spatial_ref_sys") else { return Ok(None) };
        for row in db.rows(t)? {
            let row = row?;
            if row.get_by_name("srs_id")?.as_i64() != Some(id) {
                continue;
            }
            let s = |c: &str| {
                row.get_by_name(c).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
            };
            return Ok(Some(Srs {
                id,
                name: s("srs_name"),
                organization: s("organization"),
                organization_id: row.get_by_name("organization_coordsys_id")?.as_i64().unwrap_or(0),
                definition: s("definition"),
            }));
        }
        Ok(None)
    }

    /// Adds a spatial reference system to `gpkg_spatial_ref_sys`; one with the same id and definition is
    /// already there and nothing is written.
    ///
    /// ```
    /// # fn main() -> Result<(), geopkg::Error> {
    /// # let wkt = "PROJCS[\"ETRS89 / UTM zone 32N\"]";
    /// let mut gpkg = geopkg::GeoPackage::new()?;
    /// let mut edit = gpkg.edit()?;
    /// edit.add_srs(&geopkg::Srs::new(25832, "ETRS89 / UTM zone 32N", "EPSG", 25832, wkt))?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// [`ErrorKind::InvalidLayer`] when the id exists with another definition or the GeoPackage has no
    /// `gpkg_spatial_ref_sys` table.
    pub fn add_srs(&mut self, srs: &Srs) -> Result<()> {
        self.check()?;
        if self.work.db.table("gpkg_spatial_ref_sys").is_err() {
            return Err(Error::new(ErrorKind::InvalidLayer("the file has no gpkg_spatial_ref_sys table")));
        }
        if let Some(existing) = self.srs(srs.id)? {
            if existing.definition == srs.definition
                && existing.organization.eq_ignore_ascii_case(&srs.organization)
                && existing.organization_id == srs.organization_id
            {
                return Ok(());
            }
            return Err(Error::new(ErrorKind::InvalidLayer("the srs id exists with another definition"))
                .in_table("gpkg_spatial_ref_sys")
                .in_row(srs.id));
        }
        self.insert_row(
            "gpkg_spatial_ref_sys",
            &[
                ("srs_name", srs.name.as_str().into()),
                ("srs_id", srs.id.into()),
                ("organization", srs.organization.as_str().into()),
                ("organization_coordsys_id", srs.organization_id.into()),
                ("definition", srs.definition.as_str().into()),
            ],
        )?;
        Ok(())
    }

    /// Creates a layer: its table, its `gpkg_contents` and `gpkg_geometry_columns` rows, and, for a feature
    /// layer with a spatial index, the R-tree with its triggers and `gpkg_extensions` row. Rows inserted into
    /// it in this edit are not in the commit's changeset (geodiff diffs only tables both files have); its
    /// spatial index is written packed at commit, and reads of the layer scan until then.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::InvalidLayer`] (the error's object names what) when the name is empty, taken by a table,
    /// view, index or trigger, or starts with `sqlite_`, `gpkg_` or `rtree_`; when two columns share a name or a
    /// column takes `fid` or the geometry column's name; when `not_null`, `unique` or `default` came before any
    /// column; when the file is not a GeoPackage. [`ErrorKind::NoSuchSrs`] for an unknown srs id. Nothing is
    /// written then.
    pub fn create_layer(&mut self, layer: &NewLayer) -> Result<()> {
        self.check()?;
        self.check_layer(layer).map_err(|e| e.in_table(&layer.name))?;
        self.write(|e| e.write_layer(layer)).map_err(|e| e.in_table(&layer.name))
    }

    fn check_layer(&self, layer: &NewLayer) -> Result<()> {
        let invalid = |why, what: &str| Err(Error::new(ErrorKind::InvalidLayer(why)).in_object(what));
        let db = &self.work.db;
        let name = layer.name.as_str();
        if name.is_empty() {
            return invalid("a layer needs a name", name);
        }
        let lower = name.to_ascii_lowercase();
        if ["sqlite_", "gpkg_", "rtree_"].iter().any(|p| lower.starts_with(p)) {
            return invalid("names starting with sqlite_, gpkg_ or rtree_ are reserved", name);
        }
        if taken(db, name) {
            return invalid("the name is taken", name);
        }
        if layer.misplaced {
            return invalid("not_null, unique and default apply to a column added before them", name);
        }
        if db.table("gpkg_contents").is_err() || db.table("gpkg_spatial_ref_sys").is_err() {
            return invalid("the file is not a GeoPackage (no gpkg_contents or gpkg_spatial_ref_sys)", name);
        }
        let mut seen: Vec<String> = alloc::vec![String::from("fid")];
        if let Some(g) = &layer.geometry {
            if g.column.is_empty() || g.column.eq_ignore_ascii_case("fid") {
                return invalid("the geometry column needs a name other than fid", &g.column);
            }
            seen.push(g.column.to_ascii_lowercase());
            if self.srs(g.srs_id)?.is_none() {
                return Err(Error::new(ErrorKind::NoSuchSrs(g.srs_id)));
            }
            if layer.spatial_index {
                let rtree = alloc::format!("rtree_{name}_{}", g.column);
                for suffix in ["", "_node", "_rowid", "_parent"] {
                    if taken(db, &alloc::format!("{rtree}{suffix}")) {
                        return invalid("the spatial index's name is taken", &rtree);
                    }
                }
            }
        }
        for c in &layer.columns {
            let lower = c.name.to_ascii_lowercase();
            if c.name.is_empty() || seen.contains(&lower) {
                return invalid("column names must be unique and not fid or the geometry column's", &c.name);
            }
            seen.push(lower);
        }
        Ok(())
    }

    fn write_layer(&mut self, layer: &NewLayer) -> Result<()> {
        let name = layer.name.as_str();
        let mut sql = alloc::format!(
            "CREATE TABLE {} ({} INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL",
            ident(name),
            ident("fid")
        );
        if let Some(g) = &layer.geometry {
            let _ = write!(sql, ", {} {}", ident(&g.column), g.kind.name());
        }
        for c in &layer.columns {
            let _ = write!(sql, ", {} {}", ident(&c.name), c.data_type.name());
            if c.not_null {
                sql.push_str(" NOT NULL");
            }
            if let Some(d) = &c.default {
                sql.push_str(" DEFAULT ");
                sql.push_str(&literal(d.as_value()));
            }
            if c.unique {
                sql.push_str(" UNIQUE");
            }
        }
        sql.push(')');
        self.created.insert(name.to_ascii_lowercase());
        self.add_table(name, &sql, true)?;
        let identifier = layer.identifier.as_deref().unwrap_or(name);
        let now = super::edit::now().unwrap_or_else(|| String::from("1970-01-01T00:00:00.000Z"));
        let (kind, srs) = match &layer.geometry {
            Some(g) => ("features", Value::Integer(g.srs_id)),
            None => ("attributes", Value::Null),
        };
        self.insert_row(
            "gpkg_contents",
            &[
                ("table_name", name.into()),
                ("data_type", kind.into()),
                ("identifier", identifier.into()),
                ("description", layer.description.as_str().into()),
                ("last_change", now.as_str().into()),
                ("srs_id", srs),
            ],
        )?;
        if let Some(g) = &layer.geometry {
            self.write_geometry(name, g, layer.spatial_index)?;
        }
        self.reload()
    }

    fn write_geometry(&mut self, name: &str, g: &NewGeometry, spatial_index: bool) -> Result<()> {
        if self.work.db.table("gpkg_geometry_columns").is_err() {
            self.add_table("gpkg_geometry_columns", GEOMETRY_COLUMNS, false)?;
        }
        self.insert_row(
            "gpkg_geometry_columns",
            &[
                ("table_name", name.into()),
                ("column_name", g.column.as_str().into()),
                ("geometry_type_name", g.kind.name().into()),
                ("srs_id", g.srs_id.into()),
                ("z", g.z.code().into()),
                ("m", g.m.code().into()),
            ],
        )?;
        if g.kind.is_extension() {
            let extension = alloc::format!("gpkg_geom_{}", g.kind.name());
            self.extension(
                name,
                &g.column,
                &extension,
                "http://www.geopackage.org/spec/#extension_geometry_types",
                "read-write",
            )?;
        }
        if spatial_index {
            self.write_rtree(name, &g.column)?;
        }
        Ok(())
    }

    /// A row of `gpkg_extensions`, creating the table when missing.
    fn extension(
        &mut self,
        table: &str,
        column: &str,
        extension: &str,
        definition: &str,
        scope: &str,
    ) -> Result<()> {
        if self.work.db.table("gpkg_extensions").is_err() {
            self.add_table("gpkg_extensions", EXTENSIONS, false)?;
        }
        self.insert_row(
            "gpkg_extensions",
            &[
                ("table_name", table.into()),
                ("column_name", column.into()),
                ("extension_name", extension.into()),
                ("definition", definition.into()),
                ("scope", scope.into()),
            ],
        )?;
        Ok(())
    }

    /// The R-tree of Annex F.3 for GeoPackage 1.4: the virtual table, its shadow tables (rtree.html §7.1) with
    /// an empty root node, and the seven triggers.
    fn write_rtree(&mut self, table: &str, column: &str) -> Result<()> {
        let rtree = alloc::format!("rtree_{table}_{column}");
        let db = self.db_mut();
        db.add_schema(
            "table",
            &rtree,
            &rtree,
            None,
            Some(&alloc::format!(
                "CREATE VIRTUAL TABLE {} USING rtree(id, minx, maxx, miny, maxy)",
                ident(&rtree)
            )),
        )?;
        for (suffix, columns) in [
            ("rowid", "rowid INTEGER PRIMARY KEY,nodeno"),
            ("node", "nodeno INTEGER PRIMARY KEY,data"),
            ("parent", "nodeno INTEGER PRIMARY KEY,parentnode"),
        ] {
            let shadow = alloc::format!("{rtree}_{suffix}");
            let sql = alloc::format!("CREATE TABLE {}({columns})", ident(&shadow));
            db.add_schema("table", &shadow, &shadow, Some(false), Some(&sql))?;
        }
        let (t, c, r, i) = (ident(table), ident(column), ident(&rtree), ident("fid"));
        let boxed =
            alloc::format!("NEW.{i}, ST_MinX(NEW.{c}), ST_MaxX(NEW.{c}), ST_MinY(NEW.{c}), ST_MaxY(NEW.{c})");
        let triggers = [
            (
                "insert",
                alloc::format!(
                    "AFTER INSERT ON {t} WHEN (new.{c} NOT NULL AND NOT ST_IsEmpty(NEW.{c})) BEGIN INSERT OR REPLACE INTO {r} VALUES ({boxed}); END"
                ),
            ),
            (
                "update2",
                alloc::format!(
                    "AFTER UPDATE OF {c} ON {t} WHEN OLD.{i} = NEW.{i} AND (NEW.{c} ISNULL OR ST_IsEmpty(NEW.{c})) BEGIN DELETE FROM {r} WHERE id = OLD.{i}; END"
                ),
            ),
            (
                "update4",
                alloc::format!(
                    "AFTER UPDATE ON {t} WHEN OLD.{i} != NEW.{i} AND (NEW.{c} ISNULL OR ST_IsEmpty(NEW.{c})) BEGIN DELETE FROM {r} WHERE id IN (OLD.{i}, NEW.{i}); END"
                ),
            ),
            (
                "update5",
                alloc::format!(
                    "AFTER UPDATE ON {t} WHEN OLD.{i} != NEW.{i} AND (NEW.{c} NOTNULL AND NOT ST_IsEmpty(NEW.{c})) BEGIN DELETE FROM {r} WHERE id = OLD.{i}; INSERT OR REPLACE INTO {r} VALUES ({boxed}); END"
                ),
            ),
            (
                "update6",
                alloc::format!(
                    "AFTER UPDATE OF {c} ON {t} WHEN OLD.{i} = NEW.{i} AND (NEW.{c} NOTNULL AND NOT ST_IsEmpty(NEW.{c})) AND (OLD.{c} NOTNULL AND NOT ST_IsEmpty(OLD.{c})) BEGIN UPDATE {r} SET minx = ST_MinX(NEW.{c}), maxx = ST_MaxX(NEW.{c}), miny = ST_MinY(NEW.{c}), maxy = ST_MaxY(NEW.{c}) WHERE id = NEW.{i}; END"
                ),
            ),
            (
                "update7",
                alloc::format!(
                    "AFTER UPDATE OF {c} ON {t} WHEN OLD.{i} = NEW.{i} AND (NEW.{c} NOTNULL AND NOT ST_IsEmpty(NEW.{c})) AND (OLD.{c} ISNULL OR ST_IsEmpty(OLD.{c})) BEGIN INSERT INTO {r} VALUES ({boxed}); END"
                ),
            ),
            (
                "delete",
                alloc::format!(
                    "AFTER DELETE ON {t} WHEN old.{c} NOT NULL BEGIN DELETE FROM {r} WHERE id = OLD.{i}; END"
                ),
            ),
        ];
        for (suffix, body) in triggers {
            let trigger = alloc::format!("{rtree}_{suffix}");
            let sql = alloc::format!("CREATE TRIGGER {} {body}", ident(&trigger));
            db.add_schema("trigger", &trigger, table, None, Some(&sql))?;
        }
        self.reload()?;
        // The root node: depth 0, no cells.
        let node = self.work.db.table(&alloc::format!("{rtree}_node"))?.clone();
        let values = [OwnedValue::Integer(1), OwnedValue::Blob(alloc::vec![0; RTREE_NODE])];
        self.work.db.put_row(node.root, &[], node.rowid_alias(), 1, &values, None)?;
        self.extension(
            table,
            column,
            "gpkg_rtree_index",
            "http://www.geopackage.org/spec/#extension_rtree",
            "write-only",
        )
    }
}
