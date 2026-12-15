//! The structure of a database, checked as SQLite's `PRAGMA integrity_check` checks it.
//!
//! "`PRAGMA integrity_check`" (pragma.html): it "looks for out-of-order records, missing pages, malformed
//! records, missing index entries, and UNIQUE, CHECK, and NOT NULL constraint errors", and reports at most 100
//! problems by default. "Database File Format" §1.5 (the freelist: a chain of trunk pages, each with a leaf
//! count and leaf page numbers; the header's free page count at offset 36), §1.4 (the lock-byte page is never
//! used), §1.6 (B-tree pages: keys ascend, every leaf at one depth, a table interior cell's key is the largest
//! rowid below it), §1.7 (overflow chains), §2.5 (an index entry holds the indexed columns, then the rowid).
//!
//! An R-tree virtual table is checked as `rtreecheck()` checks it (rtree.html, "Integrity Check using the
//! `rtreecheck()` SQL function"), which `PRAGMA integrity_check` runs for it: in every cell each lower bound is at
//! most its upper bound and, below the root, the cell lies within its parent's; `<name>_rowid` maps every leaf
//! entry to its node and `<name>_parent` every child node to its parent, with no other entries. Nodes are kept as
//! rtree.html §7.1 describes (`<name>_node`: a 2-byte depth on the root, a 2-byte cell count, then cells of an
//! 8-byte id and the bounds as 32-bit floats, all big-endian; every node blob has one size, the root's).
//!
//! Every page is claimed once: by a tree, an overflow chain or the freelist; a page claimed twice or never is a
//! problem. CHECK constraints are not evaluated (geopkg has no SQL engine). The walk is bounded by the page count
//! and a depth of 64, so a damaged file cannot make it loop.

use alloc::vec::Vec;
use core::cmp::Ordering;

use super::btree::{MAX_DEPTH, be32};
use super::schema::KeyPart;
use super::write::key;
use super::{Database, Table};
use crate::error::{Error, ErrorKind, Result};
use crate::value::OwnedValue;
use crate::varint;

/// Problems reported before the check stops, as SQLite's default.
const LIMIT: usize = 100;

struct Checker<'d> {
    db: &'d Database,
    used: Vec<bool>,
    problems: Vec<Error>,
}

/// What a tree walk collects: rowids of a table, entries of an index.
enum Entries {
    Rowids(Vec<i64>),
    Records(Vec<Vec<u8>>),
}

impl Checker<'_> {
    /// The schema's rows name what exists (§2.6): each table's CREATE statement parses, each entry is a table,
    /// index, view or trigger (or an automatic index known by its name), each table's, index's and view's name is
    /// the one its CREATE statement gives, a table's `tbl_name` is its name, an index's `tbl_name` and the table
    /// a trigger's statement is `ON` name a table or view. SQLite refuses a schema that breaks this as malformed.
    fn schema(&mut self) {
        let db = self.db;
        let fail = |why| Error::new(ErrorKind::InvalidSchema(why));
        for (name, why) in &db.refused {
            self.report(fail(why).in_object(name));
        }
        // SQLite refuses to open a schema it cannot parse ("malformed database schema").
        for t in db.tables().iter().filter(|t| t.unreadable() == Some(super::UNRECOGNISED_TABLE)) {
            self.report(Error::new(ErrorKind::InvalidSchema(super::UNRECOGNISED_TABLE)).in_table(t.name()));
        }
        for t in db.tables().iter().filter(|t| !t.target.eq_ignore_ascii_case(t.name())) {
            self.report(fail("a table's tbl_name is not its name").in_table(t.name()));
        }
        for i in
            db.indexes.iter().filter(|i| db.tables().iter().all(|t| !t.name().eq_ignore_ascii_case(&i.table)))
        {
            self.report(fail("an index names a table that does not exist").in_object(&i.name));
        }
        for t in db
            .triggers
            .iter()
            .filter(|x| db.tables().iter().all(|t| !t.name().eq_ignore_ascii_case(&x.table)))
        {
            self.report(fail("a trigger names a table that does not exist").in_object(&t.name));
        }
    }

    /// An R-tree virtual table, as `rtreecheck()` checks it.
    fn rtree(&mut self, t: &Table) {
        let name = t.name();
        let fail = |why: &'static str| Error::new(ErrorKind::InvalidRTree(why)).in_table(name);
        // Auxiliary columns (`+name`) follow the bounds and are not in the nodes.
        let bounds = t.module_args.iter().filter(|a| !a.starts_with('+')).count().saturating_sub(1);
        let shadow = |suffix: &str| {
            let wanted = alloc::format!("{name}_{suffix}");
            self.db.tables().iter().find(|x| x.name().eq_ignore_ascii_case(&wanted))
        };
        let (Some(nodes), Some(rowids), Some(parents)) = (shadow("node"), shadow("rowid"), shadow("parent"))
        else {
            self.report(fail("a shadow table is missing"));
            return;
        };
        // The columns the module reads (rtree.html §7.1); auxiliary columns follow in `_rowid`.
        let starts = |t: &Table, names: [&str; 2]| {
            t.columns().len() >= 2
                && t.columns().iter().zip(names).all(|(c, n)| c.name().eq_ignore_ascii_case(n))
        };
        if !starts(nodes, ["nodeno", "data"])
            || !starts(rowids, ["rowid", "nodeno"])
            || !starts(parents, ["nodeno", "parentnode"])
        {
            self.report(fail("a shadow table lacks the columns the R-tree reads"));
            return;
        }
        let (Some(mut rowid), Some(mut parent)) = (self.mapping(name, rowids), self.mapping(name, parents))
        else {
            return;
        };
        let Ok(mut lookup) = self.db.lookup(nodes) else { return };
        let mut seen = alloc::collections::BTreeSet::new();
        let mut root_size = None;
        // (node, level, the parent cell's bounds)
        let mut stack: Vec<(i64, Option<u16>, Vec<f32>)> = alloc::vec![(1, None, Vec::new())];
        while let Some((node, level, outer)) = stack.pop() {
            if self.full() {
                return;
            }
            if !seen.insert(node) {
                self.report(fail("a node is reached twice").in_row(node));
                continue;
            }
            let blob = |row: super::Row<'_>| match row.get(1) {
                Ok(crate::value::Value::Blob(b)) => Some(b.to_vec()),
                _ => None,
            };
            let Some(data) = lookup.get(node).ok().flatten().and_then(blob) else {
                self.report(fail("a node the tree points to is missing or not a blob").in_row(node));
                continue;
            };
            // Every node blob has the root's size (rtree.html §7.1).
            if *root_size.get_or_insert(data.len()) != data.len() {
                self.report(fail("a node's size differs from the root's").in_row(node));
                continue;
            }
            let Some((depth, cells)) = rtree_node(&data, bounds) else {
                self.report(fail("a node is too small for its cells").in_row(node));
                continue;
            };
            let level = level.unwrap_or(depth);
            if usize::from(level) > MAX_DEPTH {
                self.report(fail("the tree is too deep").in_row(node));
                continue;
            }
            for (id, cell) in cells {
                for d in 0..bounds / 2 {
                    let (lo, hi) = (cell.get(2 * d).copied(), cell.get(2 * d + 1).copied());
                    if lo > hi {
                        self.report(fail("a cell's lower bound exceeds its upper bound").in_row(node));
                    }
                    if let (Some(lo), Some(hi), Some(&plo), Some(&phi)) =
                        (lo, hi, outer.get(2 * d), outer.get(2 * d + 1))
                    {
                        if lo < plo || hi > phi {
                            self.report(fail("a cell lies outside its parent's box").in_row(node));
                        }
                    }
                }
                if level == 0 {
                    if rowid.remove(&id) != Some(node) {
                        self.report(
                            fail("the _rowid table does not map a leaf entry to its node").in_row(id),
                        );
                    }
                } else {
                    if parent.remove(&id) != Some(node) {
                        self.report(
                            fail("the _parent table does not map a child node to its parent").in_row(id),
                        );
                    }
                    stack.push((id, Some(level - 1), cell));
                }
            }
        }
        if !rowid.is_empty() {
            self.report(fail("the _rowid table has entries the tree does not hold"));
        }
        if !parent.is_empty() {
            self.report(fail("the _parent table has entries the tree does not hold"));
        }
    }

    /// The `_rowid` or `_parent` table of R-tree `rtree` as a map from its key to its node; `None` when the
    /// table cannot be read (its own check reports why) or holds a key or node that is not an integer.
    fn mapping(&mut self, rtree: &str, table: &Table) -> Option<alloc::collections::BTreeMap<i64, i64>> {
        let mut out = alloc::collections::BTreeMap::new();
        for row in self.db.rows(table).ok()? {
            let row = row.ok()?;
            // The key is the first column, as the R-tree module reads it: the rowid only while that column is
            // the table's INTEGER PRIMARY KEY.
            let (Some(key), Some(node)) = (row.get(0).ok()?.as_i64(), row.get(1).ok()?.as_i64()) else {
                let why = "a shadow table holds a key or node that is not an integer";
                self.report(Error::new(ErrorKind::InvalidRTree(why)).in_table(rtree));
                return None;
            };
            out.insert(key, node);
        }
        Some(out)
    }

    fn full(&self) -> bool {
        self.problems.len() >= LIMIT
    }

    fn report(&mut self, e: Error) {
        if !self.full() {
            self.problems.push(e);
        }
    }

    /// Marks page `n` used; `false` (after reporting) when it is outside the file or used already.
    fn claim(&mut self, n: u32, object: &str) -> bool {
        let Some(slot) = self.used.get_mut(n as usize).filter(|_| n != 0) else {
            self.report(Error::new(ErrorKind::PageOutOfRange(n)).in_page(n).in_object(object));
            return false;
        };
        if *slot {
            self.report(
                Error::new(ErrorKind::InvalidPage("a page is used twice")).in_page(n).in_object(object),
            );
            return false;
        }
        *slot = true;
        true
    }

    /// Walks the tree at `root`; `parts` orders an index's entries (`None`: the order is not checked).
    fn walk(&mut self, root: u32, object: &str, table: bool, parts: Option<&[KeyPart]>) -> Option<Entries> {
        let mut out = if table { Entries::Rowids(Vec::new()) } else { Entries::Records(Vec::new()) };
        let mut depth = None;
        let ok = self.descend(root, object, table, parts, &mut out, 0, &mut depth, (None, None));
        ok.then_some(out)
    }

    /// One page of a tree; `bounds` are the rowids a table page's keys lie in (above the first, at most the
    /// second). Returns `false` when the subtree could not be read whole.
    #[allow(clippy::too_many_arguments)]
    fn descend(
        &mut self,
        n: u32,
        object: &str,
        table: bool,
        parts: Option<&[KeyPart]>,
        out: &mut Entries,
        level: usize,
        depth: &mut Option<usize>,
        bounds: (Option<i64>, Option<i64>),
    ) -> bool {
        if self.full() || !self.claim(n, object) {
            return false;
        }
        if level >= MAX_DEPTH {
            self.report(Error::new(ErrorKind::TreeTooDeep).in_page(n).in_object(object));
            return false;
        }
        let node = match self.db.read_node(n) {
            Ok(node) => node,
            Err(e) => {
                self.report(e.in_object(object));
                return false;
            }
        };
        let fail = |why| Error::new(ErrorKind::InvalidPage(why)).in_page(n).in_object(object);
        if node.is_table() != table {
            self.report(fail("a page of the other kind of tree"));
            return false;
        }
        if let Some(why) = self.db.page_space(n) {
            self.report(fail(why));
        }
        if level > 0 && node.len() == 0 {
            self.report(fail("a page other than the root has no cells"));
        }
        let mut whole = true;
        if node.leaf() {
            match depth {
                Some(d) if *d != level => self.report(fail("leaves lie at different depths")),
                Some(_) => {}
                None => *depth = Some(level),
            }
            for i in 0..node.len() {
                whole &= self.entry(n, object, node.cell(i), table, parts, out, bounds);
            }
            return whole;
        }
        let mut low = bounds.0;
        for i in 0..=node.len() {
            let key = if table && i < node.len() { cell_rowid(node.cell(i), false) } else { None };
            let high = if i < node.len() { key.or(bounds.1) } else { bounds.1 };
            if table && i < node.len() && key.is_none() {
                self.report(fail("a cell is cut off"));
                return false;
            }
            if let (Some(k), Some(lo)) = (key, low) {
                if k <= lo {
                    self.report(fail("keys are out of order"));
                }
            }
            if let (Some(k), Some(hi)) = (key, bounds.1) {
                if k > hi {
                    self.report(fail("a key is above its parent's"));
                }
            }
            whole &= self.descend(node.child(i), object, table, parts, out, level + 1, depth, (low, high));
            if i < node.len() {
                if table {
                    low = key;
                } else {
                    let cell = node.cell(i);
                    whole &=
                        self.entry(n, object, cell.get(4..).unwrap_or_default(), false, parts, out, bounds);
                }
            }
        }
        whole
    }

    /// A leaf cell, or an index interior cell's entry.
    #[allow(clippy::too_many_arguments)]
    fn entry(
        &mut self,
        n: u32,
        object: &str,
        cell: &[u8],
        table: bool,
        parts: Option<&[KeyPart]>,
        out: &mut Entries,
        bounds: (Option<i64>, Option<i64>),
    ) -> bool {
        let fail = |why| Error::new(ErrorKind::InvalidPage(why)).in_page(n).in_object(object);
        match self.db.overflow(cell, table) {
            Ok(pages) => {
                for p in pages {
                    if !self.claim(p, object) {
                        return false;
                    }
                }
            }
            Err(e) => {
                self.report(e.in_page(n).in_object(object));
                return false;
            }
        }
        match out {
            Entries::Rowids(rowids) => {
                let Some(rowid) = cell_rowid(cell, true) else {
                    self.report(fail("a cell is cut off"));
                    return false;
                };
                let after = rowids.last().copied().or(bounds.0);
                if after.is_some_and(|a| rowid <= a) || bounds.1.is_some_and(|b| rowid > b) {
                    self.report(fail("keys are out of order").in_row(rowid));
                }
                rowids.push(rowid);
            }
            Entries::Records(records) => {
                let payload = match self.db.cell_payload(cell, false) {
                    Ok(p) => p,
                    Err(e) => {
                        self.report(e.in_page(n).in_object(object));
                        return false;
                    }
                };
                if let (Some(parts), Some(last)) = (parts, records.last()) {
                    match key::compare(last, &payload, parts) {
                        Ok(Ordering::Less) => {}
                        Ok(_) => self.report(fail("keys are out of order")),
                        Err(e) => self.report(e.in_page(n).in_object(object)),
                    }
                }
                records.push(payload);
            }
        }
        true
    }

    /// The rows of `table`: readable records, NOT NULL columns; then each index holds exactly its entries.
    fn table(&mut self, table: &Table) {
        let name = table.name();
        let indexes: Vec<_> = self.db.indexes.iter().filter(|i| i.table.eq_ignore_ascii_case(name)).collect();
        for index in &indexes {
            match index.unsupported {
                Some(why @ super::UNRECOGNISED_INDEX) => {
                    self.report(Error::new(ErrorKind::InvalidSchema(why)).in_object(&index.name));
                }
                Some(why @ super::ORPHAN_INDEX) if table.unreadable().is_none() => {
                    self.report(
                        Error::new(ErrorKind::InvalidSchema(why)).in_table(name).in_object(&index.name),
                    );
                }
                _ => {}
            }
        }
        if table.unreadable().is_none() {
            // Each PRIMARY KEY (but an INTEGER one) and UNIQUE constraint has its automatic index ("CREATE TABLE"
            // §3.5, lang_createtable.html); SQLite reports the file as malformed when one is missing.
            for n in 1..=table.uniques.len() {
                let auto = alloc::format!("sqlite_autoindex_{name}_{n}");
                if !indexes.iter().any(|i| i.name.eq_ignore_ascii_case(&auto)) {
                    self.report(
                        Error::new(ErrorKind::InvalidSchema("a constraint's automatic index is missing"))
                            .in_table(name)
                            .in_object(&auto),
                    );
                }
            }
        }
        let keys: Vec<super::write::IndexKey> = indexes
            .iter()
            .filter(|i| i.unsupported.is_none())
            .map(|i| super::write::IndexKey {
                name: i.name.clone(),
                root: i.root,
                unique: i.unique,
                parts: i.parts.clone(),
            })
            .collect();
        // The entries each index must hold, from the rows; `None` when the rows cannot all be read.
        let expected = match self.walk(table.root, name, !table.without_rowid, None) {
            Some(Entries::Rowids(rowids)) if table.unreadable().is_none() => {
                self.rows(table, &keys, rowids.len())
            }
            _ => None, // WITHOUT ROWID, or a table geopkg cannot read: only its pages are checked
        };
        for index in indexes {
            let k = keys.iter().position(|k| k.name == index.name);
            let wanted = expected.as_ref().zip(k).and_then(|(e, k)| e.get(k).zip(keys.get(k)));
            let parts = wanted.map(|_| index.parts.as_slice());
            let Some(Entries::Records(found)) = self.walk(index.root, &index.name, false, parts) else {
                continue;
            };
            let Some((wanted, key)) = wanted else { continue };
            let fail = |why| Error::new(ErrorKind::InvalidPage(why)).in_table(name).in_object(&index.name);
            if found.len() != wanted.len() {
                self.report(fail("an index has a different number of entries than its table has rows"));
                continue;
            }
            let mut wanted = wanted.clone();
            let mut broken = None;
            wanted.sort_by(|a, b| {
                key::compare(a, b, &index.parts).unwrap_or_else(|e| {
                    broken = Some(e);
                    Ordering::Equal
                })
            });
            if let Some(e) = broken {
                self.report(e.in_table(name).in_object(&index.name));
                continue;
            }
            if found != wanted {
                self.report(fail("an index does not hold exactly the entries of its table's rows"));
                continue;
            }
            if index.unique {
                self.duplicates(name, key, &found);
            }
        }
    }

    /// Reads every row of a table whose tree was read whole, checking NOT NULL, and returns the entries each
    /// of `keys` must hold; `None` when a row is unreadable.
    fn rows(
        &mut self,
        table: &Table,
        keys: &[super::write::IndexKey],
        count: usize,
    ) -> Option<Vec<Vec<Vec<u8>>>> {
        let name = table.name();
        let mut out: Vec<Vec<Vec<u8>>> = keys.iter().map(|_| Vec::with_capacity(count)).collect();
        let rows = match self.db.rows(table) {
            Ok(rows) => rows,
            Err(e) => {
                self.report(e.in_table(name));
                return None;
            }
        };
        let mut values = Vec::with_capacity(table.columns().len());
        for row in rows {
            let row = match row {
                Ok(row) => row,
                Err(e) => {
                    self.report(e.in_table(name));
                    return None;
                }
            };
            if !row.is_exact() {
                let e = Error::new(ErrorKind::InvalidRecord("the values do not end where the record does"));
                self.report(e.in_table(name).in_row(row.rowid()));
            }
            values.clear();
            for (i, c) in table.columns().iter().enumerate() {
                let v = match row.get(i) {
                    Ok(v) => v,
                    Err(e) => {
                        self.report(e.in_table(name).in_row(row.rowid()).in_column(i));
                        return None;
                    }
                };
                if c.not_null && v.is_null() && table.rowid_alias() != Some(i) {
                    self.report(
                        Error::new(ErrorKind::NotNull).in_table(name).in_row(row.rowid()).in_column(i),
                    );
                }
                if let Some(why) = misstored(c.affinity(), v) {
                    self.report(
                        Error::new(ErrorKind::InvalidRecord(why))
                            .in_table(name)
                            .in_row(row.rowid())
                            .in_column(i),
                    );
                }
                // Only indexed columns are needed: others stay NULL rather than copied.
                let indexed = keys.iter().any(|k| k.parts.iter().any(|p| p.column == i));
                values.push(if indexed { OwnedValue::from_value(v) } else { OwnedValue::Null });
            }
            for (k, entries) in keys.iter().zip(out.iter_mut()) {
                entries.push(self.db.index_record(k, row.rowid(), &values, table.rowid_alias()));
            }
        }
        Some(out)
    }

    /// Adjacent entries of a unique index with the same values, none NULL.
    fn duplicates(&mut self, table: &str, index: &super::write::IndexKey, entries: &[Vec<u8>]) {
        let n = index.parts.len();
        for pair in entries.windows(2) {
            let (Some(a), Some(b)) = (pair.first(), pair.get(1)) else { continue };
            let nulls = super::record::Layout::parse(a)
                .and_then(|l| (0..n).map(|i| l.value(a, i).map(|v| v.is_null())).collect::<Result<Vec<_>>>());
            if nulls.as_ref().is_ok_and(|v| v.iter().any(|&x| x)) {
                continue;
            }
            if key::same_prefix(a, b, &index.parts, n).unwrap_or(false) {
                self.report(Error::new(ErrorKind::UniqueViolation).in_table(table).in_object(&index.name));
            }
        }
    }

    /// The freelist: trunk pages, their leaves, and the count in the header.
    fn freelist(&mut self) {
        let page1 = match self.db.page(1) {
            Ok(p) => p,
            Err(e) => return self.report(e),
        };
        let (Some(mut trunk), Some(count)) = (be32(&page1, 32), be32(&page1, 36)) else { return };
        let mut seen = 0u32;
        let fail = |n: u32, why| Error::new(ErrorKind::InvalidPage(why)).in_page(n).in_object("freelist");
        while trunk != 0 && !self.full() {
            if !self.claim(trunk, "freelist") {
                return;
            }
            seen = seen.saturating_add(1);
            let page = match self.db.page(trunk) {
                Ok(p) => p,
                Err(e) => return self.report(e),
            };
            let leaves = be32(&page, 4).map_or(usize::MAX, |l| l as usize);
            if leaves > self.db.usable() / 4 - 2 {
                return self.report(fail(trunk, "a freelist trunk lists more leaves than fit"));
            }
            for i in 0..leaves {
                let Some(leaf) = be32(&page, 8 + 4 * i) else { break };
                if !self.claim(leaf, "freelist") {
                    return;
                }
                seen = seen.saturating_add(1);
            }
            trunk = be32(&page, 0).unwrap_or(0);
        }
        if seen != count {
            self.report(fail(1, "the header's free page count differs from the freelist"));
        }
    }
}

/// The rowid of a table cell: after the payload size on a leaf, after the child number on an interior page.
fn cell_rowid(cell: &[u8], leaf: bool) -> Option<i64> {
    let at = if leaf { varint::read(cell, 0)?.1 } else { 4 };
    #[allow(clippy::cast_possible_wrap)]
    varint::read(cell, at).map(|(r, _)| r as i64)
}

impl Database {
    /// Checks the database's structure as SQLite's `PRAGMA integrity_check` does and returns the problems
    /// found, at most 100; none when the database is sound.
    ///
    /// Every page belongs to exactly one tree, overflow chain or the freelist (the lock-byte page to none); keys
    /// ascend and leaves lie at one depth; records are well formed; NOT NULL columns hold values; every index
    /// holds exactly the entries of its table's rows, and a unique index no two equal ones. CHECK constraints
    /// are not evaluated. Each problem is an [`Error`] naming the page, table, row or index.
    ///
    /// ```
    /// # fn main() -> Result<(), geopkg::Error> {
    /// # let bytes = std::fs::read("tests/data/points.gpkg").unwrap();
    /// let db = geopkg::sqlite::Database::from_bytes(bytes)?;
    /// assert!(db.integrity_check().is_empty());
    /// # Ok(()) }
    /// ```
    pub fn integrity_check(&self) -> Vec<Error> {
        // The map of used pages covers the pages the file holds, so a header claiming more costs nothing.
        let held = self.pages_held();
        let mut c = Checker { db: self, used: alloc::vec![false; held as usize + 1], problems: Vec::new() };
        if held < self.page_count() {
            c.report(
                Error::new(ErrorKind::InvalidPage("the header counts more pages than the file holds"))
                    .in_page(held + 1),
            );
        }
        c.walk(1, "sqlite_schema", true, None);
        c.schema();
        for table in self.tables().iter().filter(|t| t.root != 0) {
            if c.full() {
                break;
            }
            c.table(table);
        }
        for table in
            self.tables().iter().filter(|t| t.module().is_some_and(|m| m.eq_ignore_ascii_case("rtree")))
        {
            if c.full() {
                break;
            }
            c.rtree(table);
        }
        c.freelist();
        let lock = self.lock_byte_page();
        let unused: Vec<u32> =
            (1..=held).filter(|&n| n != lock && !c.used.get(n as usize).copied().unwrap_or(true)).collect();
        for n in unused {
            c.report(Error::new(ErrorKind::InvalidPage("a page is used by nothing")).in_page(n));
        }
        c.problems
    }
}

impl Database {
    /// Checks every foreign key as SQLite's `PRAGMA foreign_key_check` does and returns the violations, at most
    /// 100: rows whose key columns, none NULL, match no row of the parent table (`foreignkeys.html` §1, §3).
    ///
    /// The parent key is the parent columns the constraint names, else the parent's primary key; child values
    /// are compared after the parent column's affinity, under its collation. A missing parent table makes every
    /// child row with a key a violation. Each violation is an [`Error`] naming the child table, the row and, as
    /// its object, the parent table.
    pub fn foreign_key_check(&self) -> Vec<Error> {
        let mut out = Vec::new();
        for table in self.tables().iter().filter(|t| t.unreadable().is_none()) {
            for fk in &table.foreign_keys {
                if out.len() >= LIMIT {
                    return out;
                }
                if let Err(e) = self.check_foreign_key(table, fk, &mut out) {
                    out.push(e.in_table(table.name()).in_object(&fk.parent));
                }
            }
        }
        out.truncate(LIMIT);
        out
    }

    fn check_foreign_key(
        &self,
        table: &Table,
        fk: &super::schema::ForeignKey,
        out: &mut Vec<Error>,
    ) -> Result<()> {
        use super::schema::Collation;
        let parent = self.table(&fk.parent).ok().filter(|p| p.unreadable().is_none());
        // Parent key columns, with the affinity and collation child values are compared under.
        let mut key: Vec<(usize, super::Affinity, Collation)> = Vec::new();
        if let Some(p) = parent {
            let columns: Vec<usize> = if fk.parent_columns.is_empty() {
                p.primary_key().to_vec()
            } else {
                fk.parent_columns.iter().filter_map(|c| p.column(c)).collect()
            };
            if columns.len() != fk.columns.len() || columns.is_empty() {
                return Err(Error::new(ErrorKind::InvalidSchema(
                    "a foreign key does not match its parent's key",
                )));
            }
            for c in columns {
                let col = p.columns().get(c).ok_or_else(|| Error::new(ErrorKind::NoSuchColumn))?;
                key.push((c, col.affinity(), col.collation));
            }
        }
        let compare = |a: &[OwnedValue], b: &[OwnedValue]| -> Ordering {
            for ((x, y), (_, _, collation)) in a.iter().zip(b).zip(&key) {
                let o = key::values(x.as_value(), y.as_value(), *collation);
                if o != Ordering::Equal {
                    return o;
                }
            }
            Ordering::Equal
        };
        let mut parents: Vec<Vec<OwnedValue>> = Vec::new();
        if let Some(p) = parent {
            for row in self.rows(p)? {
                let row = row?;
                let mut k = Vec::with_capacity(key.len());
                for (c, _, _) in &key {
                    k.push(OwnedValue::from_value(row.get(*c)?));
                }
                parents.push(k);
            }
        }
        parents.sort_by(|a, b| compare(a, b));
        for row in self.rows(table)? {
            let row = row?;
            let mut k = Vec::with_capacity(fk.columns.len());
            for (i, &c) in fk.columns.iter().enumerate() {
                let v = row.get(c)?;
                let affinity = key.get(i).map_or(super::Affinity::Blob, |(_, a, _)| *a);
                k.push(super::write::store::store(affinity, v));
            }
            if k.contains(&OwnedValue::Null) {
                continue;
            }
            if parents.binary_search_by(|p| compare(p, &k)).is_err() {
                out.push(
                    Error::new(ErrorKind::ForeignKeyViolation)
                        .in_table(table.name())
                        .in_row(row.rowid())
                        .in_object(&fk.parent),
                );
                if out.len() >= LIMIT {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

/// Why a value cannot be what its column stores, if it cannot ("Datatypes In SQLite" §3, datatype3.html): a
/// column of TEXT affinity converts numbers to text, a column of INTEGER, REAL or NUMERIC affinity converts text
/// that is a well-formed number to a number.
fn misstored(affinity: super::record::Affinity, v: crate::value::Value<'_>) -> Option<&'static str> {
    use super::record::Affinity;
    use crate::value::Value;
    match v {
        Value::Integer(_) | Value::Real(_) if affinity == Affinity::Text => {
            Some("a TEXT column holds a number")
        }
        Value::Text(_)
            if !matches!(affinity, Affinity::Text | Affinity::Blob)
                && !matches!(super::write::store::store(affinity, v), OwnedValue::Text(_)) =>
        {
            Some("a numeric column holds text that is a number")
        }
        _ => None,
    }
}

/// An R-tree cell: its id and bounds.
type Cell = (i64, Vec<f32>);

/// An R-tree node: its depth field and its cells; `None` when it is shorter than its cells.
fn rtree_node(data: &[u8], bounds: usize) -> Option<(u16, Vec<Cell>)> {
    let be16 =
        |at: usize| data.get(at..at + 2).and_then(|b| <[u8; 2]>::try_from(b).ok()).map(u16::from_be_bytes);
    let (depth, count) = (be16(0)?, usize::from(be16(2)?));
    let size = 8 + 4 * bounds;
    let cells = data.get(4..4 + count * size)?;
    let mut out = Vec::with_capacity(count);
    for c in cells.chunks_exact(size) {
        let id = i64::from_be_bytes(<[u8; 8]>::try_from(c.get(..8)?).ok()?);
        let v = c
            .get(8..)?
            .chunks_exact(4)
            .filter_map(|b| <[u8; 4]>::try_from(b).ok().map(f32::from_be_bytes))
            .collect();
        out.push((id, v));
    }
    Some((depth, out))
}

#[cfg(test)]
mod tests {
    use super::misstored;
    use crate::sqlite::record::Affinity;
    use crate::value::Value;

    #[test]
    fn values_are_checked_against_their_column_affinity() {
        let text = |t: &'static str| Value::Text(t.as_bytes());
        // As SQLite's integrity_check reports them (probed with SQLite 3.50 and 3.53).
        for v in [Value::Integer(1), Value::Real(1.5)] {
            assert!(misstored(Affinity::Text, v).is_some());
            assert!(misstored(Affinity::Blob, v).is_none());
        }
        for a in [Affinity::Integer, Affinity::Real, Affinity::Numeric] {
            for t in ["12", "1.5", " 7 ", "1e3", "+5", ".5", "5.", "9223372036854775808", "1e999"] {
                assert!(misstored(a, text(t)).is_some(), "{t} in {a:?}");
            }
            for t in ["0x10", "abc", "", "Inf", "12abc"] {
                assert!(misstored(a, text(t)).is_none(), "{t} in {a:?}");
            }
        }
        assert!(misstored(Affinity::Integer, Value::Real(3.0)).is_none());
        assert!(misstored(Affinity::Real, Value::Integer(3)).is_none());
        assert!(misstored(Affinity::Text, text("12")).is_none());
    }
}
