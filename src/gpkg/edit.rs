//! Editing a GeoPackage: rows written as SQLite would write them, with everything the file's triggers keep.
//!
//! Values are stored with their column's affinity ("Datatypes In SQLite" §3). A new rowid is one more than the
//! largest, 1 in an empty table, and with AUTOINCREMENT also past the table's `sqlite_sequence` value, which
//! an insert raises (autoinc.html §2, §3); the largest rowid in use is [`ErrorKind::Full`]. NOT NULL, UNIQUE and
//! PRIMARY KEY constraints are checked before anything is written; foreign keys are not enforced, as SQLite
//! does by default.
//!
//! Triggers are carried out by their effect, not their SQL, and only those geopkg knows: the spatial index
//! triggers `rtree_<t>_<c>_insert`, `_update1` to `_update7` and `_delete` (OGC 12-128 Annex F.3), which keep
//! exactly one R-tree entry per row with a non-empty geometry, its box the geometry's envelope; and GDAL's
//! `trigger_insert_feature_count_<t>` and `trigger_delete_feature_count_<t>`, which add one to or subtract one
//! from `gpkg_ogr_contents.feature_count` (observed with GDAL 3.9). A table with any other trigger, a CHECK
//! constraint, an ON CONFLICT clause, a generated column or an index geopkg cannot keep (partial, on an
//! expression, with an application collation) is not written: the error names it. A commit widens the layer's
//! `gpkg_contents` extent to the geometries written and sets `last_change` (OGC 12-128 §1.1.3.1.1).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::Deref;

use super::GeoPackage;
use super::rtree_write::{self, RTree};
use crate::changeset::{Changeset, Op};
use crate::error::{Error, ErrorKind, Result};
use crate::geometry::Envelope;
use crate::sqlite::schema::Default;
use crate::sqlite::write::IndexKey;
use crate::sqlite::write::store::store;
use crate::sqlite::{Database, Table, TableKind};
use crate::value::{OwnedValue, Value};

#[cfg(feature = "std")]
use crate::sqlite::write::commit::{self, Lock};

/// What writing a table involves, worked out once per edit.
#[derive(Clone, Debug)]
pub(super) struct Plan {
    table: Table,
    indexes: Vec<IndexKey>,
    /// The spatial index and the geometry column it covers, when the file's triggers keep one.
    rtree: Option<(RTree, usize)>,
    /// GDAL's feature-count triggers are present.
    counts: bool,
    /// The geometry column of a feature layer, whose extent a commit widens.
    geometry: Option<usize>,
    /// The spatial index of a layer created in this edit, written packed at commit: its name.
    deferred: Option<String>,
    /// The table was created in this edit: its rows are left out of the changeset, so none are tracked.
    created: bool,
    /// What a geometry written through `insert` and `update` must be: type, srs id, z and m (0 prohibited, 1
    /// mandatory, 2 optional).
    fit: Option<(crate::geometry::GeometryType, i64, u8, u8)>,
}

impl Plan {
    /// The table has a spatial index the commit writes: a created layer's packed, or the file's own.
    fn spatial(&self) -> bool {
        self.deferred.is_some() || self.rtree.is_some()
    }
}

/// An open edit of a [`GeoPackage`]: insert, update and delete rows, apply changesets, then
/// [`commit`](Edit::commit) to make them durable and get their changeset.
///
/// Reading through the edit (it dereferences to [`GeoPackage`]) sees its changes; the GeoPackage it came from
/// is unchanged until the commit. Dropping an edit discards it: nothing is written. Editing a file holds a lock
/// that SQLite respects from [`GeoPackage::edit`] until the edit ends; while it is held, no other program
/// (QGIS, GDAL, SQLite) can read or write the file, and opening the same file again in this process and closing
/// it releases the lock (POSIX locks belong to the process), so do not.
///
/// ```
/// # fn main() -> Result<(), geopkg::Error> {
/// # let bytes = std::fs::read("tests/data/points.gpkg").unwrap();
/// let mut gpkg = geopkg::GeoPackage::from_bytes(bytes)?;
/// let mut edit = gpkg.edit()?;
/// let point = geopkg::Geometry::point(4326, 13.4, 52.5);
/// let id = edit.insert("points", &[("geom", point.as_slice().into()), ("name", "Linde".into())])?;
/// edit.update("points", id, &[("population", 12.into())])?;
/// edit.delete("points", 1)?;
/// let changeset = edit.commit()?; // what geodiff would diff between before and after
/// assert_eq!(geopkg::Changeset::parse(&changeset)?.len(), 2);
/// # Ok(()) }
/// ```
pub struct Edit<'g> {
    target: &'g mut GeoPackage,
    pub(super) work: GeoPackage,
    base: Database,
    touched: BTreeMap<String, BTreeSet<i64>>,
    extents: BTreeMap<String, Envelope>,
    counts: BTreeMap<String, i64>,
    changed: BTreeSet<String>,
    pub(super) plans: BTreeMap<String, Arc<Plan>>,
    /// Layers created in this edit (lowercase names): left out of the changeset, spatial index packed at commit.
    pub(super) created: BTreeSet<String>,
    /// `sqlite_sequence` rows read or written in this edit: table → (rowid, value). Only this edit writes them.
    sequences: BTreeMap<String, (i64, i64)>,
    /// A write that failed halfway: the edit can only be dropped.
    pub(super) failed: Option<Error>,
    #[cfg(feature = "std")]
    lock: Option<Lock>,
    /// The state before the lock, kept open until the lock is released: closing its file would drop the lock.
    #[cfg(feature = "std")]
    _held: Option<GeoPackage>,
}

impl core::fmt::Debug for Edit<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Edit")
            .field("touched", &self.touched)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl Deref for Edit<'_> {
    type Target = GeoPackage;

    fn deref(&self) -> &GeoPackage {
        &self.work
    }
}

impl GeoPackage {
    /// Begins an edit.
    ///
    /// A file is locked first (an interrupted writer's journal is rolled back, a write-ahead log checkpointed)
    /// and read again, so the edit starts from what is on disk. Bytes in memory need no lock.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Busy`] when another program has the file open; [`ErrorKind::NotWritable`] for a file
    /// geopkg does not write (auto-vacuum, reserved page bytes); [`ErrorKind::Unsupported`] for a file on a
    /// system without POSIX locks; I/O errors.
    pub fn edit(&mut self) -> Result<Edit<'_>> {
        #[cfg(feature = "std")]
        let (lock, held) = match self.db.path.clone() {
            Some(path) => {
                let lock = Lock::take(&path)?;
                commit::recover(&mut lock.disk())?;
                let fresh = GeoPackage::open(&path)?;
                (Some(lock), Some(core::mem::replace(self, fresh)))
            }
            None => (None, None),
        };
        self.db.check_writable()?;
        let work = self.clone();
        let base = self.db.clone();
        Ok(Edit {
            target: self,
            work,
            base,
            touched: BTreeMap::new(),
            extents: BTreeMap::new(),
            counts: BTreeMap::new(),
            changed: BTreeSet::new(),
            plans: BTreeMap::new(),
            created: BTreeSet::new(),
            sequences: BTreeMap::new(),
            failed: None,
            #[cfg(feature = "std")]
            lock,
            #[cfg(feature = "std")]
            _held: held,
        })
    }

    /// The whole database as one file image, as SQLite would write it: for saving an edit made in memory.
    ///
    /// # Errors
    ///
    /// A page cannot be read.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        self.db.image()
    }
}

fn same(left: Value<'_>, right: Value<'_>) -> bool {
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Integer(l), Value::Integer(r)) => l == r,
        (Value::Text(l), Value::Text(r)) | (Value::Blob(l), Value::Blob(r)) => l == r,
        (l, r) => match (l.as_f64(), r.as_f64()) {
            #[allow(clippy::float_cmp)]
            (Some(l), Some(r)) => l == r,
            _ => false,
        },
    }
}

impl Edit<'_> {
    pub(super) fn check(&self) -> Result<()> {
        match &self.failed {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    fn db(&self) -> &Database {
        &self.work.db
    }

    /// Runs the writes of one operation; a failure among them ends the edit.
    pub(super) fn write<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let r = f(self);
        if let Err(e) = &r {
            self.failed = Some(e.clone());
        }
        r
    }

    /// The plan for writing `name`; `internal` for the tables geopkg keeps itself.
    pub(super) fn plan(&mut self, name: &str, internal: bool) -> Result<Arc<Plan>> {
        let lower;
        let key = if name.bytes().any(|b| b.is_ascii_uppercase()) {
            lower = name.to_ascii_lowercase();
            lower.as_str()
        } else {
            name
        };
        if !internal && key.starts_with("sqlite_") {
            return Err(Error::new(ErrorKind::NotWritable("SQLite keeps its own tables")).in_table(name));
        }
        if let Some(p) = self.plans.get(key) {
            return Ok(Arc::clone(p));
        }
        let plan = Arc::new(self.make_plan(name).map_err(|e| e.in_table(name))?);
        self.plans.insert(key.to_string(), Arc::clone(&plan));
        Ok(plan)
    }

    fn make_plan(&mut self, name: &str) -> Result<Plan> {
        let db = self.db();
        let table = db.table(name)?.clone();
        let deny = |why| Err(Error::new(ErrorKind::NotWritable(why)));
        match table.kind() {
            TableKind::Table => {}
            TableKind::View => return deny("a view holds no rows"),
            TableKind::Virtual => {
                return deny("a virtual table such as a spatial index is kept by geopkg, not written");
            }
        }
        if let Some(why) = table.unreadable() {
            return deny(why);
        }
        let lower = table.name().to_ascii_lowercase();
        let shadow = ["_node", "_rowid", "_parent"].iter().any(|s| {
            lower.strip_suffix(s).is_some_and(|v| {
                db.table(v).is_ok_and(|t| t.module().is_some_and(|m| m.eq_ignore_ascii_case("rtree")))
            })
        });
        if shadow {
            return deny("a spatial index is kept by geopkg, not written");
        }
        if table.check {
            return deny("a CHECK constraint, which geopkg cannot evaluate");
        }
        if table.on_conflict {
            return deny("an ON CONFLICT clause other than ABORT or FAIL");
        }
        let indexes = db.index_keys(table.name())?;
        let layer = self.work.layers.iter().flatten().find(|l| l.name.eq_ignore_ascii_case(table.name()));
        let geometry = layer.and_then(|l| l.geometry.clone());
        let rtree_name = geometry.as_ref().map(|(c, _)| alloc::format!("rtree_{}_{}", table.name(), c));
        let mut spatial = false;
        let mut counts = false;
        for trigger in db.triggers.iter().filter(|t| t.table.eq_ignore_ascii_case(table.name())) {
            let n = trigger.name.to_ascii_lowercase();
            let rtree_trigger = rtree_name.as_ref().is_some_and(|r| {
                n.strip_prefix(&alloc::format!("{}_", r.to_ascii_lowercase())).is_some_and(|s| {
                    matches!(
                        s,
                        "insert"
                            | "delete"
                            | "update1"
                            | "update2"
                            | "update3"
                            | "update4"
                            | "update5"
                            | "update6"
                            | "update7"
                    )
                })
            });
            if rtree_trigger {
                spatial = true;
            } else if n == alloc::format!("trigger_insert_feature_count_{lower}")
                || n == alloc::format!("trigger_delete_feature_count_{lower}")
            {
                counts = true;
            } else {
                return Err(Error::new(ErrorKind::NotWritable("a trigger geopkg does not carry out"))
                    .in_object(&trigger.name));
            }
        }
        let created = self.created.contains(&lower);
        let (rtree, deferred) = match (spatial, &rtree_name, &geometry) {
            (true, Some(r), Some(_)) if created => (None, Some(r.clone())),
            (true, Some(r), Some((_, column))) => (Some((RTree::open(db, r)?, *column)), None),
            _ => (None, None),
        };
        let fit = layer.and_then(|l| {
            let t = crate::geometry::GeometryType::from_name(l.geometry_type.as_deref()?)?;
            Some((t, l.srs.as_ref()?.id, l.z, l.m))
        });
        if counts && db.table("gpkg_ogr_contents").is_err() {
            return deny("feature-count triggers without a gpkg_ogr_contents table");
        }
        if table.autoincrement && db.table("sqlite_sequence").is_err() {
            return deny("AUTOINCREMENT without a sqlite_sequence table");
        }
        let in_contents = layer.is_some();
        let plan = Plan {
            table,
            indexes,
            rtree,
            counts,
            geometry: geometry.map(|(_, c)| c),
            deferred,
            created,
            fit,
        };
        // The tables a commit keeps for this one must be writable too: fail now, not at the commit.
        if in_contents {
            self.plan("gpkg_contents", true)?;
        }
        if plan.counts {
            self.plan("gpkg_ogr_contents", true)?;
        }
        if plan.table.autoincrement {
            self.plan("sqlite_sequence", true)?;
        }
        Ok(plan)
    }

    /// Column values by name, stored with each column's affinity.
    pub(super) fn by_name(plan: &Plan, values: &[(&str, Value<'_>)]) -> Result<Vec<Option<OwnedValue>>> {
        let t = &plan.table;
        let mut out = alloc::vec![None; t.columns().len()];
        for (name, v) in values {
            let i = t.column(name).ok_or_else(|| Error::new(ErrorKind::NoSuchColumn).in_object(name))?;
            let affinity =
                t.columns().get(i).map_or(crate::sqlite::Affinity::Blob, crate::sqlite::Column::affinity);
            if let Some(slot) = out.get_mut(i) {
                *slot = Some(store(affinity, *v));
            }
        }
        Ok(out)
    }

    /// Inserts a row into `table` and returns its rowid (the feature id of a layer).
    ///
    /// Columns not named take their default (NULL when none is declared). An `INTEGER PRIMARY KEY` column left
    /// out or NULL gets the next rowid.
    ///
    /// # Errors
    ///
    /// No such table or column; a table geopkg does not write ([`ErrorKind::NotWritable`] names why); a NOT
    /// NULL column without a value, a duplicate key or unique value; a geometry that is not a GeoPackage
    /// geometry in a layer with a spatial index; a default geopkg cannot evaluate. Nothing is written then.
    pub fn insert(&mut self, table: &str, values: &[(&str, Value<'_>)]) -> Result<i64> {
        self.check()?;
        let plan = self.plan(table, false)?;
        let given = Self::by_name(&plan, values).map_err(|e| e.in_table(table))?;
        Self::fits(&plan, &given).map_err(|e| e.in_table(plan.table.name()))?;
        self.insert_values(&plan, given).map_err(|e| e.in_table(plan.table.name()))
    }

    /// Sets the named columns of row `id` of `table`.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::NoSuchRow`] when there is no row `id`; otherwise as [`Edit::insert`].
    pub fn update(&mut self, table: &str, id: i64, values: &[(&str, Value<'_>)]) -> Result<()> {
        self.check()?;
        let plan = self.plan(table, false)?;
        let given = Self::by_name(&plan, values).map_err(|e| e.in_table(table).in_row(id))?;
        Self::fits(&plan, &given).map_err(|e| e.in_table(plan.table.name()).in_row(id))?;
        self.update_values(&plan, id, given).map_err(|e| e.in_table(plan.table.name()).in_row(id))
    }

    /// Deletes row `id` of `table`; `false` when there was none.
    ///
    /// # Errors
    ///
    /// No such table, or a table geopkg does not write.
    pub fn delete(&mut self, table: &str, id: i64) -> Result<bool> {
        self.check()?;
        let plan = self.plan(table, false)?;
        self.delete_id(&plan, id).map_err(|e| e.in_table(plan.table.name()).in_row(id))
    }

    /// Refuses a geometry that does not fit its layer's `gpkg_geometry_columns` entry (OGC 12-128 Requirements
    /// 32, 33; Table 6 for z and m).
    fn fits(plan: &Plan, given: &[Option<OwnedValue>]) -> Result<()> {
        let (Some((kind, srs, z, m)), Some(g)) = (plan.fit, plan.geometry) else { return Ok(()) };
        let mismatch = |why| Err(Error::new(ErrorKind::GeometryMismatch(why)).in_column(g));
        let blob = match given.get(g) {
            Some(Some(OwnedValue::Blob(b))) => b,
            Some(Some(OwnedValue::Null) | None) | None => return Ok(()),
            Some(Some(_)) => return mismatch("a geometry column holds GeoPackage geometry blobs"),
        };
        let geometry = crate::geometry::Geometry::parse(blob).map_err(|e| e.in_column(g))?;
        if i64::from(geometry.srs_id()) != srs {
            return mismatch("the geometry's spatial reference system is not its layer's");
        }
        let (found, has_z, has_m) = geometry.kind().map_err(|e| e.in_column(g))?;
        if !kind.accepts(found) {
            return mismatch("the geometry's type is not its layer's or a subtype of it");
        }
        match (z, has_z, m, has_m) {
            (0, true, ..) => mismatch("the layer prohibits z values"),
            (1, false, ..) => mismatch("the layer requires z values"),
            (_, _, 0, true) => mismatch("the layer prohibits m values"),
            (_, _, 1, false) => mismatch("the layer requires m values"),
            _ => Ok(()),
        }
    }

    pub(super) fn insert_values(&mut self, plan: &Plan, given: Vec<Option<OwnedValue>>) -> Result<i64> {
        let t = &plan.table;
        let alias = t.rowid_alias();
        let mut values = Vec::with_capacity(given.len());
        for (i, (v, column)) in given.into_iter().zip(t.columns()).enumerate() {
            values.push(match v {
                Some(v) => v,
                None => match &column.default {
                    Default::Literal(d) => store(column.affinity(), d.as_value()),
                    Default::Unsupported => {
                        return Err(Error::new(ErrorKind::UnsupportedDefault)
                            .in_column(i)
                            .in_object(column.name()));
                    }
                },
            });
        }
        let sequence = if t.autoincrement { self.sequence(t.name())? } else { None };
        // A rowid chosen here is past every row's; only a given one can be taken.
        let (rowid, given) = match alias.and_then(|a| values.get(a)) {
            None | Some(OwnedValue::Null) => (self.next_rowid(plan, sequence)?, false),
            Some(OwnedValue::Integer(i)) => (*i, true),
            Some(_) => return Err(Error::new(ErrorKind::DatatypeMismatch).in_column(alias.unwrap_or(0))),
        };
        if let Some(slot) = alias.and_then(|a| values.get_mut(a)) {
            *slot = OwnedValue::Integer(rowid);
        }
        self.constraints(plan, rowid, &values, &[])?;
        if given && self.db().row(t, rowid)?.is_some() {
            return Err(Error::new(ErrorKind::UniqueViolation).in_row(rowid).in_object("PRIMARY KEY"));
        }
        let envelope = Self::envelope(plan, &values)?;
        self.write(|e| {
            e.work.db.put_row(t.root, &plan.indexes, alias, rowid, &values, None)?;
            if t.autoincrement {
                e.raise_sequence(t.name(), rowid, sequence)?;
            }
            Ok(())
        })?;
        if plan.counts {
            with(&mut self.counts, t.name(), |c| *c += 1);
        }
        if plan.spatial() {
            with(&mut self.work.pending, t.name(), |p| p.push((rowid, envelope)));
        }
        self.mark(plan, &[rowid], envelope.as_ref());
        Ok(rowid)
    }

    fn update_values(&mut self, plan: &Plan, id: i64, given: Vec<Option<OwnedValue>>) -> Result<()> {
        let t = &plan.table;
        let alias = t.rowid_alias();
        let old = self.db().read_values(t, id)?.ok_or_else(|| Error::new(ErrorKind::NoSuchRow))?;
        let mut values = old.clone();
        for (slot, v) in values.iter_mut().zip(given) {
            if let Some(v) = v {
                *slot = v;
            }
        }
        let new_id = match alias.and_then(|a| values.get(a)) {
            None => id,
            Some(OwnedValue::Integer(i)) => *i,
            Some(_) => return Err(Error::new(ErrorKind::DatatypeMismatch).in_column(alias.unwrap_or(0))),
        };
        self.constraints(plan, new_id, &values, &[id])?;
        if new_id != id && self.db().row(t, new_id)?.is_some() {
            return Err(Error::new(ErrorKind::UniqueViolation).in_row(new_id).in_object("PRIMARY KEY"));
        }
        let after = Self::envelope(plan, &values)?;
        let moved = plan.rtree.as_ref().is_some_and(|(_, g)| new_id != id || old.get(*g) != values.get(*g));
        self.write(|e| {
            if new_id == id {
                e.work.db.put_row(t.root, &plan.indexes, alias, id, &values, Some(&old))?;
            } else {
                e.work.db.remove_row(t.root, &plan.indexes, alias, id, &old)?;
                e.work.db.put_row(t.root, &plan.indexes, alias, new_id, &values, None)?;
            }
            Ok(())
        })?;
        if plan.deferred.is_some() || moved {
            with(&mut self.work.pending, t.name(), |p| {
                if new_id != id {
                    p.push((id, None));
                }
                p.push((new_id, after));
            });
        }
        self.mark(plan, &[id, new_id], after.as_ref());
        Ok(())
    }

    fn delete_id(&mut self, plan: &Plan, id: i64) -> Result<bool> {
        let t = &plan.table;
        let Some(old) = self.db().read_values(t, id)? else { return Ok(false) };
        self.write(|e| e.work.db.remove_row(t.root, &plan.indexes, t.rowid_alias(), id, &old))?;
        if plan.counts {
            with(&mut self.counts, t.name(), |c| *c -= 1);
        }
        if plan.spatial() {
            with(&mut self.work.pending, t.name(), |p| p.push((id, None)));
        }
        self.mark(plan, &[id], None);
        Ok(true)
    }

    /// NOT NULL and UNIQUE, checked before writing.
    fn constraints(&self, plan: &Plan, rowid: i64, values: &[OwnedValue], also: &[i64]) -> Result<()> {
        let t = &plan.table;
        for (i, (v, c)) in values.iter().zip(t.columns()).enumerate() {
            if c.not_null && *v == OwnedValue::Null && t.rowid_alias() != Some(i) {
                return Err(Error::new(ErrorKind::NotNull).in_column(i).in_object(c.name()));
            }
        }
        let mut ignore = alloc::vec![rowid];
        ignore.extend_from_slice(also);
        self.db().check_unique(&plan.indexes, &ignore, values, t.rowid_alias())
    }

    /// The envelope a spatial index or the extent needs, checking the geometry.
    fn envelope(plan: &Plan, values: &[OwnedValue]) -> Result<Option<Envelope>> {
        let Some(g) = plan.rtree.as_ref().map(|(_, g)| *g).or(plan.geometry) else { return Ok(None) };
        rtree_write::envelope(values.get(g)).map_err(|e| e.in_column(g))
    }

    fn mark(&mut self, plan: &Plan, ids: &[i64], envelope: Option<&Envelope>) {
        let name = plan.table.name();
        if !plan.created {
            with(&mut self.touched, name, |t| t.extend(ids));
        }
        if let (Some(_), Some(env)) = (plan.geometry, envelope) {
            match self.extents.get_mut(name) {
                Some(e) => *e = widen(*e, env),
                None => {
                    self.extents.insert(name.to_string(), *env);
                }
            }
            self.work.widen(name, env);
        }
        if !self.changed.contains(name) {
            self.changed.insert(name.to_string());
        }
    }

    /// One past the largest rowid, and past `sequence`, the table's `sqlite_sequence` row, with AUTOINCREMENT.
    fn next_rowid(&self, plan: &Plan, sequence: Option<(i64, i64)>) -> Result<i64> {
        let last = self.db().max_rowid(plan.table.root)?.unwrap_or(0).max(sequence.map_or(0, |(_, s)| s));
        last.checked_add(1).ok_or_else(|| Error::new(ErrorKind::Full))
    }

    /// The `sqlite_sequence` row of `table`: its rowid and value.
    fn sequence(&mut self, table: &str) -> Result<Option<(i64, i64)>> {
        if let Some(&found) = self.sequences.get(table) {
            return Ok(Some(found));
        }
        let db = self.db();
        let seq = db.table("sqlite_sequence")?;
        for row in db.rows(seq)? {
            let row = row?;
            if row.get(0)?.as_bytes() == Some(table.as_bytes()) {
                let found = (row.rowid(), row.get(1)?.as_i64().unwrap_or(0));
                self.sequences.insert(table.to_string(), found);
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// Raises `table`'s `sqlite_sequence` row, `found` as [`Edit::sequence`] gave it, to `rowid`.
    fn raise_sequence(&mut self, table: &str, rowid: i64, found: Option<(i64, i64)>) -> Result<()> {
        if found.is_some_and(|(_, s)| s >= rowid) {
            return Ok(());
        }
        let plan = self.plan("sqlite_sequence", true)?;
        let at = match found {
            Some((r, _)) => r,
            None => self
                .db()
                .max_rowid(plan.table.root)?
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| Error::new(ErrorKind::Full))?,
        };
        let values = [OwnedValue::Text(table.as_bytes().to_vec()), OwnedValue::Integer(rowid)];
        // The old row matters to indexes only, which SQLite does not give sqlite_sequence.
        let old = if plan.indexes.is_empty() { None } else { self.db().read_values(&plan.table, at)? };
        self.work.db.put_row(
            plan.table.root,
            &plan.indexes,
            plan.table.rowid_alias(),
            at,
            &values,
            old.as_deref(),
        )?;
        self.sequences.insert(table.to_string(), (at, rowid));
        Ok(())
    }

    /// Applies a changeset (or patchset) to the edit: all of it, or, when any change does not match the
    /// database, none of it.
    ///
    /// Each change finds its row by primary key. An insert needs the key to be free; a delete or update needs
    /// the row, with every old value the change records equal to the stored one (numbers by value, text and
    /// blobs by bytes); then the new values are written as by [`Edit::insert`], [`Edit::update`] and
    /// [`Edit::delete`]. Conflicts are not resolved, and every one is named: a change that conflicts is left
    /// out and the rest are checked, then the error is the first conflict ([`ErrorKind::ApplyConflict`], with
    /// its change, table, row and column), [`Error::conflicts`] lists them all, and the edit is as before the
    /// call. To merge concurrent edits, [`rebase`](crate::rebase) one changeset onto the other first.
    ///
    /// # Errors
    ///
    /// A malformed changeset, conflicts, or any other error of the row operations (which stops at once).
    pub fn apply(&mut self, changeset: &[u8]) -> Result<()> {
        self.check()?;
        let cs = Changeset::parse(changeset)?;
        let saved = (
            self.work.clone(),
            self.touched.clone(),
            self.extents.clone(),
            self.counts.clone(),
            self.changed.clone(),
        );
        let mut conflicts = Vec::new();
        for (i, change) in cs.changes().enumerate() {
            if let Err(e) = self.apply_one(&change) {
                let e = e.in_table(change.table().name()).in_change(i);
                if matches!(e.kind(), ErrorKind::ApplyConflict(_)) {
                    conflicts.push(e);
                    continue;
                }
                (self.work, self.touched, self.extents, self.counts, self.changed) = saved;
                self.sequences.clear();
                self.failed = None;
                return Err(e);
            }
        }
        let Some(first) = conflicts.first().cloned() else { return Ok(()) };
        (self.work, self.touched, self.extents, self.counts, self.changed) = saved;
        self.sequences.clear();
        self.failed = None;
        Err(first.with_conflicts(conflicts))
    }

    fn apply_one(&mut self, change: &crate::changeset::Change<'_>) -> Result<()> {
        let conflict = |why| Error::new(ErrorKind::ApplyConflict(why));
        let t = change.table();
        let plan = self.plan(t.name(), false)?;
        let columns = plan.table.columns();
        if t.columns() != columns.len() {
            return Err(conflict("the table has a different number of columns"));
        }
        if t.primary_key() != plan.table.primary_key() {
            return Err(conflict("the table has a different primary key"));
        }
        let stored = |c: usize, v: Value<'_>| {
            store(columns.get(c).map_or(crate::sqlite::Affinity::Blob, crate::sqlite::Column::affinity), v)
        };
        let key: Vec<OwnedValue> =
            t.primary_key().iter().zip(change.pk()).map(|(&c, v)| stored(c, v)).collect();
        let found = self.find(&plan, &key)?;
        if change.op() == Op::Insert {
            if let Some(r) = found {
                return Err(conflict("the row to insert exists").in_row(r));
            }
            let given = (0..columns.len()).map(|c| change.new().get(c).map(|v| stored(c, v))).collect();
            self.insert_values(&plan, given)?;
            return Ok(());
        }
        let id = found.ok_or_else(|| {
            conflict(if change.op() == Op::Delete {
                "the row to delete does not exist"
            } else {
                "the row to update does not exist"
            })
        })?;
        let old = self.db().read_values(&plan.table, id)?.ok_or_else(|| Error::new(ErrorKind::NoSuchRow))?;
        for (c, current) in old.iter().enumerate() {
            if let Some(v) = change.old().get(c) {
                if !same(v, current.as_value()) {
                    let why = if change.op() == Op::Delete {
                        "a value of the row to delete differs"
                    } else {
                        "a value of the row to update differs"
                    };
                    return Err(conflict(why).in_row(id).in_column(c));
                }
            }
        }
        if change.op() == Op::Delete {
            self.delete_id(&plan, id)?;
        } else {
            let given = (0..columns.len()).map(|c| change.new().get(c).map(|v| stored(c, v))).collect();
            self.update_values(&plan, id, given)?;
        }
        Ok(())
    }

    /// The rowid of the row whose primary key is `key`.
    fn find(&self, plan: &Plan, key: &[OwnedValue]) -> Result<Option<i64>> {
        let t = &plan.table;
        let db = self.db();
        if key.contains(&OwnedValue::Null) {
            return Ok(None);
        }
        if let (Some(_), [OwnedValue::Integer(id)]) = (t.rowid_alias(), key) {
            return Ok(db.row(t, *id)?.map(|r| r.rowid()));
        }
        let pk = t.primary_key();
        if let Some(index) =
            plan.indexes.iter().find(|i| i.unique && i.parts.iter().map(|p| p.column).eq(pk.iter().copied()))
        {
            return db.find_unique(index, key);
        }
        // No index: compare every row's key.
        for row in db.rows(t)? {
            let row = row?;
            let mut equal = true;
            for (&c, k) in pk.iter().zip(key) {
                let collation =
                    t.columns().get(c).map_or(crate::sqlite::schema::Collation::Binary, |col| col.collation);
                if crate::sqlite::write::key::values(row.get(c)?, k.as_value(), collation)
                    != core::cmp::Ordering::Equal
                {
                    equal = false;
                    break;
                }
            }
            if equal {
                return Ok(Some(row.rowid()));
            }
        }
        Ok(None)
    }

    /// Writes what the commit keeps: feature counts, extents and `last_change`.
    fn finish(&mut self) -> Result<()> {
        // The spatial indexes: packed for created layers, the changed entries set in the others.
        for (table, entries) in core::mem::take(&mut self.work.pending) {
            let plan = self.plan(&table, false)?;
            let (boxes, removed) = latest(entries);
            if let Some(name) = &plan.deferred {
                RTree::open(self.db(), name)?.pack(&mut self.work.db, &boxes)?;
            } else if let Some((rtree, _)) = &plan.rtree {
                rtree.apply(&mut self.work.db, &boxes, &removed).map_err(|e| e.in_table(&table))?;
            }
        }
        let counts = core::mem::take(&mut self.counts);
        for (table, delta) in counts.into_iter().filter(|(_, d)| *d != 0) {
            self.adjust_count(&table, delta)?;
        }
        let changed = core::mem::take(&mut self.changed);
        let has_contents = self.db().table("gpkg_contents").is_ok();
        if has_contents && !changed.is_empty() {
            self.update_contents(&changed)?;
        }
        Ok(())
    }

    fn adjust_count(&mut self, table: &str, delta: i64) -> Result<()> {
        let plan = self.plan("gpkg_ogr_contents", true)?;
        let t = &plan.table;
        let (name, count) = (t.column("table_name"), t.column("feature_count"));
        let (Some(name), Some(count)) = (name, count) else { return Ok(()) };
        let mut rows = Vec::new();
        for row in self.db().rows(t)? {
            let row = row?;
            let matches = row.get(name)?.as_str().is_some_and(|n| n.eq_ignore_ascii_case(table));
            if matches {
                rows.push(row.rowid());
            }
        }
        for id in rows {
            let old = self.db().read_values(t, id)?.ok_or_else(|| Error::new(ErrorKind::NoSuchRow))?;
            let mut values = old.clone();
            if let Some(slot) = values.get_mut(count) {
                *slot = match slot {
                    OwnedValue::Integer(n) => OwnedValue::Integer(n.saturating_add(delta)),
                    #[allow(clippy::cast_precision_loss)]
                    OwnedValue::Real(r) => OwnedValue::Real(*r + delta as f64),
                    _ => continue,
                };
            }
            self.work.db.put_row(t.root, &plan.indexes, t.rowid_alias(), id, &values, Some(&old))?;
        }
        Ok(())
    }

    fn update_contents(&mut self, changed: &BTreeSet<String>) -> Result<()> {
        let plan = self.plan("gpkg_contents", true)?;
        let t = &plan.table;
        let col = |n: &str| t.column(n);
        let Some(name) = col("table_name") else { return Ok(()) };
        let mut rows = Vec::new();
        for row in self.db().rows(t)? {
            let row = row?;
            let n = row.get(name)?.as_str().map(String::from);
            if let Some(n) = n.filter(|n| changed.iter().any(|c| c.eq_ignore_ascii_case(n))) {
                rows.push((row.rowid(), n));
            }
        }
        let now = now();
        for (id, table) in rows {
            let old = self.db().read_values(t, id)?.ok_or_else(|| Error::new(ErrorKind::NoSuchRow))?;
            let mut values = old.clone();
            if let (Some(c), Some(stamp)) = (col("last_change"), &now) {
                if let Some(slot) = values.get_mut(c) {
                    *slot = OwnedValue::Text(stamp.clone().into_bytes());
                }
            }
            let extent = self.extents.iter().find(|(k, _)| k.eq_ignore_ascii_case(&table)).map(|(_, e)| *e);
            if let Some(env) = extent {
                let bounds = [
                    ("min_x", env.min_x, true),
                    ("min_y", env.min_y, true),
                    ("max_x", env.max_x, false),
                    ("max_y", env.max_y, false),
                ];
                for (column, v, low) in bounds {
                    let Some(slot) = col(column).and_then(|c| values.get_mut(c)) else { continue };
                    let current = slot.as_value().as_f64();
                    let widened = match current {
                        Some(cur) if low => cur.min(v),
                        Some(cur) => cur.max(v),
                        None => v,
                    };
                    *slot = OwnedValue::Real(widened);
                }
            }
            if values != old {
                self.work.db.put_row(t.root, &plan.indexes, t.rowid_alias(), id, &values, Some(&old))?;
            }
        }
        Ok(())
    }

    /// Makes the edit durable and returns its changeset: what geodiff's diff of the database before and after
    /// the edit gives, byte for byte (tables named `gpkg_*`, `rtree_*` and `sqlite_*` are not in it). An edit
    /// that changed nothing writes nothing and returns an empty changeset.
    ///
    /// A file is written so that a crash at any moment leaves the old or the new state, through its rollback
    /// journal or write-ahead log as SQLite would; bytes in memory are replaced.
    ///
    /// # Errors
    ///
    /// An earlier write of this edit failed; I/O errors (the file is then unchanged).
    pub fn commit(mut self) -> Result<Vec<u8>> {
        self.check()?;
        if !self.work.db.is_dirty() {
            return Ok(Vec::new());
        }
        self.finish()?;
        let created = &self.created;
        let touched: BTreeMap<String, BTreeSet<i64>> = self
            .touched
            .iter()
            .filter(|(t, _)| !created.contains(&t.to_ascii_lowercase()))
            .map(|(t, ids)| (t.clone(), ids.clone()))
            .collect();
        let changeset = crate::changeset::diff_touched(&self.base, &self.work.db, &touched)?;
        self.work.db.seal()?;
        #[cfg(feature = "std")]
        if let Some(lock) = &self.lock {
            let db = &self.work.db;
            let mut originals = BTreeMap::new();
            for (n, _) in db.dirty_pages() {
                if n <= self.base.page_count() {
                    originals.insert(n, self.base.page(n)?.to_vec());
                }
            }
            let changes = commit::Changes {
                page_size: db.header().page_size,
                pages: db.dirty_pages().collect(),
                originals,
                pages_before: self.base.page_count(),
                pages_after: db.page_count(),
                wal: self.base.header().wal,
            };
            commit::commit(&mut lock.disk(), &changes)?;
            let path =
                db.path.clone().ok_or_else(|| Error::new(ErrorKind::Io(std::io::ErrorKind::NotFound)))?;
            *self.target = GeoPackage::open(path)?;
            return Ok(changeset);
        }
        let db = core::mem::replace(&mut self.work.db, self.base.clone());
        *self.target = GeoPackage::from_database(db)?;
        Ok(changeset)
    }
}

fn widen(a: Envelope, b: &Envelope) -> Envelope {
    Envelope::new(a.min_x.min(b.min_x), a.min_y.min(b.min_y), a.max_x.max(b.max_x), a.max_y.max(b.max_y))
}

impl GeoPackage {
    /// Widens the extent the edit's readers see for `table`.
    fn widen(&mut self, table: &str, env: &Envelope) {
        for info in self.layers.iter_mut().flatten() {
            if info.name.eq_ignore_ascii_case(table) {
                info.extent = Some(info.extent.map_or(*env, |e| widen(e, env)));
            }
        }
    }
}

/// The time now as GeoPackage writes `last_change`: `YYYY-MM-DDTHH:MM:SS.SSSZ` in UTC (OGC 12-128 §1.1.3.1.1,
/// Table 5); `None` without a clock (`no_std`).
pub(super) fn now() -> Option<String> {
    #[cfg(feature = "std")]
    {
        let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?;
        let secs = i64::try_from(d.as_secs()).ok()?;
        let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
        // Days to a civil date, in the proleptic Gregorian calendar.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        Some(alloc::format!(
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
            rest / 3600,
            rest % 3600 / 60,
            rest % 60,
            d.subsec_millis()
        ))
    }
    #[cfg(not(feature = "std"))]
    None
}

/// Calls `f` on the value under `key`, inserting the default first when there is none; the key is copied
/// only then.
fn with<V: core::default::Default>(map: &mut BTreeMap<String, V>, key: &str, f: impl FnOnce(&mut V)) {
    if let Some(v) = map.get_mut(key) {
        f(v);
    } else {
        let mut v = V::default();
        f(&mut v);
        map.insert(key.to_string(), v);
    }
}

/// What a log of spatial index entries leaves, by ascending fid: the last entry for each fid, the fids with a
/// box and the fids without.
pub(super) fn latest(mut log: Vec<(i64, Option<Envelope>)>) -> (Vec<(i64, Envelope)>, Vec<i64>) {
    // A stable sort keeps each fid's entries in the order they were written; rising fids are already sorted.
    if !log.is_sorted_by_key(|e| e.0) {
        log.sort_by_key(|e| e.0);
    }
    let mut boxes: Vec<(i64, Envelope)> = Vec::with_capacity(log.len());
    let mut removed = Vec::new();
    for (id, env) in log {
        if boxes.last().is_some_and(|e| e.0 == id) {
            boxes.pop();
        }
        if removed.last() == Some(&id) {
            removed.pop();
        }
        match env {
            Some(env) => boxes.push((id, env)),
            None => removed.push(id),
        }
    }
    (boxes, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_entry_for_a_fid_decides_its_box() {
        let b = |x: f64| Some(Envelope::new(x, x, x, x));
        let log = alloc::vec![
            (3, b(1.0)),
            (1, b(2.0)),
            (3, None),
            (2, b(3.0)),
            (1, b(4.0)),
            (2, None),
            (2, b(5.0))
        ];
        let (boxes, removed) = latest(log);
        let got: Vec<(i64, f64)> = boxes.into_iter().map(|(id, e)| (id, e.min_x)).collect();
        assert_eq!(got, [(1, 4.0), (2, 5.0)]);
        assert_eq!(removed, [3]);
        let (boxes, removed) = latest(alloc::vec![(1, b(1.0)), (1, None)]);
        assert_eq!((boxes.len(), removed), (0, alloc::vec![1]));
    }
}
