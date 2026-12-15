//! Inserting into and deleting from table and index B-trees.
//!
//! "Database File Format" §1.6 "B-tree Pages": page types 2 (index interior), 5 (table interior), 10 (index
//! leaf) and 13 (table leaf); a header of 8 bytes on a leaf and 12 on an interior page (the right-most child at
//! offset 8), after the 100-byte database header on page 1; the cell pointer array, then cell content at the
//! end of the usable area. A table interior cell is a left child and the largest rowid below it; an index
//! interior cell is a left child and an index entry that sorts after every entry below it. Keys ascend and are
//! unique; every leaf lies at the same depth; only the root may have no cells.
//!
//! A changed page is rebuilt whole from its cells, so it has no free blocks or fragments. A page that
//! overflows splits into as many pages as its cells need, each filled to an even share, except an append at
//! the end of a tree's last leaf, which starts a new page so that rising keys fill pages. Table leaves pass a
//! copy of their largest rowid up; every other page passes its divider cell up. A page left without cells
//! (non-root) merges with a sibling, taking down the divider between them. The root keeps its page number:
//! when it overflows its content moves to a new child first, and an interior root left without cells takes its
//! only child's content. A deleted index entry on an interior page is replaced by the largest entry below it.

use alloc::vec::Vec;
use core::cmp::Ordering;

use super::key;
use crate::error::{Error, ErrorKind, Result};
use crate::sqlite::Database;
use crate::sqlite::btree::{MAX_DEPTH, be32};
use crate::sqlite::schema::KeyPart;
use crate::varint;

const INDEX_INTERIOR: u8 = 2;
const TABLE_INTERIOR: u8 = 5;
const INDEX_LEAF: u8 = 10;
const TABLE_LEAF: u8 = 13;

fn bad(why: &'static str) -> Error {
    Error::new(ErrorKind::InvalidPage(why))
}

fn be16(b: &[u8], at: usize) -> Option<usize> {
    b.get(at..at + 2).and_then(|s| <[u8; 2]>::try_from(s).ok()).map(|s| usize::from(u16::from_be_bytes(s)))
}

/// A B-tree page as a list of cells.
#[derive(Clone, Debug)]
pub(crate) struct Node {
    kind: u8,
    /// Cell bytes; `cells` holds each cell's start and length.
    buf: Vec<u8>,
    cells: Vec<(usize, usize)>,
    right: u32,
}

impl Node {
    fn empty(kind: u8) -> Self {
        Self { kind, buf: Vec::new(), cells: Vec::new(), right: 0 }
    }

    pub(crate) fn leaf(&self) -> bool {
        self.kind == TABLE_LEAF || self.kind == INDEX_LEAF
    }

    pub(crate) fn is_table(&self) -> bool {
        self.kind == TABLE_LEAF || self.kind == TABLE_INTERIOR
    }

    pub(crate) fn len(&self) -> usize {
        self.cells.len()
    }

    pub(crate) fn cell(&self, i: usize) -> &[u8] {
        self.cells.get(i).and_then(|&(s, n)| self.buf.get(s..s + n)).unwrap_or_default()
    }

    fn header(&self) -> usize {
        if self.leaf() { 8 } else { 12 }
    }

    /// Bytes the page needs from its B-tree header on.
    fn size(&self) -> usize {
        self.header() + self.cells.iter().map(|&(_, n)| n + 2).sum::<usize>()
    }

    fn insert(&mut self, i: usize, cell: &[u8]) {
        let start = self.buf.len();
        self.buf.extend_from_slice(cell);
        self.cells.insert(i.min(self.cells.len()), (start, cell.len()));
    }

    fn push(&mut self, cell: &[u8]) {
        self.insert(self.cells.len(), cell);
    }

    fn remove(&mut self, i: usize) -> Vec<u8> {
        let cell = self.cell(i).to_vec();
        if i < self.cells.len() {
            self.cells.remove(i);
        }
        cell
    }

    fn replace(&mut self, i: usize, cell: &[u8]) -> Vec<u8> {
        let old = self.remove(i);
        self.insert(i, cell);
        old
    }

    /// Child `i` of an interior page; `i == len` is the right-most.
    pub(crate) fn child(&self, i: usize) -> u32 {
        if i >= self.cells.len() { self.right } else { be32(self.cell(i), 0).unwrap_or(0) }
    }

    /// The rowid of a table cell.
    fn rowid(&self, i: usize) -> Option<i64> {
        let c = self.cell(i);
        let at = if self.leaf() { varint::read(c, 0)?.1 } else { 4 };
        #[allow(clippy::cast_possible_wrap)]
        varint::read(c, at).map(|(r, _)| r as i64)
    }

    /// The bytes of cell `i` after an interior page's child number: a leaf cell's layout.
    fn entry(&self, i: usize) -> &[u8] {
        let c = self.cell(i);
        if self.leaf() { c } else { c.get(4..).unwrap_or_default() }
    }
}

/// What to look for in a tree: a rowid in a table, an index record in an index.
#[derive(Clone, Copy)]
pub(crate) enum Probe<'a> {
    Rowid(i64),
    Key(&'a [u8], &'a [KeyPart]),
}

/// One page on the way from the root to a leaf: its number, its cell count, the child taken, and its cells
/// once something changes it (an interior page is searched in place and read whole only then).
#[derive(Clone, Debug)]
pub(crate) struct Step {
    page: u32,
    node: Option<Node>,
    count: usize,
    index: usize,
    dirty: bool,
}

impl Step {
    fn node(&self) -> Result<&Node> {
        self.node.as_ref().ok_or_else(|| bad("a page that was not read"))
    }

    fn node_mut(&mut self) -> Result<&mut Node> {
        self.node.as_mut().ok_or_else(|| bad("a page that was not read"))
    }
}

/// A B-tree page searched in place: its header read and checked, cells decoded only when looked at.
struct View {
    bytes: crate::sqlite::source::Bytes,
    page: u32,
    base: usize,
    kind: u8,
    count: usize,
}

impl View {
    fn leaf(&self) -> bool {
        self.kind == TABLE_LEAF || self.kind == INDEX_LEAF
    }

    fn table(&self) -> bool {
        self.kind == TABLE_LEAF || self.kind == TABLE_INTERIOR
    }

    fn fail(&self, why: &'static str) -> Error {
        bad(why).in_page(self.page)
    }

    /// The bytes from cell `i` to the end of the usable area.
    fn cell(&self, i: usize, usable: usize) -> Result<&[u8]> {
        let header = if self.leaf() { 8 } else { 12 };
        let at = be16(&self.bytes, self.base + header + 2 * i)
            .ok_or_else(|| self.fail("a cell pointer is cut off"))?;
        if at < self.base + header + 2 * self.count || at >= usable {
            return Err(self.fail("a cell pointer points outside the cell content area"));
        }
        self.bytes.get(at..usable).ok_or_else(|| self.fail("a cell leaves the page"))
    }

    /// Child `i`; `i == count` is the right-most.
    fn child(&self, i: usize, usable: usize, pages: u32) -> Result<u32> {
        let c =
            if i >= self.count { be32(&self.bytes, self.base + 8) } else { be32(self.cell(i, usable)?, 0) };
        c.filter(|&c| c >= 2 && c <= pages).ok_or_else(|| self.fail("a child page is outside the database"))
    }
}

impl Database {
    fn base(n: u32) -> usize {
        if n == 1 { 100 } else { 0 }
    }

    /// Makes page `n` an empty leaf: of an index when `index`, else of a table.
    pub(crate) fn init_root(&mut self, n: u32, index: bool) -> Result<()> {
        self.write_node(n, &Node::empty(if index { INDEX_LEAF } else { TABLE_LEAF }))
    }

    /// Page `n`, searched in place.
    fn view(&self, n: u32) -> Result<View> {
        let bytes = self.page(n)?;
        let base = Self::base(n);
        let fail = |why| bad(why).in_page(n);
        let kind = *bytes.get(base).ok_or_else(|| fail("the page is cut off"))?;
        let header = match kind {
            TABLE_LEAF | INDEX_LEAF => 8,
            TABLE_INTERIOR | INDEX_INTERIOR => 12,
            _ => return Err(fail("not a B-tree page")),
        };
        let count = be16(&bytes, base + 3).ok_or_else(|| fail("the page header is cut off"))?;
        if base + header + 2 * count > self.usable() {
            return Err(fail("the cell pointers leave the page"));
        }
        Ok(View { bytes, page: n, base, kind, count })
    }

    /// How cell `i` of a page searched in place compares with `probe`.
    fn compare_view(&self, view: &View, i: usize, probe: Probe<'_>) -> Result<Ordering> {
        let cell = view.cell(i, self.usable())?;
        let entry = if view.leaf() { cell } else { cell.get(4..).unwrap_or_default() };
        match probe {
            Probe::Rowid(r) => {
                let at = if view.leaf() { varint::read(entry, 0).map(|(_, e)| e) } else { Some(0) };
                #[allow(clippy::cast_possible_wrap)]
                let rowid = at.and_then(|a| varint::read(entry, a)).map(|(r, _)| r as i64);
                Ok(rowid.ok_or_else(|| view.fail("a rowid is cut off"))?.cmp(&r))
            }
            Probe::Key(k, parts) => key::compare(&self.cell_payload(entry, false)?, k, parts),
        }
    }

    /// Page `n` as cells.
    pub(crate) fn read_node(&self, n: u32) -> Result<Node> {
        let bytes = self.page(n)?;
        let fail = |why| bad(why).in_page(n);
        let base = Self::base(n);
        let u = self.usable();
        let kind = *bytes.get(base).ok_or_else(|| fail("the page is cut off"))?;
        let leaf = match kind {
            TABLE_LEAF | INDEX_LEAF => true,
            TABLE_INTERIOR | INDEX_INTERIOR => false,
            _ => return Err(fail("not a B-tree page")),
        };
        let count = be16(&bytes, base + 3).ok_or_else(|| fail("the page header is cut off"))?;
        let header = if leaf { 8 } else { 12 };
        let start = base + header + 2 * count;
        if start > u {
            return Err(fail("the cell pointers leave the page"));
        }
        let right = if leaf {
            0
        } else {
            be32(&bytes, base + 8).ok_or_else(|| fail("the page header is cut off"))?
        };
        if !leaf && (right < 2 || right > self.page_count()) {
            return Err(fail("a child page is outside the database"));
        }
        let mut node =
            Node { kind, buf: Vec::with_capacity(u - start), cells: Vec::with_capacity(count), right };
        for i in 0..count {
            let at = be16(&bytes, base + header + 2 * i).ok_or_else(|| fail("a cell pointer is cut off"))?;
            if at < start || at >= u {
                return Err(fail("a cell pointer points outside the cell content area"));
            }
            let len = self.cell_len(&bytes, at, kind).ok_or_else(|| fail("a cell is cut off"))?;
            let cell = bytes
                .get(at..at + len)
                .filter(|_| at + len <= u)
                .ok_or_else(|| fail("a cell leaves the page"))?;
            if !leaf && be32(cell, 0).is_none_or(|c| c < 2 || c > self.page_count()) {
                return Err(fail("a child page is outside the database"));
            }
            node.push(cell);
        }
        Ok(node)
    }

    /// What is wrong with the space of B-tree page `n`, if anything ("Database File Format" §1.6): every byte of
    /// the cell content area (from the offset at header byte 5, 0 meaning 65536, to the end of the usable space)
    /// belongs to one cell, one freeblock or one fragment; freeblocks chain in increasing order from header byte 1,
    /// each with a 2-byte next offset and a 2-byte size of at least 4 that keeps it on the page; the fragments'
    /// bytes add up to header byte 7. The page is assumed to read as a node.
    pub(crate) fn page_space(&self, n: u32) -> Option<&'static str> {
        let bytes = self.page(n).ok()?;
        let base = Self::base(n);
        let u = self.usable();
        let kind = *bytes.get(base)?;
        let leaf = kind == TABLE_LEAF || kind == INDEX_LEAF;
        let count = be16(&bytes, base + 3)?;
        let pointers = base + if leaf { 8 } else { 12 } + 2 * count;
        let content = match be16(&bytes, base + 5)? {
            0 => 65_536,
            c => c,
        };
        if content < pointers || content > u {
            return Some("the cell content area starts outside the page");
        }
        let mut used: Vec<(usize, usize)> = Vec::with_capacity(count + 8);
        for i in 0..count {
            let at = be16(&bytes, base + if leaf { 8 } else { 12 } + 2 * i)?;
            used.push((at, at + self.cell_len(&bytes, at, kind)?));
        }
        let mut next = be16(&bytes, base + 1)?;
        let mut last = 0;
        while next != 0 {
            let size = be16(&bytes, next + 2).unwrap_or(0);
            if next <= last || size < 4 || next + size > u {
                return Some("the freeblock chain is damaged");
            }
            used.push((next, next + size));
            last = next;
            next = be16(&bytes, next)?;
        }
        used.sort_unstable();
        let mut end = content;
        let mut fragments = 0;
        for (from, to) in used {
            if from < end {
                return Some("a byte of the page is used twice");
            }
            fragments += from - end;
            end = to;
        }
        fragments += u.saturating_sub(end);
        (fragments != usize::from(*bytes.get(base + 7)?)).then_some("the page's free space is miscounted")
    }

    /// The length of the cell at `at` on a page of `kind`.
    fn cell_len(&self, page: &[u8], at: usize, kind: u8) -> Option<usize> {
        let u = self.usable();
        let start = if kind == TABLE_INTERIOR || kind == INDEX_INTERIOR { at + 4 } else { at };
        if kind == TABLE_INTERIOR {
            return varint::read(page, start).map(|(_, e)| e - at);
        }
        let (p, mut pos) = varint::read(page, start)?;
        if kind == TABLE_LEAF {
            pos = varint::read(page, pos)?.1;
        }
        let total = usize::try_from(p).ok()?;
        let local = super::store::local(u, total, kind != TABLE_LEAF);
        let end = pos.checked_add(local)? + if local < total { 4 } else { 0 };
        Some(end - at)
    }

    /// Writes `node` to page `n`, keeping page 1's database header.
    fn write_node(&mut self, n: u32, node: &Node) -> Result<()> {
        let base = Self::base(n);
        let u = self.usable();
        if base + node.size() > u {
            return Err(bad("a page holds more than fits").in_page(n));
        }
        let mut page = alloc::vec![0u8; self.page_size()];
        if n == 1 {
            let old = self.page(1)?;
            page.get_mut(..100).unwrap_or_default().copy_from_slice(old.get(..100).unwrap_or(&[0; 100]));
        }
        let header = node.header();
        let mut content = u;
        let mut ptr = base + header;
        for i in 0..node.len() {
            let cell = node.cell(i);
            content -= cell.len();
            page.get_mut(content..content + cell.len()).unwrap_or_default().copy_from_slice(cell);
            #[allow(clippy::cast_possible_truncation)] // a page offset is below 65536
            page.get_mut(ptr..ptr + 2).unwrap_or_default().copy_from_slice(&(content as u16).to_be_bytes());
            ptr += 2;
        }
        let h = page.get_mut(base..base + header).unwrap_or_default();
        if let Some(b) = h.get_mut(0) {
            *b = node.kind;
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            h.get_mut(3..5).unwrap_or_default().copy_from_slice(&(node.len() as u16).to_be_bytes());
            // 65536 is written as 0 (§1.6).
            h.get_mut(5..7).unwrap_or_default().copy_from_slice(&((content % 65536) as u16).to_be_bytes());
        }
        if !node.leaf() {
            h.get_mut(8..12).unwrap_or_default().copy_from_slice(&node.right.to_be_bytes());
        }
        self.put_page(n, page)
    }

    /// Fills the empty table tree at `root` with leaf `cells` in ascending rowid order, as a tree built at once
    /// (§1.6): leaves filled in turn, then each level above with the largest rowid below each child but the
    /// right-most, the top level written to `root`. `false`, with nothing written, when the tree is not empty
    /// or a cell needs a page of its own.
    pub(crate) fn bulk_load(&mut self, root: u32, cells: &[(i64, Vec<u8>)]) -> Result<bool> {
        let view = self.view(root)?;
        let ascending = cells.windows(2).all(|w| matches!(w, [(a, _), (b, _)] if a < b));
        if view.kind != TABLE_LEAF || view.count != 0 || root == 1 || !ascending {
            return Ok(false);
        }
        drop(view);
        let usable = self.usable();
        if cells.iter().any(|(_, c)| 8 + c.len() + 2 > usable) {
            return Ok(false);
        }
        // Each level as (node, its largest rowid).
        let mut level: Vec<(Node, i64)> = Vec::new();
        let mut node = Node::empty(TABLE_LEAF);
        let mut last = 0;
        for (rowid, cell) in cells {
            if node.size() + cell.len() + 2 > usable {
                level.push((core::mem::replace(&mut node, Node::empty(TABLE_LEAF)), last));
            }
            node.push(cell);
            last = *rowid;
        }
        level.push((node, last));
        while level.len() > 1 {
            let mut pages = Vec::with_capacity(level.len());
            for (node, key) in &level {
                let n = self.allocate()?;
                self.write_node(n, node)?;
                pages.push((n, *key));
            }
            // A divider is a child page and a varint key: at most 13 bytes and its pointer.
            let per = (usable - 12) / 15 + 1;
            // As many pages as needed, the children spread evenly: each page has two or more.
            let count = pages.len().div_ceil(per);
            let (size, extra) = (pages.len() / count, pages.len() % count);
            let mut groups = Vec::with_capacity(count);
            let mut rest = pages.as_slice();
            for i in 0..count {
                let (group, tail) = rest.split_at((size + usize::from(i < extra)).min(rest.len()));
                groups.push(group);
                rest = tail;
            }
            level = groups
                .into_iter()
                .map(|group| {
                    let mut up = Node::empty(TABLE_INTERIOR);
                    let (rest, right) = group.split_at(group.len() - 1);
                    for &(child, key) in rest {
                        let mut cell = child.to_be_bytes().to_vec();
                        #[allow(clippy::cast_sign_loss)] // rowids are written as their two's complement
                        varint::write(&mut cell, key as u64);
                        up.push(&cell);
                    }
                    let (right, key) = right.first().copied().unwrap_or((0, 0));
                    up.right = right;
                    (up, key)
                })
                .collect();
        }
        match level.first() {
            Some((top, _)) => self.write_node(root, top)?,
            None => return Ok(false),
        }
        Ok(true)
    }

    /// The path from `root` to the leaf where `probe` is or belongs, whether the leaf holds it, and the level
    /// of an interior page that holds it (index trees).
    fn descend(&self, root: u32, probe: Probe<'_>) -> Result<(Vec<Step>, bool, Option<usize>)> {
        let table = matches!(probe, Probe::Rowid(_));
        let mut path: Vec<Step> = Vec::new();
        let mut n = root;
        let mut interior = None;
        loop {
            if path.len() >= MAX_DEPTH {
                return Err(Error::new(ErrorKind::TreeTooDeep).in_page(n));
            }
            let view = self.view(n)?;
            if view.table() != table {
                return Err(bad("a page of the other kind of tree").in_page(n));
            }
            let (mut lo, mut hi) = (0, view.count);
            // Past the last key, as appends and packed writes are: the end, without a search.
            if let Some(last) = view.count.checked_sub(1) {
                if self.compare_view(&view, last, probe)? == Ordering::Less {
                    lo = view.count;
                }
            }
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if self.compare_view(&view, mid, probe)? == Ordering::Less { lo = mid + 1 } else { hi = mid }
            }
            let equal = lo < view.count && self.compare_view(&view, lo, probe)? == Ordering::Equal;
            if view.leaf() {
                path.push(Step { page: n, node: None, count: view.count, index: lo, dirty: false });
                return Ok((path, equal, interior));
            }
            if equal && !table {
                interior = Some(path.len());
            }
            let child = view.child(lo, self.usable(), self.page_count())?;
            path.push(Step { page: n, node: None, count: view.count, index: lo, dirty: false });
            n = child;
        }
    }

    /// The largest rowid of the table rooted at `root`: the last cell of its right-most leaf.
    pub(crate) fn last_rowid(&self, root: u32) -> Result<Option<i64>> {
        let mut n = root;
        for _ in 0..MAX_DEPTH {
            let view = self.view(n)?;
            if !view.table() {
                return Err(bad("a page of the other kind of tree").in_page(n));
            }
            if view.leaf() {
                let Some(last) = view.count.checked_sub(1) else { return Ok(None) };
                let cell = view.cell(last, self.usable())?;
                let at = varint::read(cell, 0).map(|(_, e)| e);
                #[allow(clippy::cast_possible_wrap)]
                let rowid = at.and_then(|a| varint::read(cell, a)).map(|(r, _)| r as i64);
                return rowid.map(Some).ok_or_else(|| view.fail("a rowid is cut off"));
            }
            n = view.child(view.count, self.usable(), self.page_count())?;
        }
        Err(Error::new(ErrorKind::TreeTooDeep))
    }

    /// Reads the page at `level` of `path` whole, before it changes.
    fn load<'p>(&self, path: &'p mut [Step], level: usize) -> Result<&'p mut Step> {
        let step = path.get_mut(level).ok_or_else(|| bad("an empty path"))?;
        if step.node.is_none() {
            step.node = Some(self.read_node(step.page)?);
        }
        Ok(step)
    }

    /// Inserts `cell` (a leaf cell) at `probe`, replacing a table cell with the same rowid; returns the
    /// replaced cell, whose overflow the caller frees.
    pub(crate) fn tree_insert(
        &mut self,
        root: u32,
        probe: Probe<'_>,
        cell: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let (mut path, found, _) = self.descend(root, probe)?;
        let rightmost = path.iter().rev().skip(1).all(|s| s.index == s.count);
        let last = path.len().checked_sub(1).ok_or_else(|| bad("an empty path"))?;
        let leaf = path.get(last).ok_or_else(|| bad("an empty path"))?;
        if let Some(old) = self.patch_leaf(leaf, found, cell)? {
            return Ok(old);
        }
        let leaf = self.load(&mut path, last)?;
        let i = leaf.index;
        leaf.dirty = true;
        let node = leaf.node_mut()?;
        let old = if found {
            if !node.is_table() {
                return Err(bad("an index entry is already present"));
            }
            Some(node.replace(i, cell))
        } else {
            node.insert(i, cell);
            None
        };
        let append = !found && rightmost && i + 1 == node.len();
        self.balance(path, append)?;
        Ok(old)
    }

    /// Makes an insert into a leaf in place when it changes no other page: a table cell replaced by one of the
    /// same length (an R-tree node, a row of fixed size) is overwritten, a new cell that fits between the cell
    /// pointers and the cell content goes there (§1.6: "unallocated space"), leaving no free blocks. Returns
    /// `None` when the page must be rebuilt, else what `tree_insert` returns.
    #[allow(clippy::option_option)]
    fn patch_leaf(&mut self, leaf: &Step, found: bool, cell: &[u8]) -> Result<Option<Option<Vec<u8>>>> {
        let view = self.view(leaf.page)?;
        let u = self.usable();
        let (base, i, n) = (view.base, leaf.index, view.count);
        if found {
            if view.kind != TABLE_LEAF {
                return Err(bad("an index entry is already present"));
            }
            let at = u - view.cell(i, u)?.len();
            let len =
                self.cell_len(&view.bytes, at, view.kind).ok_or_else(|| view.fail("a cell is cut off"))?;
            if len != cell.len() || at + len > u {
                return Ok(None);
            }
            let old = view.bytes.get(at..at + len).unwrap_or_default().to_vec();
            drop(view);
            self.page_mut(leaf.page)?.get_mut(at..at + len).unwrap_or_default().copy_from_slice(cell);
            return Ok(Some(Some(old)));
        }
        let pointers = base + 8 + 2 * n;
        let content = match be16(&view.bytes, base + 5) {
            Some(0) => 65536,
            Some(c) => c,
            None => return Err(view.fail("the page header is cut off")),
        };
        if content > u || content < pointers + 2 + cell.len() {
            return Ok(None);
        }
        let start = content - cell.len();
        drop(view);
        let page = self.page_mut(leaf.page)?;
        page.get_mut(start..content).unwrap_or_default().copy_from_slice(cell);
        let slot = base + 8 + 2 * i;
        page.copy_within(slot..pointers, slot + 2);
        #[allow(clippy::cast_possible_truncation)] // offsets and counts on a page are below 65536
        {
            page.get_mut(slot..slot + 2).unwrap_or_default().copy_from_slice(&(start as u16).to_be_bytes());
            page.get_mut(base + 3..base + 5)
                .unwrap_or_default()
                .copy_from_slice(&((n + 1) as u16).to_be_bytes());
            page.get_mut(base + 5..base + 7)
                .unwrap_or_default()
                .copy_from_slice(&((start % 65536) as u16).to_be_bytes());
        }
        Ok(Some(None))
    }

    /// Deletes the cell at `probe`; returns it in leaf layout, whose overflow the caller frees.
    pub(crate) fn tree_delete(&mut self, root: u32, probe: Probe<'_>) -> Result<Option<Vec<u8>>> {
        let (mut path, found, interior) = self.descend(root, probe)?;
        let last = path.len().checked_sub(1).ok_or_else(|| bad("an empty path"))?;
        self.load(&mut path, last)?;
        if found {
            let Some(leaf) = path.last_mut() else { return Err(bad("an empty path")) };
            let index = leaf.index;
            let cell = leaf.node_mut()?.remove(index);
            leaf.dirty = true;
            self.balance(path, false)?;
            return Ok(Some(cell));
        }
        let Some(level) = interior else { return Ok(None) };
        // The entry sits on an interior page: the largest entry below it takes its place.
        let Some(leaf) = path.last_mut() else { return Err(bad("an empty path")) };
        let page = leaf.page;
        let node = leaf.node_mut()?;
        let Some(last) = node.len().checked_sub(1) else {
            return Err(bad("a leaf without cells").in_page(page));
        };
        let predecessor = node.remove(last);
        leaf.dirty = true;
        let step = self.load(&mut path, level)?;
        let index = step.index;
        step.dirty = true;
        let node = step.node_mut()?;
        let mut cell = node.child(index).to_be_bytes().to_vec();
        cell.extend_from_slice(&predecessor);
        let old = node.replace(index, &cell);
        self.balance(path, false)?;
        Ok(Some(old.get(4..).unwrap_or_default().to_vec()))
    }

    /// Writes the changed pages of `path`, splitting what overflows and merging what is left empty, from the
    /// leaf up to the root.
    fn balance(&mut self, mut path: Vec<Step>, append: bool) -> Result<()> {
        let mut level = path.len().saturating_sub(1);
        loop {
            let Some(step) = path.get(level) else { return Err(bad("an empty path")) };
            // A page nothing changed (nor read) stays as it is.
            let Some(node) = &step.node else {
                if level == 0 {
                    return Ok(());
                }
                level -= 1;
                continue;
            };
            let capacity = self.usable() - Self::base(step.page);
            if node.size() > capacity {
                if level == 0 {
                    // The root keeps its number: its content moves into a new child, which then splits.
                    let child = self.allocate()?;
                    let Some(root) = path.get_mut(0) else { return Err(bad("an empty path")) };
                    let kind = if root.node()?.is_table() { TABLE_INTERIOR } else { INDEX_INTERIOR };
                    let mut top = Node::empty(kind);
                    top.right = child;
                    let content = core::mem::replace(root.node_mut()?, top);
                    root.index = 0;
                    root.count = 0;
                    root.dirty = true;
                    path.insert(
                        1,
                        Step {
                            page: child,
                            count: content.len(),
                            node: Some(content),
                            index: 0,
                            dirty: true,
                        },
                    );
                    level = 1;
                    continue;
                }
                self.split(&mut path, level, append)?;
            } else if level > 0 && node.len() == 0 {
                self.merge(&mut path, level)?;
                continue;
            } else if step.dirty {
                let (page, node) = (step.page, node.clone());
                self.write_node(page, &node)?;
            }
            if level == 0 {
                return self.collapse(&mut path);
            }
            level -= 1;
        }
    }

    /// An interior root left without cells takes its only child's content.
    fn collapse(&mut self, path: &mut [Step]) -> Result<()> {
        let Some(root) = path.first_mut() else { return Ok(()) };
        let Some(top) = &root.node else { return Ok(()) };
        if top.leaf() || top.len() > 0 {
            return Ok(());
        }
        let child = top.right;
        let node = self.read_node(child)?;
        if Self::base(root.page) + node.size() > self.usable() {
            return Ok(());
        }
        let page = root.page;
        root.node = Some(node.clone());
        self.write_node(page, &node)?;
        self.free(child)
    }

    /// Splits the page at `level` of `path` into pages that fit, passing dividers to its parent.
    fn split(&mut self, path: &mut [Step], level: usize, append: bool) -> Result<()> {
        let Some(step) = path.get(level) else { return Err(bad("an empty path")) };
        let node = step.node()?.clone();
        let page = step.page;
        let moves = node.kind != TABLE_LEAF;
        let capacity = self.usable();
        let sizes: Vec<usize> = (0..node.len()).map(|i| node.cell(i).len() + 2).collect();
        let groups = append_groups(&sizes, node.header(), capacity, moves)
            .filter(|_| append)
            .or_else(|| even_groups(&sizes, node.header(), capacity, moves))
            .ok_or_else(|| bad("a cell does not fit a page").in_page(page))?;
        let mut pages = Vec::with_capacity(groups.len());
        for _ in 1..groups.len() {
            pages.push(self.allocate()?);
        }
        pages.push(page);
        let mut dividers = Vec::with_capacity(groups.len() - 1);
        for (g, &(start, end)) in groups.iter().enumerate() {
            let mut part = Node::empty(node.kind);
            for i in start..end {
                part.push(node.cell(i));
            }
            let number = pages.get(g).copied().unwrap_or(page);
            let last = g + 1 == groups.len();
            if !node.leaf() {
                part.right = if last { node.right } else { node.child(end) };
            }
            if !last {
                let mut divider = number.to_be_bytes().to_vec();
                if moves {
                    divider.extend_from_slice(node.entry(end));
                } else {
                    let rowid =
                        part.rowid(part.len().saturating_sub(1)).ok_or_else(|| bad("a rowid is cut off"))?;
                    #[allow(clippy::cast_sign_loss)]
                    varint::write(&mut divider, rowid as u64);
                }
                dividers.push(divider);
            }
            self.write_node(number, &part)?;
        }
        let parent = self.load(path, level - 1)?;
        let index = parent.index;
        let up = parent.node_mut()?;
        for (j, d) in dividers.iter().enumerate() {
            up.insert(index + j, d);
        }
        parent.count = up.len();
        parent.index += dividers.len();
        parent.dirty = true;
        Ok(())
    }

    /// Merges the page at `level`, left without cells, with a sibling, taking down their divider.
    fn merge(&mut self, path: &mut [Step], level: usize) -> Result<()> {
        self.load(path, level - 1)?;
        let (Some(parent), Some(step)) = (path.get(level - 1), path.get(level)) else {
            return Err(bad("an empty path"));
        };
        let i = parent.index;
        let up = parent.node()?;
        if up.len() == 0 {
            return Err(bad("an interior page without cells").in_page(parent.page));
        }
        let x = step.node()?.clone();
        let (left_page, right_page, divider) =
            if i > 0 { (up.child(i - 1), step.page, i - 1) } else { (step.page, up.child(1), 0) };
        let (left, right) = if i > 0 {
            (self.read_node(left_page)?, x)
        } else {
            let r = self.read_node(right_page)?;
            (x, r)
        };
        if left.kind != right.kind {
            return Err(bad("sibling pages at different depths").in_page(left_page));
        }
        let mut merged = Node::empty(left.kind);
        for c in 0..left.len() {
            merged.push(left.cell(c));
        }
        let d = up.cell(divider).to_vec();
        match left.kind {
            TABLE_LEAF => {}
            INDEX_LEAF => merged.push(d.get(4..).unwrap_or_default()),
            _ => {
                let mut down = left.right.to_be_bytes().to_vec();
                down.extend_from_slice(d.get(4..).unwrap_or_default());
                merged.push(&down);
            }
        }
        for c in 0..right.len() {
            merged.push(right.cell(c));
        }
        merged.right = right.right;
        // The right page's pointer bounds the merged range; the left page is freed.
        let Some(parent) = path.get_mut(level - 1) else { return Err(bad("an empty path")) };
        let up = parent.node_mut()?;
        up.remove(divider);
        parent.count = up.len();
        parent.index = divider;
        parent.dirty = true;
        let Some(step) = path.get_mut(level) else { return Err(bad("an empty path")) };
        step.page = right_page;
        step.count = merged.len();
        step.node = Some(merged);
        step.dirty = true;
        self.free(left_page)
    }
}

/// An append at the end of the last leaf: everything stays, the new cell starts a page of its own.
fn append_groups(
    sizes: &[usize],
    header: usize,
    capacity: usize,
    moves: bool,
) -> Option<Vec<(usize, usize)>> {
    let n = sizes.len();
    let left_end = if moves { n.checked_sub(2)? } else { n.checked_sub(1)? };
    if left_end == 0 || header + sizes.get(..left_end)?.iter().sum::<usize>() > capacity {
        return None;
    }
    Some(alloc::vec![(0, left_end), (n - 1, n)])
}

/// Groups of cells filled to an even share, as few as fit; with `moves`, one cell between each two groups is
/// the divider that goes to the parent.
fn even_groups(sizes: &[usize], header: usize, capacity: usize, moves: bool) -> Option<Vec<(usize, usize)>> {
    let n = sizes.len();
    let total: usize = sizes.iter().sum();
    for k in 2..=n.max(2) {
        let share = total.div_ceil(k);
        let mut groups = Vec::with_capacity(k);
        let mut i = 0;
        while i < n {
            let start = i;
            let mut used = 0;
            while let Some(&s) = sizes.get(i) {
                let full = header + used + s > capacity;
                let enough = used > 0 && used + s / 2 > share && groups.len() + 1 < k;
                if full || enough {
                    break;
                }
                used += s;
                i += 1;
            }
            if i == start {
                break;
            }
            if moves && i < n {
                if i + 1 == n {
                    // The divider would be the last cell: leave one cell for the last group.
                    if i - start < 2 {
                        break;
                    }
                    i -= 1;
                }
                groups.push((start, i));
                i += 1;
            } else {
                groups.push((start, i));
            }
        }
        let complete = i >= n && groups.last().is_some_and(|&(_, e)| e == n);
        if complete && groups.len() >= 2 && groups.iter().all(|&(s, e)| s < e) {
            return Some(groups);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_fill_evenly_and_fit() {
        let sizes = alloc::vec![100usize; 50];
        for moves in [false, true] {
            let g = even_groups(&sizes, 8, 4096, moves).unwrap();
            assert_eq!(g.len(), 2);
            let cells: usize = g.iter().map(|(s, e)| e - s).sum();
            assert_eq!(cells + if moves { g.len() - 1 } else { 0 }, 50);
            assert!(g.iter().all(|(s, e)| 8 + (e - s) * 100 <= 4096));
        }
        let big = alloc::vec![1000usize; 9];
        let g = even_groups(&big, 8, 4096, false).unwrap();
        assert!(g.len() >= 3 && g.iter().all(|(s, e)| 8 + (e - s) * 1000 <= 4096));
        assert_eq!(append_groups(&sizes, 8, 4096, false), None);
        assert_eq!(append_groups(&big[..4], 8, 4096, false), Some(alloc::vec![(0, 3), (3, 4)]));
    }
}
