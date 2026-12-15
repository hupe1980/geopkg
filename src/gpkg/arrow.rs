//! Features as an Apache Arrow IPC stream, the geometry as GeoArrow WKB.
//!
//! The stream is the Arrow IPC streaming format (Arrow Columnar Format, "Serialization and Interprocess
//! Communication", version 5): a schema message, one record batch message per batch, and the end-of-stream
//! marker. Each message is the continuation marker `0xFFFFFFFF`, the metadata size, a `Message` flatbuffer
//! (`Message.fbs`, `Schema.fbs`; encoding per the FlatBuffers "Internals" document) padded to 8 bytes, and the
//! body, whose buffers are 8-byte aligned. Arrow readers (arrow-rs `StreamReader`, pyarrow `ipc.open_stream`,
//! Polars, DuckDB) read it as is.
//!
//! Column types follow the declared GeoPackage data types (OGC 12-128 §1.1.1.1.3, Table 1): `BOOLEAN` becomes
//! Bool; `TINYINT`, `SMALLINT`, `MEDIUMINT`, `INT` and `INTEGER` become Int64; `FLOAT`, `DOUBLE` and `REAL`
//! Float64; `TEXT`, `DATE` and `DATETIME` Utf8; `BLOB` Binary; any other declared type goes by its SQLite
//! affinity. The geometry column is Binary holding the geometry's WKB (GeoPackage stores ISO WKB, §2.1.3)
//! with the field metadata `ARROW:extension:name` = `geoarrow.wkb` (GeoArrow 0.2, "Extension Types"); an
//! extended geometry is null. Every column is nullable except the feature id, which comes first as `fid` when
//! the table has no integer key column.
//!
//! SQLite does not enforce declared types, so a row can hold a value its column type does not fit: an integer
//! in a Float64 column becomes a float, a whole-number real in an Int64 column an integer, text in a Binary
//! column its bytes, non-UTF-8 text in a Utf8 column gets U+FFFD; anything else is an error naming the row and
//! column.

use alloc::string::String;
use alloc::vec::Vec;

use super::{Feature, Features};
use crate::error::{Error, ErrorKind, Result};
use crate::geometry::Geometry;
use crate::sqlite::Affinity;
use crate::value::{Value, exact_int};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bool,
    Int,
    Real,
    Text,
    Blob,
    Geometry,
}

impl Kind {
    fn of(declared: &str, affinity: Affinity) -> Self {
        let base = declared.split('(').next().unwrap_or_default().trim();
        match base.to_ascii_uppercase().as_str() {
            "BOOLEAN" => Self::Bool,
            "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "INTEGER" => Self::Int,
            "FLOAT" | "DOUBLE" | "REAL" => Self::Real,
            "TEXT" | "DATE" | "DATETIME" => Self::Text,
            "BLOB" => Self::Blob,
            _ => match affinity {
                Affinity::Integer => Self::Int,
                Affinity::Real | Affinity::Numeric => Self::Real,
                Affinity::Text => Self::Text,
                Affinity::Blob => Self::Blob,
            },
        }
    }
}

/// One output column: a table column, or the row id when the table has no integer key column.
struct Column {
    name: String,
    index: Option<usize>,
    kind: Kind,
    nullable: bool,
    metadata: Vec<(String, String)>,
}

/// An Arrow IPC stream of features, one message at a time; see [`Features::to_arrow`].
///
/// The first item is the schema message, then one item per record batch, then the end-of-stream marker.
/// Written one after another they form a stream every Arrow reader opens.
pub struct ArrowStream<'g> {
    features: Features<'g>,
    columns: Vec<Column>,
    rows: usize,
    /// Bytes of values each column took in the last batch: the capacity to start the next one with.
    sizes: Vec<usize>,
    state: State,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Schema,
    Batches,
    Done,
}

impl core::fmt::Debug for ArrowStream<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let names: Vec<&str> = self.columns.iter().map(|c| c.name.as_str()).collect();
        f.debug_struct("ArrowStream")
            .field("columns", &names)
            .field("rows", &self.rows)
            .finish_non_exhaustive()
    }
}

impl<'g> Features<'g> {
    /// The features as an Apache Arrow IPC stream of record batches of at most `rows` rows (at least 1),
    /// geometry as GeoArrow WKB; see the module documentation for the column types.
    ///
    /// ```
    /// # fn main() -> Result<(), geopkg::Error> {
    /// # let gpkg = geopkg::GeoPackage::from_bytes(std::fs::read("tests/data/points.gpkg").unwrap())?;
    /// let stream: Vec<u8> = gpkg.layer("points")?.features()?.to_arrow(65_536).to_bytes()?;
    /// // pyarrow.ipc.open_stream(stream), arrow_ipc::reader::StreamReader::try_new(&stream[..], None), ...
    /// # assert_eq!(&stream[..4], &[0xff; 4]);
    /// # Ok(()) }
    /// ```
    pub fn to_arrow(self, rows: usize) -> ArrowStream<'g> {
        let layer = self.layer;
        let table = layer.table();
        let geometry = layer.info.geometry.as_ref().map(|(_, i)| *i);
        let mut columns = Vec::new();
        if table.rowid_alias().is_none() {
            columns.push(Column {
                name: "fid".into(),
                index: None,
                kind: Kind::Int,
                nullable: false,
                metadata: Vec::new(),
            });
        }
        for (i, c) in table.columns().iter().enumerate() {
            let kind =
                if Some(i) == geometry { Kind::Geometry } else { Kind::of(c.declared_type(), c.affinity()) };
            let mut metadata = Vec::new();
            if kind == Kind::Geometry {
                metadata.push(("ARROW:extension:name".into(), "geoarrow.wkb".into()));
                if let Some(srs) = layer.srs().filter(|s| s.organization_id > 0) {
                    let crs = alloc::format!("{}:{}", srs.organization, srs.organization_id);
                    let mut json = String::from("{\"crs\":");
                    crate::json::string(&mut json, crs.as_bytes());
                    json.push('}');
                    metadata.push(("ARROW:extension:metadata".into(), json));
                }
            }
            let nullable = Some(i) != table.rowid_alias();
            columns.push(Column { name: c.name().into(), index: Some(i), kind, nullable, metadata });
        }
        let sizes = alloc::vec![0; columns.len()];
        ArrowStream { features: self, columns, rows: rows.max(1), sizes, state: State::Schema }
    }
}

impl ArrowStream<'_> {
    /// The whole stream in one buffer.
    ///
    /// # Errors
    ///
    /// As the iterator: the first error reading a feature.
    pub fn to_bytes(mut self) -> Result<Vec<u8>> {
        let mut out = schema(&self.columns);
        self.state = State::Batches;
        while self.batch(&mut out)? {}
        out.extend_from_slice(&END);
        Ok(out)
    }

    /// Appends the next record batch message to `out`; `false` when no feature is left.
    fn batch(&mut self, out: &mut Vec<u8>) -> Result<bool> {
        // The first batch starts with room for up to 65536 fixed-width values; later ones with what the last
        // one took.
        let first = self.rows.min(1 << 16);
        let mut builders: Vec<Builder> = self
            .columns
            .iter()
            .zip(&self.sizes)
            .map(|(c, &size)| Builder::new(c.kind, first, size))
            .collect();
        let mut rows = 0usize;
        for feature in self.features.by_ref() {
            let feature = feature?;
            for (b, c) in builders.iter_mut().zip(&self.columns) {
                b.push(&feature, c)?;
            }
            rows += 1;
            if rows == self.rows {
                break;
            }
        }
        if rows == 0 {
            return Ok(false);
        }
        let mut nodes = Vec::with_capacity(builders.len());
        let mut buffers = Vec::new();
        let mut body = 0;
        let parts: Vec<Vec<u8>> = builders
            .into_iter()
            .zip(&mut self.sizes)
            .flat_map(|(b, size)| {
                nodes.push((long(rows), long(b.nulls)));
                *size = b.values.len();
                b.finish()
            })
            .collect();
        for part in &parts {
            buffers.push((long(body), long(part.len())));
            body += part.len().next_multiple_of(8);
        }
        // The body follows the metadata, which ends 8-aligned, so padding the output pads the body.
        let start = out.len();
        out.reserve(body + 256 + 32 * buffers.len());
        out.extend_from_slice(&record_batch(rows, &nodes, &buffers, body));
        for part in &parts {
            out.extend_from_slice(part);
            pad(out, 8);
        }
        debug_assert_eq!((out.len() - start) % 8, 0);
        Ok(true)
    }
}

impl Iterator for ArrowStream<'_> {
    type Item = Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.state {
            State::Schema => {
                self.state = State::Batches;
                Some(Ok(schema(&self.columns)))
            }
            State::Batches => {
                let mut out = Vec::new();
                match self.batch(&mut out) {
                    Ok(true) => Some(Ok(out)),
                    Ok(false) => {
                        self.state = State::Done;
                        Some(Ok(END.to_vec()))
                    }
                    Err(e) => {
                        self.state = State::Done;
                        Some(Err(e))
                    }
                }
            }
            State::Done => None,
        }
    }
}

impl core::iter::FusedIterator for ArrowStream<'_> {}

/// The end-of-stream marker: a continuation and a zero metadata length (Arrow IPC "Streaming format").
const END: [u8; 8] = [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0];

/// A length as the 64-bit integers of the IPC metadata.
fn long(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn pad(out: &mut Vec<u8>, align: usize) {
    while out.len() % align != 0 {
        out.push(0);
    }
}

fn value<'a>(f: &'a Feature<'_>, c: &Column) -> Result<Value<'a>> {
    match c.index {
        Some(i) => f.row().get(i),
        None => Ok(Value::Integer(f.id())),
    }
}

/// Sets bit `i` of a least-significant-bit-first bitmap, growing it as needed.
fn set_bit(bits: &mut Vec<u8>, i: usize, on: bool) {
    if bits.len() <= i / 8 {
        bits.push(0);
    }
    if on {
        if let Some(b) = bits.get_mut(i / 8) {
            *b |= 1 << (i % 8);
        }
    }
}

/// One column of a batch being built (Arrow Columnar Format, "Physical Memory Layout"): a validity bitmap,
/// then the values (fixed-width, a bitmap for Bool, or 32-bit offsets and data for Utf8 and Binary).
struct Builder {
    kind: Kind,
    len: usize,
    nulls: usize,
    validity: Vec<u8>,
    values: Vec<u8>,
    offsets: Vec<u8>,
}

impl Builder {
    /// A builder with room for `rows` values, and `size` bytes of values when that is more.
    fn new(kind: Kind, rows: usize, size: usize) -> Self {
        let (mut offsets, fixed) = match kind {
            Kind::Text | Kind::Blob | Kind::Geometry => (Vec::with_capacity(4 * (rows + 1)), 0),
            Kind::Bool => (Vec::new(), rows.div_ceil(8)),
            Kind::Int | Kind::Real => (Vec::new(), 8 * rows),
        };
        if matches!(kind, Kind::Text | Kind::Blob | Kind::Geometry) {
            offsets.extend_from_slice(&0i32.to_le_bytes());
        }
        let values = Vec::with_capacity(fixed.max(size));
        Self { kind, len: 0, nulls: 0, validity: Vec::new(), values, offsets }
    }

    fn push(&mut self, feature: &Feature<'_>, column: &Column) -> Result<()> {
        let mismatch = || {
            let error =
                Error::new(ErrorKind::UnexpectedType).in_table(feature.layer().name()).in_row(feature.id());
            match column.index {
                Some(i) => error.in_column(i),
                None => error,
            }
        };
        let present = match (self.kind, value(feature, column)?) {
            (Kind::Bool, Value::Null) => {
                set_bit(&mut self.values, self.len, false);
                false
            }
            (Kind::Bool, Value::Integer(i)) => {
                set_bit(&mut self.values, self.len, i != 0);
                true
            }
            (Kind::Int | Kind::Real, Value::Null) => {
                self.values.extend_from_slice(&[0; 8]);
                false
            }
            (Kind::Int, Value::Integer(i)) => {
                self.values.extend_from_slice(&i.to_le_bytes());
                true
            }
            (Kind::Int, Value::Real(r)) => {
                self.values.extend_from_slice(&exact_int(r).ok_or_else(mismatch)?.to_le_bytes());
                true
            }
            #[allow(clippy::cast_precision_loss)]
            (Kind::Real, Value::Integer(i)) => {
                self.values.extend_from_slice(&(i as f64).to_le_bytes());
                true
            }
            (Kind::Real, Value::Real(r)) => {
                self.values.extend_from_slice(&r.to_le_bytes());
                true
            }
            (Kind::Text | Kind::Blob | Kind::Geometry, Value::Null) => false,
            (Kind::Text, Value::Text(t)) => {
                // Arrow's Utf8 must be valid UTF-8; ASCII, the common case, is checked a word at a time.
                if t.is_ascii() || core::str::from_utf8(t).is_ok() {
                    self.values.extend_from_slice(t);
                } else {
                    self.values.extend_from_slice(String::from_utf8_lossy(t).as_bytes());
                }
                true
            }
            (Kind::Blob, Value::Blob(b) | Value::Text(b)) => {
                self.values.extend_from_slice(b);
                true
            }
            (Kind::Geometry, Value::Blob(b)) => {
                let g = Geometry::parse(b)
                    .map_err(|e| e.in_table(feature.layer().name()).in_row(feature.id()))?;
                if !g.is_extended() {
                    self.values.extend_from_slice(g.wkb());
                }
                !g.is_extended()
            }
            _ => return Err(mismatch()),
        };
        if matches!(self.kind, Kind::Text | Kind::Blob | Kind::Geometry) {
            let end = i32::try_from(self.values.len()).map_err(|_| Error::new(ErrorKind::BatchTooLarge))?;
            self.offsets.extend_from_slice(&end.to_le_bytes());
        }
        if !present {
            if self.nulls == 0 {
                // The first null: every row before it was valid.
                self.validity = alloc::vec![0xff; self.len.div_ceil(8)];
                if let Some(last) = self.validity.last_mut() {
                    *last = if self.len % 8 == 0 { 0xff } else { (1u8 << (self.len % 8)) - 1 };
                }
            }
            self.nulls += 1;
        }
        if self.nulls > 0 {
            set_bit(&mut self.validity, self.len, present);
        }
        self.len += 1;
        Ok(())
    }

    /// The buffers: validity (empty when nothing is null), then the values.
    fn finish(self) -> Vec<Vec<u8>> {
        match self.kind {
            Kind::Text | Kind::Blob | Kind::Geometry => alloc::vec![self.validity, self.offsets, self.values],
            _ => alloc::vec![self.validity, self.values],
        }
    }
}

/// An encapsulated message: continuation marker, metadata size, the `Message` flatbuffer padded to 8, body.
fn message(flatbuffer: &[u8], body: &[u8]) -> Vec<u8> {
    let padded = flatbuffer.len().next_multiple_of(8);
    let mut out = Vec::with_capacity(8 + padded + body.len());
    out.extend_from_slice(&[0xff; 4]);
    out.extend_from_slice(&u32::try_from(padded).unwrap_or(u32::MAX).to_le_bytes());
    out.extend_from_slice(flatbuffer);
    out.resize(8 + padded, 0);
    out.extend_from_slice(body);
    out
}

/// `MetadataVersion.V5`.
const V5: i16 = 4;

fn schema(columns: &[Column]) -> Vec<u8> {
    let mut fb = Flatbuffer::new();
    // Message { version, header_type: Schema, header, bodyLength }
    let (root, message_refs) = fb.table(&[Slot::I16(V5), Slot::U8(1), Slot::Offset, Slot::I64(0)]);
    fb.root(root);
    // Schema { endianness: Little (default), fields }
    let (schema, schema_refs) = fb.table(&[Slot::Absent, Slot::Offset]);
    fb.patch_nth(&message_refs, 0, schema);
    let (fields, slots) = fb.offsets(columns.len());
    fb.patch_nth(&schema_refs, 0, fields);
    for (c, slot) in columns.iter().zip(slots) {
        // Type union: Int 2, FloatingPoint 3, Binary 4, Utf8 5, Bool 6.
        let type_id = match c.kind {
            Kind::Int => 2,
            Kind::Real => 3,
            Kind::Blob | Kind::Geometry => 4,
            Kind::Text => 5,
            Kind::Bool => 6,
        };
        let metadata = if c.metadata.is_empty() { Slot::Absent } else { Slot::Offset };
        // Field { name, nullable, type_type, type, dictionary, children, custom_metadata }
        let (field, refs) = fb.table(&[
            Slot::Offset,
            Slot::U8(u8::from(c.nullable)),
            Slot::U8(type_id),
            Slot::Offset,
            Slot::Absent,
            Slot::Offset,
            metadata,
        ]);
        fb.patch(slot, field);
        let name = fb.string(c.name.as_bytes());
        fb.patch_nth(&refs, 0, name);
        let ty = match c.kind {
            // Int { bitWidth: 64, is_signed: true }
            Kind::Int => fb.table(&[Slot::I32(64), Slot::U8(1)]).0,
            // FloatingPoint { precision: DOUBLE }
            Kind::Real => fb.table(&[Slot::I16(2)]).0,
            _ => fb.table(&[]).0,
        };
        fb.patch_nth(&refs, 1, ty);
        let (children, _) = fb.offsets(0);
        fb.patch_nth(&refs, 2, children);
        if let Some(&at) = refs.get(3) {
            let (list, entries) = fb.offsets(c.metadata.len());
            fb.patch(at, list);
            for ((key, value), entry) in c.metadata.iter().zip(entries) {
                // KeyValue { key, value }
                let (pair, pair_refs) = fb.table(&[Slot::Offset, Slot::Offset]);
                fb.patch(entry, pair);
                let key = fb.string(key.as_bytes());
                fb.patch_nth(&pair_refs, 0, key);
                let value = fb.string(value.as_bytes());
                fb.patch_nth(&pair_refs, 1, value);
            }
        }
    }
    message(&fb.finish(), &[])
}

/// The metadata of a record batch message whose body of `body` bytes follows it.
fn record_batch(rows: usize, nodes: &[(i64, i64)], buffers: &[(i64, i64)], body: usize) -> Vec<u8> {
    let mut fb = Flatbuffer::new();
    // Message { version, header_type: RecordBatch, header, bodyLength }
    let (root, message_refs) = fb.table(&[Slot::I16(V5), Slot::U8(3), Slot::Offset, Slot::I64(long(body))]);
    fb.root(root);
    // RecordBatch { length, nodes, buffers }
    let (batch, batch_refs) = fb.table(&[Slot::I64(long(rows)), Slot::Offset, Slot::Offset]);
    fb.patch_nth(&message_refs, 0, batch);
    let nodes = fb.structs(nodes);
    fb.patch_nth(&batch_refs, 0, nodes);
    let buffers = fb.structs(buffers);
    fb.patch_nth(&batch_refs, 1, buffers);
    message(&fb.finish(), &[])
}

/// A field of a table being written.
#[derive(Clone, Copy)]
enum Slot {
    Absent,
    U8(u8),
    I16(i16),
    I32(i32),
    I64(i64),
    /// A reference to a table, vector or string written later and patched in.
    Offset,
}

impl Slot {
    fn size(self) -> usize {
        match self {
            Self::Absent => 0,
            Self::U8(_) => 1,
            Self::I16(_) => 2,
            Self::I32(_) | Self::Offset => 4,
            Self::I64(_) => 8,
        }
    }
}

/// A little FlatBuffers writer that writes front to back (FlatBuffers "Internals"): every table is preceded by
/// its vtable (the table's signed offset to it is positive), and every reference points forward, to an object
/// written after it and patched in. Fields are laid out largest first after the 4-byte vtable offset, and a
/// table with 8-byte fields starts at 4 mod 8, so every field is aligned to its size.
struct Flatbuffer {
    buf: Vec<u8>,
}

impl Flatbuffer {
    fn new() -> Self {
        // The root offset, patched by `root`.
        Self { buf: alloc::vec![0; 4] }
    }

    fn align(&mut self, align: usize, rest: usize) {
        while self.buf.len() % align != rest {
            self.buf.push(0);
        }
    }

    fn u32_at(&mut self, at: usize, v: u32) {
        if let Some(b) = self.buf.get_mut(at..at + 4) {
            b.copy_from_slice(&v.to_le_bytes());
        }
    }

    /// Points the `n`th reference of `refs` to `target`.
    fn patch_nth(&mut self, refs: &[usize], n: usize, target: usize) {
        if let Some(&at) = refs.get(n) {
            self.patch(at, target);
        }
    }

    fn root(&mut self, table: usize) {
        self.patch(0, table);
    }

    /// Points the reference at `at` to the object at `target`, which comes after it.
    fn patch(&mut self, at: usize, target: usize) {
        self.u32_at(at, u32::try_from(target - at).unwrap_or(0));
    }

    /// Writes a table; returns its position and the positions of its `Offset` fields in field order.
    fn table(&mut self, slots: &[Slot]) -> (usize, Vec<usize>) {
        let mut order: Vec<usize> =
            (0..slots.len()).filter(|&i| slots.get(i).is_some_and(|s| s.size() > 0)).collect();
        order.sort_by_key(|&i| core::cmp::Reverse(slots.get(i).map_or(0, |s| s.size())));
        let mut offsets = alloc::vec![0u16; slots.len()];
        let mut inline = 4usize;
        for &i in &order {
            if let (Some(o), Some(s)) = (offsets.get_mut(i), slots.get(i)) {
                *o = u16::try_from(inline).unwrap_or(0);
                inline += s.size();
            }
        }
        self.align(2, 0);
        let vtable = self.buf.len();
        let vtable_size = u16::try_from(4 + 2 * slots.len()).unwrap_or(0);
        self.buf.extend_from_slice(&vtable_size.to_le_bytes());
        self.buf.extend_from_slice(&u16::try_from(inline).unwrap_or(0).to_le_bytes());
        for o in &offsets {
            self.buf.extend_from_slice(&o.to_le_bytes());
        }
        if slots.iter().any(|s| s.size() == 8) {
            self.align(8, 4);
        } else {
            self.align(4, 0);
        }
        let table = self.buf.len();
        self.buf.extend_from_slice(&i32::try_from(table - vtable).unwrap_or(0).to_le_bytes());
        self.buf.resize(table + inline, 0);
        let mut refs = Vec::new();
        for (slot, &o) in slots.iter().zip(&offsets) {
            let at = table + usize::from(o);
            let bytes: &[u8] = match slot {
                Slot::Absent => &[],
                Slot::U8(v) => &[*v],
                Slot::I16(v) => &v.to_le_bytes(),
                Slot::I32(v) => &v.to_le_bytes(),
                Slot::I64(v) => &v.to_le_bytes(),
                Slot::Offset => {
                    refs.push(at);
                    &[]
                }
            };
            if let Some(dst) = self.buf.get_mut(at..at + bytes.len()) {
                dst.copy_from_slice(bytes);
            }
        }
        (table, refs)
    }

    /// Writes a string: length, bytes, a zero byte.
    fn string(&mut self, s: &[u8]) -> usize {
        self.align(4, 0);
        let at = self.buf.len();
        self.buf.extend_from_slice(&u32::try_from(s.len()).unwrap_or(0).to_le_bytes());
        self.buf.extend_from_slice(s);
        self.buf.push(0);
        at
    }

    /// Writes a vector of `n` references; returns its position and the position of each reference.
    fn offsets(&mut self, n: usize) -> (usize, Vec<usize>) {
        self.align(4, 0);
        let at = self.buf.len();
        self.buf.extend_from_slice(&u32::try_from(n).unwrap_or(0).to_le_bytes());
        let refs = (0..n).map(|i| at + 4 + 4 * i).collect();
        self.buf.resize(at + 4 + 4 * n, 0);
        (at, refs)
    }

    /// Writes a vector of structs of two 64-bit integers (`FieldNode`, `Buffer`), elements 8-byte aligned.
    fn structs(&mut self, items: &[(i64, i64)]) -> usize {
        self.align(8, 4);
        let at = self.buf.len();
        self.buf.extend_from_slice(&u32::try_from(items.len()).unwrap_or(0).to_le_bytes());
        for (a, b) in items {
            self.buf.extend_from_slice(&a.to_le_bytes());
            self.buf.extend_from_slice(&b.to_le_bytes());
        }
        at
    }

    fn finish(self) -> Vec<u8> {
        self.buf
    }
}
