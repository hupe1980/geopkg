//! Keeping a layer's R-tree spatial index as the file's triggers would.
//!
//! SQLite's R-tree documentation (rtree.html §7.1) keeps an R-tree in three shadow tables: `<name>_node(nodeno,
//! data)` with the nodes (node 1 the root), `<name>_rowid(rowid, nodeno)` naming each entry's leaf, and
//! `<name>_parent(nodeno, parentnode)` naming each non-root node's parent. A node blob is a 2-byte big-endian
//! depth (on the root; 0 when the root is a leaf), a 2-byte cell count and 24-byte cells: an 8-byte id and the
//! box as big-endian 32-bit floats, minx, maxx, miny, maxy (OGC 12-128 Annex F.3 column order). Every node blob
//! has the root's length. Boxes are rounded outward to 32-bit floats (§3.4). `rtreecheck()` (§7.2) requires
//! ordered bounds, children within their parent's box, a `_rowid` row per leaf entry and a `_parent` row per
//! child node.
//!
//! Inserting chooses the child whose box grows least (then the smaller box), splits a full node by sorting its
//! cells on the axis where their centres spread most and halving, and widens the boxes on the way up; the root
//! keeps node number 1. Deleting removes a node left empty, with its `_parent` row and its cell in the parent,
//! and shrinks the boxes on the way up.
//!
//! A tree built at once is packed: entries sorted by the Hilbert index of their box centres, leaves filled to
//! capacity, each level above built the same way from the one below, the root numbered 1 (Kamel and Faloutsos,
//! "On Packing R-trees", 1993; "Hilbert R-tree", 1994).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, ErrorKind, Result};
use crate::geometry::Envelope;
use crate::sqlite::{Database, Table};
use crate::value::{OwnedValue, Value};

const CELL: usize = 24;
const MAX_DEPTH: u16 = 64;

fn fail(why: &'static str) -> Error {
    Error::new(ErrorKind::InvalidRTree(why))
}

/// A shadow table: a rowid table written without indexes or triggers.
#[derive(Clone, Debug)]
struct Shadow {
    table: Table,
}

impl Shadow {
    fn of(db: &Database, name: &str) -> Result<Self> {
        let table = db.table(name)?.clone();
        if let Some(why) = table.unreadable() {
            return Err(Error::new(ErrorKind::NotWritable(why)).in_table(name));
        }
        Ok(Self { table })
    }

    fn get(&self, db: &Database, rowid: i64, column: usize) -> Result<Option<OwnedValue>> {
        Ok(db.read_values(&self.table, rowid)?.and_then(|v| v.into_iter().nth(column)))
    }

    fn put(&self, db: &mut Database, rowid: i64, value: OwnedValue) -> Result<()> {
        let mut values = alloc::vec![OwnedValue::Null; self.table.columns().len().max(2)];
        if let Some(v) = values.get_mut(0) {
            *v = OwnedValue::Integer(rowid);
        }
        if let Some(v) = values.get_mut(1) {
            *v = value;
        }
        values.truncate(self.table.columns().len());
        db.put_row(self.table.root, &[], self.table.rowid_alias(), rowid, &values, None)
    }

    /// Puts `rows`, in ascending rowid order, into the table: built at once when it is empty.
    fn fill(&self, db: &mut Database, rows: &[(i64, i64)]) -> Result<()> {
        let alias = self.table.rowid_alias();
        if self.table.columns().len() == 2 {
            let format4 = db.header().schema_format >= 4;
            let mut cells = Vec::with_capacity(rows.len());
            for &(rowid, value) in rows {
                let first = if alias == Some(0) { Value::Null } else { Value::Integer(rowid) };
                let record = crate::sqlite::write::store::record([first, Value::Integer(value)], format4);
                cells.push((rowid, db.make_cell(Some(rowid), &record)?));
            }
            if db.bulk_load(self.table.root, &cells)? {
                return Ok(());
            }
        }
        for &(rowid, value) in rows {
            self.put(db, rowid, OwnedValue::Integer(value))?;
        }
        Ok(())
    }

    fn delete(&self, db: &mut Database, rowid: i64) -> Result<()> {
        db.remove_row(self.table.root, &[], self.table.rowid_alias(), rowid, &[])
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Cell {
    id: i64,
    /// minx, maxx, miny, maxy.
    b: [f32; 4],
}

#[derive(Clone, Debug)]
struct Node {
    depth: u16,
    cells: Vec<Cell>,
}

/// The next 32-bit float toward negative infinity.
fn next_down(f: f32) -> f32 {
    if f.is_nan() || f == f32::NEG_INFINITY {
        return f;
    }
    if f == 0.0 {
        return -f32::from_bits(1);
    }
    let bits = f.to_bits();
    f32::from_bits(if f > 0.0 { bits - 1 } else { bits + 1 })
}

/// The largest 32-bit float not above `x`, and the smallest not below.
#[allow(clippy::cast_possible_truncation)]
fn round_out(x: f64) -> (f32, f32) {
    let f = x as f32;
    let low = if f64::from(f) > x { next_down(f) } else { f };
    let high = if f64::from(f) < x { -next_down(-f) } else { f };
    (low, high)
}

fn union(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [a[0].min(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].max(b[3])]
}

fn area(b: [f32; 4]) -> f64 {
    (f64::from(b[1]) - f64::from(b[0])) * (f64::from(b[3]) - f64::from(b[2]))
}

fn bounds(cells: &[Cell]) -> [f32; 4] {
    cells.iter().map(|c| c.b).reduce(union).unwrap_or([0.0; 4])
}

/// A layer's R-tree and its shadow tables.
#[derive(Clone, Debug)]
pub(crate) struct RTree {
    name: String,
    node: Shadow,
    rowid: Shadow,
    parent: Shadow,
    /// The length of every node blob: the root's.
    size: usize,
}

impl RTree {
    pub(crate) fn open(db: &Database, name: &str) -> Result<Self> {
        let shadow = |suffix: &str| Shadow::of(db, &alloc::format!("{name}_{suffix}"));
        let node = shadow("node")?;
        let size = match node.get(db, 1, 1) {
            Ok(Some(OwnedValue::Blob(b))) if b.len() >= 4 + CELL => b.len(),
            Ok(_) => return Err(fail("the root node is missing or too short").in_table(name)),
            Err(e) => return Err(e.in_table(name)),
        };
        Ok(Self { name: String::from(name), node, rowid: shadow("rowid")?, parent: shadow("parent")?, size })
    }

    fn err(&self, e: Error) -> Error {
        e.in_table(&self.name)
    }

    fn load(&self, db: &Database, n: i64) -> Result<Node> {
        let Some(OwnedValue::Blob(data)) = self.node.get(db, n, 1)? else {
            return Err(fail("a node the tree points to does not exist"));
        };
        let be16 = |at: usize| data.get(at..at + 2).and_then(|b| b.try_into().ok()).map(u16::from_be_bytes);
        let depth = be16(0).ok_or_else(|| fail("a node is too short"))?;
        if depth > MAX_DEPTH {
            return Err(Error::new(ErrorKind::TreeTooDeep));
        }
        let count = usize::from(be16(2).ok_or_else(|| fail("a node is too short"))?);
        let body =
            data.get(4..4 + count * CELL).ok_or_else(|| fail("a node holds fewer cells than it counts"))?;
        let cells = body
            .chunks_exact(CELL)
            .map(|c| {
                let id = i64::from_be_bytes(c.get(..8).and_then(|b| b.try_into().ok()).unwrap_or_default());
                let f = |i: usize| {
                    f32::from_be_bytes(
                        c.get(8 + 4 * i..12 + 4 * i).and_then(|b| b.try_into().ok()).unwrap_or_default(),
                    )
                };
                Cell { id, b: [f(0), f(1), f(2), f(3)] }
            })
            .collect();
        Ok(Node { depth, cells })
    }

    fn store(&self, db: &mut Database, n: i64, node: &Node, size: usize) -> Result<()> {
        let mut data = alloc::vec![0u8; size];
        let depth = if n == 1 { node.depth } else { 0 };
        data.get_mut(..2).unwrap_or_default().copy_from_slice(&depth.to_be_bytes());
        #[allow(clippy::cast_possible_truncation)] // at most the node's capacity
        data.get_mut(2..4).unwrap_or_default().copy_from_slice(&(node.cells.len() as u16).to_be_bytes());
        for (i, c) in node.cells.iter().enumerate() {
            let at = 4 + i * CELL;
            let slot = data.get_mut(at..at + CELL).ok_or_else(|| fail("a node holds more cells than fit"))?;
            slot.get_mut(..8).unwrap_or_default().copy_from_slice(&c.id.to_be_bytes());
            for (k, v) in c.b.iter().enumerate() {
                slot.get_mut(8 + 4 * k..12 + 4 * k).unwrap_or_default().copy_from_slice(&v.to_be_bytes());
            }
        }
        self.node.put(db, n, OwnedValue::Blob(data))
    }

    /// A node, from the batch's cache or the node table.
    fn node(&self, db: &Database, nodes: &mut Nodes, n: i64) -> Result<Node> {
        if let Some(node) = nodes.cached.get(&n) {
            return Ok(node.clone());
        }
        let node = self.load(db, n)?;
        nodes.cached.insert(n, node.clone());
        Ok(node)
    }

    fn put_node(nodes: &mut Nodes, n: i64, node: Node) {
        nodes.cached.insert(n, node);
        nodes.dirty.insert(n);
        nodes.gone.remove(&n);
    }

    fn drop_node(nodes: &mut Nodes, n: i64) {
        nodes.cached.remove(&n);
        nodes.dirty.remove(&n);
        nodes.gone.insert(n);
    }

    /// A node number no node has: past every number the table and the batch hold.
    fn fresh(&self, db: &Database, nodes: &mut Nodes) -> Result<i64> {
        let n = if let Some(n) = nodes.next {
            n
        } else {
            let table = db.max_rowid(self.node.table.root)?.unwrap_or(1);
            table.max(nodes.cached.keys().next_back().copied().unwrap_or(1)) + 1
        };
        nodes.next = Some(n + 1);
        Ok(n)
    }

    /// Sets the index entries of `changes`, ascending fids each with its box or none: an entry with none is
    /// removed, one with a box replaces what the index held for the fid. The nodes are read once and each
    /// node changed is written once.
    pub(crate) fn apply(
        &self,
        db: &mut Database,
        changes: &[(i64, Envelope)],
        removed: &[i64],
    ) -> Result<()> {
        self.apply_inner(db, changes, removed).map_err(|e| self.err(e))
    }

    fn apply_inner(&self, db: &mut Database, changes: &[(i64, Envelope)], removed: &[i64]) -> Result<()> {
        let mut nodes = Nodes::default();
        // A fid above every fid the index holds needs no lookup to know it is not there.
        let known = db.max_rowid(self.rowid.table.root)?.unwrap_or(0);
        for &id in removed.iter().chain(changes.iter().map(|(id, _)| id)).filter(|&&id| id <= known) {
            self.delete_inner(db, &mut nodes, id)?;
        }
        for (id, env) in changes {
            self.insert_inner(db, &mut nodes, *id, env)?;
        }
        for n in nodes.gone {
            self.node.delete(db, n)?;
        }
        // The mappings, in key order: each row written once, however often the batch moved it.
        for (shadow, map) in [(&self.rowid, nodes.rowids), (&self.parent, nodes.parents)] {
            for (key, value) in map {
                match value {
                    Some(v) => shadow.put(db, key, OwnedValue::Integer(v))?,
                    None => shadow.delete(db, key)?,
                }
            }
        }
        for n in nodes.dirty {
            if let Some(node) = nodes.cached.get(&n) {
                self.store(db, n, node, self.size)?;
            }
        }
        Ok(())
    }

    fn insert_inner(&self, db: &mut Database, nodes: &mut Nodes, id: i64, env: &Envelope) -> Result<()> {
        let capacity = (self.size - 4) / CELL;
        let (min_x, _) = round_out(env.min_x);
        let (_, max_x) = round_out(env.max_x);
        let (min_y, _) = round_out(env.min_y);
        let (_, max_y) = round_out(env.max_y);
        let cell = Cell { id, b: [min_x, max_x, min_y, max_y] };
        // The path from the root to the leaf: node numbers and nodes.
        let root = self.node(db, nodes, 1)?;
        let mut path: Vec<(i64, Node)> = alloc::vec![(1, root)];
        loop {
            let Some((_, node)) = path.last() else { return Err(fail("an empty path")) };
            let below = u16::try_from(path.len() - 1).unwrap_or(u16::MAX);
            let level = root_depth(&path)
                .checked_sub(below)
                .ok_or_else(|| fail("a node is deeper than the root says"))?;
            if level == 0 {
                break;
            }
            let best = node
                .cells
                .iter()
                .min_by(|a, b| {
                    let grow = |c: &Cell| area(union(c.b, cell.b)) - area(c.b);
                    grow(a).total_cmp(&grow(b)).then(area(a.b).total_cmp(&area(b.b)))
                })
                .ok_or_else(|| fail("an interior node without cells"))?;
            let child = best.id;
            if path.iter().any(|(n, _)| *n == child) || path.len() > usize::from(MAX_DEPTH) {
                return Err(fail("a node is reached twice"));
            }
            let node = self.node(db, nodes, child)?;
            path.push((child, node));
        }
        if let Some((_, leaf)) = path.last_mut() {
            leaf.cells.push(cell);
        }
        let leaf_no = path.last().map_or(1, |p| p.0);
        nodes.rowids.insert(id, Some(leaf_no));
        // Split what overflows and widen the boxes, from the leaf up; a node whose content stays is not
        // written, and then nothing above it changes either.
        let leaf_level = path.len() - 1;
        let mut changed = true;
        while let Some((n, mut node)) = path.pop() {
            if !changed {
                break;
            }
            let leaf = path.len() == leaf_level;
            let before = path.last().and_then(|(_, p)| p.cells.iter().find(|c| c.id == n)).map(|c| c.b);
            let mut grew = false;
            if node.cells.len() > capacity {
                let (keep, moved) = split(node.cells);
                if n == 1 {
                    // The root stays node 1: both halves move into new nodes.
                    let (a, b) = (self.fresh(db, nodes)?, self.fresh(db, nodes)?);
                    let depth = node
                        .depth
                        .checked_add(1)
                        .filter(|&d| d <= MAX_DEPTH)
                        .ok_or_else(|| Error::new(ErrorKind::TreeTooDeep))?;
                    let root = Node {
                        depth,
                        cells: alloc::vec![
                            Cell { id: a, b: bounds(&keep) },
                            Cell { id: b, b: bounds(&moved) }
                        ],
                    };
                    for (child, cells) in [(a, keep), (b, moved)] {
                        Self::adopt(nodes, child, &cells, leaf);
                        nodes.parents.insert(child, Some(1));
                        Self::put_node(nodes, child, Node { depth: 0, cells });
                    }
                    Self::put_node(nodes, 1, root);
                    return Ok(());
                }
                let fresh = self.fresh(db, nodes)?;
                grew = true;
                Self::adopt(nodes, fresh, &moved, leaf);
                let (parent_no, parent) = path.last_mut().ok_or_else(|| fail("an empty path"))?;
                nodes.parents.insert(fresh, Some(*parent_no));
                parent.cells.push(Cell { id: fresh, b: bounds(&moved) });
                Self::put_node(nodes, fresh, Node { depth: 0, cells: moved });
                node.cells = keep;
            }
            let b = bounds(&node.cells);
            Self::put_node(nodes, n, node);
            if let Some((_, parent)) = path.last_mut() {
                if let Some(c) = parent.cells.iter_mut().find(|c| c.id == n) {
                    c.b = b;
                }
            }
            changed = grew || before != Some(b);
        }
        Ok(())
    }

    /// Points the entries (leaf) or child nodes of `cells` at node `n`.
    fn adopt(nodes: &mut Nodes, n: i64, cells: &[Cell], leaf: bool) {
        let map = if leaf { &mut nodes.rowids } else { &mut nodes.parents };
        for c in cells {
            map.insert(c.id, Some(n));
        }
    }

    /// The value a `_rowid` or `_parent` row maps `key` to: the batch's, else the table's.
    fn mapped(
        db: &Database,
        shadow: &Shadow,
        batch: &BTreeMap<i64, Option<i64>>,
        key: i64,
    ) -> Result<Option<i64>> {
        if let Some(&v) = batch.get(&key) {
            return Ok(v);
        }
        match shadow.get(db, key, 1)? {
            Some(OwnedValue::Integer(v)) => Ok(Some(v)),
            Some(_) => Err(fail("a shadow table maps to a value that is not an integer")),
            None => Ok(None),
        }
    }

    /// Removes entry `id`, if the index holds it.
    fn delete_inner(&self, db: &mut Database, nodes: &mut Nodes, id: i64) -> Result<()> {
        let Some(leaf) = Self::mapped(db, &self.rowid, &nodes.rowids, id)? else { return Ok(()) };
        let mut node = self.node(db, nodes, leaf)?;
        let before = node.cells.len();
        node.cells.retain(|c| c.id != id);
        if node.cells.len() == before {
            return Err(fail("an entry is missing from the leaf its _rowid row names"));
        }
        nodes.rowids.insert(id, None);
        let mut n = leaf;
        for _ in 0..=MAX_DEPTH {
            if n == 1 {
                if node.cells.is_empty() {
                    node.depth = 0;
                }
                Self::put_node(nodes, 1, node);
                return Ok(());
            }
            let Some(p) = Self::mapped(db, &self.parent, &nodes.parents, n)? else {
                return Err(fail("a node has no _parent row"));
            };
            let mut parent = self.node(db, nodes, p)?;
            if node.cells.is_empty() {
                Self::drop_node(nodes, n);
                nodes.parents.insert(n, None);
                parent.cells.retain(|c| c.id != n);
            } else {
                let b = bounds(&node.cells);
                Self::put_node(nodes, n, node);
                if let Some(c) = parent.cells.iter_mut().find(|c| c.id == n) {
                    c.b = b;
                }
            }
            n = p;
            node = parent;
        }
        Err(Error::new(ErrorKind::TreeTooDeep))
    }
}

/// The nodes one batch of changes reads and writes, kept in memory and written once at its end.
#[derive(Default)]
struct Nodes {
    cached: BTreeMap<i64, Node>,
    /// Changed nodes, written at the end.
    dirty: BTreeSet<i64>,
    /// Nodes left empty, deleted at the end.
    gone: BTreeSet<i64>,
    /// The next node number to hand out.
    next: Option<i64>,
    /// `_rowid` rows set (an entry's leaf) or removed (none), written at the end.
    rowids: BTreeMap<i64, Option<i64>>,
    /// `_parent` rows set (a node's parent) or removed (none), written at the end.
    parents: BTreeMap<i64, Option<i64>>,
}

impl RTree {
    /// Writes the tree of `entries` packed into an index that holds nothing yet.
    pub(crate) fn pack(&self, db: &mut Database, entries: &[(i64, Envelope)]) -> Result<()> {
        self.pack_inner(db, entries).map_err(|e| self.err(e))
    }

    fn pack_inner(&self, db: &mut Database, entries: &[(i64, Envelope)]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let capacity = (self.size - 4) / CELL;
        let mut cells: Vec<Cell> = entries
            .iter()
            .map(|(id, env)| Cell {
                id: *id,
                b: [
                    round_out(env.min_x).0,
                    round_out(env.max_x).1,
                    round_out(env.min_y).0,
                    round_out(env.max_y).1,
                ],
            })
            .collect();
        hilbert_sort(&mut cells);
        // Levels from the leaves up; above the leaves a cell's id is the index of its child on the level below.
        let mut levels: Vec<Vec<Vec<Cell>>> =
            alloc::vec![cells.chunks(capacity).map(<[Cell]>::to_vec).collect()];
        while let Some(below) = levels.last().filter(|l| l.len() > 1) {
            let parents: Vec<Cell> = below
                .iter()
                .enumerate()
                .map(|(i, child)| Cell { id: i64::try_from(i).unwrap_or(0), b: bounds(child) })
                .collect();
            let level = parents.chunks(capacity).map(<[Cell]>::to_vec).collect();
            levels.push(level);
            if levels.len() > usize::from(MAX_DEPTH) {
                return Err(Error::new(ErrorKind::TreeTooDeep));
            }
        }
        // Node numbers: the root 1, then each level below in order.
        let mut numbers: Vec<Vec<i64>> = levels.iter().map(|l| alloc::vec![0; l.len()]).collect();
        let mut next = 2i64;
        for (k, level) in numbers.iter_mut().enumerate().rev() {
            for slot in level.iter_mut() {
                *slot = if k + 1 == levels.len() { 1 } else { next };
                if k + 1 != levels.len() {
                    next += 1;
                }
            }
        }
        let depth = u16::try_from(levels.len() - 1).unwrap_or(MAX_DEPTH);
        let mut parents: Vec<(i64, i64)> = Vec::new();
        let mut leaves: Vec<(i64, i64)> = Vec::new();
        let mut nodes: Vec<(i64, Node)> = Vec::new();
        for (k, level) in levels.into_iter().enumerate() {
            for (i, mut group) in level.into_iter().enumerate() {
                let n = numbers.get(k).and_then(|l| l.get(i)).copied().unwrap_or(0);
                if k == 0 {
                    leaves.extend(group.iter().map(|c| (c.id, n)));
                } else {
                    for c in &mut group {
                        let child =
                            usize::try_from(c.id).ok().and_then(|j| numbers.get(k - 1)?.get(j)).copied();
                        c.id = child.unwrap_or(0);
                        parents.push((c.id, n));
                    }
                }
                nodes.push((n, Node { depth, cells: group }));
            }
        }
        nodes.sort_by_key(|(n, _)| *n);
        for (n, node) in &nodes {
            self.store(db, *n, node, self.size)?;
        }
        leaves.sort_unstable();
        self.rowid.fill(db, &leaves)?;
        parents.sort_unstable();
        self.parent.fill(db, &parents)
    }
}

/// Sorts cells by the Hilbert index (order 16) of their box centres within the boxes' extent.
fn hilbert_sort(cells: &mut [Cell]) {
    let all = bounds(cells);
    let span = |lo: f32, hi: f32| (f64::from(hi) - f64::from(lo)).max(f64::MIN_POSITIVE);
    let (w, h) = (span(all[0], all[1]), span(all[2], all[3]));
    let grid = |v: f64, lo: f32, extent: f64| {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // clamped to 0..=65535
        let g = (((v - f64::from(lo)) / extent) * 65_535.0).clamp(0.0, 65_535.0) as u32;
        g
    };
    let key = |c: &Cell| {
        let [min_x, max_x, min_y, max_y] = c.b;
        let x = f64::midpoint(f64::from(min_x), f64::from(max_x));
        let y = f64::midpoint(f64::from(min_y), f64::from(max_y));
        hilbert(grid(x, all[0], w), grid(y, all[2], h))
    };
    cells.sort_by_cached_key(|c| (key(c), c.id));
}

/// The distance of (`x`, `y`) along the Hilbert curve over a 65536 × 65536 grid.
fn hilbert(mut x: u32, mut y: u32) -> u64 {
    const N: u32 = 1 << 16;
    let mut d = 0u64;
    let mut s = N / 2;
    while s > 0 {
        let rx = u32::from(x & s != 0);
        let ry = u32::from(y & s != 0);
        d += u64::from(s) * u64::from(s) * u64::from((3 * rx) ^ ry);
        // Rotate the quadrant so the curve's sub-square is in standard orientation.
        if ry == 0 {
            if rx == 1 {
                x = N - 1 - x;
                y = N - 1 - y;
            }
            core::mem::swap(&mut x, &mut y);
        }
        s /= 2;
    }
    d
}

fn root_depth(path: &[(i64, Node)]) -> u16 {
    path.first().map_or(0, |(_, n)| n.depth)
}

/// Halves `cells` along the axis where their centres spread most.
fn split(mut cells: Vec<Cell>) -> (Vec<Cell>, Vec<Cell>) {
    // Axis 0 is x (minx, maxx), axis 1 is y (miny, maxy).
    let centre = |c: &Cell, axis: usize| {
        let [min_x, max_x, min_y, max_y] = c.b;
        if axis == 0 { f64::from(min_x) + f64::from(max_x) } else { f64::from(min_y) + f64::from(max_y) }
    };
    let spread = |axis: usize| {
        let (lo, hi) = cells.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), c| {
            (lo.min(centre(c, axis)), hi.max(centre(c, axis)))
        });
        hi - lo
    };
    let axis = usize::from(spread(1) > spread(0));
    cells.sort_by(|a, b| centre(a, axis).total_cmp(&centre(b, axis)));
    let moved = cells.split_off(cells.len() / 2);
    (cells, moved)
}

/// The envelope of a geometry blob for the spatial index: `None` for NULL or an empty geometry, which the
/// triggers leave out (OGC 12-128 Annex F.3: `NEW.geom NOT NULL AND NOT ST_IsEmpty(NEW.geom)`).
pub(crate) fn envelope(value: Option<&OwnedValue>) -> Result<Option<Envelope>> {
    match value.map(OwnedValue::as_value) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Blob(b)) => {
            let g = crate::geometry::Geometry::parse(b)?;
            if g.is_empty() {
                return Ok(None);
            }
            let b = g.bounds()?;
            // An empty point is written with NaN coordinates.
            Ok(b.filter(|e| ![e.min_x, e.max_x, e.min_y, e.max_y].iter().any(|v| v.is_nan())))
        }
        Some(_) => Err(Error::new(ErrorKind::InvalidGeometryMagic)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boxes_round_outward() {
        for x in [0.1, -0.1, 13.0, 52.123_456_789, 1e-40, -1e30, 0.0] {
            let (lo, hi) = round_out(x);
            assert!(f64::from(lo) <= x && f64::from(hi) >= x, "{x}");
            assert!(hi >= lo);
        }
        assert_eq!(round_out(0.5), (0.5, 0.5));
    }

    #[test]
    fn the_hilbert_curve_visits_neighbours_in_turn() {
        // Order 1 corners: (0,0) → (0,1) → (1,1) → (1,0) at the top level.
        let h = 1u32 << 15;
        let mut corners = [(0, 0), (0, h), (h, h), (h, 0)].map(|(x, y)| hilbert(x, y));
        let sorted = {
            let mut c = corners;
            c.sort_unstable();
            c
        };
        assert_eq!(corners, sorted);
        corners.sort_unstable();
        assert!(corners.windows(2).all(|w| w[0] < w[1]));
    }
}
