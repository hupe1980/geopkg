//! A hot rollback journal as a read-only overlay showing the state before the interrupted transaction.
//!
//! SQLite "Database File Format" §3 "The Rollback Journal": a header of the magic d9 d5 05 f9 20 a1 63 d7, the
//! page count of the segment (−1: to the end of the file), the checksum nonce, the initial database size in
//! pages, the sector size and the page size, padded to the sector size; then records of a page number, the
//! original page and a checksum (the nonce plus every 200th byte of the page from offset N−200 down to 0); a
//! further segment may follow at the next sector boundary. Rolling back writes every record's page back and
//! truncates the database to the initial size; a journal whose header is invalid (a committed PERSIST
//! journal is zeroed) holds nothing to roll back.
//!
//! geopkg never writes the rollback: it serves the original pages from the journal instead. The first record
//! of a page wins, since it holds the page as of the transaction's start. A page count of 0 is read like −1:
//! a record with a valid checksum holds the committed content of its page, so applying it is right whether or
//! not the writer had already changed that page.

use alloc::collections::BTreeMap;

use super::source::{Bytes, Source};

#[derive(Clone)]
pub(crate) struct Journal {
    pub(crate) pages: BTreeMap<u32, Bytes>,
    /// The database size in pages before the transaction.
    pub(crate) pages_before: u32,
}

const MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

fn be32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).and_then(|s| <[u8; 4]>::try_from(s).ok()).map_or(0, u32::from_be_bytes)
}

/// The record checksum (§3).
pub(crate) fn checksum(nonce: u32, page: &[u8]) -> u32 {
    let mut sum = nonce;
    let mut x = page.len().checked_sub(200);
    while let Some(i) = x {
        sum = sum.wrapping_add(u32::from(page.get(i).copied().unwrap_or(0)));
        x = i.checked_sub(200);
    }
    sum
}

impl Journal {
    /// Reads the journal; `None` when it holds nothing to roll back or does not match the database.
    pub(crate) fn open(source: &Source, page_size: u32) -> Option<Self> {
        let len = source.len();
        let ps = page_size as usize;
        let record = 8 + u64::from(page_size);
        let mut journal = Self { pages: BTreeMap::new(), pages_before: 0 };
        let mut offset = 0u64;
        let mut first = true;
        while let Ok(header) = source.read(offset, 28) {
            if header.get(..8) != Some(MAGIC.as_slice()) || be32(&header, 24) != page_size {
                break;
            }
            let count = be32(&header, 8);
            let nonce = be32(&header, 12);
            let sector = be32(&header, 20);
            if !(512..=65536).contains(&sector) || !sector.is_power_of_two() {
                break;
            }
            if first {
                journal.pages_before = be32(&header, 16);
                first = false;
            }
            let mut at = offset + u64::from(sector);
            let available = len.saturating_sub(at) / record;
            let n = if count == 0 || count == u32::MAX { available } else { u64::from(count).min(available) };
            let mut valid = true;
            for _ in 0..n {
                let Ok(rec) = source.read(at, 8 + ps) else {
                    valid = false;
                    break;
                };
                let page = be32(&rec, 0);
                let Some(data) = rec.slice(4, 4 + ps) else {
                    valid = false;
                    break;
                };
                if checksum(nonce, &data) != be32(&rec, 4 + ps) {
                    valid = false;
                    break;
                }
                if page != 0 && page <= journal.pages_before {
                    journal.pages.entry(page).or_insert(data);
                }
                at += record;
            }
            if !valid || count == 0 || count == u32::MAX {
                break;
            }
            // The next segment starts at the next sector boundary.
            let s = u64::from(sector);
            offset = at.div_ceil(s) * s;
        }
        (!first).then_some(journal)
    }

    /// The original content of `page`, if the journal holds it.
    pub(crate) fn page(&self, page: u32) -> Option<Bytes> {
        self.pages.get(&page).cloned()
    }
}
