//! Committing to a file: the lock, recovery of an interrupted writer, and the atomic commit.
//!
//! The lock (SQLite "File Locking And Concurrency In SQLite Version 3" §6, "How To Corrupt An SQLite Database
//! File" §2.2): SQLite takes POSIX advisory record locks; every connection holds at least a shared lock while it
//! reads, and in WAL mode while it is attached (walformat §2.3.1). geopkg takes a non-blocking write lock on the
//! whole database file, and on its `-shm` when there is one, so any SQLite connection makes it fail and its lock
//! keeps SQLite out until the edit ends. A POSIX lock is per process: closing any descriptor of the file drops
//! it, so geopkg also refuses a second edit of the same file within one process.
//!
//! Recovery (fileformat2 §3, §4; atomiccommit §4): a hot rollback journal is played back (its pages written to
//! the database, the file truncated to its initial size, synced, the journal deleted). A WAL's committed frames
//! are checkpointed into the database, which is synced; then the log and the `-shm` index are truncated, as a
//! quiescent database allows (walformat §2.3.2).
//!
//! A rollback-mode commit (atomiccommit §3.5–§3.11): the journal (header with page count 0, then every page the
//! edit changes that existed before, each with its checksum) is written and synced, its page count is written and
//! synced, the directory synced; then the pages are written to the database and synced, and deleting the journal
//! is the commit point. A WAL-mode commit (fileformat2 §4.1–§4.2): one frame per changed page, the last a commit
//! frame with the database size, salts and cumulative checksums, synced: the commit point; then the frames are
//! checkpointed and the log truncated.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::error::{Error, ErrorKind, Result};
use crate::sqlite::journal::{Journal, checksum as journal_checksum};
use crate::sqlite::source::Source;
use crate::sqlite::wal::{self, Wal};

/// The files of a database.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Target {
    Db,
    Journal,
    Wal,
    Shm,
    Dir,
}

/// The file operations a commit makes: a test can stop them at any step, as a crash would.
pub(crate) trait Io {
    fn write(&mut self, target: Target, offset: u64, data: &[u8]) -> io::Result<()>;
    fn sync(&mut self, target: Target) -> io::Result<()>;
    fn truncate(&mut self, target: Target, len: u64) -> io::Result<()>;
    fn remove(&mut self, target: Target) -> io::Result<()>;
    /// The file's first `max` bytes (all of a shorter file), or `None` when it does not exist.
    fn read(&mut self, target: Target, max: usize) -> io::Result<Option<Vec<u8>>>;
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut p = OsString::from(path.as_os_str());
    p.push(suffix);
    PathBuf::from(p)
}

/// The files on disk. The database and its `-shm` go through the locked descriptors only: opening and closing
/// another descriptor of a locked file would release the process's lock.
pub(crate) struct Disk<'l> {
    path: PathBuf,
    db: &'l File,
    shm: Option<&'l File>,
}

impl Disk<'_> {
    fn path(&self, target: Target) -> PathBuf {
        match target {
            Target::Db => self.path.clone(),
            Target::Journal => sidecar(&self.path, "-journal"),
            Target::Wal => sidecar(&self.path, "-wal"),
            Target::Shm => sidecar(&self.path, "-shm"),
            Target::Dir => match self.path.parent() {
                Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
                _ => PathBuf::from("."),
            },
        }
    }

    fn with<T>(&self, target: Target, f: impl FnOnce(&File) -> io::Result<T>) -> io::Result<T> {
        match (target, self.shm) {
            (Target::Db, _) => return f(self.db),
            (Target::Shm, Some(shm)) => return f(shm),
            // A `-shm` that did not exist when the lock was taken has nothing to truncate.
            (Target::Shm, None) => return Err(io::ErrorKind::NotFound.into()),
            _ => {}
        }
        let file = OpenOptions::new()
            .read(true)
            .write(target != Target::Dir)
            .create(target != Target::Dir)
            .truncate(false)
            .open(self.path(target))?;
        f(&file)
    }
}

impl Io for Disk<'_> {
    fn write(&mut self, target: Target, offset: u64, data: &[u8]) -> io::Result<()> {
        self.with(target, |f| write_at(f, offset, data))
    }

    fn sync(&mut self, target: Target) -> io::Result<()> {
        match self.with(target, sync) {
            // Some file systems cannot sync a directory; the entry is then as durable as they make it.
            Err(e)
                if target == Target::Dir
                    && matches!(
                        e.kind(),
                        io::ErrorKind::InvalidInput
                            | io::ErrorKind::Unsupported
                            | io::ErrorKind::PermissionDenied
                    ) =>
            {
                Ok(())
            }
            r => r,
        }
    }

    fn truncate(&mut self, target: Target, len: u64) -> io::Result<()> {
        if (target == Target::Shm && self.shm.is_none())
            || (target != Target::Db && !self.path(target).exists())
        {
            return Ok(());
        }
        self.with(target, |f| f.set_len(len))
    }

    fn remove(&mut self, target: Target) -> io::Result<()> {
        match std::fs::remove_file(self.path(target)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }

    fn read(&mut self, target: Target, max: usize) -> io::Result<Option<Vec<u8>>> {
        if target == Target::Db {
            let len = usize::try_from(self.db.metadata()?.len()).unwrap_or(usize::MAX).min(max);
            let mut buf = alloc::vec![0; len];
            read_at(self.db, 0, &mut buf)?;
            return Ok(Some(buf));
        }
        match std::fs::read(self.path(target)) {
            Ok(mut b) => {
                b.truncate(max);
                Ok(Some(b))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

#[cfg(unix)]
fn write_at(f: &File, offset: u64, data: &[u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, data, offset)
}

/// `fsync`, as SQLite syncs by default (`PRAGMA fullfsync` off; "How To Corrupt An SQLite Database File"
/// §3.1): on macOS it does not flush the drive's own cache, which the far slower `F_FULLFSYNC` would.
#[cfg(unix)]
fn sync(f: &File) -> io::Result<()> {
    rustix::fs::fsync(f).map_err(io::Error::from)
}

#[cfg(not(unix))]
fn sync(f: &File) -> io::Result<()> {
    f.sync_all()
}

#[cfg(unix)]
fn read_at(f: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, offset)
}

#[cfg(not(unix))]
fn read_at(_: &File, _: u64, _: &mut [u8]) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(unix))]
fn write_at(_: &File, _: u64, _: &[u8]) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Files this process has an edit open on, by device and inode.
static LOCKED: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// The exclusive lock of an edit; released when dropped.
pub(crate) struct Lock {
    path: PathBuf,
    file: File,
    shm: Option<File>,
    key: (u64, u64),
}

impl core::fmt::Debug for Lock {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Lock").field("path", &self.path).finish_non_exhaustive()
    }
}

impl Lock {
    /// Locks the database at `path`; [`ErrorKind::Busy`] when another connection has it.
    pub(crate) fn take(path: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let file = OpenOptions::new().read(true).write(true).open(path)?;
            let meta = file.metadata()?;
            let key = (meta.dev(), meta.ino());
            {
                let mut locked = LOCKED.lock().map_err(|_| Error::new(ErrorKind::Busy))?;
                if locked.contains(&key) {
                    return Err(Error::new(ErrorKind::Busy));
                }
                locked.push(key);
            }
            let release = |e: Error| {
                if let Ok(mut l) = LOCKED.lock() {
                    l.retain(|k| *k != key);
                }
                e
            };
            lock(&file).map_err(release)?;
            let shm = match OpenOptions::new().read(true).write(true).open(sidecar(path, "-shm")) {
                Ok(f) => {
                    lock(&f).map_err(release)?;
                    Some(f)
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(release(e.into())),
            };
            Ok(Self { path: path.to_path_buf(), file, shm, key })
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(Error::new(ErrorKind::Unsupported(
                "editing a file needs a Unix system; edit the bytes in memory",
            )))
        }
    }

    pub(crate) fn disk(&self) -> Disk<'_> {
        Disk { path: self.path.clone(), db: &self.file, shm: self.shm.as_ref() }
    }
}

#[cfg(unix)]
fn lock(file: &File) -> Result<()> {
    use rustix::fs::{FlockOperation, fcntl_lock};
    fcntl_lock(file, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
        if e == rustix::io::Errno::AGAIN || e == rustix::io::Errno::ACCESS {
            Error::new(ErrorKind::Busy)
        } else {
            Error::from(io::Error::from(e))
        }
    })
}

impl Drop for Lock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use rustix::fs::{FlockOperation, fcntl_lock};
            if let Some(shm) = &self.shm {
                let _ = fcntl_lock(shm, FlockOperation::Unlock);
            }
            let _ = fcntl_lock(&self.file, FlockOperation::Unlock);
        }
        if let Ok(mut l) = LOCKED.lock() {
            l.retain(|k| *k != self.key);
        }
    }
}

fn page_size(db: &[u8]) -> Option<u32> {
    crate::sqlite::header::page_size(db).ok()
}

/// Plays back a hot journal or checkpoints a WAL, leaving the database file alone in its committed state.
pub(crate) fn recover(io: &mut impl Io) -> Result<()> {
    let Some(head) = io.read(Target::Db, 100)? else {
        return Err(Error::new(ErrorKind::Io(io::ErrorKind::NotFound)));
    };
    let Some(ps) = page_size(&head) else { return Ok(()) };
    let size = u64::from(ps);
    let wal_mode = head.get(19) == Some(&2);
    if wal_mode {
        if let Some(bytes) = io.read(Target::Wal, usize::MAX)? {
            if let Some(log) = Wal::open(Source::memory(bytes.into()), ps) {
                for (n, page) in log.pages() {
                    io.write(Target::Db, u64::from(n - 1) * size, &page?)?;
                }
                io.truncate(Target::Db, u64::from(log.pages) * size)?;
                io.sync(Target::Db)?;
            }
            io.truncate(Target::Wal, 0)?;
            io.sync(Target::Wal)?;
        }
        io.truncate(Target::Shm, 0)?;
        return Ok(());
    }
    if let Some(bytes) = io.read(Target::Journal, usize::MAX)? {
        if let Some(journal) = Journal::open(&Source::memory(bytes.into()), ps) {
            for (&n, page) in &journal.pages {
                io.write(Target::Db, u64::from(n - 1) * size, page)?;
            }
            if journal.pages_before > 0 {
                io.truncate(Target::Db, u64::from(journal.pages_before) * size)?;
            }
            io.sync(Target::Db)?;
        }
        io.remove(Target::Journal)?;
        io.sync(Target::Dir)?;
    }
    Ok(())
}

/// A number no two commits are likely to share, for the journal nonce and WAL salts.
fn random() -> u32 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()),
    );
    #[allow(clippy::cast_possible_truncation)]
    let r = h.finish() as u32;
    r
}

/// What a commit writes: the changed pages, the originals of those that existed, and the new size.
pub(crate) struct Changes<'a> {
    pub(crate) page_size: u32,
    pub(crate) pages: BTreeMap<u32, &'a [u8]>,
    /// The original content of each changed page that existed before the edit.
    pub(crate) originals: BTreeMap<u32, Vec<u8>>,
    pub(crate) pages_before: u32,
    pub(crate) pages_after: u32,
    pub(crate) wal: bool,
}

/// Writes `changes` atomically: after a crash at any step the file holds the old or the new state.
///
/// A file only grows: freed pages go to the freelist (no auto-vacuum), so the journal holds every page the
/// commit overwrites.
pub(crate) fn commit(io: &mut impl Io, changes: &Changes<'_>) -> Result<()> {
    if changes.pages_after < changes.pages_before {
        return Err(Error::new(ErrorKind::Unsupported("a commit that shrinks the file")));
    }
    if changes.wal { commit_wal(io, changes) } else { commit_rollback(io, changes) }
}

const SECTOR: usize = 512;
const SECTOR_U32: u32 = 512;

fn commit_rollback(io: &mut impl Io, c: &Changes<'_>) -> Result<()> {
    let ps = c.page_size as usize;
    let nonce = random();
    let mut journal = Vec::with_capacity(SECTOR + c.originals.len() * (ps + 8));
    journal.extend_from_slice(&[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]);
    journal.extend_from_slice(&0u32.to_be_bytes());
    journal.extend_from_slice(&nonce.to_be_bytes());
    journal.extend_from_slice(&c.pages_before.to_be_bytes());
    journal.extend_from_slice(&SECTOR_U32.to_be_bytes());
    journal.extend_from_slice(&c.page_size.to_be_bytes());
    journal.resize(SECTOR, 0);
    for (&n, page) in &c.originals {
        journal.extend_from_slice(&n.to_be_bytes());
        journal.extend_from_slice(page);
        journal.extend_from_slice(&journal_checksum(nonce, page).to_be_bytes());
    }
    io.remove(Target::Journal)?;
    io.write(Target::Journal, 0, &journal)?;
    io.sync(Target::Journal)?;
    let count = u32::try_from(c.originals.len()).map_err(|_| Error::new(ErrorKind::Full))?;
    io.write(Target::Journal, 8, &count.to_be_bytes())?;
    io.sync(Target::Journal)?;
    io.sync(Target::Dir)?;
    for (&n, page) in &c.pages {
        io.write(Target::Db, u64::from(n - 1) * ps as u64, page)?;
    }
    io.sync(Target::Db)?;
    // The commit point.
    io.remove(Target::Journal)?;
    io.sync(Target::Dir)?;
    Ok(())
}

fn commit_wal(io: &mut impl Io, c: &Changes<'_>) -> Result<()> {
    let ps = c.page_size as usize;
    let mut log = Vec::with_capacity(32 + c.pages.len() * (ps + 24));
    log.extend_from_slice(&0x377f_0683u32.to_be_bytes());
    log.extend_from_slice(&3_007_000u32.to_be_bytes());
    log.extend_from_slice(&c.page_size.to_be_bytes());
    log.extend_from_slice(&0u32.to_be_bytes());
    let salts = [random(), random()];
    log.extend_from_slice(&salts[0].to_be_bytes());
    log.extend_from_slice(&salts[1].to_be_bytes());
    let mut sum = wal::checksum(true, (0, 0), log.get(..24).unwrap_or_default());
    log.extend_from_slice(&sum.0.to_be_bytes());
    log.extend_from_slice(&sum.1.to_be_bytes());
    let last = c.pages.keys().next_back().copied();
    for (&n, page) in &c.pages {
        let start = log.len();
        log.extend_from_slice(&n.to_be_bytes());
        log.extend_from_slice(&(if Some(n) == last { c.pages_after } else { 0 }).to_be_bytes());
        log.extend_from_slice(&salts[0].to_be_bytes());
        log.extend_from_slice(&salts[1].to_be_bytes());
        sum = wal::checksum(true, sum, log.get(start..start + 8).unwrap_or_default());
        sum = wal::checksum(true, sum, page);
        log.extend_from_slice(&sum.0.to_be_bytes());
        log.extend_from_slice(&sum.1.to_be_bytes());
        log.extend_from_slice(page);
    }
    io.truncate(Target::Shm, 0)?;
    io.write(Target::Wal, 0, &log)?;
    io.truncate(Target::Wal, log.len() as u64)?;
    // The commit point.
    io.sync(Target::Wal)?;
    io.sync(Target::Dir)?;
    for (&n, page) in &c.pages {
        io.write(Target::Db, u64::from(n - 1) * ps as u64, page)?;
    }
    io.sync(Target::Db)?;
    io.truncate(Target::Wal, 0)?;
    io.sync(Target::Wal)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    //! A crash at every step of a commit, and of the recovery after it, leaves the old or the new database.
    #![allow(clippy::cast_possible_truncation)]
    use super::*;
    use alloc::format;

    /// A file system in memory: data is durable once its file is synced, a name once the directory is.
    #[derive(Clone, Default)]
    struct Mem {
        /// The names as a program sees them, each to its file.
        names: BTreeMap<Target, usize>,
        /// The names on disk.
        durable_names: BTreeMap<Target, usize>,
        /// Each file: what a program sees, and what is on disk.
        files: Vec<(Vec<u8>, Vec<u8>)>,
        /// Operations left before the crash.
        left: Option<usize>,
    }

    #[derive(Clone, Copy, Debug)]
    enum Crash {
        /// Everything not synced is lost.
        Lose,
        /// Everything reached the disk, names included.
        Keep,
        /// The data reached the disk, the directory did not.
        KeepData,
    }

    impl Mem {
        fn with_db(db: &[u8]) -> Self {
            let mut m = Self::default();
            m.files.push((db.to_vec(), db.to_vec()));
            m.names.insert(Target::Db, 0);
            m.durable_names.insert(Target::Db, 0);
            m
        }

        fn step(&mut self) -> io::Result<()> {
            match &mut self.left {
                Some(0) => Err(io::ErrorKind::Interrupted.into()),
                Some(n) => {
                    *n -= 1;
                    Ok(())
                }
                None => Ok(()),
            }
        }

        fn file(&mut self, target: Target) -> &mut Vec<u8> {
            let n = if let Some(&n) = self.names.get(&target) {
                n
            } else {
                self.files.push((Vec::new(), Vec::new()));
                self.names.insert(target, self.files.len() - 1);
                self.files.len() - 1
            };
            &mut self.files[n].0
        }

        /// The files after a crash, with no operation limit.
        fn crash(&self, how: Crash) -> Self {
            let names = match how {
                Crash::Keep => self.names.clone(),
                Crash::Lose | Crash::KeepData => self.durable_names.clone(),
            };
            let files = self
                .files
                .iter()
                .map(|(now, disk)| {
                    let kept = if matches!(how, Crash::Lose) { disk } else { now };
                    (kept.clone(), kept.clone())
                })
                .collect();
            Self { durable_names: names.clone(), names, files, left: None }
        }

        /// Writes the files as `<name>.db` and its `-journal` or `-wal`, for SQLite to open (oracle/crash.py).
        fn save(&self, dir: &Path, name: &str) {
            std::fs::create_dir_all(dir).unwrap();
            for (target, suffix) in [(Target::Db, ""), (Target::Journal, "-journal"), (Target::Wal, "-wal")] {
                if let Some(&n) = self.names.get(&target) {
                    std::fs::write(dir.join(format!("{name}.db{suffix}")), &self.files[n].0).unwrap();
                }
            }
        }

        fn db(&self) -> Vec<u8> {
            self.files[self.names[&Target::Db]].0.clone()
        }
    }

    impl Io for Mem {
        fn write(&mut self, target: Target, offset: u64, data: &[u8]) -> io::Result<()> {
            self.step()?;
            let f = self.file(target);
            let at = offset as usize;
            if f.len() < at + data.len() {
                f.resize(at + data.len(), 0);
            }
            f[at..at + data.len()].copy_from_slice(data);
            Ok(())
        }

        fn sync(&mut self, target: Target) -> io::Result<()> {
            self.step()?;
            if target == Target::Dir {
                self.durable_names = self.names.clone();
            } else if let Some(&n) = self.names.get(&target) {
                self.files[n].1 = self.files[n].0.clone();
            }
            Ok(())
        }

        fn truncate(&mut self, target: Target, len: u64) -> io::Result<()> {
            self.step()?;
            if target == Target::Db || self.names.contains_key(&target) {
                self.file(target).resize(len as usize, 0);
            }
            Ok(())
        }

        fn remove(&mut self, target: Target) -> io::Result<()> {
            self.step()?;
            self.names.remove(&target);
            Ok(())
        }

        fn read(&mut self, target: Target, max: usize) -> io::Result<Option<Vec<u8>>> {
            Ok(self.names.get(&target).map(|&n| self.files[n].0.iter().take(max).copied().collect()))
        }
    }

    const PS: usize = 512;

    /// The fixture, in rollback or WAL mode, and the same file with page 1 and up to four other pages changed
    /// and up to three added, chosen by `seed`.
    fn images(wal: bool, seed: u64) -> (Vec<u8>, Vec<u8>) {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut next = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        let mut old = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/btree.db")).unwrap();
        assert_eq!(crate::sqlite::header::page_size(&old).unwrap() as usize, PS);
        let mode = if wal { 2 } else { 1 };
        old[18] = mode;
        old[19] = mode;
        let mut new = old.clone();
        new[24..28].copy_from_slice(&(u32::from_be_bytes(old[24..28].try_into().unwrap()) + 1).to_be_bytes());
        let pages = old.len() / PS;
        for _ in 0..next(5) {
            let n = 2 + next(pages - 1);
            let fill = next(256);
            for (i, b) in new[(n - 1) * PS..n * PS].iter_mut().enumerate() {
                *b = (i * n + fill) as u8;
            }
        }
        new.extend((0..next(4) * PS).map(|i| (i % 251) as u8));
        let pages = (new.len() / PS) as u32;
        new[28..32].copy_from_slice(&pages.to_be_bytes());
        (old, new)
    }

    fn changes<'a>(old: &[u8], new: &'a [u8], wal: bool) -> Changes<'a> {
        let pages: BTreeMap<u32, &[u8]> = new
            .chunks(PS)
            .enumerate()
            .filter(|(i, p)| old.get(i * PS..(i + 1) * PS) != Some(*p))
            .map(|(i, p)| (i as u32 + 1, p))
            .collect();
        let originals = pages
            .keys()
            .filter_map(|&n| old.get((n as usize - 1) * PS..n as usize * PS).map(|p| (n, p.to_vec())))
            .collect();
        Changes {
            page_size: PS as u32,
            pages,
            originals,
            pages_before: (old.len() / PS) as u32,
            pages_after: (new.len() / PS) as u32,
            wal,
        }
    }

    /// Runs the commit and stops it after every possible number of steps, crashes in each way, recovers (and
    /// crashes during recovery too); the database must hold the old or the new image, the new one once the
    /// commit point was passed.
    fn crash_everywhere(wal: bool, seed: u64) {
        let mode = if wal { "wal" } else { "rollback" };
        let (old, new) = images(wal, seed);
        let c = changes(&old, &new, wal);
        let mut full = Mem::with_db(&old);
        full.left = Some(usize::MAX);
        commit(&mut full, &c).unwrap();
        let steps = usize::MAX - full.left.unwrap();
        assert_eq!(full.db(), new);
        let mut seen_new = false;
        for limit in 0..=steps {
            let mut m = Mem::with_db(&old);
            m.left = Some(limit);
            let done = commit(&mut m, &c).is_ok();
            for how in [Crash::Lose, Crash::Keep, Crash::KeepData] {
                if let Some(dir) = std::env::var_os("GEOPKG_CRASH_DIR") {
                    m.crash(how).save(Path::new(&dir), &format!("{mode}-{seed}-{limit}-{how:?}"));
                }
                let mut after = m.crash(how);
                recover(&mut after).unwrap();
                let db = after.db();
                assert!(db == old || db == new, "limit {limit}, {how:?}: neither image");
                if done {
                    assert_eq!(db, new, "limit {limit}, {how:?}: a finished commit was lost");
                }
                seen_new |= db == new;
                // A second crash during recovery: recovering again ends in the same state.
                for again in 0..12 {
                    let mut twice = m.crash(how);
                    twice.left = Some(again);
                    let _ = recover(&mut twice);
                    for how2 in [Crash::Lose, Crash::Keep, Crash::KeepData] {
                        let mut third = twice.crash(how2);
                        recover(&mut third).unwrap();
                        assert_eq!(
                            third.db(),
                            db,
                            "limit {limit}, {how:?}, recovery stopped at {again}, {how2:?}"
                        );
                    }
                }
            }
        }
        assert!(seen_new);
        if let Some(dir) = std::env::var_os("GEOPKG_CRASH_DIR") {
            std::fs::write(Path::new(&dir).join(format!("{mode}-{seed}.old")), &old).unwrap();
            std::fs::write(Path::new(&dir).join(format!("{mode}-{seed}.new")), &new).unwrap();
        }
    }

    /// Commits per journal mode, each a different set of pages.
    const COMMITS: u64 = 50;

    #[test]
    fn a_rollback_commit_survives_a_crash_at_every_step() {
        for seed in 0..COMMITS {
            crash_everywhere(false, seed);
        }
    }

    #[test]
    fn a_wal_commit_survives_a_crash_at_every_step() {
        for seed in 0..COMMITS {
            crash_everywhere(true, seed);
        }
    }
}
