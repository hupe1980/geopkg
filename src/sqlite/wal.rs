//! The write-ahead log as a read-only overlay showing its last committed state.
//!
//! SQLite "Database File Format" §4.1 "WAL File Format": a 32-byte header (magic 0x377f0682 or 0x377f0683,
//! format version 3007000, page size, checkpoint sequence, salt-1, salt-2, checksum-1, checksum-2 over the
//! first 24 bytes), then frames of a 24-byte header (page number, database size after commit or 0 for a
//! non-commit frame, salt-1, salt-2, cumulative checksum-1 and -2) and one page. §4.2 "Checksum Algorithm":
//! 32-bit words, big-endian when the magic's low bit is set, little-endian otherwise; for each pair
//! `s0 += x0 + s1; s1 += x1 + s0`, continued from the header through each frame's first 8 header bytes and
//! its page. A frame is valid when its salts equal the header's and its checksum matches. "WAL-mode File
//! Format" §3 "Recovery": the scan stops at the first invalid frame, and the last valid commit frame ends the
//! log. §4.4 "Reader Algorithm": a page's content is its last frame at or before that commit.
//!
//! The `-shm` index is neither read nor written; the log is scanned once at open. Every later read of a frame
//! checks its salts again, so a log reset by a checkpoint since open is reported as [`ErrorKind::Changed`]
//! instead of mixing two states.

use alloc::collections::BTreeMap;

use super::source::{Bytes, Source};
use crate::error::{Error, ErrorKind, Result};

#[derive(Clone)]
pub(crate) struct Wal {
    source: Source,
    page_size: usize,
    salts: [u8; 8],
    /// Page number → offset of the frame holding its committed content.
    frames: BTreeMap<u32, u64>,
    /// The database size in pages after the last commit.
    pub(crate) pages: u32,
}

fn be32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).and_then(|s| <[u8; 4]>::try_from(s).ok()).map_or(0, u32::from_be_bytes)
}

/// Continues a WAL checksum over `data`, whose length is a multiple of 8 (§4.2).
pub(crate) fn checksum(big: bool, mut s: (u32, u32), data: &[u8]) -> (u32, u32) {
    for pair in data.chunks_exact(8) {
        let word = |i: usize| {
            let b = pair.get(i..i + 4).and_then(|w| <[u8; 4]>::try_from(w).ok()).unwrap_or_default();
            if big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) }
        };
        s.0 = s.0.wrapping_add(word(0)).wrapping_add(s.1);
        s.1 = s.1.wrapping_add(word(4)).wrapping_add(s.0);
    }
    s
}

impl Wal {
    /// Scans the log; `None` when it is empty, its header is invalid, or it holds no complete commit.
    pub(crate) fn open(source: Source, page_size: u32) -> Option<Self> {
        let Ok(header) = source.read(0, 32) else { return None };
        let magic = be32(&header, 0);
        if magic & !1 != 0x377f_0682 || be32(&header, 4) != 3_007_000 || be32(&header, 8) != page_size {
            return None;
        }
        let big = magic & 1 == 1;
        let mut sum = checksum(big, (0, 0), header.get(..24).unwrap_or_default());
        if sum != (be32(&header, 24), be32(&header, 28)) {
            return None;
        }
        let mut salts = [0u8; 8];
        salts.copy_from_slice(header.get(16..24).unwrap_or(&[0; 8]));
        let ps = page_size as usize;
        let frame_len = 24 + u64::from(page_size);
        let mut wal = Self { source, page_size: ps, salts, frames: BTreeMap::new(), pages: 0 };
        let mut pending: BTreeMap<u32, u64> = BTreeMap::new();
        let mut committed = false;
        let mut offset = 32u64;
        while offset + frame_len <= wal.source.len() {
            let Ok(frame) = wal.source.read(offset, 24 + ps) else { break };
            if frame.get(8..16) != Some(salts.as_slice()) {
                break;
            }
            sum = checksum(big, sum, frame.get(..8).unwrap_or_default());
            sum = checksum(big, sum, frame.get(24..).unwrap_or_default());
            if sum != (be32(&frame, 16), be32(&frame, 20)) {
                break;
            }
            let page = be32(&frame, 0);
            if page == 0 {
                break;
            }
            pending.insert(page, offset);
            let size = be32(&frame, 4);
            if size != 0 {
                wal.frames.append(&mut pending);
                wal.pages = size;
                committed = true;
            }
            offset += frame_len;
        }
        committed.then_some(wal)
    }

    #[cfg(feature = "std")]
    /// Every page the log holds, with its committed content.
    pub(crate) fn pages(&self) -> impl Iterator<Item = (u32, Result<Bytes>)> + '_ {
        self.frames
            .keys()
            .map(|&n| (n, self.page(n).and_then(|p| p.ok_or_else(|| Error::new(ErrorKind::Changed)))))
    }

    /// The committed content of `page`, if the log holds it.
    pub(crate) fn page(&self, page: u32) -> Result<Option<Bytes>> {
        let Some(&offset) = self.frames.get(&page) else { return Ok(None) };
        let frame =
            self.source.read(offset, 24 + self.page_size).map_err(|_| Error::new(ErrorKind::Changed))?;
        if frame.get(8..16) != Some(self.salts.as_slice()) {
            return Err(Error::new(ErrorKind::Changed).in_page(page));
        }
        frame.slice(24, 24 + self.page_size).map(Some).ok_or_else(|| Error::new(ErrorKind::Changed))
    }
}
