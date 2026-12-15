//! Writing SQLite pages: an edit's changes stay in memory as whole pages until a commit writes them.
//!
//! "Database File Format" §1.5 "The Freelist": the header's first trunk page (offset 32) and free page count
//! (36); a trunk page holds the next trunk, a leaf count and leaf page numbers, of which writers use at most
//! U/4−8 for compatibility. §1.4 "The Lock-Byte Page": the page holding bytes 1 073 741 824 to 1 073 742 335 is
//! never used. §1.3.6–§1.3.7: a commit adds one to the change counter (24), stores the page count (28) and sets
//! the version-valid-for number (92) to the new counter so the stored page count is trusted. §1.3.4, §1.3.10,
//! §1.3.11: files with reserved bytes per page, a schema format below 1 or auto-vacuum (52) are not written.
//!
//! A freed page is zeroed, so deleted rows do not linger in the file.
//!
//! §2.6 "Storage Of The SQL Database Schema": a schema object is a row of `sqlite_schema(type, name, tbl_name,
//! rootpage, sql)` on the tree rooted at page 1, with a root page for tables and indexes and 0 for views,
//! triggers and virtual tables; §1.3.8: each schema change adds one to the schema cookie at offset 40.

#[cfg(feature = "std")]
pub(crate) mod commit;
pub(crate) mod key;
pub(crate) mod sql;
pub(crate) mod store;
pub(crate) mod tree;

#[cfg(test)]
mod tests;

use alloc::vec::Vec;

use crate::error::{Error, ErrorKind, Result};
use crate::sqlite::schema::KeyPart;
use crate::sqlite::{Database, Table};
use crate::value::{OwnedValue, Value};
use tree::Probe;

/// An index as a writer needs it: copied out of the schema so the database can change meanwhile.
#[derive(Clone, Debug)]
pub(crate) struct IndexKey {
    pub(crate) name: alloc::string::String,
    pub(crate) root: u32,
    pub(crate) unique: bool,
    pub(crate) parts: Vec<KeyPart>,
}

fn header_u32(page1: &[u8], at: usize) -> Result<u32> {
    crate::sqlite::btree::be32(page1, at).ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, at))
}

impl Database {
    pub(crate) fn page_size(&self) -> usize {
        self.header.page_size as usize
    }

    /// Whether the edit changed any page.
    pub(crate) fn is_dirty(&self) -> bool {
        !self.dirty.is_empty()
    }

    #[cfg(feature = "std")]
    /// The pages the edit changed, in page order.
    pub(crate) fn dirty_pages(&self) -> impl Iterator<Item = (u32, &[u8])> {
        self.dirty.iter().map(|(&n, b)| (n, &**b))
    }

    /// Replaces page `n` for the rest of the edit.
    pub(crate) fn put_page(&mut self, n: u32, page: Vec<u8>) -> Result<()> {
        if n == 0 || n > self.page_count {
            return Err(Error::new(ErrorKind::PageOutOfRange(n)).in_page(n));
        }
        self.dirty.insert(n, crate::sqlite::source::Bytes::whole(page.into()));
        Ok(())
    }

    /// Page `n` to change in place: the edit's own copy, made the first time the page changes or while
    /// something else (a reader, a saved state) still holds the previous one.
    pub(crate) fn page_mut(&mut self, n: u32) -> Result<&mut [u8]> {
        if n == 0 || n > self.page_count {
            return Err(Error::new(ErrorKind::PageOutOfRange(n)).in_page(n));
        }
        if self.dirty.get_mut(&n).and_then(crate::sqlite::source::Bytes::whole_mut).is_none() {
            let copy: alloc::sync::Arc<[u8]> = alloc::sync::Arc::from(&*self.page(n)?);
            self.dirty.insert(n, crate::sqlite::source::Bytes::whole(copy));
        }
        self.dirty
            .get_mut(&n)
            .and_then(crate::sqlite::source::Bytes::whole_mut)
            .ok_or_else(|| Error::new(ErrorKind::PageOutOfRange(n)).in_page(n))
    }

    fn get_header(&self, at: usize) -> Result<u32> {
        header_u32(&self.page(1)?, at)
    }

    fn set_header(&mut self, at: usize, value: u32) -> Result<()> {
        let mut page = self.page(1)?.to_vec();
        page.get_mut(at..at + 4)
            .ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, at))?
            .copy_from_slice(&value.to_be_bytes());
        self.put_page(1, page)
    }

    /// An empty database of `page_size` bytes per page, UTF-8, schema format 4, with `user_version` and
    /// `application_id` set (§1.3: header fields at 16–23, 44, 56, 60, 68; the schema table is an empty leaf).
    pub(crate) fn empty(page_size: u16, user_version: u32, application_id: u32) -> Result<Self> {
        let size = if page_size == 1 { 65_536 } else { usize::from(page_size) };
        let mut page = alloc::vec![0u8; size];
        let mut put = |at: usize, bytes: &[u8]| {
            if let Some(slot) = page.get_mut(at..at + bytes.len()) {
                slot.copy_from_slice(bytes);
            }
        };
        put(0, b"SQLite format 3\0");
        put(16, &page_size.to_be_bytes());
        put(18, &[1, 1, 0, 64, 32, 32]);
        put(24, &1u32.to_be_bytes()); // change counter
        put(28, &1u32.to_be_bytes()); // page count
        put(44, &4u32.to_be_bytes()); // schema format
        put(56, &1u32.to_be_bytes()); // UTF-8
        put(60, &user_version.to_be_bytes());
        put(68, &application_id.to_be_bytes());
        put(92, &1u32.to_be_bytes()); // version-valid-for = change counter
        put(96, &3_050_004u32.to_be_bytes()); // the SQLite version whose format this is
        #[allow(clippy::cast_possible_truncation)] // 65536 is written as 0 (§1.6)
        let content = (size % 65_536) as u16;
        put(100, &[13, 0, 0, 0, 0]); // table leaf, no free block, no cells
        put(105, &content.to_be_bytes());
        Self::from_bytes(page)
    }

    /// Adds a schema object: a row of `sqlite_schema`, with a new root page (a table or index leaf) when
    /// `root` names the kind of tree. Returns the root page (0 without one). The schema is read again by
    /// [`Database::reload_schema`].
    pub(crate) fn add_schema(
        &mut self,
        kind: &str,
        name: &str,
        table: &str,
        root: Option<bool>,
        sql: Option<&str>,
    ) -> Result<u32> {
        let page = match root {
            Some(index) => {
                let n = self.allocate()?;
                self.init_root(n, index)?;
                n
            }
            None => 0,
        };
        let rowid =
            self.last_rowid(1)?.unwrap_or(0).checked_add(1).ok_or_else(|| Error::new(ErrorKind::Full))?;
        let text = |s: &str| OwnedValue::Text(s.as_bytes().to_vec());
        let values = [
            text(kind),
            text(name),
            text(table),
            OwnedValue::Integer(i64::from(page)),
            sql.map_or(OwnedValue::Null, text),
        ];
        self.put_row(1, &[], None, rowid, &values, None)?;
        let cookie = self.get_header(40)?.wrapping_add(1);
        self.set_header(40, cookie)?;
        Ok(page)
    }

    /// Reads the schema again after [`Database::add_schema`].
    pub(crate) fn reload_schema(&mut self) -> Result<()> {
        self.header = crate::sqlite::Header::parse(&self.page(1)?)?;
        self.read_schema()
    }

    /// Refuses a file geopkg cannot write faithfully.
    pub(crate) fn check_writable(&self) -> Result<()> {
        let page1 = self.page(1)?;
        let refuse = |why| Err(Error::new(ErrorKind::NotWritable(why)));
        if page1.get(18).is_some_and(|&v| v > 2) {
            return refuse("the file's write version is newer than SQLite's format 2");
        }
        if self.header.reserved != 0 {
            return refuse("pages reserve bytes for an extension (such as encryption or checksums)");
        }
        if header_u32(&page1, 52)? != 0 {
            return refuse("auto-vacuum files keep pointer maps geopkg does not write");
        }
        if self.header.schema_format == 0 {
            return refuse("the database has no schema");
        }
        Ok(())
    }

    /// The page holding the lock bytes, never used (§1.4).
    pub(crate) fn lock_byte_page(&self) -> u32 {
        u32::try_from((1u64 << 30) / self.page_size() as u64 + 1).unwrap_or(u32::MAX)
    }

    /// A page for new content: from the freelist, else the end of the file.
    pub(crate) fn allocate(&mut self) -> Result<u32> {
        let trunk = self.get_header(32)?;
        if trunk != 0 {
            let count = self.get_header(36)?;
            let bad = || Error::new(ErrorKind::InvalidPage("a freelist trunk is damaged")).in_page(trunk);
            if trunk < 2 || trunk > self.page_count {
                return Err(bad());
            }
            let mut page = self.page(trunk)?.to_vec();
            let leaves = header_u32(&page, 4)? as usize;
            if leaves > self.usable() / 4 - 2 {
                return Err(bad());
            }
            self.set_header(36, count.saturating_sub(1))?;
            if leaves > 0 {
                let at = 8 + 4 * (leaves - 1);
                let leaf = header_u32(&page, at)?;
                if leaf < 2 || leaf > self.page_count || leaf == trunk {
                    return Err(bad());
                }
                page.get_mut(at..at + 4).ok_or_else(bad)?.fill(0);
                page.get_mut(4..8)
                    .ok_or_else(bad)?
                    .copy_from_slice(&u32::try_from(leaves - 1).unwrap_or(0).to_be_bytes());
                self.put_page(trunk, page)?;
                return Ok(leaf);
            }
            let next = header_u32(&page, 0)?;
            self.set_header(32, next)?;
            return Ok(trunk);
        }
        let mut n = self.page_count.checked_add(1).ok_or_else(|| Error::new(ErrorKind::Full))?;
        if n == self.lock_byte_page() {
            self.page_count = n;
            self.put_page(n, alloc::vec![0; self.page_size()])?;
            n = n.checked_add(1).ok_or_else(|| Error::new(ErrorKind::Full))?;
        }
        if n == u32::MAX {
            return Err(Error::new(ErrorKind::Full));
        }
        self.page_count = n;
        self.put_page(n, alloc::vec![0; self.page_size()])?;
        Ok(n)
    }

    /// Zeroes page `n` and puts it on the freelist (§1.5).
    pub(crate) fn free(&mut self, n: u32) -> Result<()> {
        if n < 2 || n > self.page_count || n == self.lock_byte_page() {
            return Err(Error::new(ErrorKind::PageOutOfRange(n)).in_page(n));
        }
        let trunk = self.get_header(32)?;
        let count = self.get_header(36)?;
        let mut page = alloc::vec![0u8; self.page_size()];
        if trunk != 0 && trunk <= self.page_count {
            let mut t = self.page(trunk)?.to_vec();
            let leaves = header_u32(&t, 4)? as usize;
            if leaves < self.usable() / 4 - 8 {
                let at = 8 + 4 * leaves;
                if let Some(slot) = t.get_mut(at..at + 4) {
                    slot.copy_from_slice(&n.to_be_bytes());
                    t.get_mut(4..8)
                        .unwrap_or_default()
                        .copy_from_slice(&u32::try_from(leaves + 1).unwrap_or(0).to_be_bytes());
                    self.put_page(trunk, t)?;
                    self.put_page(n, page)?;
                    return self.set_header(36, count + 1);
                }
            }
        }
        page.get_mut(..4).unwrap_or_default().copy_from_slice(&trunk.to_be_bytes());
        self.put_page(n, page)?;
        self.set_header(32, n)?;
        self.set_header(36, count + 1)
    }

    /// Frees the overflow pages of a removed leaf cell.
    pub(crate) fn free_cell(&mut self, cell: &[u8], table: bool) -> Result<()> {
        for n in self.overflow(cell, table)? {
            self.free(n)?;
        }
        Ok(())
    }

    /// Updates the header for a commit (§1.3.6, §1.3.7).
    pub(crate) fn seal(&mut self) -> Result<()> {
        let counter = self.get_header(24)?.wrapping_add(1);
        self.set_header(24, counter)?;
        self.set_header(92, counter)?;
        self.set_header(28, self.page_count)?;
        self.header = crate::sqlite::Header::parse(&self.page(1)?)?;
        Ok(())
    }

    /// The whole database as one file image.
    pub(crate) fn image(&self) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(self.page_count as usize * self.page_size());
        for n in 1..=self.page_count {
            if n == self.lock_byte_page() && !self.dirty.contains_key(&n) {
                out.resize(out.len() + self.page_size(), 0);
                continue;
            }
            out.extend_from_slice(&self.page(n)?);
        }
        Ok(out)
    }

    /// The indexes of `table` as a writer needs them, or why one cannot be kept.
    pub(crate) fn index_keys(&self, table: &str) -> Result<Vec<IndexKey>> {
        let mut out = Vec::new();
        for index in self.indexes.iter().filter(|i| i.table.eq_ignore_ascii_case(table)) {
            if let Some(why) = index.unsupported {
                return Err(Error::new(ErrorKind::NotWritable(why)).in_table(table).in_object(&index.name));
            }
            out.push(IndexKey {
                name: index.name.clone(),
                root: index.root,
                unique: index.unique,
                parts: index.parts.clone(),
            });
        }
        Ok(out)
    }

    /// Every value of row `rowid` of `table` as SQLite returns it, if the row exists.
    pub(crate) fn read_values(&self, table: &Table, rowid: i64) -> Result<Option<Vec<OwnedValue>>> {
        let Some(row) = self.row(table, rowid)? else { return Ok(None) };
        let mut values = Vec::with_capacity(table.columns().len());
        for i in 0..table.columns().len() {
            values.push(OwnedValue::from_value(row.get(i)?));
        }
        Ok(Some(values))
    }

    /// The largest rowid of the table rooted at `root`.
    pub(crate) fn max_rowid(&self, root: u32) -> Result<Option<i64>> {
        self.last_rowid(root)
    }

    /// The index record of a row: the indexed values, then the rowid.
    pub(crate) fn index_record(
        &self,
        index: &IndexKey,
        rowid: i64,
        values: &[OwnedValue],
        alias: Option<usize>,
    ) -> Vec<u8> {
        let value = |c: usize| {
            if alias == Some(c) {
                Value::Integer(rowid)
            } else {
                values.get(c).map_or(Value::Null, OwnedValue::as_value)
            }
        };
        let format4 = self.header.schema_format >= 4;
        store::record(index.parts.iter().map(|p| value(p.column)).chain([Value::Integer(rowid)]), format4)
    }

    /// Fails with [`ErrorKind::UniqueViolation`] when another row than `rowid` holds the same values in a
    /// unique index; `NULL` values never collide (SQL "CREATE INDEX", "Unique Indexes").
    pub(crate) fn check_unique(
        &self,
        indexes: &[IndexKey],
        ignore: &[i64],
        values: &[OwnedValue],
        alias: Option<usize>,
    ) -> Result<()> {
        let rowid = ignore.first().copied().unwrap_or(0);
        for index in indexes.iter().filter(|i| i.unique) {
            let entry = self.index_record(index, rowid, values, alias);
            let n = index.parts.len();
            let prefix = {
                let layout = crate::sqlite::record::Layout::parse(&entry)?;
                let mut vals = Vec::with_capacity(n);
                for i in 0..n {
                    vals.push(layout.value(&entry, i)?);
                }
                if vals.iter().any(Value::is_null) {
                    continue;
                }
                store::record(vals, self.header.schema_format >= 4)
            };
            for found in self.index_successors(index.root, &prefix, &index.parts)? {
                if !key::same_prefix(&found, &prefix, &index.parts, n)? {
                    break;
                }
                let layout = crate::sqlite::record::Layout::parse(&found)?;
                if !layout.value(&found, n)?.as_i64().is_some_and(|r| ignore.contains(&r)) {
                    return Err(Error::new(ErrorKind::UniqueViolation).in_object(&index.name));
                }
            }
        }
        Ok(())
    }

    /// The rowid of the entry of a unique index whose indexed values are `key`.
    pub(crate) fn find_unique(&self, index: &IndexKey, key: &[OwnedValue]) -> Result<Option<i64>> {
        let n = index.parts.len();
        let prefix = store::record(key.iter().map(OwnedValue::as_value), self.header.schema_format >= 4);
        let Some(found) = self.index_successors(index.root, &prefix, &index.parts)?.into_iter().next() else {
            return Ok(None);
        };
        if !key::same_prefix(&found, &prefix, &index.parts, n)? {
            return Ok(None);
        }
        let layout = crate::sqlite::record::Layout::parse(&found)?;
        Ok(layout.value(&found, n)?.as_i64())
    }

    /// The first two entries of an index at or after `probe`, in order.
    fn index_successors(&self, root: u32, probe: &[u8], parts: &[KeyPart]) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        let mut n = root;
        // Interior entries that follow the path, nearest last.
        let mut pending: Vec<Vec<u8>> = Vec::new();
        for _ in 0..crate::sqlite::btree::MAX_DEPTH {
            let node = self.read_node(n)?;
            let (mut lo, mut hi) = (0, node.len());
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let payload = self.cell_payload(node_entry(&node, mid), false)?;
                if key::compare(&payload, probe, parts)? == core::cmp::Ordering::Less {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            if node.leaf() {
                for i in lo..node.len() {
                    if out.len() == 2 {
                        break;
                    }
                    out.push(self.cell_payload(node.cell(i), false)?);
                }
                while out.len() < 2 {
                    match pending.pop() {
                        Some(e) => out.push(e),
                        None => break,
                    }
                }
                return Ok(out);
            }
            if lo < node.len() {
                pending.push(self.cell_payload(node_entry(&node, lo), false)?);
            }
            n = node.child(lo);
        }
        Err(Error::new(ErrorKind::TreeTooDeep))
    }

    /// Stores row `rowid` of the table rooted at `root`, replacing `old` (its current values) and keeping the
    /// indexes. Values are as stored, after affinity; an `INTEGER PRIMARY KEY` column is kept as NULL in the
    /// record, as SQLite keeps it.
    pub(crate) fn put_row(
        &mut self,
        root: u32,
        indexes: &[IndexKey],
        alias: Option<usize>,
        rowid: i64,
        values: &[OwnedValue],
        old: Option<&[OwnedValue]>,
    ) -> Result<()> {
        let format4 = self.header.schema_format >= 4;
        for index in indexes {
            let new = self.index_record(index, rowid, values, alias);
            if let Some(old) = old {
                let before = self.index_record(index, rowid, old, alias);
                if before == new {
                    continue;
                }
                self.index_remove(index, &before)?;
            }
            let cell = self.make_cell(None, &new)?;
            self.tree_insert(index.root, Probe::Key(&new, &index.parts), &cell)?;
        }
        let record = store::record(
            values.iter().enumerate().map(|(i, v)| if alias == Some(i) { Value::Null } else { v.as_value() }),
            format4,
        );
        let cell = self.make_cell(Some(rowid), &record)?;
        if let Some(replaced) = self.tree_insert(root, Probe::Rowid(rowid), &cell)? {
            self.free_cell(&replaced, true)?;
        }
        Ok(())
    }

    /// Removes row `rowid`, whose current values are `old`, with its index entries.
    pub(crate) fn remove_row(
        &mut self,
        root: u32,
        indexes: &[IndexKey],
        alias: Option<usize>,
        rowid: i64,
        old: &[OwnedValue],
    ) -> Result<()> {
        for index in indexes {
            let entry = self.index_record(index, rowid, old, alias);
            self.index_remove(index, &entry)?;
        }
        if let Some(cell) = self.tree_delete(root, Probe::Rowid(rowid))? {
            self.free_cell(&cell, true)?;
        }
        Ok(())
    }

    fn index_remove(&mut self, index: &IndexKey, entry: &[u8]) -> Result<()> {
        match self.tree_delete(index.root, Probe::Key(entry, &index.parts))? {
            Some(cell) => self.free_cell(&cell, false),
            None => Err(Error::new(ErrorKind::InvalidPage("an index lacks the entry of a row"))
                .in_object(&index.name)),
        }
    }
}

fn node_entry(node: &tree::Node, i: usize) -> &[u8] {
    let c = node.cell(i);
    if node.leaf() { c } else { c.get(4..).unwrap_or_default() }
}
