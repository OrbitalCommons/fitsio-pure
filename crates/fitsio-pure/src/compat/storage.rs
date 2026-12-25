//! Where an open file's bytes are, and every way they change.
//!
//! A file is held in memory whole, or stays on disk and is read as needed. A
//! file edited in place is written where it is, through the same few
//! operations that change one held in memory, so the write functions of the
//! other modules don't know which they are writing to.

use std::borrow::Cow;
use std::fs::{File, Metadata};
use std::ops::Range;
use std::sync::OnceLock;

use super::disk::DiskFile;
use super::errors::{Error, Result};
use super::hdu_index::{FileKey, Index};
use super::sys;
use crate::BLOCK_SIZE;

/// The most bytes of a file held at once to change or move them, and so the
/// most a write function should pass to [`Storage::edit_bytes`] in one call.
pub(crate) const CHUNK: usize = 1 << 20;

/// Where an open file's bytes are.
pub(crate) enum Storage {
    /// The whole file, in memory.
    Memory(Vec<u8>),
    /// A file on disk, read as needed.
    Disk {
        file: DiskFile,
        /// The whole file, once [`FitsFile::data`](super::FitsFile::data)
        /// has been asked for it, until this handle next writes to it.
        loaded: OnceLock<Loaded>,
        /// Where a read-only file's HDUs lie; `None` for a file edited in
        /// place, whose headers are kept parsed instead.
        index: Option<Box<DiskIndex>>,
    },
}

/// All of a file on disk, as it was after so many writes.
pub(crate) struct Loaded {
    pub(crate) bytes: Vec<u8>,
    writes: u64,
}

impl Loaded {
    pub(crate) fn read(file: &DiskFile) -> Result<Loaded> {
        // Counted before reading, so a write during the read makes the copy
        // stale.
        let writes = file.writes();
        let mut bytes = vec![0; file.len()];
        file.read_direct_at(0, &mut bytes)?;
        Ok(Loaded { bytes, writes })
    }

    /// Whether no handle in this process has written to `file` since.
    pub(crate) fn is_current(&self, file: &DiskFile) -> bool {
        self.writes == file.writes()
    }
}

/// Where the HDUs of a file opened read-only lie.
pub(crate) struct DiskIndex {
    /// Found by walking the headers since the file was opened.
    pub(crate) headers: OnceLock<DiskHeaders>,
    /// The file's identity, for the process-wide
    /// [`hdu_index`](super::hdu_index) cache.
    pub(crate) key: Option<FileKey>,
    /// Where the HDUs lay when the file was last walked, from that cache,
    /// used until the file is walked again. Each HDU's header is checked
    /// against the file when the HDU is first used.
    pub(crate) cached: Option<DiskHeaders>,
}

/// The HDUs of a file on disk: where each lies, from a skim of the headers
/// when the file was opened, and each header's cards, parsed when its HDU
/// is first used.
pub(crate) struct DiskHeaders {
    pub(crate) spans: Index,
    pub(crate) hdus: Box<[OnceLock<crate::hdu::Hdu>]>,
}

impl DiskHeaders {
    pub(crate) fn new(spans: Index) -> Self {
        let hdus = spans.iter().map(|_| OnceLock::new()).collect();
        DiskHeaders { spans, hdus }
    }
}

/// What a change made through [`Storage::edit_bytes`] does with the old bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Old {
    /// It keeps some of them.
    Kept,
    /// It replaces all of them, unless it fails, so they needn't be read
    /// from disk first.
    Replaced,
}

impl Storage {
    /// `file`, which `meta` describes, to be edited in place.
    pub(crate) fn in_place(file: File, meta: &Metadata) -> Storage {
        let id = FileKey::of(meta).map(|key| key.id);
        Storage::Disk {
            file: DiskFile::new(file, meta.len() as usize, id),
            loaded: OnceLock::new(),
            index: None,
        }
    }

    /// The length of the file in bytes.
    pub(crate) fn len(&self) -> usize {
        match self {
            Storage::Memory(data) => data.len(),
            Storage::Disk { file, .. } => file.len(),
        }
    }

    /// Whether the file is edited in place.
    pub(crate) fn is_in_place(&self) -> bool {
        matches!(self, Storage::Disk { index: None, .. })
    }

    /// The whole file, if it is in memory and as it is on disk.
    pub(crate) fn in_memory(&self) -> Option<&[u8]> {
        match self {
            Storage::Memory(data) => Some(data),
            Storage::Disk { file, loaded, .. } => loaded
                .get()
                .filter(|loaded| loaded.is_current(file))
                .map(|loaded| loaded.bytes.as_slice()),
        }
    }

    /// Fail unless the file has the `len` bytes from `offset`, with the
    /// status of cfitsio's read of them: `END_OF_FILE` or `READ_ERROR`.
    ///
    /// It reads fewer than 8640 bytes a 2880-byte record at a time. If the
    /// first record isn't there at all that is `END_OF_FILE`, and if it is
    /// there in part `READ_ERROR`; if it is whole, the same goes for the last
    /// record. It reads more bytes at once, and any missing is `READ_ERROR`.
    /// `scattered` bytes, such as a column's, are always read by the record.
    pub(crate) fn check_has(&self, offset: usize, len: usize, scattered: bool) -> Result<()> {
        const MIN_DIRECT: usize = 3 * BLOCK_SIZE;
        let end = offset.checked_add(len);
        if len == 0 || end.is_some_and(|end| end <= self.len()) {
            return Ok(());
        }
        let record = |at: usize| at / BLOCK_SIZE;
        let first_whole = record(offset) < record(self.len());
        let deciding = match first_whole {
            true => record(end.unwrap_or(usize::MAX) - 1),
            false => record(offset),
        };
        let by_record = scattered || len < MIN_DIRECT;
        Err(Error::status(
            match by_record && deciding * BLOCK_SIZE >= self.len() {
                true => sys::END_OF_FILE,
                false => sys::READ_ERROR,
            },
        ))
    }

    /// Fill `buf` with the bytes from `offset`, or fail as
    /// [`Storage::check_has`] does. From disk, a `sparse` read reads only
    /// those bytes (see [`DiskFile::read_sparse_at`]).
    pub(crate) fn read_at(&self, offset: usize, buf: &mut [u8], sparse: bool) -> Result<()> {
        self.check_has(offset, buf.len(), false)?;
        if buf.is_empty() {
            return Ok(());
        }
        let data = match self {
            Storage::Memory(data) => data,
            Storage::Disk { file, loaded, .. } => {
                match loaded.get().filter(|loaded| loaded.is_current(file)) {
                    Some(loaded) => &loaded.bytes,
                    None if sparse => return Ok(file.read_sparse_at(offset, buf)?),
                    None => return Ok(file.read_at(offset, buf)?),
                }
            }
        };
        buf.copy_from_slice(&data[offset..offset + buf.len()]);
        Ok(())
    }

    /// The bytes in `range`, such as a header's, read if they are on disk.
    pub(crate) fn bytes(&self, range: Range<usize>) -> Result<Cow<'_, [u8]>> {
        if let Some(data) = self.in_memory() {
            let bytes = data.get(range).ok_or(crate::Error::UnexpectedEof)?;
            return Ok(Cow::Borrowed(bytes));
        }
        let mut bytes = vec![0; range.len()];
        self.read_at(range.start, &mut bytes, true)?;
        Ok(Cow::Owned(bytes))
    }

    /// Change the bytes in `range`, all inside the file, with `change`: the
    /// bytes in memory themselves, or a buffer of them that is then written.
    ///
    /// If `change` fails, what it had changed by then stays changed, in
    /// memory and on disk alike. It must do the same again if called again.
    pub(crate) fn edit_bytes(
        &mut self,
        range: Range<usize>,
        old: Old,
        change: impl Fn(&mut [u8]) -> Result<()>,
    ) -> Result<()> {
        let file = match self {
            Storage::Memory(data) => {
                return change(data.get_mut(range).ok_or(crate::Error::UnexpectedEof)?)
            }
            Storage::Disk { file, loaded, .. } => {
                loaded.take();
                file
            }
        };
        let mut bytes = vec![0; range.len()];
        if old == Old::Kept {
            file.read_sparse_at(range.start, &mut bytes)?;
        }
        let mut changed = change(&mut bytes);
        if changed.is_err() && old == Old::Replaced {
            file.read_sparse_at(range.start, &mut bytes)?;
            changed = change(&mut bytes);
        }
        file.write_at(range.start, &bytes)?;
        changed
    }

    /// Replace the bytes from `offset`, all inside the file, with `bytes`.
    pub(crate) fn write_at(&mut self, offset: usize, bytes: &[u8]) -> Result<()> {
        match self {
            Storage::Memory(data) => data
                .get_mut(offset..offset + bytes.len())
                .ok_or(crate::Error::UnexpectedEof)?
                .copy_from_slice(bytes),
            Storage::Disk { file, loaded, .. } => {
                loaded.take();
                file.write_at(offset, bytes)?;
            }
        }
        Ok(())
    }

    /// Set the bytes in `range` to `byte`.
    pub(crate) fn fill(&mut self, range: Range<usize>, byte: u8) -> Result<()> {
        match self {
            Storage::Memory(data) => data[range].fill(byte),
            Storage::Disk { file, loaded, .. } => {
                loaded.take();
                let bytes = vec![byte; CHUNK.min(range.len())];
                for start in range.clone().step_by(CHUNK) {
                    file.write_at(start, &bytes[..CHUNK.min(range.end - start)])?;
                }
            }
        }
        Ok(())
    }

    /// The byte that everything from `offset` to the end of the file is, if
    /// it is all the same.
    pub(crate) fn only_byte_from(&self, offset: usize) -> Result<Option<u8>> {
        let mut bytes = vec![0; CHUNK.min(self.len().saturating_sub(offset))];
        let mut only = None;
        for start in (offset..self.len()).step_by(CHUNK) {
            let chunk = &mut bytes[..CHUNK.min(self.len() - start)];
            self.read_at(start, chunk, true)?;
            let byte = *only.get_or_insert(chunk[0]);
            if chunk.iter().any(|&b| b != byte) {
                return Ok(None);
            }
        }
        Ok(only)
    }

    /// Copy the bytes in `range` to `to`, as if all were read before any was
    /// written, however they overlap.
    pub(crate) fn copy_within(&mut self, range: Range<usize>, to: usize) -> Result<()> {
        match self {
            Storage::Memory(data) => data.copy_within(range, to),
            Storage::Disk { file, loaded, .. } => {
                loaded.take();
                let mut bytes = vec![0; CHUNK.min(range.len())];
                let chunks = range.len().div_ceil(CHUNK);
                for i in 0..chunks {
                    // Moving down the file, the last chunk goes first.
                    let i = if to > range.start { chunks - 1 - i } else { i };
                    let at = i * CHUNK;
                    let chunk = &mut bytes[..CHUNK.min(range.len() - at)];
                    file.read_direct_at(range.start + at, chunk)?;
                    file.write_at(to + at, chunk)?;
                }
            }
        }
        Ok(())
    }

    /// Cut the file to `len` bytes, or extend it to them with zeros.
    pub(crate) fn set_len(&mut self, len: usize) -> Result<()> {
        match self {
            Storage::Memory(data) => data.resize(len, 0),
            Storage::Disk { file, loaded, .. } => {
                loaded.take();
                file.set_len(len)?;
            }
        }
        Ok(())
    }

    /// Move everything from `from` to the end of the file to `to`, and the
    /// end with it. What is left between them when the tail moves down the
    /// file is for the caller to write.
    pub(crate) fn shift_tail(&mut self, from: usize, to: usize) -> Result<()> {
        let len = self.len();
        if to <= from {
            self.copy_within(from..len, to)?;
            return self.set_len(len - (from - to));
        }
        self.set_len(len + (to - from))?;
        // The part that lands past the old end goes first: if the disk is
        // full, that fails before anything is overwritten.
        let over_old = len.saturating_sub(to - from).max(from);
        if let Err(e) = self.copy_within(over_old..len, over_old + (to - from)) {
            let _ = self.set_len(len);
            return Err(e);
        }
        self.copy_within(from..over_old, to)
    }
}

#[cfg(test)]
mod tests {
    use crate::compat::images::{ImageDescription, ImageType};
    use crate::compat::tables::{ColumnDataType, ColumnDescription};
    use crate::compat::FitsFile;

    const PLANE: usize = 512 * 512 * 4;

    /// A file edited in place, its headers read: a 32 MiB cube of 32 planes,
    /// a small image and a table, and what reading them moved.
    fn large_file(dir: &tempfile::TempDir) -> FitsFile {
        let path = dir.path().join("large.fits");
        {
            let mut f = FitsFile::create(&path).in_place().open().unwrap();
            let image = |dimensions| ImageDescription {
                data_type: ImageType::Float,
                dimensions,
            };
            f.create_image("CUBE", &image(&[32, 512, 512])).unwrap();
            f.create_image("SMALL", &image(&[4])).unwrap();
            let columns = [("A", ColumnDataType::Int), ("B", ColumnDataType::Double)].map(
                |(name, data_type)| {
                    ColumnDescription::new(name)
                        .with_type(data_type)
                        .create()
                        .unwrap()
                },
            );
            f.create_table("ROWS", &columns).unwrap();
        }
        let f = FitsFile::edit_in_place(&path).unwrap();
        assert_eq!(f.moved(), (0, 0));
        assert_eq!(f.num_hdus().unwrap(), 4);
        assert_eq!(f.moved(), (4 * 2880, 0));
        f
    }

    /// What `change` reads and writes.
    fn moved_by(f: &mut FitsFile, change: impl FnOnce(&mut FitsFile)) -> (u64, u64) {
        let (read, written) = f.moved();
        change(f);
        let after = f.moved();
        (after.0 - read, after.1 - written)
    }

    #[test]
    fn edits_in_place_move_only_what_they_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = large_file(&dir);
        let cube = f.hdu("CUBE").unwrap();

        // A key: its header is read, and what differs written.
        for (value, most) in [(1, 160), (2, 1), (2, 0)] {
            let (read, written) = moved_by(&mut f, |f| cube.write_key(f, "SEQ", value).unwrap());
            assert_eq!(read, 2880, "SEQ = {value}");
            assert!(written <= most, "SEQ = {value}: {written}");
        }

        // A plane: just its pixels.
        let pixels = vec![1.5f32; PLANE / 4];
        let range = 7 * pixels.len()..8 * pixels.len();
        let moved = moved_by(&mut f, |f| {
            cube.write_section(f, range.start, range.end, &pixels)
                .unwrap()
        });
        assert_eq!(moved, (0, PLANE as u64));

        // A region: just its rows' pixels.
        let moved = moved_by(&mut f, |f| {
            cube.write_region(f, &[&(10..20), &(5..25), &(3..4)], &[2f32; 200])
                .unwrap()
        });
        assert_eq!(moved, (0, 800));

        // Rows: their cells, and those between them.
        let table = f.hdu("ROWS").unwrap();
        let rows: Vec<i32> = (0..100_000).collect();
        let (read, written) = moved_by(&mut f, |f| {
            table.write_col(f, "A", &rows).unwrap();
        });
        let span = 100_000 * 12;
        assert!(read <= span + 2880, "{read}");
        assert!(written <= span + 2880, "{written}");
        // One more row, at the end of the file.
        for row in 100_000..100_100 {
            let (read, written) = moved_by(&mut f, |f| {
                table
                    .write_col_range(f, "A", &[1], &(row..row + 1))
                    .unwrap();
            });
            assert!(read <= 2880 && written <= 200, "{read}, {written}");
        }
    }

    #[test]
    fn appending_hdus_in_place_reads_nothing_and_writes_their_headers() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = large_file(&dir);
        let desc = ImageDescription {
            data_type: ImageType::Double,
            dimensions: &[1000, 1000],
        };
        for i in 0..200 {
            let moved = moved_by(&mut f, |f| {
                let hdu = f.create_image(format!("IMG{i}"), &desc).unwrap();
                assert_eq!(hdu.number, 4 + i);
            });
            assert_eq!(moved, (0, 2880));
        }
    }

    /// Only what follows a header or table is moved, once, and holding a
    /// chunk at a time.
    #[test]
    fn growing_in_place_moves_what_follows_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = large_file(&dir);
        let len = f.byte_len() as u64;
        let text = "grow ".repeat(500);
        let small = f.hdu("SMALL").unwrap();
        let after_cube = len - f.hdu_at(2).unwrap().data_start as u64;
        for (number, tail) in [(2, after_cube), (0, len - 2880)] {
            let hdu = f.hdu(number).unwrap();
            let (read, written) = moved_by(&mut f, |f| hdu.write_comment(f, &text).unwrap());
            assert!((tail..tail + 9000).contains(&read), "{read}, {tail}");
            assert!((tail..tail + 9000).contains(&written), "{written}, {tail}");
        }
        assert_eq!(small.read_image::<Vec<f32>>(&f).unwrap(), [0.0; 4]);
    }

    #[test]
    fn copies_within_a_file_keep_overlapping_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bytes");
        let bytes: Vec<u8> = (0..5 * super::CHUNK / 2).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let meta = file.metadata().unwrap();
        let mut disk = super::Storage::in_place(file, &meta);
        let mut memory = super::Storage::Memory(bytes);
        let end = 5 * super::CHUNK / 2;
        for storage in [&mut memory, &mut disk] {
            storage.copy_within(5..end - 3000, 3000).unwrap();
            storage.copy_within(9000..end, 77).unwrap();
            storage.shift_tail(100, 100 + 2880).unwrap();
            storage.shift_tail(end, end + 3 * super::CHUNK).unwrap();
            storage.shift_tail(8000, 3000).unwrap();
            storage.fill(50..super::CHUNK + 60, 7).unwrap();
            let len = storage.len();
            assert_eq!(storage.only_byte_from(len).unwrap(), None);
            assert_eq!(storage.only_byte_from(50).unwrap(), None);
            storage.set_len(len + 2 * super::CHUNK).unwrap();
            storage.fill(len..len + 2 * super::CHUNK, 9).unwrap();
            assert_eq!(storage.only_byte_from(len).unwrap(), Some(9));
            storage.write_at(len + super::CHUNK, &[8]).unwrap();
            assert_eq!(storage.only_byte_from(len).unwrap(), None);
        }
        let super::Storage::Memory(memory) = memory else {
            unreachable!()
        };
        // Between where a tail was and is now, either may hold anything.
        let gap = end - 5000..end - 5000 + 3 * super::CHUNK;
        let disk = std::fs::read(&path).unwrap();
        assert_eq!(memory.len(), disk.len());
        assert!(memory[..gap.start] == disk[..gap.start]);
        assert!(memory[gap.end..] == disk[gap.end..]);
    }
}
