//! Table B-trees: pages, cells, overflow chains and a cursor.
//!
//! SQLite "Database File Format" §1.6 "B-tree Pages": a page header of 8 bytes (leaves) or 12 (interior
//! pages, with the right-most child at offset 8), after the 100-byte database header on page 1; the type at
//! offset 0 (5 interior table, 13 leaf table; 2 and 10 are index pages); the cell count at 3; the cell pointer
//! array after the header. A table leaf cell is the payload size, the rowid, the local payload and, if the
//! payload spills, the first overflow page; an interior cell is the left child and its largest rowid. Local
//! payload: X = U−35; if P ≤ X all of it, else M = ((U−12)·32/255)−23, K = M+((P−M) mod (U−4)), K bytes if
//! K ≤ X else M. §1.7 "Cell Payload Overflow Pages": each page starts with the next page number (0 on the
//! last) and holds U−4 bytes of payload.
//!
//! Every page number, pointer and size is checked; a tree deeper than 64 levels, a scan visiting more pages
//! than the file has, or rowids out of order are errors, so a damaged file cannot make a scan loop.

use alloc::vec::Vec;

use super::Database;
use super::source::Bytes;
use crate::error::{Error, ErrorKind, Result};
use crate::varint;

/// Deepest B-tree accepted; real files stay below 10.
pub(crate) const MAX_DEPTH: usize = 64;

const INTERIOR_TABLE: u8 = 5;
const LEAF_TABLE: u8 = 13;

/// A page with its header decoded.
#[derive(Clone)]
pub(crate) struct Page {
    pub(crate) number: u32,
    bytes: Bytes,
    /// Where the B-tree header starts: 100 on page 1, 0 elsewhere.
    base: usize,
    kind: u8,
    cells: usize,
    right: u32,
}

fn be16(b: &[u8], at: usize) -> Option<usize> {
    b.get(at..at + 2).and_then(|s| <[u8; 2]>::try_from(s).ok()).map(|s| usize::from(u16::from_be_bytes(s)))
}

pub(crate) fn be32(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4).and_then(|s| <[u8; 4]>::try_from(s).ok()).map(u32::from_be_bytes)
}

impl Page {
    pub(crate) fn read(db: &Database, number: u32) -> Result<Self> {
        let bytes = db.page(number)?;
        let base = if number == 1 { 100 } else { 0 };
        let bad = |why| Error::new(ErrorKind::InvalidPage(why)).in_page(number);
        let kind = *bytes.get(base).ok_or_else(|| bad("the page is cut off"))?;
        if kind != INTERIOR_TABLE && kind != LEAF_TABLE {
            return Err(bad("not a table B-tree page"));
        }
        let cells = be16(&bytes, base + 3).ok_or_else(|| bad("the page header is cut off"))?;
        let header = if kind == LEAF_TABLE { 8 } else { 12 };
        if base + header + 2 * cells > db.usable() {
            return Err(bad("the cell pointers leave the page"));
        }
        let right =
            if kind == INTERIOR_TABLE { be32(&bytes, base + 8).ok_or_else(|| bad("cut off"))? } else { 0 };
        Ok(Self { number, bytes, base, kind, cells, right })
    }

    pub(crate) fn is_leaf(&self) -> bool {
        self.kind == LEAF_TABLE
    }

    pub(crate) fn cells(&self) -> usize {
        self.cells
    }

    fn bad(&self, why: &'static str) -> Error {
        Error::new(ErrorKind::InvalidPage(why)).in_page(self.number)
    }

    /// The offset of cell `i`, checked to lie in the content area.
    fn cell(&self, db: &Database, i: usize) -> Result<usize> {
        let header = if self.is_leaf() { 8 } else { 12 };
        let at = self.base + header + 2 * i;
        let ptr = be16(&self.bytes, at).ok_or_else(|| self.bad("a cell pointer is cut off"))?;
        if ptr < self.base + header + 2 * self.cells || ptr >= db.usable() {
            return Err(self.bad("a cell pointer points outside the cell content area"));
        }
        Ok(ptr)
    }

    /// Interior cell `i`: its left child and its key; `i == cells` is the right-most child.
    pub(crate) fn child(&self, db: &Database, i: usize) -> Result<(u32, Option<i64>)> {
        if i == self.cells {
            return Ok((self.right, None));
        }
        let at = self.cell(db, i)?;
        let child = be32(&self.bytes, at).ok_or_else(|| self.bad("an interior cell is cut off"))?;
        let (key, _) =
            varint::read(&self.bytes, at + 4).ok_or_else(|| self.bad("an interior key is cut off"))?;
        #[allow(clippy::cast_possible_wrap)] // rowids are stored as the two's-complement bits of an i64
        Ok((child, Some(key as i64)))
    }

    /// Leaf cell `i`: its rowid and the position of its payload.
    pub(crate) fn leaf(&self, db: &Database, i: usize) -> Result<LeafCell> {
        let at = self.cell(db, i)?;
        let (size, p) = varint::read(&self.bytes, at).ok_or_else(|| self.bad("a payload size is cut off"))?;
        let (rowid, p) = varint::read(&self.bytes, p).ok_or_else(|| self.bad("a rowid is cut off"))?;
        #[allow(clippy::cast_possible_wrap)]
        Ok(LeafCell { rowid: rowid as i64, size, at: p })
    }

    /// The whole payload of a leaf cell: a window on the page, or assembled from its overflow chain.
    pub(crate) fn payload(&self, db: &Database, cell: &LeafCell) -> Result<Bytes> {
        let u = db.usable();
        let x = u - 35;
        let total = usize::try_from(cell.size).map_err(|_| Error::new(ErrorKind::InvalidOverflow))?;
        let local = if total <= x {
            total
        } else {
            let m = ((u - 12) * 32 / 255) - 23;
            let k = m + (total - m) % (u - 4);
            if k <= x { k } else { m }
        };
        let end = cell
            .at
            .checked_add(local)
            .filter(|&e| e <= u)
            .ok_or_else(|| self.bad("a payload leaves the page"))?;
        if local == total {
            return self.bytes.slice(cell.at, end).ok_or_else(|| self.bad("a payload leaves the page"));
        }
        // The chain must have exactly the pages the rest of the payload needs, each within the file.
        let rest = total - local;
        let pages = rest.div_ceil(u - 4);
        if pages > db.page_count() as usize {
            return Err(Error::new(ErrorKind::InvalidOverflow).in_page(self.number));
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(self.bytes.get(cell.at..end).unwrap_or_default());
        let mut next = be32(&self.bytes, end).ok_or_else(|| self.bad("the overflow pointer is cut off"))?;
        for _ in 0..pages {
            if next < 2 || next > db.page_count() {
                return Err(Error::new(ErrorKind::InvalidOverflow).in_page(self.number));
            }
            let page = db.page(next)?;
            let take = (total - out.len()).min(u - 4);
            out.extend_from_slice(
                page.get(4..4 + take).ok_or_else(|| Error::new(ErrorKind::InvalidOverflow))?,
            );
            next = be32(&page, 0).ok_or_else(|| Error::new(ErrorKind::InvalidOverflow))?;
        }
        if next != 0 {
            return Err(Error::new(ErrorKind::InvalidOverflow).in_page(self.number));
        }
        Ok(Bytes::whole(out.into()))
    }
}

pub(crate) struct LeafCell {
    pub(crate) rowid: i64,
    size: u64,
    at: usize,
}

/// One level of a cursor's path: the page, the index of the cell taken, and the keys bounding it.
#[derive(Clone)]
struct Level {
    page: Page,
    index: usize,
    /// Rowids in this subtree are greater than `low` and at most `high`.
    low: Option<i64>,
    high: Option<i64>,
}

/// A position in a table B-tree: scans in rowid order and seeks by rowid, reusing its path.
pub(crate) struct Cursor<'d> {
    db: &'d Database,
    root: u32,
    path: Vec<Level>,
    started: bool,
    last: Option<i64>,
    /// Pages read by this cursor's scan; more than the file has means a loop.
    visited: u64,
}

impl<'d> Cursor<'d> {
    pub(crate) fn new(db: &'d Database, root: u32) -> Self {
        Self { db, root, path: Vec::new(), started: false, last: None, visited: 0 }
    }

    fn push(&mut self, number: u32, low: Option<i64>, high: Option<i64>) -> Result<()> {
        if self.path.len() >= MAX_DEPTH {
            return Err(Error::new(ErrorKind::TreeTooDeep).in_page(number));
        }
        self.visited += 1;
        if self.visited > u64::from(self.db.page_count()) * 2 + 2 {
            return Err(Error::new(ErrorKind::TreeTooDeep).in_page(number));
        }
        let page = Page::read(self.db, number)?;
        self.path.push(Level { page, index: 0, low, high });
        Ok(())
    }

    /// Descends to the leftmost leaf below the last level.
    fn descend_left(&mut self) -> Result<()> {
        loop {
            let Some(top) = self.path.last() else { return Ok(()) };
            if top.page.is_leaf() {
                return Ok(());
            }
            let (child, key) = top.page.child(self.db, top.index)?;
            let low = if top.index == 0 { top.low } else { top.page.child(self.db, top.index - 1)?.1 };
            let high = key.or(top.high);
            self.push(child, low, high)?;
        }
    }

    /// Moves to the next leaf position that holds a cell; `false` at the end.
    fn advance(&mut self) -> Result<bool> {
        if !self.started {
            self.started = true;
            self.push(self.root, None, None)?;
            self.descend_left()?;
        }
        loop {
            let Some(top) = self.path.last_mut() else { return Ok(false) };
            if top.page.is_leaf() {
                if top.index < top.page.cells() {
                    return Ok(true);
                }
                self.path.pop();
                continue;
            }
            // An interior page: move to its next child, or climb when all are done.
            if top.index < top.page.cells() {
                top.index += 1;
                self.descend_left()?;
            } else {
                self.path.pop();
            }
        }
    }

    /// The next leaf cell in rowid order; [`Cursor::page`] is the page it is on.
    pub(crate) fn next(&mut self) -> Result<Option<LeafCell>> {
        if !self.advance()? {
            return Ok(None);
        }
        let Some(top) = self.path.last_mut() else { return Ok(None) };
        let i = top.index;
        top.index += 1;
        let cell = top.page.leaf(self.db, i)?;
        if self.last.is_some_and(|l| cell.rowid <= l) {
            return Err(Error::new(ErrorKind::InvalidPage("rowids out of order")).in_page(top.page.number));
        }
        self.last = Some(cell.rowid);
        Ok(Some(cell))
    }

    /// The page of the cell [`Cursor::next`] returned last.
    pub(crate) fn page(&self) -> Option<&Page> {
        self.path.last().map(|l| &l.page)
    }

    /// Skips the cells left on the current leaf, returning how many; `None` at the end.
    pub(crate) fn skip_leaf(&mut self) -> Result<Option<usize>> {
        if !self.advance()? {
            return Ok(None);
        }
        let Some(top) = self.path.last_mut() else { return Ok(None) };
        let n = top.page.cells() - top.index;
        top.index = top.page.cells();
        Ok(Some(n))
    }

    /// The cell with `rowid`, if any. Seeks in increasing order reuse the path; any order is correct.
    pub(crate) fn seek(&mut self, rowid: i64) -> Result<Option<(Page, LeafCell)>> {
        // A seek reads at most one path; the visit bound is for scans.
        self.visited = 0;
        // Climb until the subtree can hold the key.
        while let Some(top) = self.path.last() {
            let inside = top.low.is_none_or(|l| rowid > l) && top.high.is_none_or(|h| rowid <= h);
            if inside {
                break;
            }
            self.path.pop();
        }
        if self.path.is_empty() {
            self.push(self.root, None, None)?;
        }
        loop {
            let Some(top) = self.path.last_mut() else { return Ok(None) };
            let page = top.page.clone();
            if page.is_leaf() {
                // Binary search over the leaf's rowids.
                let (mut lo, mut hi) = (0, page.cells());
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let cell = page.leaf(self.db, mid)?;
                    match cell.rowid.cmp(&rowid) {
                        core::cmp::Ordering::Equal => return Ok(Some((page, cell))),
                        core::cmp::Ordering::Less => lo = mid + 1,
                        core::cmp::Ordering::Greater => hi = mid,
                    }
                }
                return Ok(None);
            }
            // The first cell whose key is at least the rowid, else the right-most child.
            let (mut lo, mut hi) = (0, page.cells());
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let key = page.child(self.db, mid)?.1.unwrap_or(i64::MAX);
                if key < rowid { lo = mid + 1 } else { hi = mid }
            }
            top.index = lo;
            let (child, key) = page.child(self.db, lo)?;
            let low = if lo == 0 { top.low } else { page.child(self.db, lo - 1)?.1 };
            let high = key.or(top.high);
            self.push(child, low, high)?;
        }
    }
}
