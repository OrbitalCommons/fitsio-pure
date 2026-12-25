//! Reading and writing a FITS file on disk at offsets, with few, large
//! requests.

use std::collections::VecDeque;
use std::fs::File;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use super::hdu_index::{self, FileId};

/// A file on disk, read and written at offsets as cfitsio does.
///
/// Reads are positional (`pread` on Unix, `seek_read` on Windows), so
/// threads reading different parts of one file don't wait for each other.
/// A read of at least [`DiskFile::BLOCK`] bytes goes straight to the file.
/// A smaller one, such as a table cell or a group's parameters, is served
/// from the block it falls in, read whole and kept with the last few read, as
/// cfitsio's buffers keep them, so reading a table a cell at a time costs a
/// read per block rather than one per cell.
///
/// Writes go straight to the file. Where the platform identifies files, they
/// are counted for every `DiskFile` this process has for the same file, so
/// none serves a block it kept from before a write, and each can tell when
/// another changed the headers.
pub(crate) struct DiskFile {
    file: PositionalFile,
    len: usize,
    /// Recently read blocks, most recent first.
    blocks: Mutex<VecDeque<Block>>,
    id: Option<FileId>,
    changes: Arc<Changes>,
    /// `changes.headers` when this handle was opened, and its own changes
    /// since.
    headers_seen: AtomicU64,
    #[cfg(test)]
    pub(crate) moved: Moved,
}

/// A block of a file, as it was after so many writes.
#[derive(Clone)]
struct Block {
    number: usize,
    writes: u64,
    bytes: Arc<[u8]>,
}

/// Counts of this process's changes to a file in place.
#[derive(Default)]
struct Changes {
    writes: AtomicU64,
    headers: AtomicU64,
}

impl Changes {
    /// The counts every handle to file `id` shares, or new ones if the
    /// platform doesn't identify files.
    fn of(id: Option<FileId>) -> Arc<Changes> {
        static OPEN: Mutex<Vec<(FileId, Weak<Changes>)>> = Mutex::new(Vec::new());
        let Some(id) = id else {
            return Arc::default();
        };
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        open.retain(|(_, changes)| changes.strong_count() > 0);
        let shared = open.iter().find(|(other, _)| *other == id);
        if let Some(changes) = shared.and_then(|(_, changes)| changes.upgrade()) {
            return changes;
        }
        let changes = Arc::default();
        open.push((id, Arc::downgrade(&changes)));
        changes
    }
}

/// How many bytes a [`DiskFile`] has read and written.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Moved {
    pub(crate) read: AtomicU64,
    pub(crate) written: AtomicU64,
    /// How many more writes work before one, and only one, fails halfway.
    pub(crate) writes_before_failure: Option<usize>,
}

impl DiskFile {
    /// The size of the blocks small reads are served from.
    pub(crate) const BLOCK: usize = 64 * 1024;
    /// How many blocks are kept: 1 MiB of them.
    const KEPT: usize = 16;

    /// `file`, `len` bytes long, identified by `id` if the platform can.
    pub(crate) fn new(file: File, len: usize, id: Option<FileId>) -> DiskFile {
        let changes = Changes::of(id);
        DiskFile {
            file: PositionalFile::new(file),
            len,
            blocks: Mutex::default(),
            id,
            headers_seen: AtomicU64::new(changes.headers.load(Ordering::SeqCst)),
            changes,
            #[cfg(test)]
            moved: Moved::default(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Note that this handle has changed the headers, or tried to: other
    /// handles' parses of them, and any the process has cached, are stale.
    pub(crate) fn headers_changed(&self) {
        let before = self.changes.headers.fetch_add(1, Ordering::SeqCst);
        // If another handle changed them too, this one's parse is stale.
        let _ = self.headers_seen.compare_exchange(
            before,
            before + 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        if let Some(id) = self.id {
            hdu_index::forget_file(id);
        }
    }

    /// Whether another handle in this process has changed the headers in
    /// place since this one was opened.
    pub(crate) fn headers_changed_elsewhere(&self) -> bool {
        self.headers_seen.load(Ordering::SeqCst) != self.changes.headers.load(Ordering::SeqCst)
    }

    /// How many times this process has written to the file in place: what was
    /// read from it when this was another number may be out of date.
    pub(crate) fn writes(&self) -> u64 {
        self.changes.writes.load(Ordering::SeqCst)
    }

    /// Write `bytes` at `offset`, all inside the file.
    pub(crate) fn write_at(&mut self, offset: usize, bytes: &[u8]) -> crate::Result<()> {
        self.check_inside(offset, bytes.len())?;
        #[cfg(test)]
        if let Some(left) = self.moved.writes_before_failure.take() {
            if left == 0 {
                let half = &bytes[..bytes.len() / 2];
                self.file.write_all_at(offset as u64, half).unwrap();
                self.changes.writes.fetch_add(1, Ordering::SeqCst);
                return Err(crate::Error::Io(std::io::ErrorKind::Other.into()));
            }
            self.moved.writes_before_failure = Some(left - 1);
        }
        let written = self.file.write_all_at(offset as u64, bytes);
        self.changes.writes.fetch_add(1, Ordering::SeqCst);
        #[cfg(test)]
        self.moved
            .written
            .fetch_add(bytes.len() as u64, Ordering::SeqCst);
        written.map_err(crate::Error::Io)
    }

    /// Cut the file to `len` bytes, or extend it to them with zeros.
    pub(crate) fn set_len(&mut self, len: usize) -> crate::Result<()> {
        if len == self.len {
            return Ok(());
        }
        let set = self.file.with_file(|file| file.set_len(len as u64));
        self.changes.writes.fetch_add(1, Ordering::SeqCst);
        set.map_err(crate::Error::Io)?;
        self.len = len;
        Ok(())
    }

    /// Fsync the file.
    pub(crate) fn sync(&self) -> std::io::Result<()> {
        self.file.with_file(File::sync_all)
    }

    fn check_inside(&self, offset: usize, len: usize) -> crate::Result<()> {
        match offset.checked_add(len) {
            Some(end) if end <= self.len => Ok(()),
            _ => Err(crate::Error::UnexpectedEof),
        }
    }

    /// Fill `buf` with the file's bytes from `offset`, without using or
    /// keeping any blocks.
    pub(crate) fn read_direct_at(&self, offset: usize, buf: &mut [u8]) -> crate::Result<()> {
        self.check_inside(offset, buf.len())?;
        self.read_exact_at(offset, buf)
    }

    /// Fill `buf` with the file's bytes from `offset`.
    pub(crate) fn read_at(&self, offset: usize, buf: &mut [u8]) -> crate::Result<()> {
        self.check_inside(offset, buf.len())?;
        if buf.len() >= Self::BLOCK {
            return self.read_exact_at(offset, buf);
        }
        let mut done = 0;
        while done < buf.len() {
            let at = offset + done;
            let block = self.block(at / Self::BLOCK)?;
            let from = &block[at % Self::BLOCK..];
            let n = from.len().min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&from[..n]);
            done += n;
        }
        Ok(())
    }

    /// Fill `buf` with the file's bytes from `offset`, for a small read
    /// whose neighbours won't be read soon, such as one group's parameters
    /// out of groups longer than a block. It is served from a kept block if
    /// there is one, and otherwise read exactly, without reading or keeping
    /// the rest of its block.
    pub(crate) fn read_sparse_at(&self, offset: usize, buf: &mut [u8]) -> crate::Result<()> {
        let end = offset.checked_add(buf.len());
        let first_block = offset / Self::BLOCK;
        let all_kept = end.is_some_and(|end| {
            let blocks = self.lock();
            (first_block..end.div_ceil(Self::BLOCK))
                .all(|number| blocks.iter().any(|b| b.number == number))
        });
        if !all_kept && end.is_some_and(|end| end <= self.len) {
            return self.read_exact_at(offset, buf);
        }
        self.read_at(offset, buf)
    }

    /// Block `number`, from those kept or read from the file.
    fn block(&self, number: usize) -> crate::Result<Arc<[u8]>> {
        if let Some(block) = self.kept(number) {
            return Ok(block);
        }
        // Counted before reading, so a write during the read makes the block
        // stale.
        let writes = self.writes();
        // Read without holding the lock, so other threads' reads of kept
        // blocks don't wait for this one.
        let start = number * Self::BLOCK;
        let mut bytes = vec![0; Self::BLOCK.min(self.len - start)];
        self.read_exact_at(start, &mut bytes)?;
        let bytes: Arc<[u8]> = bytes.into();
        let mut blocks = self.lock();
        if !blocks.iter().any(|b| b.number == number) {
            blocks.push_front(Block {
                number,
                writes,
                bytes: bytes.clone(),
            });
            blocks.truncate(Self::KEPT);
        }
        Ok(bytes)
    }

    /// Block `number` if it is kept, made the most recent.
    fn kept(&self, number: usize) -> Option<Arc<[u8]>> {
        let mut blocks = self.lock();
        let i = blocks.iter().position(|b| b.number == number)?;
        let block = blocks.remove(i)?;
        blocks.push_front(block.clone());
        Some(block.bytes)
    }

    /// The numbers of the blocks kept, most recent first.
    #[cfg(test)]
    pub(crate) fn kept_blocks(&self) -> Vec<usize> {
        self.lock().iter().map(|b| b.number).collect()
    }

    /// The kept blocks, less any read before the file was last written to.
    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<Block>> {
        // The blocks are only ever whole, so a panic elsewhere can't leave
        // them inconsistent.
        let mut blocks = self.blocks.lock().unwrap_or_else(PoisonError::into_inner);
        let writes = self.writes();
        blocks.retain(|b| b.writes == writes);
        blocks
    }

    fn read_exact_at(&self, offset: usize, buf: &mut [u8]) -> crate::Result<()> {
        #[cfg(test)]
        self.moved
            .read
            .fetch_add(buf.len() as u64, Ordering::SeqCst);
        self.file
            .read_exact_at(offset as u64, buf)
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::UnexpectedEof => crate::Error::UnexpectedEof,
                _ => crate::Error::Io(e),
            })
    }
}

/// A file read and written at offsets without moving a shared position,
/// where the platform can; elsewhere, seeking first under a lock.
struct PositionalFile {
    #[cfg(any(unix, windows))]
    file: File,
    #[cfg(not(any(unix, windows)))]
    file: Mutex<File>,
}

impl PositionalFile {
    fn new(file: File) -> PositionalFile {
        PositionalFile {
            #[cfg(any(unix, windows))]
            file,
            #[cfg(not(any(unix, windows)))]
            file: Mutex::new(file),
        }
    }

    #[cfg(unix)]
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(&self.file, buf, offset)
    }

    #[cfg(windows)]
    fn read_exact_at(&self, mut offset: u64, mut buf: &mut [u8]) -> std::io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            match self.file.seek_read(buf, offset) {
                Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    buf = &mut buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(buf)
    }

    #[cfg(unix)]
    fn write_all_at(&self, offset: u64, bytes: &[u8]) -> std::io::Result<()> {
        std::os::unix::fs::FileExt::write_all_at(&self.file, bytes, offset)
    }

    #[cfg(windows)]
    fn write_all_at(&self, mut offset: u64, mut bytes: &[u8]) -> std::io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !bytes.is_empty() {
            match self.file.seek_write(bytes, offset) {
                Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    bytes = &bytes[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    fn write_all_at(&self, offset: u64, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(bytes)
    }

    fn with_file<T>(&self, with: impl FnOnce(&File) -> T) -> T {
        #[cfg(any(unix, windows))]
        return with(&self.file);
        #[cfg(not(any(unix, windows)))]
        with(&self.file.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_of(len: usize) -> (tempfile::NamedTempFile, Vec<u8>) {
        let bytes: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, &bytes).unwrap();
        (file, bytes)
    }

    #[test]
    fn reads_of_any_size_and_place_read_the_files_bytes() {
        let len = 5 * DiskFile::BLOCK + 123;
        let (tmp, bytes) = file_of(len);
        let disk = DiskFile::new(File::open(tmp.path()).unwrap(), len, None);
        let block = DiskFile::BLOCK;
        for (offset, n) in [
            (0, 1),
            (17, 300),
            (block - 5, 10),
            (block - 5, 2 * block + 10),
            (3 * block, block),
            (len - 1, 1),
            (len - 200, 200),
            (0, len),
            (len, 0),
        ] {
            let mut buf = vec![0; n];
            disk.read_at(offset, &mut buf).unwrap();
            assert_eq!(buf, bytes[offset..offset + n], "{offset} + {n}");
        }
        // Many small reads, through more blocks than are kept, and back.
        for offset in (0..len - 20)
            .step_by(997)
            .chain((0..len - 20).step_by(4999).rev())
        {
            let mut buf = [0; 20];
            disk.read_at(offset, &mut buf).unwrap();
            assert_eq!(buf, bytes[offset..offset + 20]);
        }
    }

    #[test]
    fn a_read_past_the_end_is_unexpected_eof() {
        let (tmp, _) = file_of(1000);
        let disk = DiskFile::new(File::open(tmp.path()).unwrap(), 1000, None);
        for (offset, n) in [(990, 11), (1001, 0), (0, 1001), (usize::MAX, 1)] {
            let mut buf = vec![0; n];
            assert!(matches!(
                disk.read_at(offset, &mut buf),
                Err(crate::Error::UnexpectedEof)
            ));
        }
    }

    #[test]
    fn sparse_reads_read_just_their_bytes_or_use_kept_blocks() {
        let len = 4 * DiskFile::BLOCK + 99;
        let (tmp, bytes) = file_of(len);
        let disk = DiskFile::new(File::open(tmp.path()).unwrap(), len, None);
        let kept = DiskFile::kept_blocks;
        let mut params = [0; 20];
        for offset in (0..len - 20).step_by(36_884) {
            disk.read_sparse_at(offset, &mut params).unwrap();
            assert_eq!(params, bytes[offset..offset + 20]);
        }
        assert!(kept(&disk).is_empty());
        // Once a block is kept, sparse reads in it come from it.
        let mut cell = [0; 8];
        disk.read_at(DiskFile::BLOCK + 10, &mut cell).unwrap();
        disk.read_sparse_at(DiskFile::BLOCK + 500, &mut params)
            .unwrap();
        assert_eq!(params, bytes[DiskFile::BLOCK + 500..][..20]);
        // Across a kept and an unkept block, and past the end.
        let at = 2 * DiskFile::BLOCK - 10;
        disk.read_sparse_at(at, &mut params).unwrap();
        assert_eq!(params, bytes[at..at + 20]);
        assert_eq!(kept(&disk), [1]);
        assert!(matches!(
            disk.read_sparse_at(len - 10, &mut params),
            Err(crate::Error::UnexpectedEof)
        ));
    }

    #[test]
    fn small_reads_keep_their_blocks() {
        let len = 3 * DiskFile::BLOCK;
        let (tmp, _) = file_of(len);
        let disk = DiskFile::new(File::open(tmp.path()).unwrap(), len, None);
        let mut cell = [0; 8];
        for offset in (0..len - 8).step_by(100) {
            disk.read_at(offset, &mut cell).unwrap();
        }
        assert_eq!(disk.kept_blocks(), [2, 1, 0]);
    }
}
