//! SQLite's file format, read directly: the layer GeoPackages are stored in.
//!
//! A [`Database`] is one committed state of a SQLite file, fixed when it is opened: the main file with its
//! write-ahead log or hot rollback journal applied as a read-only overlay (SQLite "Database File Format" §3,
//! §4). Its tables come from the schema; their rows are read in rowid order or by rowid, each value as SQLite
//! returns it. Nothing is written, created or locked.
//!
//! ```
//! # fn main() -> Result<(), geopkg::Error> {
//! # let bytes = std::fs::read("tests/data/points.gpkg").unwrap();
//! let db = geopkg::sqlite::Database::from_bytes(bytes)?;
//! let table = db.table("points")?;
//! for row in db.rows(table)? {
//!     let row = row?;
//!     println!("{} {:?}", row.rowid(), row.get_by_name("name")?);
//! }
//! # Ok(()) }
//! ```

pub(crate) mod btree;
mod check;
pub(crate) mod header;
pub(crate) mod journal;
pub(crate) mod record;
pub(crate) mod schema;
pub(crate) mod source;
pub(crate) mod wal;
pub(crate) mod write;

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;

pub use header::Header;
pub use record::Affinity;
pub use schema::{Column, TableKind};

pub(crate) use btree::Cursor;
use btree::{LeafCell, Page};
use journal::Journal;
use record::Layout;
use schema::{Collation, Default, KeyPart, Unique};
use source::{Bytes, Source};
use wal::Wal;

use crate::error::{Error, ErrorKind, Result};
use crate::value::Value;

/// A SQLite database at one committed state.
///
/// Immutable once opened, so it is `Send` and `Sync`: share it between threads freely.
#[derive(Clone)]
pub struct Database {
    main: Source,
    wal: Option<Wal>,
    journal: Option<Journal>,
    /// Pages an edit changed: they hide every other copy (empty for a snapshot).
    dirty: BTreeMap<u32, Bytes>,
    header: Header,
    page_count: u32,
    usable: usize,
    tables: Vec<Table>,
    pub(crate) indexes: Vec<Index>,
    pub(crate) triggers: Vec<Trigger>,
    /// Schema entries SQLite refuses as malformed, and why.
    pub(crate) refused: Vec<(String, &'static str)>,
    #[cfg(feature = "std")]
    pub(crate) path: Option<std::path::PathBuf>,
}

/// An index of a table: a B-tree of records holding the indexed columns, then the rowid (fileformat2 §2.5).
#[derive(Clone, Debug)]
pub(crate) struct Index {
    pub(crate) name: String,
    pub(crate) table: String,
    pub(crate) root: u32,
    pub(crate) unique: bool,
    /// The indexed columns, each with the collation that applies there.
    pub(crate) parts: Vec<KeyPart>,
    /// Why geopkg cannot keep this index, when it cannot.
    pub(crate) unsupported: Option<&'static str>,
}

/// A trigger: its name and the table it fires on (its SQL is not evaluated).
#[derive(Clone, Debug)]
pub(crate) struct Trigger {
    pub(crate) name: String,
    pub(crate) table: String,
}

impl core::fmt::Debug for Database {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Database")
            .field("header", &self.header)
            .field("page_count", &self.page_count)
            .field("wal", &self.wal.is_some())
            .field("journal", &self.journal.is_some())
            .field("tables", &self.tables.len())
            .finish_non_exhaustive()
    }
}

/// Why a table or index is not read when SQLite's grammar would refuse its statement as well.
pub(crate) const UNRECOGNISED_TABLE: &str = "the CREATE TABLE statement was not recognised";
pub(crate) const UNRECOGNISED_INDEX: &str = "the CREATE INDEX statement was not recognised";
/// Why an automatic index is unusable: its table has no key constraint for it, and SQLite refuses the schema
/// ("orphan index").
pub(crate) const ORPHAN_INDEX: &str = "an automatic index matches no constraint";

/// A table, view or virtual table of the schema.
#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)] // independent facts of the CREATE statement, not a state machine
pub struct Table {
    name: String,
    kind: TableKind,
    pub(crate) root: u32,
    sql: Option<String>,
    module: Option<String>,
    columns: Vec<Column>,
    primary_key: Vec<usize>,
    rowid_alias: Option<usize>,
    unreadable: Option<&'static str>,
    pub(crate) uniques: Vec<Unique>,
    pub(crate) check: bool,
    pub(crate) autoincrement: bool,
    pub(crate) on_conflict: bool,
    pub(crate) foreign_keys: Vec<schema::ForeignKey>,
    pub(crate) module_args: Vec<String>,
    /// `WITHOUT ROWID`: the rows are kept in an index-format tree (`withoutrowid.html` §4).
    pub(crate) without_rowid: bool,
    /// The schema row's `tbl_name`, which for a table or view is its own name (§2.6).
    pub(crate) target: String,
}

impl Table {
    /// The table name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Table, virtual table or view.
    pub fn kind(&self) -> TableKind {
        self.kind
    }

    /// The columns in declaration order; empty for virtual tables and views.
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    /// The index of the column called `name` (ASCII case-insensitive, as SQLite compares names).
    pub fn column(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name))
    }

    /// The primary-key columns in key order; for an `INTEGER PRIMARY KEY` table, that column.
    pub fn primary_key(&self) -> &[usize] {
        &self.primary_key
    }

    /// The column that aliases the rowid (`INTEGER PRIMARY KEY`), if any.
    pub fn rowid_alias(&self) -> Option<usize> {
        self.rowid_alias
    }

    /// Why the rows cannot be read, or `None` when they can.
    pub fn unreadable(&self) -> Option<&'static str> {
        self.unreadable
    }

    /// The `CREATE` statement as stored in the schema.
    pub fn sql(&self) -> Option<&str> {
        self.sql.as_deref()
    }

    /// The module of a virtual table (`rtree` for a spatial index).
    pub fn module(&self) -> Option<&str> {
        self.module.as_deref()
    }

    fn check_readable(&self) -> Result<()> {
        match self.unreadable {
            Some(why) => Err(Error::new(ErrorKind::NotReadable(why)).in_table(&self.name)),
            None => Ok(()),
        }
    }
}

/// One row: its rowid and its values, decoded on access and borrowed from the page where they lie.
#[derive(Clone, Debug)]
pub struct Row<'t> {
    table: &'t Table,
    rowid: i64,
    payload: Bytes,
    layout: Layout,
}

impl<'t> Row<'t> {
    /// Whether the record ends where its values do.
    pub(crate) fn is_exact(&self) -> bool {
        record::exact(&self.payload)
    }

    fn new(table: &'t Table, rowid: i64, payload: Bytes) -> Result<Self> {
        let layout = Layout::parse(&payload).map_err(|e| e.in_table(&table.name).in_row(rowid))?;
        Ok(Self { table, rowid, payload, layout })
    }

    /// The rowid (for a GeoPackage feature table, the feature id).
    pub fn rowid(&self) -> i64 {
        self.rowid
    }

    /// The table this row belongs to.
    pub fn table(&self) -> &'t Table {
        self.table
    }

    /// The number of columns.
    pub fn len(&self) -> usize {
        self.table.columns.len()
    }

    /// Whether the table has no columns.
    pub fn is_empty(&self) -> bool {
        self.table.columns.is_empty()
    }

    /// The value of column `i` as SQLite returns it: the rowid for an `INTEGER PRIMARY KEY`, the declared
    /// default for a column added after the row was written, a float for a whole number in a REAL column.
    ///
    /// # Errors
    ///
    /// No such column, a malformed value, or a default that is not a literal.
    pub fn get(&self, i: usize) -> Result<Value<'_>> {
        let fail = |e: Error| e.in_table(&self.table.name).in_row(self.rowid).in_column(i);
        let column = self.table.columns.get(i).ok_or_else(|| fail(Error::new(ErrorKind::NoSuchColumn)))?;
        if self.table.rowid_alias == Some(i) {
            return Ok(Value::Integer(self.rowid));
        }
        if i < self.layout.len() {
            let v = self.layout.value(&self.payload, i).map_err(fail)?;
            return Ok(record::apply(column.affinity, v));
        }
        match &column.default {
            Default::Literal(v) => Ok(record::apply(column.affinity, v.as_value())),
            Default::Unsupported => Err(fail(Error::new(ErrorKind::UnsupportedDefault))),
        }
    }

    /// The value of the column called `name`.
    ///
    /// # Errors
    ///
    /// As [`Row::get`], or no column of that name.
    pub fn get_by_name(&self, name: &str) -> Result<Value<'_>> {
        let i = self.table.column(name).ok_or_else(|| {
            Error::new(ErrorKind::NoSuchColumn).in_table(&self.table.name).in_row(self.rowid)
        })?;
        self.get(i)
    }
}

/// The rows of a table in rowid order.
pub struct Rows<'d> {
    db: &'d Database,
    table: &'d Table,
    cursor: Cursor<'d>,
    done: bool,
}

impl<'d> Iterator for Rows<'d> {
    type Item = Result<Row<'d>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let item = match self.cursor.next() {
            Ok(Some(cell)) => match self.cursor.page() {
                Some(page) => self.db.row_at(self.table, page, &cell),
                None => Err(Error::new(ErrorKind::InvalidPage("the cursor lost its page"))),
            },
            Ok(None) => {
                self.done = true;
                return None;
            }
            Err(e) => Err(e.in_table(&self.table.name)),
        };
        if item.is_err() {
            self.done = true;
        }
        Some(item)
    }
}

impl core::iter::FusedIterator for Rows<'_> {}

/// Rowid lookups that reuse their path: lookups in increasing order read each page once.
pub(crate) struct Lookup<'d> {
    db: &'d Database,
    table: &'d Table,
    cursor: Cursor<'d>,
}

impl<'d> Lookup<'d> {
    pub(crate) fn get(&mut self, rowid: i64) -> Result<Option<Row<'d>>> {
        match self.cursor.seek(rowid) {
            Ok(Some((page, cell))) => self.db.row_at(self.table, &page, &cell).map(Some),
            Ok(None) => Ok(None),
            Err(e) => Err(e.in_table(&self.table.name).in_row(rowid)),
        }
    }
}

impl Database {
    /// Opens the database at `path` with its `-wal` or `-journal` file, read-only.
    ///
    /// # Errors
    ///
    /// The file cannot be read, is not a SQLite database, or breaks the file format.
    #[cfg(feature = "std")]
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        use source::file::File;
        let path = path.as_ref();
        // The main file's pages are kept once read: a checkpoint writes there only pages whose newer
        // versions are in the WAL, read first. The WAL itself is read afresh, to notice a restarted log.
        let main =
            File::open(path, true)?.ok_or_else(|| Error::new(ErrorKind::Io(std::io::ErrorKind::NotFound)))?;
        let sidecar = |suffix: &str| -> Result<Option<Source>> {
            let mut p = std::ffi::OsString::from(path.as_os_str());
            p.push(suffix);
            Ok(File::open(std::path::Path::new(&p), false)?.map(|f| Source::File(Arc::new(f))))
        };
        let mut db = Self::build(Source::File(Arc::new(main)), sidecar("-wal")?, sidecar("-journal")?)?;
        db.path = Some(path.to_path_buf());
        Ok(db)
    }

    /// Reads a database from bytes in memory, without copying them.
    ///
    /// # Errors
    ///
    /// The bytes are not a SQLite database or break the file format.
    pub fn from_bytes(db: impl Into<Arc<[u8]>>) -> Result<Self> {
        Self::build(Source::memory(db.into()), None, None)
    }

    /// Reads a database from bytes in memory together with its WAL or rollback journal.
    ///
    /// # Errors
    ///
    /// As [`Database::from_bytes`].
    pub fn from_parts(db: Arc<[u8]>, wal: Option<Arc<[u8]>>, journal: Option<Arc<[u8]>>) -> Result<Self> {
        Self::build(Source::memory(db), wal.map(Source::memory), journal.map(Source::memory))
    }

    fn build(main: Source, wal: Option<Source>, journal: Option<Source>) -> Result<Self> {
        let first = main.read(0, 100).map_err(|_| Error::at(ErrorKind::NotADatabase, 0))?;
        let page_size = header::page_size(&first)?;
        let wal_mode = first.get(19) == Some(&2);
        let wal = match (wal_mode, wal) {
            (true, Some(w)) => Wal::open(w, page_size),
            _ => None,
        };
        let journal = match (wal_mode, journal) {
            (false, Some(j)) => Journal::open(&j, page_size),
            _ => None,
        };
        let mut db = Self {
            main,
            wal,
            journal,
            dirty: BTreeMap::new(),
            header: header::Header::parse(&first)?,
            page_count: 1,
            usable: 512,
            tables: Vec::new(),
            indexes: Vec::new(),
            triggers: Vec::new(),
            refused: Vec::new(),
            #[cfg(feature = "std")]
            path: None,
        };
        let file_pages = u32::try_from(db.main.len() / u64::from(page_size)).unwrap_or(u32::MAX);
        let page1 = db.page(1)?;
        db.header = Header::parse(&page1)?;
        db.header.check_encoding()?;
        db.usable = db.header.usable_size() as usize;
        db.page_count = match (&db.wal, &db.journal) {
            (Some(w), _) => w.pages,
            (None, Some(j)) => j.pages_before,
            _ => db.header.page_count.unwrap_or(file_pages),
        }
        .max(1);
        db.read_schema()?;
        Ok(db)
    }

    /// The database header as of the snapshot.
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// The number of pages in the snapshot.
    pub fn page_count(&self) -> u32 {
        self.page_count
    }

    /// Whether a write-ahead log or a hot rollback journal was applied.
    pub fn has_overlay(&self) -> bool {
        self.wal.is_some() || self.journal.is_some()
    }

    /// The pages the snapshot can read: the page count, but no more than the main file holds when neither a
    /// WAL, a journal nor an edit adds pages (a damaged header can claim more).
    pub(crate) fn pages_held(&self) -> u32 {
        if self.wal.is_some() || self.journal.is_some() || !self.dirty.is_empty() {
            return self.page_count;
        }
        let file = self.main.len() / u64::from(self.header.page_size.max(1));
        self.page_count.min(u32::try_from(file).unwrap_or(u32::MAX))
    }

    pub(crate) fn usable(&self) -> usize {
        self.usable
    }

    /// Page `n` as the snapshot sees it.
    pub(crate) fn page(&self, n: u32) -> Result<Bytes> {
        if n == 0 || n > self.page_count {
            return Err(Error::new(ErrorKind::PageOutOfRange(n)).in_page(n));
        }
        if let Some(p) = self.dirty.get(&n) {
            return Ok(p.clone());
        }
        if let Some(wal) = &self.wal {
            if let Some(p) = wal.page(n)? {
                return Ok(p);
            }
        }
        if let Some(p) = self.journal.as_ref().and_then(|j| j.page(n)) {
            return Ok(p);
        }
        let size = self.header.page_size as usize;
        self.main.read(u64::from(n - 1) * size as u64, size).map_err(|e| match e.kind() {
            ErrorKind::UnexpectedEnd => Error::new(ErrorKind::PageOutOfRange(n)).in_page(n),
            _ => e.in_page(n),
        })
    }

    /// Tables, views and virtual tables, in schema order (indexes and triggers are left out).
    pub fn tables(&self) -> &[Table] {
        &self.tables
    }

    /// The table called `name` (ASCII case-insensitive).
    ///
    /// # Errors
    ///
    /// No such table.
    pub fn table(&self, name: &str) -> Result<&Table> {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| Error::new(ErrorKind::NoSuchTable).in_table(name))
    }

    /// The rows of `table` in rowid order.
    ///
    /// # Errors
    ///
    /// The table cannot be read (a view, a virtual table, `WITHOUT ROWID`, generated columns).
    pub fn rows<'d>(&'d self, table: &'d Table) -> Result<Rows<'d>> {
        table.check_readable()?;
        Ok(Rows { db: self, table, cursor: Cursor::new(self, table.root), done: false })
    }

    /// The row of `table` with `rowid`, if there is one.
    ///
    /// # Errors
    ///
    /// The table cannot be read, or its B-tree is damaged on the way to the row.
    pub fn row<'d>(&'d self, table: &'d Table, rowid: i64) -> Result<Option<Row<'d>>> {
        self.lookup(table)?.get(rowid)
    }

    pub(crate) fn lookup<'d>(&'d self, table: &'d Table) -> Result<Lookup<'d>> {
        table.check_readable()?;
        Ok(Lookup { db: self, table, cursor: Cursor::new(self, table.root) })
    }

    /// The number of rows of `table`, counted from the leaf pages without decoding a row.
    ///
    /// # Errors
    ///
    /// As [`Database::rows`].
    pub fn count(&self, table: &Table) -> Result<u64> {
        table.check_readable()?;
        let mut cursor = Cursor::new(self, table.root);
        let mut n = 0u64;
        while let Some(cells) = cursor.skip_leaf().map_err(|e| e.in_table(&table.name))? {
            n += cells as u64;
        }
        Ok(n)
    }

    fn row_at<'d>(&self, table: &'d Table, page: &Page, cell: &LeafCell) -> Result<Row<'d>> {
        let payload = page.payload(self, cell).map_err(|e| e.in_table(&table.name).in_row(cell.rowid))?;
        Row::new(table, cell.rowid, payload)
    }

    /// Reads `sqlite_schema` (page 1) into tables, indexes and triggers.
    pub(crate) fn read_schema(&mut self) -> Result<()> {
        let schema = Table {
            name: "sqlite_schema".to_string(),
            kind: TableKind::Table,
            root: 1,
            sql: None,
            module: None,
            columns: ["type", "name", "tbl_name", "rootpage", "sql"]
                .iter()
                .map(|n| Column {
                    name: (*n).to_string(),
                    declared: String::new(),
                    affinity: Affinity::Blob,
                    default: Default::Literal(crate::value::OwnedValue::Null),
                    generated: false,
                    not_null: false,
                    collation: schema::Collation::Binary,
                })
                .collect(),
            primary_key: Vec::new(),
            rowid_alias: None,
            unreadable: None,
            uniques: Vec::new(),
            check: false,
            autoincrement: false,
            on_conflict: false,
            foreign_keys: Vec::new(),
            module_args: Vec::new(),
            without_rowid: false,
            target: "sqlite_schema".to_string(),
        };
        let mut tables = Vec::new();
        let mut indexes = Vec::new();
        let mut triggers = Vec::new();
        let mut refused = Vec::new();
        for row in self.rows(&schema)? {
            let row = row?;
            let bad =
                |why| Error::new(ErrorKind::InvalidSchema(why)).in_table("sqlite_schema").in_row(row.rowid);
            // SQLite takes the bytes as they are (identifiers may hold any byte above 0x7f); a byte sequence
            // that is not UTF-8 is replaced rather than refused. A type, name or table of another type is read
            // as text, as SQLite reads it; SQL that is not text is refused, as SQLite refuses it.
            let text = |i, strict| -> Result<Option<String>> {
                Ok(match row.get(i)? {
                    Value::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
                    Value::Null => None,
                    _ if strict => return Err(bad("the SQL column holds another type than text")),
                    Value::Blob(t) => Some(String::from_utf8_lossy(t).into_owned()),
                    Value::Integer(n) => Some(n.to_string()),
                    Value::Real(r) => Some(r.to_string()),
                })
            };
            let entry = text(0, false)?;
            let name = text(1, false)?.ok_or_else(|| bad("an entry has no name"))?;
            let target = text(2, false)?.unwrap_or_default();
            let sql = text(4, true)?;
            let created = sql.as_deref().and_then(schema::created);
            let typed = matches!(entry.as_deref(), Some("table" | "view" | "index" | "trigger"))
                || sql.is_none() && name.starts_with("sqlite_autoindex_");
            // SQLite refuses an entry whose type is none of the four, unless it is an automatic index known by
            // its name, and a table, index or view whose CREATE statement gives another name; it names a
            // trigger by its statement alone.
            if !typed {
                refused.push((name.clone(), "an entry's type is not table, index, view or trigger"));
            } else if created.as_ref().is_some_and(|(k, n)| *k != "trigger" && !n.eq_ignore_ascii_case(&name))
            {
                refused.push((name.clone(), "the CREATE statement gives another name"));
            }
            let root = match row.get(3)? {
                Value::Integer(r) => u32::try_from(r).unwrap_or(0),
                _ => 0,
            };
            // An automatic index (NULL SQL) is known by its name (file format, section 2.6), whatever its type
            // says, as SQLite knows it; an entry refused above is still read as what its SQL creates.
            let kind = match (entry.as_deref(), created.as_ref().map(|(k, _)| *k)) {
                (Some(k @ ("table" | "view" | "index" | "trigger")), _) | (_, Some(k)) => Some(k),
                (_, None) if sql.is_none() && name.starts_with("sqlite_autoindex_") => Some("index"),
                _ => None,
            };
            match kind {
                Some("table") => tables.push(self.table_from(TableKind::Table, name, target, root, sql)),
                Some("view") => tables.push(self.table_from(TableKind::View, name, target, root, sql)),
                Some("index") => indexes.push((name, target, root, sql)),
                // SQLite takes a trigger's name and table from its statement, not from the entry.
                Some("trigger") => triggers.push(Trigger {
                    name: created.map_or(name, |(_, n)| n),
                    table: sql.as_deref().and_then(schema::trigger_table).unwrap_or(target),
                }),
                _ => {}
            }
        }
        self.indexes =
            indexes.into_iter().map(|(n, t, r, sql)| index_from(&tables, n, t, r, sql.as_deref())).collect();
        self.tables = tables;
        self.triggers = triggers;
        self.refused = refused;
        Ok(())
    }

    fn table_from(
        &self,
        kind: TableKind,
        name: String,
        target: String,
        root: u32,
        sql: Option<String>,
    ) -> Table {
        let mut table = Table {
            target,
            name,
            kind,
            root,
            sql,
            module: None,
            columns: Vec::new(),
            primary_key: Vec::new(),
            rowid_alias: None,
            unreadable: None,
            uniques: Vec::new(),
            check: false,
            autoincrement: false,
            on_conflict: false,
            foreign_keys: Vec::new(),
            module_args: Vec::new(),
            without_rowid: false,
        };
        if kind == TableKind::View {
            table.unreadable = Some("a view has no rows of its own");
            return table;
        }
        let Some(parsed) = table.sql.as_deref().and_then(schema::parse) else {
            table.unreadable = Some(UNRECOGNISED_TABLE);
            return table;
        };
        if let Some(module) = parsed.virtual_module {
            table.kind = TableKind::Virtual;
            table.module = Some(module);
            table.module_args = parsed.virtual_args;
            table.unreadable = Some("a virtual table keeps its rows elsewhere");
            return table;
        }
        table.without_rowid = parsed.without_rowid;
        table.unreadable = if parsed.without_rowid {
            Some("WITHOUT ROWID tables are not read yet")
        } else if parsed.columns.iter().any(|c| c.generated) {
            Some("generated columns are not read yet")
        } else if root < 2 || root > self.page_count {
            Some("the root page is outside the database")
        } else {
            None
        };
        table.columns = parsed.columns;
        table.primary_key = parsed.primary_key;
        table.rowid_alias = parsed.rowid_alias;
        table.uniques = parsed.uniques;
        table.check = parsed.check;
        table.autoincrement = parsed.autoincrement;
        table.on_conflict = parsed.on_conflict;
        table.foreign_keys = parsed.foreign_keys;
        table
    }
}

/// The table and constraint number an automatic index's name gives: `sqlite_autoindex_<table>_<n>`.
fn automatic(name: &str) -> Option<(&str, usize)> {
    let (table, n) = name.strip_prefix("sqlite_autoindex_")?.rsplit_once('_')?;
    Some((table, n.parse().ok()?))
}

/// An index from its schema entry: an automatic one from its table's constraints, any other from its SQL.
fn index_from(tables: &[Table], name: String, table: String, root: u32, sql: Option<&str>) -> Index {
    // An automatic index `sqlite_autoindex_<table>_<n>` belongs to its table by name, whatever its `tbl_name`
    // (observed: SQLite matches the row to the n-th key constraint of the table it names).
    let auto = sql.is_none().then(|| automatic(&name)).flatten();
    let table = auto.map_or(table, |(t, _)| t.to_string());
    let n = auto.map(|(_, n)| n);
    let mut index = Index { name, table, root, unique: false, parts: Vec::new(), unsupported: None };
    let Some(t) = tables.iter().find(|t| t.name.eq_ignore_ascii_case(&index.table)) else {
        index.unsupported = Some("the indexed table is missing");
        return index;
    };
    let collation = |p: KeyPart| KeyPart {
        collation: Some(
            p.collation.unwrap_or(t.columns.get(p.column).map_or(Collation::Binary, |c| c.collation)),
        ),
        ..p
    };
    match sql {
        None => match n.and_then(|n| n.checked_sub(1)).and_then(|i| t.uniques.get(i)) {
            Some(Unique { parts, .. }) => {
                index.unique = true;
                index.parts = parts.iter().copied().map(collation).collect();
            }
            None => index.unsupported = Some(ORPHAN_INDEX),
        },
        Some(sql) => match schema::parse_index(sql) {
            None => index.unsupported = Some(UNRECOGNISED_INDEX),
            Some(p) if p.partial => index.unsupported = Some("a partial index (WHERE) is not kept by geopkg"),
            Some(p) => {
                index.unique = p.unique;
                match p.parts {
                    None => index.unsupported = Some("an index on an expression is not kept by geopkg"),
                    Some(parts) => {
                        for (column, coll, desc) in parts {
                            match t.column(&column) {
                                Some(c) => {
                                    index.parts.push(collation(KeyPart { column: c, collation: coll, desc }));
                                }
                                None => index.unsupported = Some("an index on the rowid or a missing column"),
                            }
                        }
                    }
                }
            }
        },
    }
    if index.parts.iter().any(|p| p.collation == Some(Collation::Other)) {
        index.unsupported = Some("an index with an application-defined collation");
    }
    index
}

#[cfg(test)]
mod tests;
