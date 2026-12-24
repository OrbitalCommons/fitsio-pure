//! A process-wide cache of where the HDUs of files on disk lie.
//!
//! Opening a file walks its headers to find its HDUs. Programs that reopen
//! the same file for every read, as mwalib does once per timestep and
//! channel, would walk the same headers again each time. So each walk is
//! kept, keyed by the file's identity, and later opens of the same file
//! reuse it. A file's identity is its device, inode, length and modification
//! time.
//!
//! A file rewritten within one tick of its filesystem's clock (a millisecond
//! on ext4, a second on some others) can keep its identity, so only files
//! last modified at least [`SETTLED`] ago are cached: any later change to one
//! shows in its modification time. A reused walk is still checked against
//! the file as it is used: each HDU's header must hash as it did when the
//! file was walked, and the file is walked again if one doesn't, or if
//! something needs all its HDUs. Files fitsio-pure writes, by saving them or
//! in place, are dropped from the cache.
//!
//! The cache holds the most recently opened 256 files. The
//! `FITSIO_PURE_HDU_INDEX_CACHE` environment variable, read once, sets
//! another count; `0` turns the cache off.

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use crate::hdu::HduSpan;

/// A file's HDUs, in order.
pub(crate) type Index = Arc<[HduSpan]>;

/// What identifies a file, whatever it holds, by any of its paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FileId {
    dev: u64,
    ino: u64,
}

/// What identifies a file's contents without reading them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileKey {
    pub(crate) id: FileId,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl FileKey {
    /// The key of the file `meta` describes, where the platform gives a
    /// file's device and inode.
    pub(crate) fn of(meta: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(FileKey {
                id: FileId {
                    dev: meta.dev(),
                    ino: meta.ino(),
                },
                len: meta.len(),
                mtime: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            None
        }
    }

    /// Whether the file was last modified at least [`SETTLED`] ago.
    fn settled(&self) -> bool {
        let (Ok(secs), Ok(nanos)) = (u64::try_from(self.mtime), u32::try_from(self.mtime_nsec))
        else {
            return false;
        };
        let modified = std::time::UNIX_EPOCH.checked_add(Duration::new(secs, nanos));
        modified.is_some_and(|modified| {
            SystemTime::now()
                .duration_since(modified)
                .is_ok_and(|age| age >= SETTLED)
        })
    }
}

/// How long ago a file must have been modified to be cached.
pub(crate) const SETTLED: Duration = Duration::from_secs(2);

const DEFAULT_FILES: usize = 256;

fn capacity() -> usize {
    static CAPACITY: OnceLock<usize> = OnceLock::new();
    *CAPACITY.get_or_init(|| {
        std::env::var("FITSIO_PURE_HDU_INDEX_CACHE")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_FILES)
    })
}

/// The cached files, least recently used first.
fn entries() -> std::sync::MutexGuard<'static, Vec<(FileKey, Index)>> {
    static ENTRIES: Mutex<Vec<(FileKey, Index)>> = Mutex::new(Vec::new());
    ENTRIES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The cached index of the file `key` identifies, if any.
pub(crate) fn get(key: FileKey) -> Option<Index> {
    if capacity() == 0 || !key.settled() {
        return None;
    }
    let mut entries = entries();
    let at = entries.iter().position(|(k, _)| *k == key)?;
    let entry = entries.remove(at);
    let index = entry.1.clone();
    entries.push(entry);
    Some(index)
}

/// Caches `index` for the file `key` identifies, if it was modified at least
/// [`SETTLED`] ago, dropping the least recently used file if the cache is
/// full. Any index cached before for `key` is dropped either way.
pub(crate) fn insert(key: FileKey, index: Index) {
    let capacity = capacity();
    if capacity == 0 {
        return;
    }
    let mut entries = entries();
    entries.retain(|(k, _)| *k != key);
    if !key.settled() {
        return;
    }
    if entries.len() >= capacity {
        entries.remove(0);
    }
    entries.push((key, index));
}

/// Drops the file at `path`, as it is now, from the cache.
pub(crate) fn forget(path: &Path) {
    if let Some(key) = std::fs::metadata(path).ok().as_ref().and_then(FileKey::of) {
        entries().retain(|(k, _)| *k != key);
    }
}

/// Drops the file `id` identifies from the cache, whatever its length and
/// modification time were when it was cached.
pub(crate) fn forget_file(id: FileId) {
    entries().retain(|(k, _)| k.id != id);
}
