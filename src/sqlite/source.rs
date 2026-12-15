//! Where pages come from: bytes in memory, shared without copying, or a file read with positional reads.
//!
//! A file is opened for reading only; nothing is ever written, created or locked, not even the `-shm` file
//! SQLite keeps beside a WAL database.

use alloc::sync::Arc;
use core::ops::Deref;

use crate::error::{Error, ErrorKind, Result};

/// A run of bytes that shares its buffer: a page in memory is a window on the whole file, no copy.
#[derive(Clone)]
pub(crate) struct Bytes {
    buf: Arc<[u8]>,
    start: usize,
    end: usize,
}

impl Bytes {
    pub(crate) fn whole(buf: Arc<[u8]>) -> Self {
        let end = buf.len();
        Self { buf, start: 0, end }
    }

    /// The bytes to change in place, when this holds all of them and nothing else shares them.
    pub(crate) fn whole_mut(&mut self) -> Option<&mut [u8]> {
        let whole = self.start == 0 && self.end == self.buf.len();
        whole.then(|| Arc::get_mut(&mut self.buf)).flatten()
    }

    /// A window on these bytes, or `None` when the range leaves them.
    pub(crate) fn slice(&self, start: usize, end: usize) -> Option<Self> {
        let s = self.start.checked_add(start)?;
        let e = self.start.checked_add(end)?;
        (start <= end && e <= self.end).then(|| Self { buf: Arc::clone(&self.buf), start: s, end: e })
    }
}

impl Deref for Bytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.buf.get(self.start..self.end).unwrap_or_default()
    }
}

impl core::fmt::Debug for Bytes {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Bytes({} bytes)", self.end - self.start)
    }
}

/// The bytes of one file of a database: the main file, its WAL or its rollback journal.
#[derive(Clone)]
pub(crate) enum Source {
    Memory(Bytes),
    #[cfg(feature = "std")]
    File(Arc<file::File>),
}

impl Source {
    pub(crate) fn memory(buf: Arc<[u8]>) -> Self {
        Self::Memory(Bytes::whole(buf))
    }

    pub(crate) fn len(&self) -> u64 {
        match self {
            Self::Memory(b) => b.len() as u64,
            #[cfg(feature = "std")]
            Self::File(f) => f.len,
        }
    }

    /// `len` bytes at `offset`; reading past the end is an error.
    pub(crate) fn read(&self, offset: u64, len: usize) -> Result<Bytes> {
        let end = offset.checked_add(len as u64).filter(|&e| e <= self.len());
        let Some(end) = end else {
            return Err(Error::new(ErrorKind::UnexpectedEnd));
        };
        match self {
            Self::Memory(b) => {
                let (s, e) = (usize::try_from(offset), usize::try_from(end));
                match (s, e) {
                    (Ok(s), Ok(e)) => b.slice(s, e).ok_or_else(|| Error::new(ErrorKind::UnexpectedEnd)),
                    _ => Err(Error::new(ErrorKind::UnexpectedEnd)),
                }
            }
            #[cfg(feature = "std")]
            Self::File(f) => Ok(f.read(offset, len)?),
        }
    }
}

#[cfg(feature = "std")]
pub(crate) mod file {
    //! A file opened read-only, read at offsets, with the pages read last kept: a B-tree's upper pages, read
    //! again for every lookup, are then read from the file once.

    use alloc::sync::Arc;
    use alloc::vec::Vec;
    use std::io;
    use std::path::Path;
    use std::sync::Mutex;

    use super::Bytes;

    /// Reads kept, each in the slot its position picks.
    const SLOTS: usize = 256;

    pub(crate) struct File {
        inner: Inner,
        pub(crate) len: u64,
        /// Empty when reads are not kept.
        cache: Mutex<Vec<Option<(u64, Bytes)>>>,
    }

    #[cfg(any(unix, windows))]
    type Inner = std::fs::File;
    #[cfg(not(any(unix, windows)))]
    type Inner = std::sync::Mutex<std::fs::File>;

    impl File {
        /// Opens `path` for reading, keeping what is read when `cached`; `Ok(None)` when it does not exist.
        pub(crate) fn open(path: &Path, cached: bool) -> io::Result<Option<Self>> {
            let f = match std::fs::OpenOptions::new().read(true).open(path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            };
            let len = f.metadata()?.len();
            #[cfg(not(any(unix, windows)))]
            let f = std::sync::Mutex::new(f);
            Ok(Some(Self {
                inner: f,
                len,
                cache: Mutex::new(if cached { alloc::vec![None; SLOTS] } else { Vec::new() }),
            }))
        }

        /// `len` bytes at `offset`, kept for the next read of the same bytes.
        pub(crate) fn read(&self, offset: u64, len: usize) -> io::Result<Bytes> {
            #[allow(clippy::cast_possible_truncation)] // the remainder is below SLOTS
            let slot = (offset / len.max(1) as u64 % SLOTS as u64) as usize;
            if let Ok(cache) = self.cache.lock() {
                if let Some(Some((at, b))) = cache.get(slot) {
                    if *at == offset && b.len() == len {
                        return Ok(b.clone());
                    }
                }
            }
            // Read straight into the shared buffer: `Arc::from(Vec)` would copy the page once more.
            let mut buf: Arc<[u8]> = core::iter::repeat_n(0u8, len).collect();
            let dst = Arc::get_mut(&mut buf).ok_or(io::ErrorKind::OutOfMemory)?;
            self.read_at(offset, dst)?;
            let bytes = Bytes::whole(buf);
            if let Ok(mut cache) = self.cache.lock() {
                if let Some(s) = cache.get_mut(slot) {
                    *s = Some((offset, bytes.clone()));
                }
            }
            Ok(bytes)
        }

        pub(crate) fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            #[cfg(unix)]
            {
                std::os::unix::fs::FileExt::read_exact_at(&self.inner, buf, offset)
            }
            #[cfg(windows)]
            {
                let mut done = 0;
                while done < buf.len() {
                    let rest = buf.get_mut(done..).unwrap_or_default();
                    let n =
                        std::os::windows::fs::FileExt::seek_read(&self.inner, rest, offset + done as u64)?;
                    if n == 0 {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    done += n;
                }
                Ok(())
            }
            #[cfg(not(any(unix, windows)))]
            {
                use std::io::{Read, Seek, SeekFrom};
                let mut f = self.inner.lock().map_err(|_| io::Error::other("poisoned"))?;
                f.seek(SeekFrom::Start(offset))?;
                f.read_exact(buf)
            }
        }
    }
}
