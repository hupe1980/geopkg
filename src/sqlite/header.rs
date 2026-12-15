//! The 100-byte database header.
//!
//! SQLite "Database File Format" §1.3 "The Database Header": the header string at 0, the page size at 16
//! (§1.3.2, 1 meaning 65536), the file format write and read versions at 18 and 19 (§1.3.3, 2 is WAL), the
//! reserved bytes per page at 20 (§1.3.4, usable size at least 480), the change counter at 24 (§1.3.6), the
//! in-header database size at 28 (§1.3.7, valid only when non-zero and the change counter equals the
//! version-valid-for number at 92), the schema format at 44 (§1.3.10, 1 to 4), the text encoding at 56
//! (§1.3.13), the user version at 60 (§1.3.14) and the application id at 68 (§1.3.15).

use crate::error::{Error, ErrorKind, Result};

/// The facts of the database header geopkg uses, as of the snapshot it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Header {
    /// Bytes per page: a power of two from 512 to 65536.
    pub page_size: u32,
    /// Bytes per page reserved for extensions at the end of each page.
    pub reserved: u8,
    /// Whether the file is in WAL mode (format versions 2).
    pub wal: bool,
    /// The file change counter.
    pub change_counter: u32,
    /// The in-header database size, when valid (§1.3.7).
    pub page_count: Option<u32>,
    /// The schema format number, 1 to 4.
    pub schema_format: u32,
    /// The text encoding: 1 for UTF-8.
    pub encoding: u32,
    /// `PRAGMA user_version`; GeoPackage 1.4 writes 10400.
    pub user_version: u32,
    /// `PRAGMA application_id`; GeoPackage writes `GPKG` (0x47504B47).
    pub application_id: u32,
}

/// The header string every SQLite 3 file starts with (§1.3.1).
const MAGIC: &[u8; 16] = b"SQLite format 3\0";

fn u32_at(b: &[u8], at: usize) -> Result<u32> {
    b.get(at..at + 4)
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map(u32::from_be_bytes)
        .ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, at))
}

/// The page size from the first bytes of the main file, before any overlay (§1.3.2).
pub(crate) fn page_size(first: &[u8]) -> Result<u32> {
    if first.get(..16) != Some(MAGIC.as_slice()) {
        return Err(Error::at(ErrorKind::NotADatabase, 0));
    }
    let raw = first
        .get(16..18)
        .and_then(|b| <[u8; 2]>::try_from(b).ok())
        .map(|b| u32::from(u16::from_be_bytes(b)))
        .ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, 16))?;
    let size = if raw == 1 { 65536 } else { raw };
    if !(512..=65536).contains(&size) || !size.is_power_of_two() {
        return Err(Error::at(ErrorKind::UnsupportedPageSize(size), 16));
    }
    Ok(size)
}

impl Header {
    /// Decodes the header from page 1 as the snapshot sees it.
    pub(crate) fn parse(page1: &[u8]) -> Result<Self> {
        let page_size = page_size(page1)?;
        let byte = |at: usize| page1.get(at).copied().ok_or_else(|| Error::at(ErrorKind::UnexpectedEnd, at));
        let (write_version, read_version) = (byte(18)?, byte(19)?);
        // A write version above 2 still allows reading (§1.3.3).
        if !(1..=2).contains(&read_version) || write_version == 0 {
            return Err(Error::at(ErrorKind::UnsupportedFormat, 19));
        }
        let reserved = byte(20)?;
        if page_size - u32::from(reserved) < 480 {
            return Err(Error::at(ErrorKind::UnsupportedPageSize(page_size), 20));
        }
        let change_counter = u32_at(page1, 24)?;
        let in_header = u32_at(page1, 28)?;
        let valid_for = u32_at(page1, 92)?;
        let schema_format = u32_at(page1, 44)?;
        // A fresh database that has no schema yet stores 0.
        if schema_format > 4 {
            return Err(Error::at(ErrorKind::UnsupportedFormat, 44));
        }
        let encoding = u32_at(page1, 56)?;
        Ok(Self {
            page_size,
            reserved,
            wal: read_version == 2,
            change_counter,
            page_count: (in_header != 0 && change_counter == valid_for).then_some(in_header),
            schema_format,
            encoding,
            user_version: u32_at(page1, 60)?,
            application_id: u32_at(page1, 68)?,
        })
    }

    /// Bytes per page that hold content: the page size minus the reserved bytes (§1.3.4).
    pub fn usable_size(&self) -> u32 {
        self.page_size - u32::from(self.reserved)
    }

    /// Checks the encoding: geopkg reads UTF-8 (1); UTF-16 files (2, 3) are refused, not converted. An empty
    /// database stores 0.
    pub(crate) fn check_encoding(&self) -> Result<()> {
        match self.encoding {
            0 | 1 => Ok(()),
            n => Err(Error::at(ErrorKind::UnsupportedEncoding(n), 56)),
        }
    }
}
