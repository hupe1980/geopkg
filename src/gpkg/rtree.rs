//! Search over a GeoPackage R-tree spatial index.
//!
//! OGC 12-128 Annex F.3 defines the index as the SQLite R-tree virtual table `rtree_<t>_<c>(id, minx, maxx,
//! miny, maxy)`. SQLite's R-tree documentation (rtree.html §7.1) keeps its nodes in the shadow table
//! `<name>_node(nodeno INTEGER PRIMARY KEY, data BLOB)`; node 1 is the root. A node blob starts with a 2-byte
//! big-endian tree depth (meaningful on the root, 0 when the root is a leaf) and a 2-byte cell count, followed by
//! the cells: an 8-byte big-endian id (a feature id in a leaf, a child node number above) and the box as
//! big-endian 32-bit floats in column order, minx, maxx, miny, maxy. The floats are rounded outward (rtree.html
//! §3.4), so a box test here can only over-select; the caller confirms each candidate against its own envelope.

use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use crate::error::{Error, ErrorKind, Result};
use crate::geometry::Envelope;
use crate::sqlite::{Database, Table};
use crate::value::Value;

/// Cells: an 8-byte id and four 4-byte floats.
const CELL: usize = 24;
/// The deepest tree read; SQLite's own limit for an R-tree is 40.
const MAX_DEPTH: u16 = 64;

fn fail(why: &'static str) -> Error {
    Error::new(ErrorKind::InvalidRTree(why))
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

/// The ids of every leaf entry whose box meets `bbox`, sorted and without repeats.
pub(super) fn search(db: &Database, nodes: &Table, bbox: &Envelope) -> Result<Vec<i64>> {
    let mut ids = Vec::new();
    walk(db, nodes, |id, [min_x, max_x, min_y, max_y], leaf| {
        // A NaN box cannot be compared; keep it, the exact check decides.
        let meets = !(min_x > bbox.max_x || max_x < bbox.min_x || min_y > bbox.max_y || max_y < bbox.min_y);
        if meets && leaf {
            ids.push(id);
        }
        meets
    })?;
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

/// Every leaf entry: its id and box (minx, maxx, miny, maxy), in tree order.
pub(super) fn entries(db: &Database, nodes: &Table) -> Result<Vec<(i64, [f64; 4])>> {
    let mut out = Vec::new();
    walk(db, nodes, |id, b, leaf| {
        if leaf {
            out.push((id, b));
        }
        true
    })?;
    Ok(out)
}

/// Visits the cells of the tree from the root: `visit(id, box, leaf)` says whether to descend into a child.
///
/// Each node is read at most once, so a cycle in a damaged tree ends the walk instead of looping.
fn walk(db: &Database, nodes: &Table, mut visit: impl FnMut(i64, [f64; 4], bool) -> bool) -> Result<()> {
    let mut lookup = db.lookup(nodes)?;
    let mut seen = BTreeSet::new();
    // (node, level): level 0 is a leaf.
    let mut stack: Vec<(i64, u16)> = Vec::new();
    let mut root_depth = None;
    stack.push((1, 0));
    while let Some((node, level)) = stack.pop() {
        if !seen.insert(node) {
            return Err(fail("a node is reached twice"));
        }
        let Some(row) = lookup.get(node)? else {
            return Err(fail("a node the tree points to does not exist"));
        };
        let Value::Blob(data) = row.get(1)? else { return Err(fail("a node is not a blob")) };
        let level = match root_depth {
            None => {
                let depth = be16(data, 0).ok_or_else(|| fail("the root node is too short"))?;
                if depth > MAX_DEPTH {
                    return Err(Error::new(ErrorKind::TreeTooDeep));
                }
                root_depth = Some(depth);
                depth
            }
            Some(_) => level,
        };
        let count = usize::from(be16(data, 2).ok_or_else(|| fail("a node is too short"))?);
        let cells =
            data.get(4..4 + count * CELL).ok_or_else(|| fail("a node holds fewer cells than it counts"))?;
        for cell in cells.chunks_exact(CELL) {
            let id = i64::from_be_bytes(
                cell.get(..8).and_then(|b| b.try_into().ok()).ok_or_else(|| fail("cell"))?,
            );
            let f = |i: usize| -> f64 {
                let at = 8 + 4 * i;
                cell.get(at..at + 4)
                    .and_then(|b| b.try_into().ok())
                    .map_or(f64::NAN, |b| f64::from(f32::from_be_bytes(b)))
            };
            if visit(id, [f(0), f(1), f(2), f(3)], level == 0) && level > 0 {
                stack.push((id, level - 1));
            }
        }
    }
    Ok(())
}
