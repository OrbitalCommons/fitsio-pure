//! A process-wide cache of where the HDUs of files on disk lie.
//!
//! Opening a file walks its headers to find its HDUs. Programs that reopen
//! the same file for every read, as mwalib does once per timestep and
//! channel, would walk the same headers again each time. So each walk is
//! kept, keyed by the file's identity, and later opens of the same file
//! reuse it. A file's identity is its device, inode, length and modification
//! time. A reused walk is checked against the file before use: the header of
//! the first HDU read must hash as it did when the file was walked, or the
//! file is walked again.
//!
//! The cache holds the most recently opened 256 files. The
//! `FITSIO_PURE_HDU_INDEX_CACHE` environment variable, read once, sets
//! another count; `0` turns the cache off.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::hdu::HduSpan;

/// A file's HDUs, in order.
pub(crate) type Index = Arc<[HduSpan]>;

/// What identifies a file's contents without reading them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileKey {
    dev: u64,
    ino: u64,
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
                dev: meta.dev(),
                ino: meta.ino(),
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
}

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
    if capacity() == 0 {
        return None;
    }
    let mut entries = entries();
    let at = entries.iter().position(|(k, _)| *k == key)?;
    let entry = entries.remove(at);
    let index = entry.1.clone();
    entries.push(entry);
    Some(index)
}

/// Caches `index` for the file `key` identifies, dropping the least recently
/// used file if the cache is full.
pub(crate) fn insert(key: FileKey, index: Index) {
    let capacity = capacity();
    if capacity == 0 {
        return;
    }
    let mut entries = entries();
    entries.retain(|(k, _)| *k != key);
    if entries.len() >= capacity {
        entries.remove(0);
    }
    entries.push((key, index));
}

/// Drops the file `key` identifies from the cache.
pub(crate) fn remove(key: FileKey) {
    entries().retain(|(k, _)| *k != key);
}
