//! Validation against OGC 12-128 (GeoPackage Encoding Standard 1.4.0, with the rules of the version a file
//! declares).
//!
//! Checked: the SQLite container (Requirements 2, 3, 5, 6, 7), spatial reference systems (10, 11), contents (13
//! to 16, 18), features (19, 21 to 33, 146, 152), attributes (118, 119), the extension mechanism (58, 61, 62,
//! 64, 68) and the R-tree spatial index (75 to 77), the index's entries against its table's geometries
//! included. Requirements 146 and 152 apply from 1.3 (`user_version` 10300); the R-tree's update triggers are
//! `_update1` to `_update4` before 1.4 and `_update2`, `_update4` to `_update7` from 1.4 (Annex F.3).
//!
//! Tables are compared column by column (name, declared type, NOT NULL, primary key) with Annex C; other columns
//! are allowed, as extensions may add them (Requirement 58). Triggers are recognised by name and table. What
//! the file holds and geopkg does not check (tiles, gridded coverages, metadata, schema, the CRS WKT extension,
//! related tables, views, other extensions) is listed in [`Report::unchecked`].

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

use super::create::{CONTENTS, EXTENSIONS, GEOMETRY_COLUMNS, SPATIAL_REF_SYS};
use super::{GeoPackage, rtree};
use crate::geometry::{Envelope, Geometry, GeometryType};
use crate::sqlite::{Database, Table, TableKind, schema};
use crate::value::Value;

/// Findings about rows kept per requirement and table; the rest are counted in [`Report::omitted`].
const PER_TABLE: usize = 10;

/// The extension names of the author gpkg that OGC 12-128 and its extensions define, `gpkg_geom_<TYPE>` aside
/// (Requirement 62).
const GPKG_EXTENSIONS: [&str; 11] = [
    "rtree_index",
    "crs_wkt",
    "crs_wkt_1_1",
    "metadata",
    "schema",
    "webp",
    "zoom_other",
    "2d_gridded_coverage",
    "related_tables",
    "geometry_type_trigger",
    "srs_id_trigger",
];

/// `application_id` of a GeoPackage (Requirement 2) and of the 1.0 and 1.1 drafts ("GP10", "GP11").
const GPKG: u32 = 0x4750_4B47;
const GP10: u32 = 0x4750_3130;
const GP11: u32 = 0x4750_3131;

/// The result of [`GeoPackage::validate`]: the findings, and what geopkg did not check.
#[derive(Clone, Debug, Default)]
pub struct Report {
    findings: Vec<Finding>,
    unchecked: Vec<String>,
    omitted: usize,
    version: u32,
}

impl Report {
    /// Whether no requirement that geopkg checks is broken.
    pub fn is_conforming(&self) -> bool {
        self.findings.is_empty() && self.omitted == 0
    }

    /// The broken requirements, in the order they were found.
    pub fn findings(&self) -> &[Finding] {
        &self.findings
    }

    /// The parts of the file geopkg does not check, one sentence each.
    pub fn unchecked(&self) -> &[String] {
        &self.unchecked
    }

    /// Findings about further rows of a table and requirement past the first ten, which are not kept.
    pub fn omitted(&self) -> usize {
        self.omitted
    }

    /// The version the file was checked as: `user_version`, such as 10400 for 1.4.0.
    pub fn version(&self) -> u32 {
        self.version
    }
}

impl fmt::Display for Report {
    /// One line per finding, then one per unchecked part.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let v = self.version;
        if self.is_conforming() {
            writeln!(f, "conforms to GeoPackage {}.{}.{}", v / 10000, v / 100 % 100, v % 100)?;
        }
        for finding in &self.findings {
            writeln!(f, "{finding}")?;
        }
        if self.omitted > 0 {
            writeln!(f, "{} more findings about rows omitted", self.omitted)?;
        }
        for part in &self.unchecked {
            writeln!(f, "not checked: {}", Escaped(part))?;
        }
        Ok(())
    }
}

/// Text from the file with its control characters escaped, so a hostile name cannot forge a line of a report
/// or send a terminal escape sequence.
struct Escaped<'a>(&'a str);

impl fmt::Display for Escaped<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use core::fmt::Write as _;
        for c in self.0.chars() {
            if c.is_control() {
                write!(f, "{}", c.escape_default())?;
            } else {
                f.write_char(c)?;
            }
        }
        Ok(())
    }
}

/// One broken requirement: where, why, and how to fix it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    requirement: u16,
    table: Option<String>,
    column: Option<String>,
    row: Option<i64>,
    page: Option<u32>,
    message: String,
    fix: &'static str,
}

impl Finding {
    fn new(requirement: u16, message: impl Into<String>, fix: &'static str) -> Self {
        Self { requirement, table: None, column: None, row: None, page: None, message: message.into(), fix }
    }

    fn table(mut self, table: &str) -> Self {
        self.table = Some(table.into());
        self
    }

    fn column(mut self, column: &str) -> Self {
        self.column = Some(column.into());
        self
    }

    fn row(mut self, row: i64) -> Self {
        self.row = Some(row);
        self
    }

    /// The number of the requirement of OGC 12-128 that is broken.
    pub fn requirement(&self) -> u16 {
        self.requirement
    }

    /// The table concerned, if one is.
    pub fn table_name(&self) -> Option<&str> {
        self.table.as_deref()
    }

    /// The column concerned, if one is.
    pub fn column_name(&self) -> Option<&str> {
        self.column.as_deref()
    }

    /// The rowid of the row concerned, if one is.
    pub fn row_id(&self) -> Option<i64> {
        self.row
    }

    /// The database page concerned, if one is.
    pub fn page(&self) -> Option<u32> {
        self.page
    }

    /// What is wrong.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// How to make it right.
    pub fn fix(&self) -> &str {
        self.fix
    }
}

impl fmt::Display for Finding {
    /// `Requirement N (table t, row r, column c, page p): message. Fix: fix`, on one line: control characters
    /// in names and messages taken from the file are escaped.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Requirement {}", self.requirement)?;
        let mut parts: Vec<String> = Vec::new();
        if let Some(t) = &self.table {
            parts.push(format!("table {}", Escaped(t)));
        }
        if let Some(r) = self.row {
            parts.push(format!("row {r}"));
        }
        if let Some(c) = &self.column {
            parts.push(format!("column {}", Escaped(c)));
        }
        if let Some(p) = self.page {
            parts.push(format!("page {p}"));
        }
        if !parts.is_empty() {
            write!(f, " ({})", parts.join(", "))?;
        }
        write!(f, ": {}. Fix: {}", Escaped(&self.message), self.fix)
    }
}

impl GeoPackage {
    /// Checks the GeoPackage against OGC 12-128, under the rules of the version it declares, and reports every
    /// broken requirement with where and how to fix it.
    ///
    /// ```
    /// # fn main() -> Result<(), geopkg::Error> {
    /// let gpkg = geopkg::GeoPackage::open("tests/data/points.gpkg")?;
    /// let report = gpkg.validate();
    /// assert!(report.is_conforming(), "{report}");
    /// # Ok(()) }
    /// ```
    pub fn validate(&self) -> Report {
        validate(&self.db)
    }
}

/// Checks a database as a GeoPackage, for files [`GeoPackage`] refuses to open; see [`GeoPackage::validate`].
pub fn validate(db: &Database) -> Report {
    let mut v = Validator { db, version: 10400, report: Report::default(), counts: BTreeMap::new() };
    v.header();
    v.container();
    let srs = v.spatial_ref_sys();
    let contents = v.contents(&srs);
    let extensions = v.extensions();
    v.features(&contents, &srs, &extensions);
    v.attributes(&contents);
    v.unchecked_tables();
    v.report.version = v.version;
    v.report
}

/// A row of `gpkg_contents`.
struct Content {
    name: String,
    kind: String,
    srs: Option<i64>,
}

/// A row of `gpkg_extensions`.
struct Extension {
    table: Option<String>,
    column: Option<String>,
    name: String,
}

struct Validator<'d> {
    db: &'d Database,
    version: u32,
    report: Report,
    counts: BTreeMap<(u16, String), usize>,
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

impl<'d> Validator<'d> {
    fn find(&mut self, f: Finding) {
        if f.row.is_some() {
            let n = self.counts.entry((f.requirement, f.table.clone().unwrap_or_default())).or_default();
            *n += 1;
            if *n > PER_TABLE {
                self.report.omitted += 1;
                return;
            }
        }
        self.report.findings.push(f);
    }

    fn unchecked(&mut self, part: String) {
        if !self.report.unchecked.contains(&part) {
            self.report.unchecked.push(part);
        }
    }

    fn table(&self, name: &str) -> Option<&'d Table> {
        self.db.tables().iter().find(|t| same(t.name(), name))
    }

    /// The rows of a table, each a list of values by column name; a damaged table ends the list where the
    /// damage starts (Requirement 6 reports it).
    fn rows(&self, table: &'d Table, columns: &[&str]) -> Vec<(i64, Vec<OwnedCell>)> {
        let Ok(rows) = self.db.rows(table) else { return Vec::new() };
        let mut out = Vec::new();
        for row in rows {
            let Ok(row) = row else { break };
            let cells = columns
                .iter()
                .map(|c| row.get_by_name(c).map_or(OwnedCell::Null, |v| OwnedCell::from(&v)))
                .collect();
            out.push((row.rowid(), cells));
        }
        out
    }

    /// Requirement 2: the application id and version.
    fn header(&mut self) {
        let h = self.db.header();
        match h.application_id {
            GPKG => {
                let v = h.user_version;
                if (10200..100_000).contains(&v) {
                    self.version = v;
                } else {
                    self.find(Finding::new(
                        2,
                        format!("user_version is {v}, not a GeoPackage version such as 10400 for 1.4.0"),
                        "set PRAGMA user_version to the version the file follows",
                    ));
                }
            }
            GP10 | GP11 => {
                self.version = 10200;
                self.unchecked(String::from(
                    "the file declares GeoPackage 1.0 or 1.1 (application_id GP10 or GP11): checked under 1.2's rules",
                ));
            }
            other => self.find(Finding::new(
                2,
                format!("application_id is 0x{other:08X}, not 0x47504B47 (\"GPKG\")"),
                "set PRAGMA application_id to 1196444487",
            )),
        }
    }

    /// Requirements 3, 6, 7: the file name and SQLite's own checks.
    fn container(&mut self) {
        #[cfg(feature = "std")]
        if let Some(path) = &self.db.path {
            if path.extension().and_then(|e| e.to_str()) != Some("gpkg") {
                self.find(Finding::new(3, "the file name does not end in .gpkg", "rename the file"));
            }
        }
        let db = self.db;
        for e in db.integrity_check() {
            let fix = if matches!(e.kind(), crate::ErrorKind::InvalidRTree(_)) {
                "drop the spatial index and create it again"
            } else {
                "restore the file from a copy, or rebuild it with VACUUM"
            };
            let mut f = Finding::new(6, e.kind().to_string(), fix);
            f.table = e.table().map(String::from);
            f.row = e.row();
            f.page = e.page();
            f.column = e.object().map(String::from);
            self.report.findings.push(f);
        }
        for e in db.foreign_key_check() {
            let mut f = Finding::new(
                7,
                format!("a foreign key names no row of {}", e.object().unwrap_or("its parent table")),
                "add the parent row, or correct or delete the child row",
            );
            f.table = e.table().map(String::from);
            f.row = e.row();
            self.find(f);
        }
    }

    /// Compares a table with its Annex C definition; `None` when it is missing.
    fn definition(&mut self, requirement: u16, name: &str, ddl: &str) -> Option<&'d Table> {
        let Some(table) = self.table(name) else {
            self.find(
                Finding::new(requirement, "the table is missing", "create it as Annex C defines it")
                    .table(name),
            );
            return None;
        };
        let Some(want) = schema::parse(ddl) else { return Some(table) };
        let fix = "define the table as Annex C does";
        if table.kind() != TableKind::Table {
            self.find(Finding::new(requirement, "this is not an ordinary table", fix).table(name));
            return None;
        }
        for (i, w) in want.columns.iter().enumerate() {
            let Some(j) = table.column(w.name()) else {
                self.find(
                    Finding::new(requirement, "the column is missing", fix).table(name).column(w.name()),
                );
                continue;
            };
            let Some(got) = table.columns().get(j) else { continue };
            if !same(got.declared_type(), w.declared_type()) {
                let m = format!("declared {}, not {}", got.declared_type(), w.declared_type());
                self.find(Finding::new(requirement, m, fix).table(name).column(w.name()));
            }
            let want_pk = want.primary_key.contains(&i);
            if want_pk != table.primary_key().contains(&j) {
                let m = if want_pk { "not part of the primary key" } else { "part of the primary key" };
                self.find(Finding::new(requirement, m, fix).table(name).column(w.name()));
            }
            // An INTEGER PRIMARY KEY is never NULL, declared so or not.
            let alias = want.rowid_alias == Some(i);
            if w.not_null && !got.not_null && !alias {
                self.find(
                    Finding::new(requirement, "not declared NOT NULL", fix).table(name).column(w.name()),
                );
            }
        }
        Some(table)
    }

    /// Requirements 10, 11: `gpkg_spatial_ref_sys` and its three required rows. Returns the ids.
    fn spatial_ref_sys(&mut self) -> BTreeSet<i64> {
        let mut ids = BTreeSet::new();
        let Some(table) = self.definition(10, "gpkg_spatial_ref_sys", SPATIAL_REF_SYS) else { return ids };
        let rows = self.rows(table, &["srs_id", "organization", "organization_coordsys_id", "definition"]);
        let mut found = BTreeMap::new();
        for (_, cells) in rows {
            let [id, org, org_id, def] = cells.as_slice() else { continue };
            let OwnedCell::Integer(id) = id else { continue };
            ids.insert(*id);
            found.insert(*id, (cell_text(org), cell_int(org_id), cell_text(def)));
        }
        let fix = "insert the row Table 4 of OGC 12-128 lists";
        for (id, org, org_id, undefined) in
            [(-1, "NONE", -1, true), (0, "NONE", 0, true), (4326, "EPSG", 4326, false)]
        {
            let m = match found.get(&id) {
                None => format!("no row for srs_id {id}"),
                Some((o, oid, def)) => {
                    let right = o.as_deref().is_some_and(|o| same(o, org))
                        && *oid == Some(org_id)
                        && (!undefined || def.as_deref() == Some("undefined"));
                    if right {
                        continue;
                    }
                    if undefined {
                        format!("srs_id {id} is not organization NONE, id {org_id}, definition 'undefined'")
                    } else {
                        String::from("srs_id 4326 is not EPSG 4326")
                    }
                }
            };
            self.find(Finding::new(11, m, fix).table("gpkg_spatial_ref_sys"));
        }
        if table.column("definition_12_063").is_some() {
            self.unchecked(String::from("the CRS WKT extension (definition_12_063)"));
        }
        ids
    }

    /// Requirements 13 to 16, 18, 118: `gpkg_contents`.
    fn contents(&mut self, srs: &BTreeSet<i64>) -> Vec<Content> {
        let mut out = Vec::new();
        let Some(table) = self.definition(13, "gpkg_contents", CONTENTS) else { return out };
        let rows = self.rows(table, &["table_name", "data_type", "last_change", "srs_id"]);
        let t = "gpkg_contents";
        for (rowid, cells) in rows {
            let [name, kind, last_change, srs_id] = cells.as_slice() else { continue };
            let name = cell_text(name).unwrap_or_default();
            let kind = cell_text(kind).unwrap_or_default();
            let srs_id = cell_int(srs_id);
            let present =
                self.table(&name).is_some_and(|t| matches!(t.kind(), TableKind::Table | TableKind::View));
            if !present {
                let m = format!("table_name {name} is not a table or view");
                self.find(Finding::new(14, m, "create the table, or delete the row").table(t).row(rowid));
            }
            if !cell_text(last_change).is_some_and(|d| datetime(&d, true)) {
                let m = "last_change is not a time of the form YYYY-MM-DDTHH:MM:SS.SSSZ";
                self.find(
                    Finding::new(15, m, "set last_change to the time of the last change, in UTC")
                        .table(t)
                        .row(rowid),
                );
            }
            if let Some(id) = srs_id {
                if !srs.contains(&id) {
                    let m = format!("srs_id {id} is not in gpkg_spatial_ref_sys");
                    self.find(
                        Finding::new(16, m, "add the reference system, or correct srs_id")
                            .table(t)
                            .row(rowid),
                    );
                }
            }
            for (lower, requirement) in [("features", 18), ("attributes", 118)] {
                if same(&kind, lower) && kind != lower {
                    let m = format!("data_type {kind} is not lowercase");
                    self.find(
                        Finding::new(requirement, m, "write data_type in lowercase").table(t).row(rowid),
                    );
                }
            }
            match kind.to_ascii_lowercase().as_str() {
                "features" | "attributes" => {}
                "tiles" => self.unchecked(format!("tiles table {name} (Requirements 33 to 57)")),
                other => self.unchecked(format!("{other} table {name}")),
            }
            out.push(Content { name, kind: kind.to_ascii_lowercase(), srs: srs_id });
        }
        out
    }

    /// Requirements 58, 61, 62, 64: `gpkg_extensions`.
    fn extensions(&mut self) -> Vec<Extension> {
        let mut out = Vec::new();
        if self.table("gpkg_extensions").is_none() {
            return out;
        }
        let Some(table) = self.definition(58, "gpkg_extensions", EXTENSIONS) else { return out };
        let t = "gpkg_extensions";
        for (rowid, cells) in self.rows(table, &["table_name", "column_name", "extension_name", "scope"]) {
            let [tn, cn, en, scope] = cells.as_slice() else { continue };
            let (tn, cn, name) = (cell_text(tn), cell_text(cn), cell_text(en).unwrap_or_default());
            match (&tn, &cn) {
                (None, Some(c)) => {
                    let m = format!("column_name {c} without a table_name");
                    self.find(
                        Finding::new(61, m, "set column_name to NULL, or name the table").table(t).row(rowid),
                    );
                }
                (Some(tn), Some(c)) if self.table(tn).is_none_or(|x| x.column(c).is_none()) => {
                    let m = format!("{tn} has no column {c}");
                    self.find(Finding::new(61, m, "correct table_name and column_name").table(t).row(rowid));
                }
                _ => {}
            }
            if !extension_name(&name) {
                let m = format!(
                    "{name} is not an extension name of the form <author>_<name>, or not one of gpkg's"
                );
                self.find(Finding::new(62, m, "correct extension_name").table(t).row(rowid));
            }
            let scope = cell_text(scope).unwrap_or_default();
            if scope != "read-write" && scope != "write-only" {
                let m = format!("scope {scope} is neither read-write nor write-only");
                self.find(Finding::new(64, m, "set scope to read-write or write-only").table(t).row(rowid));
            }
            let known = name == "gpkg_rtree_index"
                || name.strip_prefix("gpkg_geom_").and_then(GeometryType::from_name).is_some();
            if !known {
                let on = tn.as_deref().map(|t| format!(" on {t}")).unwrap_or_default();
                self.unchecked(format!("extension {name}{on}"));
            }
            out.push(Extension { table: tn, column: cn, name });
        }
        out
    }

    /// Requirements 19, 21 to 33, 68, 75 to 77, 146, 152: feature tables, their geometries and indexes.
    fn features(&mut self, contents: &[Content], srs: &BTreeSet<i64>, extensions: &[Extension]) {
        let layers: Vec<&Content> = contents.iter().filter(|c| c.kind == "features").collect();
        let present = self.table("gpkg_geometry_columns").is_some();
        if layers.is_empty() && !present {
            return;
        }
        let Some(table) = self.definition(21, "gpkg_geometry_columns", GEOMETRY_COLUMNS) else { return };
        let t = "gpkg_geometry_columns";
        let mut columns: Vec<GeometryColumn> = Vec::new();
        let names = ["table_name", "column_name", "geometry_type_name", "srs_id", "z", "m"];
        for (rowid, cells) in self.rows(table, &names) {
            let [tn, cn, kind, srs_id, z, m] = cells.as_slice() else { continue };
            let c = GeometryColumn {
                table: cell_text(tn).unwrap_or_default(),
                column: cell_text(cn).unwrap_or_default(),
                kind: cell_text(kind).unwrap_or_default(),
                srs: cell_int(srs_id).unwrap_or_default(),
                z: cell_int(z).unwrap_or(-1),
                m: cell_int(m).unwrap_or(-1),
            };
            if !layers.iter().any(|l| same(&l.name, &c.table)) {
                let m = format!("{} is not a features table of gpkg_contents", c.table);
                self.find(
                    Finding::new(23, m, "add its gpkg_contents row, or delete this one").table(t).row(rowid),
                );
            }
            if self.table(&c.table).is_none_or(|x| x.column(&c.column).is_none()) {
                let m = format!("{} has no column {}", c.table, c.column);
                self.find(Finding::new(24, m, "correct column_name").table(t).row(rowid));
            }
            if !srs.contains(&c.srs) {
                let m = format!("srs_id {} is not in gpkg_spatial_ref_sys", c.srs);
                self.find(
                    Finding::new(26, m, "add the reference system, or correct srs_id").table(t).row(rowid),
                );
            }
            for (v, requirement, what) in [(c.z, 27, "z"), (c.m, 28, "m")] {
                if !(0..=2).contains(&v) {
                    let m = format!("{what} is {v}, not 0, 1 or 2");
                    self.find(
                        Finding::new(
                            requirement,
                            m,
                            "set it to 0 (prohibited), 1 (mandatory) or 2 (optional)",
                        )
                        .table(t)
                        .row(rowid),
                    );
                }
            }
            if self.version >= 10300 {
                let content = layers.iter().find(|l| same(&l.name, &c.table));
                if let Some(Some(cs)) = content.map(|l| l.srs) {
                    if cs != c.srs {
                        let m = format!("srs_id {} differs from gpkg_contents' {cs}", c.srs);
                        self.find(Finding::new(146, m, "make both srs_id the same").table(t).row(rowid));
                    }
                }
            }
            self.geometry_type(&c, rowid, extensions);
            columns.push(c);
        }
        for layer in layers {
            let of: Vec<&GeometryColumn> = columns.iter().filter(|c| same(&c.table, &layer.name)).collect();
            match of.as_slice() {
                [] => {
                    let m = "the features table has no gpkg_geometry_columns row";
                    self.find(Finding::new(22, m, "add its row to gpkg_geometry_columns").table(&layer.name));
                }
                [c] => self.feature_table(layer, c, extensions),
                _ => {
                    let m = "the features table has more than one geometry column";
                    self.find(
                        Finding::new(30, m, "keep one row in gpkg_geometry_columns").table(&layer.name),
                    );
                }
            }
        }
    }

    /// Requirements 25 and 68: the geometry type name, and the extension row of a non-linear one.
    fn geometry_type(&mut self, c: &GeometryColumn, rowid: i64, extensions: &[Extension]) {
        let t = "gpkg_geometry_columns";
        match GeometryType::from_name(&c.kind) {
            Some(kind) if kind.is_extension() => {
                let wanted = format!("gpkg_geom_{}", kind.name());
                let registered = extensions.iter().any(|e| {
                    e.name == wanted
                        && e.table.as_deref().is_some_and(|x| same(x, &c.table))
                        && e.column.as_deref().is_some_and(|x| same(x, &c.column))
                });
                if !registered {
                    let m =
                        format!("the non-linear type {} has no {wanted} row in gpkg_extensions", kind.name());
                    self.find(Finding::new(68, m, "add the extension row").table(&c.table).column(&c.column));
                }
            }
            Some(_) => {}
            None => {
                let suffix = format!("_geom_{}", c.kind);
                let extended = extensions.iter().any(|e| {
                    e.name.ends_with(&suffix) && e.table.as_deref().is_some_and(|x| same(x, &c.table))
                });
                if extended {
                    self.unchecked(format!("geometry type {} of {} (an extension)", c.kind, c.table));
                } else {
                    let m = format!("{} is not an uppercase geometry type name of Annex G", c.kind);
                    self.find(Finding::new(25, m, "correct geometry_type_name").table(t).row(rowid));
                }
            }
        }
    }

    fn feature_table(&mut self, layer: &Content, c: &GeometryColumn, extensions: &[Extension]) {
        let Some(table) = self.table(&layer.name) else { return };
        if table.kind() == TableKind::View {
            self.unchecked(format!("view {} (Requirement 150)", layer.name));
            return;
        }
        let name = table.name();
        self.rowid_alias(29, table);
        let Some(g) = table.column(&c.column) else { return };
        if let Some(col) = table.columns().get(g) {
            if !same(col.declared_type(), &c.kind) {
                let m =
                    format!("declared {}, not {} as gpkg_geometry_columns says", col.declared_type(), c.kind);
                self.find(
                    Finding::new(31, m, "declare the column with its geometry type")
                        .table(name)
                        .column(&c.column),
                );
            }
        }
        self.declared_types(table, Some(g));
        let mut boxes: BTreeMap<i64, Envelope> = BTreeMap::new();
        let Ok(rows) = self.db.rows(table) else { return };
        for row in rows {
            let Ok(row) = row else { break };
            let id = row.rowid();
            self.values(table, &row, Some(g));
            let Ok(v) = row.get(g) else { continue };
            match v {
                Value::Null => {}
                Value::Blob(b) => {
                    if let Some(e) = self.geometry(name, c, id, b) {
                        boxes.insert(id, e);
                    }
                }
                _ => {
                    let m = "the geometry is not a blob";
                    self.find(
                        Finding::new(19, m, "store a GeoPackage geometry blob")
                            .table(name)
                            .column(&c.column)
                            .row(id),
                    );
                }
            }
        }
        self.spatial_index(name, &c.column, &boxes, extensions);
    }

    /// Requirements 19, 27, 28, 32, 33, 152 for one geometry; returns its envelope for the index check.
    fn geometry(&mut self, table: &str, col: &GeometryColumn, id: i64, blob: &[u8]) -> Option<Envelope> {
        let column = col.column.as_str();
        let at = |requirement: u16, message: String, fix: &'static str| {
            Finding::new(requirement, message, fix).table(table).column(column).row(id)
        };
        let fix = "write the geometry as OGC 12-128 §2.1.3 encodes it";
        let geom = match Geometry::parse(blob) {
            Ok(geom) => geom,
            Err(err) => {
                self.find(at(19, format!("not a GeoPackage geometry: {err}"), fix));
                return None;
            }
        };
        if geom.is_extended() {
            self.unchecked(format!("extended geometries in {table}.{column}"));
            return geom.envelope();
        }
        let read = geom.kind().and_then(|kind| Ok((kind, geom.points()?)));
        let ((found, has_z, has_m), points) = match read {
            Ok(read) => read,
            Err(err) => {
                self.find(at(19, format!("the well-known binary is malformed: {err}"), fix));
                return None;
            }
        };
        if let Some(kind) = GeometryType::from_name(&col.kind) {
            if !kind.accepts(found) {
                let message = format!("a {found} in a {kind} column");
                self.find(at(32, message, "store a geometry of the column's type"));
            }
        }
        if i64::from(geom.srs_id()) != col.srs {
            let message = format!("srs_id {} differs from the column's {}", geom.srs_id(), col.srs);
            self.find(at(33, message, "store the geometry in the column's reference system"));
        }
        for (has, rule, requirement, what) in [(has_z, col.z, 27, "z"), (has_m, col.m, 28, "m")] {
            if has && rule == 0 || !has && rule == 1 {
                let state = if has { "has" } else { "lacks" };
                let law = if rule == 0 { "prohibits" } else { "requires" };
                let message = format!("the geometry {state} {what} values, which the column {law}");
                self.find(at(
                    requirement,
                    message,
                    "store geometries with the dimensions the column declares",
                ));
            }
        }
        if self.version >= 10300 {
            let flagged = geom.is_empty();
            if flagged && geom.envelope().is_some() || points.is_none() && !flagged {
                let message = String::from("an empty geometry needs the empty flag and no envelope");
                self.find(at(152, message, "set the empty flag and envelope code 0"));
            }
        }
        if geom.is_empty() {
            return None;
        }
        // A curve's control points do not bound it: without a header envelope its box is not known.
        let header = geom.envelope().map(|e| Envelope { z: None, m: None, ..e });
        header.or(if found.is_extension() { None } else { points })
    }

    /// Requirements 75 to 77: the R-tree of a geometry column, its triggers and its entries.
    fn spatial_index(
        &mut self,
        table: &str,
        column: &str,
        boxes: &BTreeMap<i64, Envelope>,
        extensions: &[Extension],
    ) {
        let name = format!("rtree_{table}_{column}");
        let row = extensions.iter().find(|e| {
            e.name == "gpkg_rtree_index"
                && e.table.as_deref().is_some_and(|x| same(x, table))
                && e.column.as_deref().is_some_and(|x| same(x, column))
        });
        let Some(rtree) = self.table(&name) else {
            if row.is_some() {
                let m = format!("gpkg_extensions declares a spatial index, but {name} is missing");
                self.find(
                    Finding::new(77, m, "create the index, or delete the extension row")
                        .table(table)
                        .column(column),
                );
            }
            return;
        };
        if row.is_none() {
            let m = "the spatial index has no gpkg_rtree_index row in gpkg_extensions";
            self.find(Finding::new(76, m, "add the row with scope write-only").table(table).column(column));
        }
        let fix = "drop the index and create it as Annex F.3 defines it";
        let args: Vec<String> =
            rtree.module_args.iter().map(|a| a.trim_matches('"').to_ascii_lowercase()).collect();
        if !rtree.module().is_some_and(|m| same(m, "rtree")) || args != ["id", "minx", "maxx", "miny", "maxy"]
        {
            let m = format!("{name} is not rtree(id, minx, maxx, miny, maxy)");
            self.find(Finding::new(77, m, fix).table(table).column(column));
            return;
        }
        let triggers: &[&str] = if self.version >= 10400 {
            &["insert", "update2", "update4", "update5", "update6", "update7", "delete"]
        } else {
            &["insert", "update1", "update2", "update3", "update4", "delete"]
        };
        for t in triggers {
            let trigger = format!("{name}_{t}");
            if !self.db.triggers.iter().any(|x| same(&x.name, &trigger) && same(&x.table, table)) {
                let m = format!("the trigger {trigger} is missing");
                self.find(Finding::new(77, m, fix).table(table).column(column));
            }
        }
        let Some(nodes) = self.table(&format!("{name}_node")) else {
            self.find(Finding::new(77, format!("{name}_node is missing"), fix).table(table).column(column));
            return;
        };
        let entries = match rtree::entries(self.db, nodes) {
            Ok(e) => e,
            Err(e) => {
                self.find(
                    Finding::new(77, format!("the index cannot be read: {e}"), fix)
                        .table(table)
                        .column(column),
                );
                return;
            }
        };
        let mut seen = BTreeSet::new();
        for (id, [min_x, max_x, min_y, max_y]) in entries {
            let at = |m: &str| Finding::new(77, m, fix).table(table).column(column).row(id);
            if !seen.insert(id) {
                self.find(at("the index holds the row twice"));
                continue;
            }
            match boxes.get(&id) {
                None => self.find(at("the index holds a row without a geometry")),
                Some(e)
                    if !(min_x <= e.min_x && max_x >= e.max_x && min_y <= e.min_y && max_y >= e.max_y) =>
                {
                    self.find(at("the index's box does not enclose the geometry"));
                }
                Some(_) => {}
            }
        }
        for id in boxes.keys().filter(|id| !seen.contains(id)) {
            self.find(
                Finding::new(77, "the index lacks the row's geometry", fix)
                    .table(table)
                    .column(column)
                    .row(*id),
            );
        }
    }

    /// Requirements 118, 119: attribute tables.
    fn attributes(&mut self, contents: &[Content]) {
        for layer in contents.iter().filter(|c| c.kind == "attributes") {
            let Some(table) = self.table(&layer.name) else { continue };
            if table.kind() == TableKind::View {
                self.unchecked(format!("view {} (Requirement 151)", layer.name));
                continue;
            }
            self.rowid_alias(119, table);
            self.declared_types(table, None);
            let Ok(rows) = self.db.rows(table) else { continue };
            for row in rows {
                let Ok(row) = row else { break };
                self.values(table, &row, None);
            }
        }
    }

    /// Requirements 29 and 119: an INTEGER PRIMARY KEY that is the rowid.
    fn rowid_alias(&mut self, requirement: u16, table: &Table) {
        if table.rowid_alias().is_none() {
            let m = "the table has no INTEGER PRIMARY KEY column that is its rowid";
            self.find(
                Finding::new(requirement, m, "add an INTEGER PRIMARY KEY column such as fid")
                    .table(table.name()),
            );
        }
    }

    /// Requirement 5: declared types of Table 1 (the geometry column is Requirement 31's).
    fn declared_types(&mut self, table: &Table, geometry: Option<usize>) {
        for (i, c) in table.columns().iter().enumerate() {
            if Some(i) == geometry || ColumnType::of(c.declared_type()).is_some() {
                continue;
            }
            let m = format!("declared {}, which is not a type of Table 1", c.declared_type());
            self.find(Finding::new(5, m, "declare a type of Table 1").table(table.name()).column(c.name()));
        }
    }

    /// Requirement 5: values of the declared types (Table 1), NULL aside.
    fn values(&mut self, table: &Table, row: &crate::sqlite::Row<'_>, geometry: Option<usize>) {
        for (i, c) in table.columns().iter().enumerate() {
            if Some(i) == geometry || table.rowid_alias() == Some(i) {
                continue;
            }
            let (Some(t), Ok(v)) = (ColumnType::of(c.declared_type()), row.get(i)) else { continue };
            if !t.holds(&v) {
                let m = format!("the value is not a {}", c.declared_type());
                let f = Finding::new(5, m, "store a value of the declared type");
                self.find(f.table(table.name()).column(c.name()).row(row.rowid()));
            }
        }
    }

    /// Tables of parts geopkg does not check (tiles show as their `gpkg_contents` rows).
    fn unchecked_tables(&mut self) {
        let parts = [
            ("gpkg_metadata", "the metadata extension"),
            ("gpkg_metadata_reference", "the metadata extension"),
            ("gpkg_data_columns", "the schema extension"),
            ("gpkg_data_column_constraints", "the schema extension"),
            ("gpkgext_relations", "the related tables extension"),
            ("gpkg_2d_gridded_coverage_ancillary", "gridded coverages"),
            ("gpkg_2d_gridded_tile_ancillary", "gridded coverages"),
        ];
        for (table, part) in parts {
            if self.table(table).is_some() {
                self.unchecked(String::from(part));
            }
        }
    }
}

/// A row of `gpkg_geometry_columns`.
struct GeometryColumn {
    table: String,
    column: String,
    kind: String,
    srs: i64,
    z: i64,
    m: i64,
}

/// A value read out of a row, owned.
#[derive(Clone, Debug, PartialEq)]
enum OwnedCell {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob,
}

impl From<&Value<'_>> for OwnedCell {
    fn from(v: &Value<'_>) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Integer(i) => Self::Integer(*i),
            Value::Real(r) => Self::Real(*r),
            Value::Text(t) => Self::Text(String::from_utf8_lossy(t).into_owned()),
            Value::Blob(_) => Self::Blob,
        }
    }
}

fn cell_text(c: &OwnedCell) -> Option<String> {
    match c {
        OwnedCell::Text(t) => Some(t.clone()),
        _ => None,
    }
}

fn cell_int(c: &OwnedCell) -> Option<i64> {
    match c {
        OwnedCell::Integer(i) => Some(*i),
        _ => None,
    }
}

/// A column type of OGC 12-128 Table 1 and the values it holds.
#[derive(Clone, Copy)]
enum ColumnType {
    Boolean,
    Integer(i64, i64),
    Real,
    Text(Option<u64>),
    Blob(Option<u64>),
    Date,
    DateTime,
}

impl ColumnType {
    fn of(declared: &str) -> Option<Self> {
        let upper = declared.trim().to_ascii_uppercase();
        let (base, size) = match upper.split_once('(') {
            Some((b, rest)) => (b.trim(), Some(rest.trim_end_matches(')').trim().parse::<u64>().ok()?)),
            None => (upper.as_str(), None),
        };
        Some(match (base, size) {
            ("TEXT", s) => Self::Text(s),
            ("BLOB", s) => Self::Blob(s),
            ("BOOLEAN", None) => Self::Boolean,
            ("TINYINT", None) => Self::Integer(i64::from(i8::MIN), i64::from(i8::MAX)),
            ("SMALLINT", None) => Self::Integer(i64::from(i16::MIN), i64::from(i16::MAX)),
            ("MEDIUMINT", None) => Self::Integer(i64::from(i32::MIN), i64::from(i32::MAX)),
            ("INT" | "INTEGER", None) => Self::Integer(i64::MIN, i64::MAX),
            ("FLOAT" | "DOUBLE" | "REAL", None) => Self::Real,
            ("DATE", None) => Self::Date,
            ("DATETIME", None) => Self::DateTime,
            _ => return None,
        })
    }

    fn holds(self, v: &Value<'_>) -> bool {
        match (self, v) {
            (_, Value::Null) | (Self::Real, Value::Real(_) | Value::Integer(_)) => true,
            (Self::Boolean, Value::Integer(i)) => *i == 0 || *i == 1,
            (Self::Integer(lo, hi), Value::Integer(i)) => (lo..=hi).contains(i),
            (Self::Text(max), Value::Text(t)) => {
                max.is_none_or(|n| core::str::from_utf8(t).is_ok_and(|s| s.chars().count() as u64 <= n))
            }
            (Self::Blob(max), Value::Blob(b)) => max.is_none_or(|n| b.len() as u64 <= n),
            (Self::Date, Value::Text(t)) => core::str::from_utf8(t).is_ok_and(date),
            (Self::DateTime, Value::Text(t)) => core::str::from_utf8(t).is_ok_and(|s| datetime(s, false)),
            _ => false,
        }
    }
}

/// `YYYY-MM-DD` (OGC 12-128 Table 1, ISO 8601).
fn date(s: &str) -> bool {
    let b = s.as_bytes();
    let digits = |r: core::ops::Range<usize>| b.get(r).is_some_and(|d| d.iter().all(u8::is_ascii_digit));
    b.len() == 10
        && digits(0..4)
        && b.get(4) == Some(&b'-')
        && digits(5..7)
        && b.get(7) == Some(&b'-')
        && digits(8..10)
}

/// `YYYY-MM-DDTHH:MM:SS.SSSZ` (OGC 12-128 Table 1); the fraction may have other lengths, and is optional unless
/// `fraction` is set.
fn datetime(s: &str, fraction: bool) -> bool {
    let b = s.as_bytes();
    let digits = |r: core::ops::Range<usize>| b.get(r).is_some_and(|d| d.iter().all(u8::is_ascii_digit));
    let head = s.get(..10).is_some_and(date)
        && b.get(10) == Some(&b'T')
        && digits(11..13)
        && b.get(13) == Some(&b':')
        && digits(14..16)
        && b.get(16) == Some(&b':')
        && digits(17..19);
    let rest = b.get(19..).unwrap_or_default();
    let tail = match rest {
        [b'Z'] => !fraction,
        [b'.', f @ .., b'Z'] => !f.is_empty() && f.iter().all(u8::is_ascii_digit),
        _ => false,
    };
    head && tail
}

/// `<author>_<name>`: author `[a-zA-Z0-9]+`, name `[a-zA-Z0-9_]+`; for the author gpkg, one of the names OGC
/// 12-128 and its extensions define (Requirement 62).
fn extension_name(name: &str) -> bool {
    let Some((author, rest)) = name.split_once('_') else { return false };
    let well_formed = !author.is_empty()
        && author.bytes().all(|c| c.is_ascii_alphanumeric())
        && !rest.is_empty()
        && rest.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
    if !well_formed {
        return false;
    }
    if author != "gpkg" {
        return true;
    }
    GPKG_EXTENSIONS.contains(&rest)
        || rest
            .strip_prefix("geom_")
            .and_then(GeometryType::from_name)
            .is_some_and(GeometryType::is_extension)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hostile_name_cannot_break_a_report_line() {
        let f = Finding::new(13, "table_name a\nb is not a table or view", "fix it").table("a\nb\u{1b}[31m");
        assert_eq!(
            f.to_string(),
            "Requirement 13 (table a\\nb\\u{1b}[31m): table_name a\\nb is not a table or view. Fix: fix it"
        );
        let report = Report {
            findings: Vec::new(),
            unchecked: alloc::vec!["view v\r".into()],
            omitted: 0,
            version: 10400,
        };
        assert_eq!(report.to_string().lines().count(), 2);
    }

    #[test]
    fn times_and_names_follow_the_standard() {
        assert!(datetime("2024-01-02T03:04:05.678Z", true));
        assert!(datetime("2024-01-02T03:04:05Z", false));
        assert!(!datetime("2024-01-02T03:04:05Z", true));
        assert!(!datetime("2024-01-02 03:04:05.678Z", false));
        assert!(!datetime("2024-01-02T03:04:05.Z", false));
        assert!(date("2024-01-02") && !date("2024-1-02"));
        assert!(extension_name("gpkg_rtree_index") && extension_name("gpkg_geom_CIRCULARSTRING"));
        assert!(
            extension_name("acme_my_thing") && !extension_name("gpkg_unknown") && !extension_name("bad-x_y")
        );
        assert!(!extension_name("gpkg_geom_POINT") && !extension_name("noauthor"));
    }

    #[test]
    fn column_types_hold_their_values() {
        let t = |s| ColumnType::of(s).map(|t| t.holds(&Value::Integer(200)));
        assert_eq!(t("TINYINT"), Some(false));
        assert_eq!(t("smallint"), Some(true));
        assert_eq!(t("TEXT(10)"), Some(false));
        assert_eq!(t("VARCHAR"), None);
        assert!(ColumnType::of("TEXT(3)").is_some_and(|t| t.holds(&Value::Text("äöü".as_bytes()))));
        assert!(ColumnType::of("TEXT(2)").is_some_and(|t| !t.holds(&Value::Text(b"abc"))));
    }
}
