//! Inverting a changeset.
//!
//! SQLite session documentation, "Invert A Changeset" (session.html): each DELETE becomes an INSERT, each
//! INSERT a DELETE, and an UPDATE exchanges its old and new values; the order of changes is kept. The
//! primary key stays in the old record of an inverted UPDATE, as SQLite and geodiff write it (research R4).

use alloc::vec::Vec;

use crate::error::{Error, ErrorKind, Result};

use super::write::put;
use super::{Changeset, Kind, Op};

impl Changeset<'_> {
    /// The changeset that undoes this one: applied after it, the database is as before.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Patchset`]: a patchset has no old values to restore.
    pub fn invert(&self) -> Result<Vec<u8>> {
        if self.kind() == Kind::Patchset {
            return Err(Error::new(ErrorKind::Patchset));
        }
        let mut out = Vec::with_capacity(self.as_bytes().len());
        for table in self.tables() {
            out.extend_from_slice(table.header_bytes());
            for change in table.changes() {
                let raw = change.raw();
                match change.op() {
                    Op::Insert | Op::Delete => {
                        out.push(if change.op() == Op::Insert { 0x09 } else { 0x12 });
                        out.extend_from_slice(raw.get(1..).unwrap_or_default());
                    }
                    Op::Update => {
                        out.extend_from_slice(raw.get(..2).unwrap_or_default());
                        let old = change.old();
                        let new = change.new();
                        for (c, (o, n)) in old.iter().zip(new.iter()).enumerate() {
                            put(&mut out, if table.is_pk(c) { o } else { n });
                        }
                        for (c, o) in old.iter().enumerate() {
                            put(&mut out, if table.is_pk(c) { None } else { o });
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}
