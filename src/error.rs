//! One error type for every decoder and builder, with the place it happened.

use alloc::boxed::Box;
use alloc::string::String;
use core::fmt;

/// What went wrong, and where.
///
/// Every error from geopkg says what was expected and, when the input is bytes, at which byte offset it
/// failed, in which table, change and column. Field values never appear in an error, so errors can be logged
/// without leaking attribute data, and table names are shown escaped, so a name with control characters
/// cannot forge a log line.
///
/// An error is one pointer wide, so a `Result` costs little more than its value.
#[derive(Clone, PartialEq, Eq)]
pub struct Error(Box<Inner>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Inner {
    kind: ErrorKind,
    offset: Option<usize>,
    page: Option<u32>,
    table: Option<String>,
    row: Option<i64>,
    change: Option<usize>,
    column: Option<usize>,
    object: Option<String>,
    /// Every conflict of a changeset apply, this one first.
    conflicts: alloc::vec::Vec<Error>,
}

/// The kind of an [`Error`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The input ended inside a structure.
    UnexpectedEnd,
    /// A table block must start with `T` (changeset) or `P` (patchset).
    InvalidTableMarker(u8),
    /// A changeset and a patchset were mixed, in one input or in one operation.
    MixedKinds,
    /// A table must have between 1 and 32 767 columns.
    InvalidColumnCount(u64),
    /// A table must have at least one primary-key column.
    NoPrimaryKey,
    /// A primary-key flag names a position beyond the column count.
    InvalidPrimaryKeyFlag(u8),
    /// Primary-key columns must be distinct and within the table.
    InvalidPrimaryKey,
    /// A table name must end with a zero byte.
    UnterminatedTableName,
    /// A table name must be UTF-8 and not empty.
    InvalidTableName,
    /// An operation byte must be INSERT (`0x12`), UPDATE (`0x17`) or DELETE (`0x09`).
    InvalidOperation(u8),
    /// The indirect flag must be 0 or 1.
    InvalidIndirectFlag(u8),
    /// A value type byte must be between `0x00` and `0x05`.
    InvalidValueType(u8),
    /// A value is undefined where the operation requires one.
    UndefinedValue,
    /// A length is larger than the rest of the input.
    LengthTooLarge(u64),
    /// A record has the wrong number of values for its table.
    WrongValueCount {
        /// Values the table needs.
        expected: usize,
        /// Values given.
        found: usize,
    },
    /// An update changes no column, or tries to change a primary-key column.
    InvalidUpdate,
    /// A change was added before any table.
    NoTable,
    /// The operation needs old values, which a patchset does not have.
    Patchset,
    /// Two changesets describe the same table with different columns or keys.
    SchemaMismatch,
    /// Two changesets disagree about a row: one inserts a key the other updates or deletes.
    InconsistentRow,
    /// An insert of ours needs a new integer key, and every key above the ones taken is in use (the largest is
    /// `i64::MAX`).
    NoFreeKey,
    /// A geometry blob does not start with the GeoPackage magic `GP`.
    InvalidGeometryMagic,
    /// A GeoPackage geometry header version other than 0.
    UnsupportedGeometryVersion(u8),
    /// The geometry header flags use reserved bits or an envelope code above 4.
    InvalidGeometryFlags(u8),
    /// A well-known binary byte-order mark other than 0 or 1.
    InvalidByteOrder(u8),
    /// A well-known binary geometry type GeoJSON cannot express or geopkg does not decode.
    UnsupportedGeometryType(u32),
    /// A geometry collection is nested deeper than 32 levels.
    GeometryTooDeep,
    /// A part of a multi-geometry has the wrong type.
    InvalidGeometryPart(u32),
    /// The geometry uses the GeoPackage extended encoding, whose body geopkg does not decode.
    ExtendedGeometry,
    /// The input does not start with the SQLite header string `SQLite format 3\0`.
    NotADatabase,
    /// The page size is not a power of two from 512 to 65536, or leaves fewer than 480 usable bytes.
    UnsupportedPageSize(u32),
    /// The text encoding is UTF-16 (2 or 3) or not defined; geopkg reads UTF-8 files (1).
    UnsupportedEncoding(u32),
    /// The file format read version or schema format is one geopkg does not know.
    UnsupportedFormat,
    /// A page breaks a rule of the B-tree page format; the text names the rule.
    InvalidPage(&'static str),
    /// A page number is 0 or beyond the end of the database.
    PageOutOfRange(u32),
    /// A B-tree or R-tree is deeper than 64 levels, or a traversal visits more pages than the file has.
    TreeTooDeep,
    /// An overflow chain is shorter or longer than its payload, or leaves the file.
    InvalidOverflow,
    /// A record header or value breaks the record format.
    InvalidRecord(&'static str),
    /// A schema entry cannot be used; the text says why.
    InvalidSchema(&'static str),
    /// The table's rows cannot be read: a view, a virtual table, `WITHOUT ROWID` or generated columns.
    NotReadable(&'static str),
    /// No table or layer has this name.
    NoSuchTable,
    /// No column has this name.
    NoSuchColumn,
    /// A short record needs a column default that is not a literal.
    UnsupportedDefault,
    /// An R-tree node blob breaks the node layout.
    InvalidRTree(&'static str),
    /// The write-ahead log was reset by another program since the database was opened.
    Changed,
    /// A value does not fit its column's declared type in a typed export.
    UnexpectedType,
    /// A record batch holds more than 2 GiB of text or binary in one column; ask for fewer rows per batch.
    BatchTooLarge,
    /// Two databases to diff do not have the same tables.
    DifferentTables,
    /// A table to diff has different columns or a different key in the two databases.
    DifferentSchema,
    /// Another program has the file open, or holds a lock on it; nothing was written.
    Busy,
    /// The table or file cannot be written faithfully; the reason names what geopkg does not model.
    NotWritable(&'static str),
    /// No row has this id.
    NoSuchRow,
    /// A unique index or primary key already holds these values.
    UniqueViolation,
    /// A NOT NULL column would hold NULL.
    NotNull,
    /// A foreign key names a parent row that does not exist (the error's object is the parent table).
    ForeignKeyViolation,
    /// A geometry does not fit its layer: the text says how (type, spatial reference system, z or m).
    GeometryMismatch(&'static str),
    /// No spatial reference system has this id in `gpkg_spatial_ref_sys`.
    NoSuchSrs(i64),
    /// A layer cannot be created as described: the text says why, the object names what.
    InvalidLayer(&'static str),
    /// An `INTEGER PRIMARY KEY` column would hold something other than an integer.
    DatatypeMismatch,
    /// A change of a changeset does not match the database: the reason says how.
    ApplyConflict(&'static str),
    /// No rowid is left: the largest possible one is in use.
    Full,
    /// This needs a facility the platform or build does not have.
    Unsupported(&'static str),
    /// Reading or writing a file failed.
    #[cfg(feature = "std")]
    Io(std::io::ErrorKind),
}

impl Error {
    pub(crate) fn new(kind: ErrorKind) -> Self {
        Self(Box::new(Inner {
            kind,
            offset: None,
            page: None,
            table: None,
            row: None,
            change: None,
            column: None,
            object: None,
            conflicts: alloc::vec::Vec::new(),
        }))
    }

    /// This error, the first conflict of an apply, with every conflict attached.
    pub(crate) fn with_conflicts(mut self, all: alloc::vec::Vec<Error>) -> Self {
        self.0.conflicts = all;
        self
    }

    pub(crate) fn at(kind: ErrorKind, offset: usize) -> Self {
        let mut e = Self::new(kind);
        e.0.offset = Some(offset);
        e
    }

    pub(crate) fn in_table(mut self, table: &str) -> Self {
        if self.0.table.is_none() {
            self.0.table = Some(String::from(table));
        }
        self
    }

    pub(crate) fn in_page(mut self, page: u32) -> Self {
        if self.0.page.is_none() {
            self.0.page = Some(page);
        }
        self
    }

    pub(crate) fn in_row(mut self, row: i64) -> Self {
        if self.0.row.is_none() {
            self.0.row = Some(row);
        }
        self
    }

    pub(crate) fn in_change(mut self, change: usize) -> Self {
        if self.0.change.is_none() {
            self.0.change = Some(change);
        }
        self
    }

    pub(crate) fn in_column(mut self, column: usize) -> Self {
        if self.0.column.is_none() {
            self.0.column = Some(column);
        }
        self
    }

    pub(crate) fn in_object(mut self, object: &str) -> Self {
        if self.0.object.is_none() {
            self.0.object = Some(String::from(object));
        }
        self
    }

    /// What went wrong.
    pub fn kind(&self) -> &ErrorKind {
        &self.0.kind
    }

    /// The byte offset in the input, when the error comes from decoding bytes.
    pub fn offset(&self) -> Option<usize> {
        self.0.offset
    }

    /// The table the error occurred in, when known.
    pub fn table(&self) -> Option<&str> {
        self.0.table.as_deref()
    }

    /// The database page, counted from 1, when the error comes from reading a file.
    pub fn page(&self) -> Option<u32> {
        self.0.page
    }

    /// The rowid of the row the error occurred in, when known.
    pub fn row(&self) -> Option<i64> {
        self.0.row
    }

    /// The index of the change within the whole changeset, counted from 0, when known.
    pub fn change(&self) -> Option<usize> {
        self.0.change
    }

    /// The column index, counted from 0, when known.
    pub fn column(&self) -> Option<usize> {
        self.0.column
    }

    /// The schema object the error names (an index, trigger or constraint), when there is one.
    pub fn object(&self) -> Option<&str> {
        self.0.object.as_deref()
    }

    /// Every conflict of a changeset apply ([`ErrorKind::ApplyConflict`]), each with its change, table, row and
    /// column; this error is the first of them. Empty for other errors.
    pub fn conflicts(&self) -> &[Error] {
        &self.0.conflicts
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut sep = "";
        if let Some(page) = self.0.page {
            write!(f, "page {page}")?;
            sep = " ";
        }
        if let Some(offset) = self.0.offset {
            write!(f, "{sep}byte {offset}")?;
            sep = " ";
        }
        let context = self.0.table.is_some()
            || self.0.row.is_some()
            || self.0.change.is_some()
            || self.0.column.is_some()
            || self.0.object.is_some();
        if context {
            f.write_str(sep)?;
            f.write_str("(")?;
            let mut inner = "";
            if let Some(table) = &self.0.table {
                // Debug escaping keeps control characters out of logs and terminals.
                write!(f, "table {table:?}")?;
                inner = ", ";
            }
            if let Some(row) = self.0.row {
                write!(f, "{inner}row {row}")?;
                inner = ", ";
            }
            if let Some(change) = self.0.change {
                write!(f, "{inner}change {change}")?;
                inner = ", ";
            }
            if let Some(column) = self.0.column {
                write!(f, "{inner}column {column}")?;
                inner = ", ";
            }
            if let Some(object) = &self.0.object {
                write!(f, "{inner}{object:?}")?;
            }
            f.write_str(")")?;
        }
        if !sep.is_empty() || context {
            f.write_str(": ")?;
        }
        fmt::Display::fmt(&self.0.kind, f)?;
        match self.0.conflicts.len() {
            0 | 1 => Ok(()),
            2 => f.write_str(" (and 1 more conflict)"),
            n => write!(f, " (and {} more conflicts)", n - 1),
        }
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let i = &self.0;
        f.debug_struct("Error")
            .field("kind", &i.kind)
            .field("offset", &i.offset)
            .field("page", &i.page)
            .field("table", &i.table)
            .field("row", &i.row)
            .field("change", &i.change)
            .field("column", &i.column)
            .field("object", &i.object)
            .finish()
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedEnd => f.write_str("the input ends inside a structure"),
            Self::InvalidTableMarker(b) => {
                write!(f, "a table block starts with 'T' or 'P', found 0x{b:02x}")
            }
            Self::MixedKinds => f.write_str("changesets and patchsets cannot be mixed"),
            Self::InvalidColumnCount(n) => write!(f, "a table has 1 to 32767 columns, found {n}"),
            Self::NoPrimaryKey => f.write_str("a table needs at least one primary-key column"),
            Self::InvalidPrimaryKeyFlag(b) => {
                write!(f, "primary-key position {b} is beyond the column count")
            }
            Self::InvalidPrimaryKey => {
                f.write_str("primary-key columns must be distinct and within the table")
            }
            Self::UnterminatedTableName => f.write_str("the table name has no terminating zero byte"),
            Self::InvalidTableName => f.write_str("a table name must be non-empty UTF-8"),
            Self::InvalidOperation(b) => {
                write!(f, "an operation is INSERT (0x12), UPDATE (0x17) or DELETE (0x09), found 0x{b:02x}")
            }
            Self::InvalidIndirectFlag(b) => write!(f, "the indirect flag is 0 or 1, found {b}"),
            Self::InvalidValueType(b) => {
                write!(f, "a value type is 0x00 to 0x05, found 0x{b:02x}")
            }
            Self::UndefinedValue => f.write_str("a value is undefined where the operation needs one"),
            Self::LengthTooLarge(n) => write!(f, "length {n} is larger than the rest of the input"),
            Self::WrongValueCount { expected, found } => {
                write!(f, "the table needs {expected} values, found {found}")
            }
            Self::InvalidUpdate => {
                f.write_str("an update changes at least one column and never a primary-key column")
            }
            Self::NoTable => f.write_str("a change needs a table first"),
            Self::Patchset => f.write_str("this needs old values, which a patchset does not have"),
            Self::SchemaMismatch => {
                f.write_str("the same table appears with different columns or primary key")
            }
            Self::InconsistentRow => f.write_str("one changeset inserts a key the other updates or deletes"),
            Self::NoFreeKey => f.write_str("no integer key is free for a renumbered insert"),
            Self::InvalidGeometryMagic => f.write_str("a GeoPackage geometry starts with 'GP'"),
            Self::UnsupportedGeometryVersion(v) => {
                write!(f, "GeoPackage geometry version {v} is not 0")
            }
            Self::InvalidGeometryFlags(b) => write!(f, "geometry flags 0x{b:02x} are invalid"),
            Self::InvalidByteOrder(b) => write!(f, "a byte-order mark is 0 or 1, found {b}"),
            Self::UnsupportedGeometryType(t) => {
                write!(f, "geometry type {t} has no GeoJSON form or is not supported")
            }
            Self::GeometryTooDeep => f.write_str("geometry collections are nested deeper than 32 levels"),
            Self::InvalidGeometryPart(t) => write!(f, "geometry type {t} is not allowed in this collection"),
            Self::ExtendedGeometry => f.write_str("extended GeoPackage geometries are not decoded"),
            Self::NotADatabase => f.write_str("the file does not start with \"SQLite format 3\""),
            Self::UnsupportedPageSize(n) => write!(f, "page size {n} is not allowed"),
            Self::UnsupportedEncoding(n) => {
                write!(f, "text encoding {n} is not UTF-8 (1); geopkg reads UTF-8 files")
            }
            Self::UnsupportedFormat => f.write_str("the file format version is newer than geopkg reads"),
            Self::InvalidPage(why) => write!(f, "invalid B-tree page: {why}"),
            Self::PageOutOfRange(n) => write!(f, "page number {n} is outside the database"),
            Self::TreeTooDeep => f.write_str("a tree is deeper than 64 levels or loops"),
            Self::InvalidOverflow => f.write_str("an overflow chain does not match its payload"),
            Self::InvalidRecord(why) => write!(f, "invalid record: {why}"),
            Self::InvalidSchema(why) => write!(f, "invalid schema: {why}"),
            Self::NotReadable(why) => write!(f, "rows cannot be read: {why}"),
            Self::NoSuchTable => f.write_str("no such table or layer"),
            Self::NoSuchColumn => f.write_str("no such column"),
            Self::UnsupportedDefault => {
                f.write_str("the row predates this column and its default is not a literal")
            }
            Self::InvalidRTree(why) => write!(f, "invalid R-tree: {why}"),
            Self::Changed => f.write_str("the write-ahead log was reset by another program since opening"),
            Self::UnexpectedType => f.write_str("the value does not fit the column's declared type"),
            Self::BatchTooLarge => {
                f.write_str("a batch holds more than 2 GiB in one column; use fewer rows per batch")
            }
            Self::DifferentTables => f.write_str("the two databases do not have the same tables"),
            Self::DifferentSchema => f.write_str("the table has different columns in the two databases"),
            Self::Busy => f.write_str("another program has the file open or locked; nothing was written"),
            Self::NotWritable(why) => write!(f, "cannot be written faithfully: {why}"),
            Self::NoSuchRow => f.write_str("no row has this id"),
            Self::UniqueViolation => f.write_str("a unique index or primary key already holds these values"),
            Self::NotNull => f.write_str("a NOT NULL column would hold NULL"),
            Self::ForeignKeyViolation => f.write_str("a foreign key names a parent row that does not exist"),
            Self::GeometryMismatch(why) => write!(f, "the geometry does not fit its layer: {why}"),
            Self::NoSuchSrs(id) => {
                write!(
                    f,
                    "no spatial reference system {id} in gpkg_spatial_ref_sys (add it with Edit::add_srs)"
                )
            }
            Self::InvalidLayer(why) => write!(f, "the layer cannot be created: {why}"),
            Self::DatatypeMismatch => f.write_str("an INTEGER PRIMARY KEY column holds only integers"),
            Self::ApplyConflict(why) => write!(f, "the changeset does not match the database: {why}"),
            Self::Full => f.write_str("the largest rowid is in use; no new rowid is left"),
            Self::Unsupported(why) => write!(f, "not supported here: {why}"),
            #[cfg(feature = "std")]
            Self::Io(kind) => write!(f, "file I/O failed: {kind}"),
        }
    }
}

impl core::error::Error for Error {}

#[cfg(feature = "std")]
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::new(ErrorKind::Io(e.kind()))
    }
}

/// `Result` with geopkg's [`Error`].
pub type Result<T, E = Error> = core::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    #[test]
    fn display_is_one_escaped_line() {
        let e = Error::at(ErrorKind::InvalidValueType(7), 12)
            .in_table("a\nb\u{1b}[31m")
            .in_change(3)
            .in_column(2);
        let s = e.to_string();
        assert_eq!(
            s,
            "byte 12 (table \"a\\nb\\u{1b}[31m\", change 3, column 2): a value type is 0x00 to 0x05, found 0x07"
        );
        assert!(!s.contains('\n'));
    }

    #[test]
    fn display_without_context() {
        assert_eq!(Error::new(ErrorKind::NoTable).to_string(), "a change needs a table first");
    }
}
