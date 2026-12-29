use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use super::compression::CompressSpec;
use super::disk::DiskFile;
use super::errors::{Error, Result};
use super::hdu::FitsHdu;
use super::hdu_index::{self, FileKey, Index};
use super::images::ImageDescription;
use super::storage::{DiskHeaders, DiskIndex, Loaded, Old, Storage};
use super::sys;
use super::tables::TableLayout;
use crate::block::padded_byte_len;
use crate::header::Header;
use crate::io::{sync_dir_of, write_atomic_with, Durability};

/// Whether a file is opened for reading or writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOpenMode {
    ReadOnly,
    ReadWrite,
}

/// An open FITS file.
///
/// A file opened with [`FitsFile::open`] is read on demand: opening it reads
/// the headers alone, and image and table reads fetch only the pixels or
/// rows they return. A file opened with [`FitsFile::edit_in_place`], or created
/// with [`NewFitsFile::in_place`], is read the same way, and written where it
/// is as each change is made.
/// Other writable files, and in-memory ones, are held in memory whole, and
/// the writable ones saved whole.
///
/// **Call [`flush`](FitsFile::flush) before dropping a file you have written
/// to.** Dropping it saves it too, but has no way to return an error, so one
/// saving the file, such as a full disk, is lost, and with it the changes.
/// This holds for files opened with [`FitsFile::edit`] or created with
/// [`FitsFile::create`] as well as those edited in place.
///
/// A file cut short partway through its last HDU's data opens, as it does with
/// cfitsio, and its headers and the data that is there read normally. Reading
/// any data that is missing fails, with cfitsio's `END_OF_FILE` or
/// `READ_ERROR`. Keys and the data that is there can be changed, but adding an
/// HDU or rows, or writing data where the file has none, is an error: cfitsio
/// makes up zeros for what is missing.
///
/// The parse cache is a [`OnceLock`], so `&FitsFile` is `Sync` and one open
/// file can be shared across threads (reading every column of a table in
/// parallel, say) instead of reopening and reparsing the file per thread.
pub struct FitsFile {
    storage: Storage,
    filename: PathBuf,
    mode: FileOpenMode,
    /// No backing file, so `flush` and `Drop` never touch disk.
    in_memory: bool,
    cached_parse: OnceLock<crate::hdu::FitsData>,
    /// Tables' column layouts by HDU index, parsed from `cached_parse`
    /// as they are needed, and dropped with it.
    table_layouts: Mutex<HashMap<usize, Arc<TableLayout>>>,
    /// A `[compress …]` spec given to `create`: images are tile-compressed
    /// when the file is saved.
    compression: Option<CompressSpec>,
    /// How saves reach the disk: atomically, as cfitsio's level by default,
    /// or also durably on request.
    durability: Durability,
    /// Whether the bytes differ from the file on disk: set by every change
    /// and on create, cleared by a save. Saves only happen when it is set.
    /// For a file edited in place, whether it has changed since it was last
    /// fsynced.
    dirty: AtomicBool,
    /// Whether this is a new file created in place, whose directory a durable
    /// flush fsyncs too.
    new_in_place: bool,
    /// An error writing to the file from [`FitsFile::set_data`], which can't
    /// return it, for the next `flush`.
    unreported: Mutex<Option<Error>>,
}

/// Builder for creating a new FITS file.
pub struct NewFitsFile<'a> {
    path: PathBuf,
    primary: NewPrimary<'a>,
    overwrite: bool,
    durable: bool,
    in_place: bool,
}

/// The primary HDU of a new file.
enum NewPrimary<'a> {
    Empty,
    Image(ImageDescription<'a>),
    Header(&'a Header),
}

/// Trait for types that can identify an HDU (by index or name).
///
/// A missing HDU is an error with cfitsio's status: `END_OF_FILE` for an index
/// past the last HDU, `BAD_HDU_NUM` for a name no HDU has.
pub trait DescribesHdu {
    fn get_hdu<'a>(
        &self,
        fits_data: &'a crate::hdu::FitsData,
    ) -> Result<(usize, &'a crate::hdu::Hdu)>;

    /// The index of the HDU this describes in `file`, as [`get_hdu`]
    /// finds it in the file's parse. The implementations here read only the
    /// headers they need.
    ///
    /// [`get_hdu`]: DescribesHdu::get_hdu
    #[doc(hidden)]
    fn index_in(&self, file: &FitsFile) -> Result<usize> {
        self.get_hdu(file.parsed()?).map(|(index, _)| index)
    }
}

impl DescribesHdu for usize {
    fn get_hdu<'a>(
        &self,
        fits_data: &'a crate::hdu::FitsData,
    ) -> Result<(usize, &'a crate::hdu::Hdu)> {
        fits_data
            .get(*self)
            .map(|hdu| (*self, hdu))
            .ok_or(Error::status(sys::END_OF_FILE))
    }

    fn index_in(&self, file: &FitsFile) -> Result<usize> {
        file.hdu_at(*self).map(|_| *self)
    }
}

/// Whether `hdu`'s `EXTNAME`, or failing that its `HDUNAME`, is `name`,
/// ignoring case, as cfitsio matches them.
fn has_name(hdu: &crate::hdu::Hdu, name: &str) -> bool {
    // Like cfitsio, only the first card with the keyword counts.
    let named = |keyword: &str| {
        matches!(
            hdu.cards
                .iter()
                .find(|card| card.keyword_str() == keyword)
                .and_then(|card| card.value.as_ref()),
            Some(crate::value::Value::String(s)) if s.trim().eq_ignore_ascii_case(name)
        )
    };
    named("EXTNAME") || named("HDUNAME")
}

/// Matches the first HDU whose `EXTNAME`, or failing that `HDUNAME`, equals the
/// name ignoring case, as cfitsio does.
impl DescribesHdu for &str {
    fn get_hdu<'a>(
        &self,
        fits_data: &'a crate::hdu::FitsData,
    ) -> Result<(usize, &'a crate::hdu::Hdu)> {
        fits_data
            .iter()
            .enumerate()
            .find(|(_, hdu)| has_name(hdu, self))
            .ok_or(Error::status(sys::BAD_HDU_NUM))
    }

    /// Reads headers in order, up to the first with the name.
    fn index_in(&self, file: &FitsFile) -> Result<usize> {
        let mut index = 0;
        while let Some(hdu) = file.hdu_if_any(index)? {
            if has_name(hdu, self) {
                return Ok(index);
            }
            index += 1;
        }
        Err(Error::status(sys::BAD_HDU_NUM))
    }
}

impl DescribesHdu for String {
    fn get_hdu<'a>(
        &self,
        fits_data: &'a crate::hdu::FitsData,
    ) -> Result<(usize, &'a crate::hdu::Hdu)> {
        self.as_str().get_hdu(fits_data)
    }

    fn index_in(&self, file: &FitsFile) -> Result<usize> {
        self.as_str().index_in(file)
    }
}

impl FitsFile {
    fn new(storage: Storage, filename: PathBuf, mode: FileOpenMode) -> Self {
        FitsFile {
            storage,
            filename,
            mode,
            in_memory: false,
            cached_parse: OnceLock::new(),
            table_layouts: Mutex::default(),
            compression: None,
            durability: Durability::Atomic,
            dirty: AtomicBool::new(false),
            new_in_place: false,
            unreported: Mutex::default(),
        }
    }

    /// Open an existing FITS file in read-only mode.
    ///
    /// Only the headers are read here, and only skimmed: each HDU's header
    /// is fully parsed when the HDU is first used. Image reads then read just
    /// the pixels they return, so cutting a small region from a large image
    /// is fast and uses little memory. A tile-compressed image read reads its
    /// own data unit. Table reads read just the rows they return.
    ///
    /// Where a file's HDUs lie is kept for the process, so reopening a file
    /// that hasn't changed (the same device, inode, length and modification
    /// time) reads only the headers of the HDUs it uses, each checked against
    /// what was kept; the file is walked again if one has changed. Only files
    /// last modified at least two seconds ago are kept, as a file rewritten
    /// sooner can keep its modification time. The last 256 files are kept; the
    /// `FITSIO_PURE_HDU_INDEX_CACHE` environment variable sets another count,
    /// and `0` turns this off.
    ///
    /// A gzip-compressed file (`.fits.gz`, `.fit.gz`) is decompressed into
    /// memory, as cfitsio does.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        let not_opened = |_| Error::status(sys::FILE_NOT_OPENED);
        let mut file = std::fs::File::open(path).map_err(not_opened)?;
        let meta = file.metadata().map_err(not_opened)?;
        let len = meta.len() as usize;
        let mut magic = [0u8; 2];
        let storage = if len >= magic.len()
            && file.read_exact(&mut magic).is_ok()
            && crate::gzip::is_gzip(&magic)
        {
            let mut data = Vec::with_capacity(len);
            file.seek(SeekFrom::Start(0))?;
            file.read_to_end(&mut data)?;
            Storage::Memory(crate::gzip::decompress(&data)?)
        } else {
            let key = FileKey::of(&meta);
            Storage::Disk {
                file: DiskFile::new(file, len, key.map(|key| key.id)),
                loaded: OnceLock::new(),
                index: Some(Box::new(DiskIndex {
                    headers: OnceLock::new(),
                    cached: key.and_then(hdu_index::get).map(DiskHeaders::new),
                    key,
                })),
            }
        };
        let file = FitsFile::new(storage, path.to_path_buf(), FileOpenMode::ReadOnly);
        // As cfitsio does, fail to open a file that isn't FITS.
        let mut first = [0u8; 8];
        if file.byte_len() < crate::BLOCK_SIZE {
            return Err(Error::status(sys::READ_ERROR));
        }
        file.read_sparse_at(0, &mut first)?;
        if &first != b"SIMPLE  " {
            return Err(Error::status(sys::UNKNOWN_REC));
        }
        match &file.storage {
            // A cached index is checked when an HDU is first used.
            Storage::Disk {
                index: Some(index), ..
            } => {
                if index.cached.is_none() {
                    file.walked()?;
                }
            }
            _ => {
                file.parsed()?;
            }
        }
        Ok(file)
    }

    /// Whether another handle in this process has changed the file's headers
    /// in place since this one was opened, so that its parse of them may no
    /// longer be right.
    fn changed_elsewhere(&self) -> bool {
        match &self.storage {
            Storage::Memory(_) => false,
            Storage::Disk { file, .. } => file.headers_changed_elsewhere(),
        }
    }

    /// Fail if [`FitsFile::changed_elsewhere`].
    fn check_current(&self) -> Result<()> {
        if self.changed_elsewhere() {
            return Err(Error::Message(format!(
                "{}: its headers were changed in place through another handle after the file was \
                 opened; open it again",
                self.filename.display()
            )));
        }
        Ok(())
    }

    /// The HDUs of a read-only file on disk, from walking its headers,
    /// skimming each, once since it was opened. The walk is cached for later
    /// opens. Fails as parsing the headers would.
    fn walked(&self) -> Result<&DiskHeaders> {
        let Storage::Disk {
            file,
            index: Some(index),
            ..
        } = &self.storage
        else {
            unreachable!("only read-only files on disk are walked")
        };
        let headers = &index.headers;
        if let Some(found) = headers.get() {
            return Ok(found);
        }
        // Each header block is read on its own, not with the rest of its
        // cache block: a file reopened for every read of one of many HDUs
        // would otherwise read 64 KiB per header to see 2880 bytes.
        let spans: Index =
            crate::hdu::scan_fits_headers(file.len(), |at, buf| file.read_sparse_at(at, buf))?
                .into();
        self.check_current()?;
        if let Some(key) = index.key {
            hdu_index::insert(key, spans.clone());
        }
        // A concurrent caller may have set them first; either is the file's.
        let _ = headers.set(DiskHeaders::new(spans));
        Ok(headers.get().expect("set immediately above"))
    }

    /// HDU `index` of `headers` with its header parsed, if the header on
    /// disk is the one `headers` was found with.
    fn parsed_hdu<'a>(
        &self,
        headers: &'a DiskHeaders,
        index: usize,
    ) -> Result<Option<&'a crate::hdu::Hdu>> {
        let slot = &headers.hdus[index];
        // A header changed elsewhere is checked again each time.
        if let Some(hdu) = slot.get().filter(|_| !self.changed_elsewhere()) {
            return Ok(Some(hdu));
        }
        let span = &headers.spans[index];
        let mut bytes = vec![0u8; span.data_start - span.header_start];
        self.read_sparse_at(span.header_start, &mut bytes)?;
        if crate::hdu::header_hash(&bytes) != span.header_hash {
            return Ok(None);
        }
        let hdu = crate::hdu::Hdu {
            info: span.info.clone(),
            header_start: span.header_start,
            data_start: span.data_start,
            data_len: span.data_len,
            cards: crate::header::parse_header_blocks(&bytes)?,
        };
        // A concurrent caller may have parsed it first; either parse is equal.
        let _ = slot.set(hdu);
        Ok(Some(slot.get().expect("set immediately above")))
    }

    /// HDU `index` with its header parsed, or `None` if the file has no such
    /// HDU. From disk, only this HDU's header is read and parsed, unless it
    /// doesn't match the cached walk being used, or the cached walk has no
    /// such HDU: then the file is walked again.
    pub(crate) fn hdu_if_any(&self, index: usize) -> Result<Option<&crate::hdu::Hdu>> {
        let Storage::Disk {
            index: Some(found), ..
        } = &self.storage
        else {
            return Ok(self.parsed()?.get(index));
        };
        if let (None, Some(cached)) = (found.headers.get(), &found.cached) {
            if index < cached.spans.len() {
                if let Some(hdu) = self.parsed_hdu(cached, index)? {
                    return Ok(Some(hdu));
                }
            }
        }
        let walked = self.walked()?;
        if index >= walked.spans.len() {
            self.check_current()?;
            return Ok(None);
        }
        self.parsed_hdu(walked, index)?.map(Some).ok_or_else(|| {
            Error::Message(format!(
                "{}: the header of HDU {index} changed on disk after the file was opened",
                self.filename.display()
            ))
        })
    }

    /// HDU `index` with its header parsed, or `END_OF_FILE` if the file has
    /// no such HDU, as [`FitsFile::hdu_if_any`] finds it.
    pub(crate) fn hdu_at(&self, index: usize) -> Result<&crate::hdu::Hdu> {
        self.hdu_if_any(index)?
            .ok_or_else(|| Error::status(sys::END_OF_FILE))
    }

    /// Open an existing FITS file for editing, safely: the file on disk is
    /// always whole.
    ///
    /// The whole file is read into memory and edited there, and each save
    /// (`flush`, or drop) replaces the file atomically. A crash, a full disk
    /// or an error partway leaves the file as it was last saved, and other
    /// readers never see it half changed. The price is the memory for the
    /// whole file, and reading and rewriting all of it however small the
    /// change. When that is too much, such as for changing a key in a file of
    /// gigabytes, or a file that doesn't fit in memory, use
    /// [`FitsFile::edit_in_place`], which gives up that safety.
    ///
    /// Call [`flush`](FitsFile::flush) when done: dropping the file saves it
    /// too, but loses any error doing so.
    ///
    /// Fails with `FILE_NOT_OPENED`, as cfitsio does, if the file can't be
    /// opened for writing: replacing a write-protected file needs only
    /// permission to write to its directory. A gzip-compressed file is refused,
    /// as cfitsio refuses it: saving would replace it with uncompressed bytes.
    /// Decompress it first to edit it.
    pub fn edit<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        let (mut file, meta) = open_for_writing(path)?;
        let mut data = Vec::with_capacity(meta.len() as usize);
        file.read_to_end(&mut data)
            .map_err(|_| Error::status(sys::FILE_NOT_OPENED))?;
        if crate::gzip::is_gzip(&data) {
            return Err(Error::Message(format!(
                "{} is gzip-compressed and can only be opened read-only",
                path.display()
            )));
        }
        Ok(FitsFile::new(
            Storage::Memory(data),
            path.to_path_buf(),
            FileOpenMode::ReadWrite,
        ))
    }

    /// Open an existing FITS file for editing where it is on disk, as cfitsio
    /// does: fast and in little memory, but **a crash can corrupt the file**.
    ///
    /// Every operation works as on a file opened with [`FitsFile::edit`], and
    /// leaves the same bytes in the file. But each change is written to the
    /// file itself before the call making it returns, and only what changes is
    /// written, about 1 MiB of it held in memory at a time. Changing a key
    /// writes its card. Writing pixels or rows writes them. Adding an HDU
    /// or rows at the end of the file writes just those.
    ///
    /// **This is not atomic.** If the program or the machine crashes, the disk
    /// fills up or a write fails partway through a change, the file can be
    /// left corrupt, with nothing to restore it from. Other programs, and
    /// other handles in this one, can see a change half made. Nothing is
    /// undone if the file is dropped without a `flush`. Use
    /// [`FitsFile::edit`] unless the file is too large for it, or can be made
    /// again if it is lost.
    ///
    /// Two kinds of change also move everything after them in the file, and
    /// take time to match: filling a header past its last 2880-byte block (or
    /// emptying one), and growing a table past its last block, in any HDU but
    /// the last. A crash while the file is moved is the most likely to corrupt
    /// it.
    ///
    /// The file stays the same file: symbolic links to it are followed, and
    /// its hard links and permissions kept. Changes reach the operating
    /// system, so they survive the program crashing, but are only fsynced by
    /// a [`flush`](FitsFile::flush) or drop when the file is
    /// [durable](FitsFile::set_durable).
    ///
    /// Call [`flush`](FitsFile::flush) when done. Each call returns its own
    /// error, but for [`set_data`](FitsFile::set_data), whose error the next
    /// `flush` returns, as it does one fsyncing the file. Dropping the file
    /// without a `flush` loses both.
    ///
    /// Use one handle at a time to change a file. Handles opened earlier in
    /// this process, by [`FitsFile::open`] or here, read pixels and rows as
    /// they now are, but once another handle has changed a header, an HDU
    /// whose header or place in the file has changed is an error to use (on
    /// Unix): open the file again. So is [`data`](FitsFile::data), if it had
    /// read the file before any write by another handle.
    ///
    /// Fails with `FILE_NOT_OPENED`, as cfitsio does, if the file can't be
    /// opened for writing. A gzip-compressed file is refused: it can't be
    /// changed in place.
    pub fn edit_in_place<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        let (mut file, meta) = open_for_writing(path)?;
        let mut magic = [0u8; 2];
        if file.read_exact(&mut magic).is_ok() && crate::gzip::is_gzip(&magic) {
            return Err(Error::Message(format!(
                "{} is gzip-compressed, so it can't be edited in place: decompress it first, \
                 then use `edit_in_place` or `edit`",
                path.display()
            )));
        }
        Ok(FitsFile::new(
            Storage::in_place(file, &meta),
            path.to_path_buf(),
            FileOpenMode::ReadWrite,
        ))
    }

    /// Whether changes are written to the file on disk as they are made: it
    /// was opened with [`FitsFile::edit_in_place`], or created with
    /// [`NewFitsFile::in_place`].
    pub fn is_in_place(&self) -> bool {
        self.storage.is_in_place()
    }

    /// Open FITS data that is already in memory, such as an upload, a network
    /// response or an embedded asset, in read-only mode.
    ///
    /// Nothing is written to disk. Gzip-compressed bytes are decompressed. The
    /// data is parsed immediately, so bytes that are not a valid FITS file are
    /// rejected here rather than on first use.
    pub fn from_bytes(data: impl Into<Vec<u8>>) -> Result<Self> {
        let data = gunzip_if_compressed(data.into())?;
        let file = Self::new_in_memory(data, FileOpenMode::ReadOnly);
        file.parsed()?;
        Ok(file)
    }

    /// Create a new, writable FITS file that lives only in memory.
    ///
    /// It starts with a minimal primary HDU, like [`FitsFile::create`]. Build it
    /// with the usual methods and take the result with [`FitsFile::into_bytes`];
    /// `flush` and `Drop` never write it to disk.
    pub fn create_in_memory() -> Result<Self> {
        Self::create_in_memory_as(NewPrimary::Empty)
    }

    /// Create a new, writable in-memory FITS file whose primary HDU is an image
    /// described by `desc`, the in-memory twin of
    /// [`NewFitsFile::with_custom_primary`].
    ///
    /// Write its pixels through [`FitsFile::primary_hdu`].
    pub fn create_in_memory_with_custom_primary(desc: &ImageDescription) -> Result<Self> {
        Self::create_in_memory_as(NewPrimary::Image(desc.clone()))
    }

    fn create_in_memory_as(primary: NewPrimary) -> Result<Self> {
        let (header, data_len) = primary_hdu_header(&primary)?;
        let mut file = Self::new_in_memory(Vec::new(), FileOpenMode::ReadWrite);
        file.write_new_hdu(0, 0, &header, data_len)?;
        Ok(file)
    }

    fn new_in_memory(data: Vec<u8>, mode: FileOpenMode) -> Self {
        let mut file = FitsFile::new(Storage::Memory(data), PathBuf::new(), mode);
        file.in_memory = true;
        file
    }

    /// Return the cached parse of the FITS data, parsing if needed.
    pub fn parsed(&self) -> Result<&crate::hdu::FitsData> {
        self.check_current()?;
        if let Some(cached) = self.cached_parse.get() {
            return Ok(cached);
        }
        let parsed = match &self.storage {
            Storage::Memory(data) => crate::hdu::parse_cut_fits_headers(data.len(), |at, buf| {
                buf.copy_from_slice(&data[at..at + buf.len()]);
                Ok(())
            })?,
            Storage::Disk {
                file, index: None, ..
            } => crate::hdu::parse_cut_fits_headers(file.len(), |at, buf| {
                file.read_sparse_at(at, buf)
            })?,
            Storage::Disk { .. } => {
                let count = self.walked()?.spans.len();
                crate::hdu::FitsData {
                    hdus: (0..count)
                        .map(|i| self.hdu_at(i).cloned())
                        .collect::<Result<_>>()?,
                }
            }
        };
        // A concurrent caller may have won the race; either parse is equivalent,
        // so keep whichever landed first.
        let _ = self.cached_parse.set(parsed);
        Ok(self
            .cached_parse
            .get()
            .expect("cache is populated immediately above"))
    }

    /// Invalidate the cached parse (called after changes it can't be updated
    /// to match).
    fn invalidate_cache(&mut self) {
        self.cached_parse.take();
        self.layouts_mut().clear();
    }

    fn layouts_mut(&mut self) -> &mut HashMap<usize, Arc<TableLayout>> {
        self.table_layouts
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Table HDU `idx`'s column layout, parsed the first time it's needed
    /// after its header was read or changed.
    pub(crate) fn table_layout(&self, idx: usize) -> Result<Arc<TableLayout>> {
        let mut layouts = self
            .table_layouts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(layout) = layouts.get(&idx) {
            return Ok(layout.clone());
        }
        let layout = Arc::new(TableLayout::parse(self.hdu_at(idx)?)?);
        layouts.insert(idx, layout.clone());
        Ok(layout)
    }

    /// Return a builder for creating a new FITS file.
    ///
    /// As in cfitsio, a `[compress …]` spec after the file name, such as
    /// `"image.fits[compress]"` or `"image.fits[compress G 100,100; q 8]"`,
    /// tile-compresses the file's images when it is saved: `R` (the default)
    /// for `RICE_1`, `G` for `GZIP_1`, then optional tile dimensions and a
    /// quantization level for floats (`q0` for no dithering). The file is
    /// edited uncompressed in memory. A primary image is saved as cfitsio
    /// saves it, in the first extension behind an empty primary HDU. See
    /// [`crate::compress`].
    pub fn create<'a, P: AsRef<Path>>(path: P) -> NewFitsFile<'a> {
        NewFitsFile {
            path: path.as_ref().to_path_buf(),
            primary: NewPrimary::Empty,
            overwrite: false,
            durable: false,
            in_place: false,
        }
    }

    /// Return a handle to the primary HDU (index 0).
    pub fn primary_hdu(&self) -> Result<FitsHdu> {
        FitsHdu::at(self, 0)
    }

    /// Return a handle to the HDU described by `desc` (index or name).
    pub fn hdu<D: DescribesHdu>(&self, desc: D) -> Result<FitsHdu> {
        FitsHdu::at(self, desc.index_in(self)?)
    }

    /// Return the number of HDUs in this file.
    ///
    /// A file on disk whose HDUs were found from the process's cache is
    /// walked again for this, as the count rests on every header.
    pub fn num_hdus(&self) -> Result<usize> {
        match &self.storage {
            Storage::Disk { index: Some(_), .. } => {
                let count = self.walked()?.spans.len();
                self.check_current()?;
                Ok(count)
            }
            _ => Ok(self.parsed()?.len()),
        }
    }

    /// Iterate over handles to the file's HDUs, primary first, as `fitsio`
    /// does, so `f.iter().count()` is the number of HDUs.
    pub fn iter(&self) -> super::hdu::FitsHduIterator<'_> {
        super::hdu::FitsHduIterator::new(self)
    }

    /// Create a new image extension HDU with the given name and description.
    ///
    /// The name is anything that converts into a `String`, as in `fitsio`, so
    /// both `"SCI"` and `"SCI".to_string()` work.
    pub fn create_image<T: Into<String>>(
        &mut self,
        extname: T,
        desc: &ImageDescription,
    ) -> Result<FitsHdu> {
        self.check_writable()?;
        // `dimensions` are row-major, as in `fitsio`; FITS lists NAXIS1 first.
        let cards = cfitsio_extension_cards(
            desc.data_type.to_bitpix(),
            &super::hdu::row_major(desc.dimensions),
        )?;
        let extname = extname.into();
        let (header, data_len) = image_hdu_header(cards, &extname, desc)?;
        self.append_hdu(&header, data_len)?;
        self.last_hdu()
    }

    fn last_hdu(&self) -> Result<FitsHdu> {
        FitsHdu::at(self, self.num_hdus()? - 1)
    }

    /// Add an HDU with `header` and a zeroed data unit of `data_len` bytes,
    /// padded, after the file's last HDU.
    ///
    /// The last HDU is padded first if the file lacks its padding. cfitsio
    /// doesn't, and then can't find the HDU it adds. Nothing but zeros or
    /// nothing but blanks after the last HDU is filler, which the new one
    /// replaces. Fails if the file has any other bytes there, which cfitsio
    /// overwrites, or ends partway through the last HDU's data, which cfitsio
    /// then fills in with zeros.
    fn append_hdu(&mut self, header: &[u8], data_len: usize) -> Result<()> {
        self.check_current()?;
        let last = self.parsed()?.hdus.last().expect("a file has an HDU");
        let start = last.data_start + padded_byte_len(last.data_len);
        let len = self.storage.len();
        if last.data_start + last.data_len > len {
            return Err(self.cut_short("add an HDU"));
        }
        let filler = if len > start {
            self.storage
                .only_byte_from(start)?
                .filter(|&byte| byte == 0 || byte == b' ')
                .ok_or_else(|| {
                    Error::Message(format!(
                        "can't add an HDU: the {} bytes after the last HDU, from byte {start}, \
                         are not an HDU, and would be overwritten; remove them first",
                        len - start
                    ))
                })?
        } else if let crate::hdu::HduInfo::AsciiTable { .. } = last.info {
            b' '
        } else {
            0
        };
        self.write_new_hdu(start, filler, header, data_len)
    }

    /// The error for a change that can't be made to a file that ends partway
    /// through its last HDU's data without making up the missing data.
    pub(crate) fn cut_short(&self, change: &str) -> Error {
        Error::Message(format!(
            "can't {change}: the file is cut short, ending at byte {}, before the end of its \
             last HDU's data",
            self.byte_len()
        ))
    }

    /// Write an HDU with `header` and a zeroed data unit of `data_len` bytes,
    /// padded, at `start`, and end the file there. If the file is shorter
    /// than `start`, `filler` fills it up to there; if it is longer, `filler`
    /// is all it has from there. If this fails, the file is left as it was.
    fn write_new_hdu(
        &mut self,
        start: usize,
        filler: u8,
        header: &[u8],
        data_len: usize,
    ) -> Result<()> {
        let hdu = crate::hdu::hdu_of_header(header, start, start == 0)
            .filter(|hdu| hdu.data_len == data_len)
            .ok_or_else(|| Error::Message("the new HDU's header is not valid".to_string()))?;
        self.dirty.store(true, Ordering::Relaxed);
        let storage = &mut self.storage;
        let len = storage.len();
        let data_start = start + header.len();
        let end = data_start + padded_byte_len(data_len);
        // The data unit first, so that a file never ends in a header without
        // its data, and the file is only cut short once nothing else can fail.
        let mut write = || {
            storage.set_len(end.max(len))?;
            storage.fill(len.min(start)..start, filler)?;
            if filler != 0 {
                storage.fill(data_start..end.min(len).max(data_start), 0)?;
            }
            storage.write_at(start, header)?;
            storage.set_len(end)
        };
        let written = write();
        if written.is_err() {
            let _ = storage.fill(start..end.min(len).max(start), filler);
            let _ = storage.set_len(len);
        }
        self.headers_changed();
        if let (Ok(()), Some(parsed)) = (&written, self.cached_parse.get_mut()) {
            parsed.hdus.push(hdu);
        }
        written
    }

    /// Create an empty binary table extension called `extname` with
    /// `table_description`'s columns, as `fitsio` does:
    ///
    /// ```
    /// use fitsio_pure::compat::fitsfile::FitsFile;
    /// use fitsio_pure::compat::tables::{ColumnDataType, ColumnDescription};
    ///
    /// let mut f = FitsFile::create_in_memory()?;
    /// let col = ColumnDescription::new("A").with_type(ColumnDataType::Int).create()?;
    /// let hdu = f.create_table("EXTNAME".to_string(), &[col])?;
    /// hdu.write_col(&mut f, "A", &[1i32, 2, 3])?;
    /// # Ok::<(), fitsio_pure::compat::errors::Error>(())
    /// ```
    ///
    /// The unsigned types and `SignedByte` get a `TZEROn` offset, as cfitsio
    /// gives them. Writing a column grows the table to fit.
    pub fn create_table<T: Into<String>>(
        &mut self,
        extname: T,
        table_description: &[super::tables::ConcreteColumnDescription],
    ) -> Result<FitsHdu> {
        self.check_writable()?;
        let mut cards = super::tables::table_cards(table_description)?;

        let extname_card = crate::header::Card {
            keyword: make_keyword("EXTNAME"),
            value: Some(crate::value::Value::String(extname.into())),
            comment: Some("name of this binary table extension".to_string()),
        };
        cards.push(extname_card);

        self.append_hdu(&crate::header::serialize_header(&cards)?, 0)?;
        self.last_hdu()
    }

    /// Create a new ASCII table extension HDU.
    pub fn create_ascii_table(
        &mut self,
        extname: &str,
        columns: &[crate::table::AsciiColumnDescriptor],
    ) -> Result<FitsHdu> {
        self.check_writable()?;
        let mut cards = crate::table::build_ascii_table_cards(columns, 0)?;

        let extname_card = crate::header::Card {
            keyword: make_keyword("EXTNAME"),
            value: Some(crate::value::Value::String(extname.to_string())),
            comment: None,
        };
        cards.push(extname_card);

        self.append_hdu(&crate::header::serialize_header(&cards)?, 0)?;
        self.last_hdu()
    }

    /// Return the file's FITS bytes.
    ///
    /// For a file opened with [`FitsFile::open`] or
    /// [`FitsFile::edit_in_place`], the first call reads the whole file into
    /// memory. A file edited in place drops them when it is next written to.
    ///
    /// Once another handle in this process has written to the file in place,
    /// the bytes read by an earlier call are out of date, and this is an
    /// error (on Unix): open the file again. Image and table reads still give
    /// what the file now holds, as does [`FitsFile::into_bytes`].
    pub fn data(&self) -> Result<&[u8]> {
        match &self.storage {
            Storage::Memory(data) => Ok(data),
            Storage::Disk { file, loaded, .. } => {
                self.check_current()?;
                if loaded.get().is_none() {
                    // A concurrent caller may have loaded it first; keep either.
                    let _ = loaded.set(Loaded::read(file)?);
                }
                self.storage.in_memory().ok_or_else(|| {
                    Error::Message(format!(
                        "{}: the file was written to through another handle after `data` read it, \
                         so those bytes are out of date; open it again",
                        self.filename.display()
                    ))
                })
            }
        }
    }

    /// The length of the file in bytes.
    pub(crate) fn byte_len(&self) -> usize {
        self.storage.len()
    }

    /// Fill `buf` with the file's bytes from `offset`, reading from disk only
    /// what is asked for.
    pub(crate) fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<()> {
        self.storage.read_at(offset, buf, false)
    }

    /// [`FitsFile::read_at`] for a small read whose neighbours won't be
    /// read soon: from disk, only those bytes are read (see
    /// [`DiskFile::read_sparse_at`]).
    pub(crate) fn read_sparse_at(&self, offset: usize, buf: &mut [u8]) -> Result<()> {
        self.storage.read_at(offset, buf, true)
    }

    /// Fail as a read of the `len` bytes from `offset` would if the file
    /// doesn't have them all (see [`Storage::check_has`]), for checking before
    /// allocating what a header says they take.
    pub(crate) fn check_has(&self, offset: usize, len: usize, scattered: bool) -> Result<()> {
        self.storage.check_has(offset, len, scattered)
    }

    /// The bytes holding `hdu`'s data unit, as far as the file has it, and
    /// `hdu` with its offsets into them. That is the whole file when it is
    /// already in memory; otherwise just the data unit is read from disk, so
    /// memory scales with the HDU rather than the file.
    ///
    /// From disk, the data unit's block padding is read too. Some writers read
    /// `PCOUNT` as the size of the heap from `THEAP`, not, as the standard has
    /// it, of the gap and the heap, so a heap after a gap can run past the data
    /// unit the standard computes and into its padding. It reads as it does
    /// from the whole file.
    pub(crate) fn hdu_data<'a>(
        &'a self,
        hdu: &'a crate::hdu::Hdu,
    ) -> Result<(Cow<'a, [u8]>, Cow<'a, crate::hdu::Hdu>)> {
        if let Some(data) = self.storage.in_memory() {
            return Ok((Cow::Borrowed(data), Cow::Borrowed(hdu)));
        }
        let padded = padded_byte_len(hdu.data_len);
        let len = padded.min(self.byte_len().saturating_sub(hdu.data_start));
        let mut data = vec![0u8; len];
        self.read_at(hdu.data_start, &mut data)?;
        let mut local = hdu.clone();
        local.header_start = 0;
        local.data_start = 0;
        Ok((Cow::Owned(data), Cow::Owned(local)))
    }

    /// How many bytes this handle has read from the file on disk and written
    /// to it.
    #[cfg(test)]
    pub(crate) fn moved(&self) -> (u64, u64) {
        let Storage::Disk { file, .. } = &self.storage else {
            panic!("a file on disk")
        };
        let load = |count: &std::sync::atomic::AtomicU64| count.load(Ordering::SeqCst);
        (load(&file.moved.read), load(&file.moved.written))
    }

    /// Whether the whole file is in memory.
    #[cfg(test)]
    pub(crate) fn is_loaded(&self) -> bool {
        match &self.storage {
            Storage::Memory(_) => true,
            Storage::Disk { loaded, .. } => loaded.get().is_some(),
        }
    }

    /// Replace the file's FITS bytes with `data`.
    ///
    /// For a file edited in place, that writes `data` to the file, whose
    /// length becomes `data`'s. For any other, the next save does. Either way
    /// an error doing so is returned by the next [`flush`](FitsFile::flush),
    /// so call it: **dropping the file without one loses the error**, and the
    /// data may not have been written.
    pub fn set_data(&mut self, data: Vec<u8>) {
        self.invalidate_cache();
        self.dirty.store(true, Ordering::Relaxed);
        if !self.storage.is_in_place() {
            self.storage = Storage::Memory(data);
            return;
        }
        let written = self
            .storage
            .set_len(data.len())
            .and_then(|()| self.storage.write_at(0, &data));
        self.headers_changed();
        if let Err(e) = written {
            *self
                .unreported
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner) = Some(e);
        }
    }

    /// Change bytes within a data unit, moving nothing, with `change`, as
    /// [`Storage::edit_bytes`] does. Headers stay as they are, so the parse
    /// of them is kept.
    pub(crate) fn edit_bytes(
        &mut self,
        range: Range<usize>,
        old: Old,
        change: impl Fn(&mut [u8]) -> Result<()>,
    ) -> Result<()> {
        self.dirty.store(true, Ordering::Relaxed);
        self.storage.edit_bytes(range, old, change)
    }

    /// Change headers and where HDUs lie with `change`, which updates the
    /// parse it is given to match, so that the file isn't parsed again.
    pub(crate) fn change_layout(
        &mut self,
        change: impl FnOnce(&mut Storage, &mut crate::hdu::FitsData) -> Result<()>,
    ) -> Result<()> {
        self.parsed()?;
        self.dirty.store(true, Ordering::Relaxed);
        let parsed = self.cached_parse.get_mut().expect("parsed above");
        let changed = change(&mut self.storage, parsed);
        self.headers_changed();
        if changed.is_err() {
            self.invalidate_cache();
        }
        changed
    }

    /// Tell this process's other handles to a file edited in place that its
    /// headers have changed.
    fn headers_changed(&self) {
        if let Storage::Disk { file, .. } = &self.storage {
            file.headers_changed();
        }
    }

    /// Replace HDU `idx`'s header with `header`, whole blocks of it, moving
    /// what follows if it takes more or fewer.
    pub(crate) fn replace_header(&mut self, idx: usize, header: &[u8]) -> Result<()> {
        let hdu = self.hdu_at(idx)?;
        let (start, old_end, data_len) = (hdu.header_start, hdu.data_start, hdu.data_len);
        let old = self.storage.bytes(start..old_end)?;
        // Rewriting bytes with the same bytes, such as setting a key to the
        // value it has, changes nothing, so the file stays unchanged.
        if *old == *header {
            return Ok(());
        }
        let same_len = old.len() == header.len();
        let differs = |(old, new): (&u8, &u8)| old != new;
        let first = old.iter().zip(header).position(differs).unwrap_or(0);
        let last = old.iter().zip(header).rposition(differs).unwrap_or(0);
        drop(old);
        self.dirty.store(true, Ordering::Relaxed);
        let written = if same_len {
            self.storage.write_at(start + first, &header[first..=last])
        } else {
            self.storage
                .shift_tail(old_end, start + header.len())
                .and_then(|()| self.storage.write_at(start, header))
        };
        self.headers_changed();

        let hdu = crate::hdu::hdu_of_header(header, start, idx == 0)
            .filter(|hdu| written.is_ok() && hdu.data_len == data_len);
        match (self.cached_parse.get_mut(), hdu) {
            // The data unit is as long as it was, so what follows only moved.
            (Some(parsed), Some(hdu)) => {
                for later in &mut parsed.hdus[idx + 1..] {
                    later.header_start = later.header_start - old_end + hdu.data_start;
                    later.data_start = later.data_start - old_end + hdu.data_start;
                }
                parsed.hdus[idx] = hdu;
                self.layouts_mut().remove(&idx);
            }
            _ => self.invalidate_cache(),
        }
        written
    }

    /// Save the file to disk if it was opened for writing from a path and
    /// has changed since it was opened or last saved. A new file from
    /// [`FitsFile::create`] counts as changed until its first save. Does
    /// nothing for a file from [`FitsFile::create_in_memory`].
    ///
    /// The file is replaced atomically with [`crate::io::write_atomic_with`],
    /// so a failed or interrupted flush leaves the previous file intact. It
    /// isn't fsynced unless the file is [durable](FitsFile::set_durable).
    ///
    /// A file edited in place is already written, so this only fsyncs it, if
    /// it is durable.
    pub fn flush(&self) -> Result<()> {
        if let Storage::Disk {
            file, index: None, ..
        } = &self.storage
        {
            let unreported = self
                .unreported
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(e) = unreported {
                return Err(e);
            }
            if self.durable() && self.dirty.load(Ordering::Relaxed) {
                file.sync()?;
                if self.new_in_place {
                    sync_dir_of(&self.filename)?;
                }
                self.dirty.store(false, Ordering::Relaxed);
            }
            return Ok(());
        }
        if self.mode == FileOpenMode::ReadWrite
            && !self.in_memory
            && self.dirty.load(Ordering::Relaxed)
        {
            // Opens of the file before and after this save mustn't find
            // where its HDUs lay in the process's cache.
            hdu_index::forget(&self.filename);
            write_atomic_with(&self.filename, &self.saved_bytes()?, self.durability)?;
            hdu_index::forget(&self.filename);
            self.dirty.store(false, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Make saves durable, or not.
    ///
    /// By default a save is atomic but, like cfitsio's, not fsynced: other
    /// readers never see a partly written file, but after a power loss or
    /// OS crash the latest save may be lost. With `durable` set, each save
    /// also fsyncs the file and its directory ([`Durability::Durable`]),
    /// which costs two fsyncs per save.
    ///
    /// A file edited in place is written as it is changed, never atomically.
    /// With `durable` set, each flush, and drop, fsyncs it (and a new file's
    /// directory) if it has changed: what was written before a flush then
    /// survives a crash, but a crash during later changes can still corrupt
    /// the file.
    pub fn set_durable(&mut self, durable: bool) {
        self.durability = match durable {
            true => Durability::Durable,
            false => Durability::Atomic,
        };
    }

    /// Whether saves are durable; see [`FitsFile::set_durable`].
    pub fn durable(&self) -> bool {
        self.durability == Durability::Durable
    }

    /// The bytes a save writes: the file as it is, or, for a file created
    /// with a `[compress …]` spec, with its images tile-compressed.
    fn saved_bytes(&self) -> Result<std::borrow::Cow<'_, [u8]>> {
        match &self.compression {
            None => Ok(self.data()?.into()),
            Some(spec) => Ok(super::compression::compress_images(self.data()?, spec)?.into()),
        }
    }

    /// Consume the file and return its FITS bytes.
    ///
    /// A writable file opened from a path is flushed first, so the file on disk
    /// matches the returned bytes.
    pub fn into_bytes(mut self) -> Result<Vec<u8>> {
        self.flush()?;
        // The bytes are handed back, so Drop must not write them out again.
        self.in_memory = true;
        if self.compression.is_some() {
            return Ok(self.saved_bytes()?.into_owned());
        }
        self.check_current()?;
        match &mut self.storage {
            Storage::Memory(data) => Ok(std::mem::take(data)),
            Storage::Disk { file, loaded, .. } => {
                match loaded.take().filter(|loaded| loaded.is_current(file)) {
                    Some(loaded) => Ok(loaded.bytes),
                    None => Ok(Loaded::read(file)?.bytes),
                }
            }
        }
    }

    /// Return the file path. Empty for an in-memory file.
    pub fn filename(&self) -> &Path {
        &self.filename
    }

    /// Return the file path, as `fitsio`'s `file_path` does. Empty for an
    /// in-memory file.
    pub fn file_path(&self) -> &Path {
        &self.filename
    }

    /// Return the open mode.
    pub fn mode(&self) -> FileOpenMode {
        self.mode
    }

    /// Refuse to change a read-only file, with the status `fitsio` uses.
    pub(crate) fn check_writable(&self) -> Result<()> {
        match self.mode {
            FileOpenMode::ReadWrite => Ok(()),
            FileOpenMode::ReadOnly => Err(Error::status(READONLY_STATUS)),
        }
    }
}

impl Drop for FitsFile {
    fn drop(&mut self) {
        // As flush does: only a changed (or new) file is saved.
        let _ = self.flush();
    }
}

impl<'a> NewFitsFile<'a> {
    /// Set whether to overwrite an existing file.
    pub fn overwrite(mut self) -> Self {
        self.overwrite = true;
        self
    }

    /// Make the file's saves durable; see [`FitsFile::set_durable`].
    pub fn durable(mut self, durable: bool) -> Self {
        self.durable = durable;
        self
    }

    /// Make the primary HDU an image described by `description` instead of an
    /// empty one, so its pixels can be written through [`FitsFile::primary_hdu`].
    pub fn with_custom_primary(mut self, description: &ImageDescription<'a>) -> Self {
        self.primary = NewPrimary::Image(description.clone());
        self
    }

    /// Give the primary HDU `header`, with every card as it is there, and
    /// zeros for the data it describes. This is the way to make a file whose
    /// header comes from another one's:
    ///
    /// ```
    /// use fitsio_pure::compat::fitsfile::FitsFile;
    /// use fitsio_pure::header::{Header, KeywordClass};
    ///
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let (input, output) = (dir.path().join("in.fits"), dir.path().join("out.fits"));
    /// # FitsFile::create(&input).open()?;
    /// let old = FitsFile::open(&input)?;
    /// let mut kept = old.primary_hdu()?.read_header(&old)?;
    /// kept.retain(|name| KeywordClass::of(name) == KeywordClass::Other);
    /// let mut header = Header::primary(-32, &[200, 100])?;
    /// header.append(&kept);
    ///
    /// let mut new = FitsFile::create(&output).with_header(&header).open()?;
    /// new.primary_hdu()?.write_image(&mut new, &vec![1.5f32; 20_000])?;
    /// # Ok::<(), fitsio_pure::compat::errors::Error>(())
    /// ```
    ///
    /// This and [`with_custom_primary`](NewFitsFile::with_custom_primary)
    /// replace each other: the last one called holds. If `header` isn't that
    /// of a primary HDU, [`open`](NewFitsFile::open) fails before touching
    /// any file.
    pub fn with_header(mut self, header: &'a Header) -> Self {
        self.primary = NewPrimary::Header(header);
        self
    }

    /// Build the file on disk as it is written, rather than in memory: the
    /// file can be larger than memory, but **a crash can leave it corrupt**.
    ///
    /// Without this, the new file is held in memory whole and saved
    /// atomically, when flushed or dropped: other readers see nothing of it
    /// before then, and an interrupted program leaves an empty file, or the
    /// old one if it is overwriting. With it, each change is written to the
    /// file as it is made, as for [`FitsFile::edit_in_place`], which says what
    /// that means. The finished file is the same either way. Use this for files
    /// too large to hold in memory, such as a cube written a plane at a
    /// time.
    ///
    /// With [`NewFitsFile::overwrite`], the old file's contents are **gone as
    /// soon as the new one is opened**, not when it is saved: the same file is
    /// emptied and written again, keeping its links and permissions.
    ///
    /// The space for an image is only taken up as its pixels are written, on
    /// filesystems that have sparse files, so a full disk may fail a write
    /// rather than the creation of the image.
    ///
    /// A `[compress …]` spec after the file name is refused: the images of
    /// such a file are compressed when it is saved whole.
    pub fn in_place(mut self) -> Self {
        self.in_place = true;
        self
    }

    /// Finalize creation: start the file with a primary HDU (minimal unless
    /// [`NewFitsFile::with_custom_primary`] or [`NewFitsFile::with_header`]
    /// was given) and return an open `FitsFile`.
    ///
    /// As with cfitsio, the file is created here but its contents are written
    /// when it is flushed or dropped, so the image isn't written twice. Until
    /// then a new file is empty, and with [`NewFitsFile::overwrite`] an
    /// existing file keeps its old contents. Each save replaces the file
    /// atomically. The new file is held in memory whole; for one too large
    /// for that, see [`NewFitsFile::in_place`].
    pub fn open(self) -> Result<FitsFile> {
        let (header, data_len) = primary_hdu_header(&self.primary)?;
        let (path, compression) = super::compression::split_path(&self.path)?;
        if self.in_place && compression.is_some() {
            return Err(Error::Message(format!(
                "{}: a `[compress …]` file can't be created in place, as its images are \
                 compressed when it is saved whole: use `create` without `in_place`",
                self.path.display()
            )));
        }

        let overwriting = self.overwrite && path.exists();
        let created = match overwriting {
            // Kept as it is until the save.
            true if !self.in_place => None,
            _ => {
                let mut options = std::fs::OpenOptions::new();
                options.read(self.in_place).write(true);
                match overwriting {
                    true => options.truncate(true),
                    false => options.create_new(true),
                };
                match options.open(&path) {
                    Ok(file) => Some(file),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        return Err(Error::ExistingFile(path.to_string_lossy().into_owned()))
                    }
                    Err(_) => return Err(Error::status(sys::FILE_NOT_CREATED)),
                }
            }
        };
        let storage = match created.filter(|_| self.in_place) {
            Some(file) => {
                let meta = file.metadata()?;
                Storage::in_place(file, &meta)
            }
            None => Storage::Memory(Vec::new()),
        };

        let mut file = FitsFile::new(storage, path, FileOpenMode::ReadWrite);
        file.compression = compression;
        file.set_durable(self.durable);
        file.new_in_place = self.in_place && !overwriting;
        // In memory, this leaves it to be written by the first save.
        file.write_new_hdu(0, 0, &header, data_len)?;
        Ok(file)
    }
}

/// The header of a new primary HDU, and the length of its data unit: minimal
/// when it is empty, or an image named `_PRIMARY` (as rust-fitsio names it)
/// when it is described.
fn primary_hdu_header(primary: &NewPrimary) -> Result<(Vec<u8>, usize)> {
    match primary {
        NewPrimary::Empty => {
            let cards = cfitsio_primary_cards(8, &[])?;
            Ok((crate::header::serialize_header(&cards)?, 0))
        }
        NewPrimary::Header(header) => {
            let header = header.to_bytes()?;
            let hdu = crate::hdu::hdu_of_header(&header, 0, true)
                .filter(|_| header.starts_with(b"SIMPLE  "))
                .ok_or_else(|| {
                    Error::Message("the header is not that of a primary HDU".to_string())
                })?;
            Ok((header, hdu.data_len))
        }
        NewPrimary::Image(desc) => {
            // `dimensions` are row-major, as in `fitsio`; FITS lists NAXIS1 first.
            let cards = cfitsio_primary_cards(
                desc.data_type.to_bitpix(),
                &super::hdu::row_major(desc.dimensions),
            )?;
            image_hdu_header(cards, "_PRIMARY", desc)
        }
    }
}

/// The primary header cfitsio's `ffphpr` writes, as `fitsio`'s `create`
/// writes it: `SIMPLE`, `BITPIX`, `NAXIS` and `NAXISn` with cfitsio's
/// comments, `EXTEND = T`, and the two `COMMENT` cards citing the FITS
/// definition.
fn cfitsio_primary_cards(bitpix: i64, naxes: &[usize]) -> Result<Vec<crate::header::Card>> {
    use crate::value::Value;
    let simple = commented_card(
        "SIMPLE",
        Value::Logical(true),
        "file does conform to FITS standard",
    )?;
    let mut cards = cfitsio_image_cards(simple, bitpix, naxes)?;
    cards.push(commented_card(
        "EXTEND",
        Value::Logical(true),
        "FITS dataset may contain extensions",
    )?);
    for text in crate::primary::FITS_DEFINITION_COMMENTS {
        cards.push(crate::header::Card {
            keyword: *b"COMMENT ",
            value: None,
            comment: Some(text.to_string()),
        });
    }
    Ok(cards)
}

/// The image extension header cfitsio's `ffphext` writes, as `fitsio`'s
/// `create_image` writes it: `XTENSION`, `BITPIX`, `NAXIS`, `NAXISn`,
/// `PCOUNT` and `GCOUNT`, with cfitsio's comments.
fn cfitsio_extension_cards(bitpix: i64, naxes: &[usize]) -> Result<Vec<crate::header::Card>> {
    use crate::value::Value;
    let xtension = commented_card(
        "XTENSION",
        Value::String("IMAGE".to_string()),
        "IMAGE extension",
    )?;
    let mut cards = cfitsio_image_cards(xtension, bitpix, naxes)?;
    cards.push(commented_card(
        "PCOUNT",
        Value::Integer(0),
        "required keyword; must = 0",
    )?);
    cards.push(commented_card(
        "GCOUNT",
        Value::Integer(1),
        "required keyword; must = 1",
    )?);
    Ok(cards)
}

/// `first`, then `BITPIX`, `NAXIS` and `NAXISn` with cfitsio's comments.
fn cfitsio_image_cards(
    first: crate::header::Card,
    bitpix: i64,
    naxes: &[usize],
) -> Result<Vec<crate::header::Card>> {
    use crate::value::Value;
    let mut cards = vec![
        first,
        commented_card(
            "BITPIX",
            Value::Integer(bitpix),
            "number of bits per data pixel",
        )?,
        commented_card(
            "NAXIS",
            Value::Integer(naxes.len() as i64),
            "number of data axes",
        )?,
    ];
    for (i, &len) in naxes.iter().enumerate() {
        let n = i + 1;
        cards.push(commented_card(
            &format!("NAXIS{n}"),
            Value::Integer(len as i64),
            &format!("length of data axis {n}"),
        )?);
    }
    Ok(cards)
}

fn commented_card(
    keyword: &str,
    value: crate::value::Value,
    comment: &str,
) -> Result<crate::header::Card> {
    let mut card = crate::header::Card::new(keyword, value)?;
    card.comment = Some(comment.to_string());
    Ok(card)
}

/// Finish an image HDU's header from its structural `cards`, adding the
/// unsigned-type scaling and `EXTNAME`. Returns it and the length of the
/// image's data unit.
fn image_hdu_header(
    mut cards: Vec<crate::header::Card>,
    extname: &str,
    desc: &ImageDescription,
) -> Result<(Vec<u8>, usize)> {
    // For unsigned pixel types, record the cfitsio storage convention
    // (signed BITPIX offset by BZERO) so readers recover unsigned values.
    if let Some(bzero) = desc.data_type.unsigned_bzero() {
        let range = match desc.data_type {
            super::images::ImageType::Byte => "signed byte",
            super::images::ImageType::UnsignedShort => "unsigned short",
            super::images::ImageType::UnsignedLong => "unsigned long",
            _ => "unsigned long long",
        };
        cards.push(crate::header::Card {
            keyword: make_keyword("BZERO"),
            value: Some(bzero),
            comment: Some(format!("offset data range to that of {range}")),
        });
        cards.push(crate::header::Card {
            keyword: make_keyword("BSCALE"),
            value: Some(crate::value::Value::Integer(1)),
            comment: Some("default scaling factor".to_string()),
        });
    }

    cards.push(crate::header::Card {
        keyword: make_keyword("EXTNAME"),
        value: Some(crate::value::Value::String(extname.to_string())),
        comment: None,
    });

    let header = crate::header::serialize_header(&cards)?;

    // NAXIS = 0 means no data unit, not the empty product's one pixel.
    let pixels = match desc.dimensions {
        [] => 0,
        dims => dims.iter().product::<usize>(),
    };
    let data_len = pixels * ((desc.data_type.to_bitpix().unsigned_abs() as usize) / 8);
    Ok((header, data_len))
}

/// `fitsio`'s status for a write to a read-only file. Not a cfitsio status:
/// `fitsio` checks the open mode itself.
const READONLY_STATUS: u32 = 602;

/// The file at `path`, opened to be read and written, or `FILE_NOT_OPENED`.
fn open_for_writing(path: &Path) -> Result<(std::fs::File, std::fs::Metadata)> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .and_then(|file| file.metadata().map(|meta| (file, meta)))
        .ok()
        .filter(|(_, meta)| meta.is_file())
        .ok_or_else(|| Error::status(sys::FILE_NOT_OPENED))
}

fn gunzip_if_compressed(data: Vec<u8>) -> Result<Vec<u8>> {
    if crate::gzip::is_gzip(&data) {
        Ok(crate::gzip::decompress(&data)?)
    } else {
        Ok(data)
    }
}

fn make_keyword(name: &str) -> [u8; 8] {
    let mut kw = [b' '; 8];
    let bytes = name.as_bytes();
    let len = bytes.len().min(8);
    kw[..len].copy_from_slice(&bytes[..len]);
    kw
}

#[cfg(test)]
mod tests {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}

    /// `&FitsFile` crossing a thread boundary is the whole point of the
    /// `OnceLock` cache; a `RefCell` here would fail to compile.
    #[test]
    fn fits_file_is_send_and_sync() {
        assert_send::<super::FitsFile>();
        assert_sync::<super::FitsFile>();
    }

    use super::*;
    use crate::compat::images::ImageType;

    /// Opening a file reads each header block on its own, not the 64 KiB
    /// around it: a reader that reopens a file of many HDUs for every read,
    /// as mwalib does, would otherwise read 64 KiB per header each time.
    #[test]
    fn headers_are_read_without_caching_their_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("many.fits");
        {
            let mut f = FitsFile::create(&path).open().unwrap();
            let desc = ImageDescription {
                data_type: ImageType::Float,
                dimensions: &[64, 64],
            };
            for i in 0..8 {
                f.create_image(format!("HDU{i}"), &desc).unwrap();
            }
        }
        let f = FitsFile::open(&path).unwrap();
        assert_eq!(f.parsed().unwrap().hdus.len(), 9);
        let Storage::Disk { file, .. } = &f.storage else {
            panic!("a file on disk");
        };
        assert!(file.kept_blocks().is_empty());
    }

    #[test]
    fn from_bytes_reads_what_open_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        {
            let mut f = FitsFile::create(&path).open().unwrap();
            let desc = ImageDescription {
                data_type: ImageType::Short,
                dimensions: &[3, 2],
            };
            f.create_image("SCI", &desc).unwrap();
        }

        let from_disk = FitsFile::open(&path).unwrap();
        let from_mem = FitsFile::from_bytes(std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(from_mem.mode(), FileOpenMode::ReadOnly);
        assert_eq!(from_mem.filename(), Path::new(""));
        assert_eq!(from_mem.file_path(), Path::new(""));
        assert_eq!(from_disk.file_path(), path);
        assert_eq!(from_mem.data().unwrap(), from_disk.data().unwrap());
        assert_eq!(from_mem.num_hdus().unwrap(), from_disk.num_hdus().unwrap());
        assert_eq!(
            from_mem.hdu("SCI").unwrap().number,
            from_disk.hdu("SCI").unwrap().number
        );
    }

    #[test]
    fn from_bytes_rejects_non_fits() {
        assert!(FitsFile::from_bytes(b"not a FITS file".to_vec()).is_err());
    }

    #[test]
    fn in_memory_file_round_trips_through_bytes() {
        use crate::compat::images::{ReadPixels, WriteImage};

        let mut f = FitsFile::create_in_memory().unwrap();
        assert_eq!(f.mode(), FileOpenMode::ReadWrite);
        assert_eq!(f.filename(), Path::new(""));

        let desc = ImageDescription {
            data_type: ImageType::Short,
            dimensions: &[3, 2],
        };
        let hdu = f.create_image("SCI", &desc).unwrap();
        let pixels: Vec<i16> = vec![-3, -2, -1, 0, 1, 2];
        i16::write_image(&mut f, &hdu, &pixels).unwrap();
        f.flush().unwrap();

        let g = FitsFile::from_bytes(f.into_bytes().unwrap()).unwrap();
        let hdu = g.hdu("SCI").unwrap();
        let back: Vec<i16> = i16::read_image(&g, &hdu).unwrap();
        assert_eq!(back, pixels);
    }

    #[test]
    fn into_bytes_flushes_a_file_opened_for_editing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        drop(FitsFile::create(&path).open().unwrap());

        let mut f = FitsFile::edit(&path).unwrap();
        let desc = ImageDescription {
            data_type: ImageType::UnsignedByte,
            dimensions: &[4],
        };
        f.create_image("EXTRA", &desc).unwrap();
        let bytes = f.into_bytes().unwrap();

        // The file holds the edit, and Drop did not overwrite it with an empty buffer.
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn gzip_compressed_files_open_transparently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        {
            let mut f = FitsFile::create(&path).open().unwrap();
            let desc = ImageDescription {
                data_type: ImageType::Short,
                dimensions: &[3, 2],
            };
            f.create_image("SCI", &desc).unwrap();
        }
        let plain = std::fs::read(&path).unwrap();
        let gz = crate::gzip::encode_for_tests(&plain);
        let gz_path = dir.path().join("test.fits.gz");
        std::fs::write(&gz_path, &gz).unwrap();

        let from_file = FitsFile::open(&gz_path).unwrap();
        assert_eq!(from_file.data().unwrap(), &plain[..]);
        assert_eq!(from_file.hdu("SCI").unwrap().number, 1);

        let from_bytes = FitsFile::from_bytes(gz.clone()).unwrap();
        assert_eq!(from_bytes.data().unwrap(), &plain[..]);

        // Saving would replace the compressed file with plain bytes, so editing is refused.
        assert!(FitsFile::edit(&gz_path).is_err());
        assert_eq!(std::fs::read(&gz_path).unwrap(), gz);
    }

    #[test]
    fn flush_replaces_the_file_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        drop(FitsFile::create(&path).open().unwrap());

        let mut f = FitsFile::edit(&path).unwrap();
        let desc = ImageDescription {
            data_type: ImageType::Float,
            dimensions: &[2, 3],
        };
        f.create_image("SCI", &desc).unwrap();
        f.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), f.data().unwrap());
        drop(f);

        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from("test.fits")]);
    }

    /// Saving would replace the file, which takes no permission to write to it.
    #[test]
    fn a_write_protected_file_is_refused_when_opened_for_editing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        drop(FitsFile::create(&path).open().unwrap());
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();
        // Root can write to it all the same.
        if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
            return;
        }
        for edit in [FitsFile::edit, FitsFile::edit_in_place] {
            let refused = edit(&path).err();
            assert!(matches!(refused, Some(Error::Fits(e)) if e.status == 104));
        }
        FitsFile::open(&path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn flush_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        drop(FitsFile::create(&path).open().unwrap());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();

        let f = FitsFile::edit(&path).unwrap();
        f.flush().unwrap();
        drop(f);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
    }

    #[test]
    fn create_and_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        let f = FitsFile::create(&path).open().unwrap();
        assert_eq!(f.mode(), FileOpenMode::ReadWrite);
        assert!(f.data().unwrap().len() >= 2880);
    }

    #[test]
    fn create_exists_without_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        FitsFile::create(&path).open().unwrap();
        assert!(FitsFile::create(&path).open().is_err());
    }

    #[test]
    fn create_with_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        FitsFile::create(&path).open().unwrap();
        FitsFile::create(&path).overwrite().open().unwrap();
    }

    #[test]
    fn open_readonly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        FitsFile::create(&path).open().unwrap();
        let f = FitsFile::open(&path).unwrap();
        assert_eq!(f.mode(), FileOpenMode::ReadOnly);
    }

    #[test]
    fn edit_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        FitsFile::create(&path).open().unwrap();
        let f = FitsFile::edit(&path).unwrap();
        assert_eq!(f.mode(), FileOpenMode::ReadWrite);
    }

    #[test]
    fn primary_hdu() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        let f = FitsFile::create(&path).open().unwrap();
        let hdu = f.primary_hdu().unwrap();
        assert_eq!(hdu.number, 0);
    }

    #[test]
    fn num_hdus() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        let f = FitsFile::create(&path).open().unwrap();
        assert_eq!(f.num_hdus().unwrap(), 1);
    }

    #[test]
    fn create_image_extension() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        let mut f = FitsFile::create(&path).open().unwrap();
        let desc = ImageDescription {
            data_type: ImageType::Float,
            dimensions: &[10, 10],
        };
        let hdu = f.create_image("SCI", &desc).unwrap();
        assert_eq!(hdu.number, 1);
        assert_eq!(f.num_hdus().unwrap(), 2);
    }

    #[test]
    fn hdu_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        let mut f = FitsFile::create(&path).open().unwrap();
        let desc = ImageDescription {
            data_type: ImageType::Float,
            dimensions: &[10],
        };
        f.create_image("SCI", &desc).unwrap();
        let hdu = f.hdu("SCI").unwrap();
        assert_eq!(hdu.number, 1);
    }

    /// cfitsio compares names ignoring case and falls back to HDUNAME, and
    /// callers rely on it (one pipeline asks for both "Orbit_Attitude" and
    /// "ORBIT_ATTITUDE").
    #[test]
    fn hdu_by_name_ignores_case_and_falls_back_to_hduname() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        let mut f = FitsFile::create(&path).open().unwrap();
        let desc = ImageDescription {
            data_type: ImageType::Float,
            dimensions: &[10],
        };
        f.create_image("Events", &desc).unwrap();
        let second = f.create_image("WHT", &desc).unwrap();
        second.write_key(&mut f, "HDUNAME", "Weights").unwrap();

        assert_eq!(f.hdu("Events").unwrap().number, 1);
        assert_eq!(f.hdu("EVENTS").unwrap().number, 1);
        assert_eq!(f.hdu("events").unwrap().number, 1);
        assert_eq!(f.hdu("wht").unwrap().number, 2);
        assert_eq!(f.hdu("WEIGHTS").unwrap().number, 2);
        assert!(f.hdu("EVENT").is_err());
    }

    #[test]
    fn hdu_by_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        let f = FitsFile::create(&path).open().unwrap();
        let hdu = f.hdu(0usize).unwrap();
        assert_eq!(hdu.number, 0);
    }

    #[test]
    fn hdu_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        let f = FitsFile::create(&path).open().unwrap();
        assert!(f.hdu("MISSING").is_err());
    }

    #[test]
    fn iter_hdus() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        let mut f = FitsFile::create(&path).open().unwrap();
        let desc = ImageDescription {
            data_type: ImageType::Short,
            dimensions: &[5],
        };
        f.create_image("EXT1", &desc).unwrap();
        f.create_image("EXT2", &desc).unwrap();
        assert_eq!(f.iter().count(), 3);
        let names: Vec<String> = f.iter().map(|hdu| hdu.name(&f).unwrap()).collect();
        assert_eq!(names, ["", "EXT1", "EXT2"]);
        let numbers: Vec<usize> = f.iter().map(|hdu| hdu.number).collect();
        assert_eq!(numbers, [0, 1, 2]);
    }

    #[test]
    fn custom_primary_holds_the_image() {
        use crate::compat::hdu::HduInfo;
        use crate::compat::images::{ReadPixels, WriteImage};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        let desc = ImageDescription {
            data_type: ImageType::Float,
            dimensions: &[5, 7],
        };
        let pixels: Vec<f32> = (0..35).map(|i| i as f32 * 0.5 - 3.0).collect();
        {
            let mut f = FitsFile::create(&path)
                .with_custom_primary(&desc)
                .open()
                .unwrap();
            assert_eq!(f.num_hdus().unwrap(), 1);
            let hdu = f.primary_hdu().unwrap();
            f32::write_image(&mut f, &hdu, &pixels).unwrap();
        }

        let f = FitsFile::open(&path).unwrap();
        assert_eq!(f.num_hdus().unwrap(), 1);
        let hdu = f.hdu(0usize).unwrap();
        assert_eq!(
            hdu.info(&f).unwrap(),
            HduInfo::ImageInfo {
                shape: vec![5, 7],
                image_type: ImageType::Float,
            }
        );
        // Row-major [5, 7] is 5 rows of 7: NAXIS1 = 7, NAXIS2 = 5.
        assert_eq!(hdu.read_key::<i64>(&f, "NAXIS1").unwrap(), 7);
        assert_eq!(hdu.read_key::<i64>(&f, "NAXIS2").unwrap(), 5);
        assert_eq!(f32::read_image(&f, &hdu).unwrap(), pixels);
        assert_eq!(f.hdu("_PRIMARY").unwrap().number, 0);
    }

    #[test]
    fn custom_primary_unsigned_keeps_bzero() {
        use crate::compat::images::{ReadPixels, WriteImage};

        let desc = ImageDescription {
            data_type: ImageType::UnsignedShort,
            dimensions: &[5, 7],
        };
        let pixels: Vec<u16> = (0..35).map(|i| i * 1871).collect();
        let mut f = FitsFile::create_in_memory_with_custom_primary(&desc).unwrap();
        let hdu = f.primary_hdu().unwrap();
        u16::write_image(&mut f, &hdu, &pixels).unwrap();

        let g = FitsFile::from_bytes(f.into_bytes().unwrap()).unwrap();
        let hdu = g.primary_hdu().unwrap();
        assert_eq!(hdu.read_key::<i64>(&g, "BITPIX").unwrap(), 16);
        assert_eq!(hdu.read_key::<i64>(&g, "BZERO").unwrap(), 32_768);
        assert_eq!(u16::read_image(&g, &hdu).unwrap(), pixels);
    }

    #[test]
    fn custom_primary_comes_before_extensions() {
        use crate::compat::images::{ReadPixels, WriteImage};

        let primary = ImageDescription {
            data_type: ImageType::Short,
            dimensions: &[5, 7],
        };
        let mut f = FitsFile::create_in_memory_with_custom_primary(&primary).unwrap();
        let ext = f
            .create_image(
                "SCI",
                &ImageDescription {
                    data_type: ImageType::Double,
                    dimensions: &[3],
                },
            )
            .unwrap();
        // Writing the primary after an extension exists must not disturb it.
        let pixels: Vec<i16> = (0..35).map(|i| i * 100 - 1700).collect();
        f64::write_image(&mut f, &ext, &[1.5, -2.5, 3.5]).unwrap();
        let primary_hdu = f.primary_hdu().unwrap();
        i16::write_image(&mut f, &primary_hdu, &pixels).unwrap();

        assert_eq!(f.num_hdus().unwrap(), 2);
        assert_eq!(i16::read_image(&f, &primary_hdu).unwrap(), pixels);
        let ext = f.hdu("SCI").unwrap();
        assert_eq!(f64::read_image(&f, &ext).unwrap(), vec![1.5, -2.5, 3.5]);
    }

    #[test]
    fn custom_primary_chains_with_overwrite_in_either_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.fits");
        let desc = ImageDescription {
            data_type: ImageType::Short,
            dimensions: &[2, 3],
        };
        FitsFile::create(&path).open().unwrap();
        assert!(FitsFile::create(&path)
            .with_custom_primary(&desc)
            .open()
            .is_err());

        let f = FitsFile::create(&path)
            .with_custom_primary(&desc)
            .overwrite()
            .open()
            .unwrap();
        assert_eq!(f.data().unwrap().len(), 2 * 2880);
        drop(f);
        let f = FitsFile::create(&path)
            .overwrite()
            .with_custom_primary(&desc)
            .open()
            .unwrap();
        assert_eq!(f.data().unwrap().len(), 2 * 2880);
    }

    #[test]
    fn custom_primary_without_axes_has_no_data_unit() {
        let desc = ImageDescription {
            data_type: ImageType::Float,
            dimensions: &[],
        };
        let mut f = FitsFile::create_in_memory_with_custom_primary(&desc).unwrap();
        assert_eq!(f.data().unwrap().len(), 2880);
        f.create_image("SCI", &desc).unwrap();
        assert_eq!(f.num_hdus().unwrap(), 2);
    }

    /// A file of two `u16` images (stored as `BZERO`-offset `i16`), 7×5 and
    /// 3×4, with distinct pixel values, as written by compat.
    fn two_image_file(path: &Path) -> (Vec<u16>, Vec<u16>) {
        let mut f = FitsFile::create(path).open().unwrap();
        let a: Vec<u16> = (0..35).map(|i| 40000 + i * 7).collect();
        let b: Vec<u16> = (0..12).map(|i| i * 3).collect();
        for (name, dims, pixels) in [("A", [5, 7], &a), ("B", [4, 3], &b)] {
            let desc = ImageDescription {
                data_type: ImageType::UnsignedShort,
                dimensions: &dims,
            };
            let hdu = f.create_image(name, &desc).unwrap();
            hdu.write_image(&mut f, pixels).unwrap();
        }
        (a, b)
    }

    #[test]
    fn open_reads_pixels_from_disk_as_from_bytes_does() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lazy.fits");
        let (a, b) = two_image_file(&path);

        let disk = FitsFile::open(&path).unwrap();
        let mem = FitsFile::from_bytes(std::fs::read(&path).unwrap()).unwrap();
        for f in [&disk, &mem] {
            let hdu = f.hdu("A").unwrap();
            assert_eq!(hdu.read_image::<Vec<u16>>(f).unwrap(), a);
            assert_eq!(hdu.read_section::<Vec<u16>>(f, 3, 11).unwrap(), a[3..11]);
            assert_eq!(hdu.read_rows::<Vec<u16>>(f, 1, 2).unwrap(), a[7..21]);
            // Columns 2..5 of rows 1..4: three runs, read separately.
            let region: Vec<u16> = hdu.read_region(f, &[&(2..5), &(1..4)]).unwrap();
            let expected: Vec<u16> = (1..4)
                .flat_map(|row| a[row * 7 + 2..row * 7 + 5].to_vec())
                .collect();
            assert_eq!(region, expected);
            // Whole rows: one run.
            let rows: Vec<u16> = hdu.read_region(f, &[&(0..7), &(2..4)]).unwrap();
            assert_eq!(rows, a[14..28]);

            let hdu = f.hdu("B").unwrap();
            assert_eq!(hdu.read_image::<Vec<u16>>(f).unwrap(), b);
            assert_eq!(hdu.read_key::<i64>(f, "NAXIS1").unwrap(), 3);
        }
        assert_eq!(disk.data().unwrap(), mem.data().unwrap());
    }

    #[test]
    fn open_reads_regions_from_threads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("threads.fits");
        let (a, _) = two_image_file(&path);

        let f = FitsFile::open(&path).unwrap();
        let hdu = f.hdu("A").unwrap();
        std::thread::scope(|scope| {
            for row in 0..5 {
                let (f, hdu, a) = (&f, &hdu, &a);
                scope.spawn(move || {
                    let got: Vec<u16> = hdu.read_region(f, &[&(0..7), &(row..row + 1)]).unwrap();
                    assert_eq!(got, a[row * 7..row * 7 + 7]);
                });
            }
        });
    }

    #[test]
    fn open_rejects_a_file_that_is_not_fits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("junk.fits");
        std::fs::write(&path, vec![b'x'; 2 * 2880]).unwrap();
        assert!(matches!(
            FitsFile::open(&path),
            Err(Error::Fits(crate::compat::errors::FitsError {
                status: 252,
                ..
            }))
        ));
    }

    /// `check` on a file of `bytes`, opened in every way.
    fn opened_every_way(bytes: &[u8], check: impl Fn(FitsFile)) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.fits");
        for open in [FitsFile::open, FitsFile::edit, FitsFile::edit_in_place] {
            std::fs::write(&path, bytes).unwrap();
            check(open(&path).unwrap());
        }
        check(FitsFile::from_bytes(bytes).unwrap());
    }

    fn missing<T: std::fmt::Debug>(read: Result<T>) -> bool {
        matches!(read, Err(Error::Fits(e)) if [107, 108].contains(&e.status))
    }

    #[test]
    fn a_file_cut_short_reads_what_it_has() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.fits");
        two_image_file(&path);
        let bytes = std::fs::read(&path).unwrap();
        let start = crate::hdu::parse_fits(&bytes).unwrap().hdus[1].data_start;
        // Five of image A's pixels, and half of the sixth.
        opened_every_way(&bytes[..start + 11], |f| {
            assert_eq!(f.num_hdus().unwrap(), 2);
            assert_eq!(f.hdu(0).unwrap().read_key::<i64>(&f, "NAXIS").unwrap(), 0);
            let a = f.hdu("A").unwrap();
            assert_eq!(a.read_key::<i64>(&f, "BITPIX").unwrap(), 16);
            let whole: Vec<u16> = FitsFile::from_bytes(&bytes[..])
                .and_then(|f| f.hdu("A")?.read_section(&f, 0, 5))
                .unwrap();
            assert_eq!(a.read_section::<Vec<u16>>(&f, 0, 5).unwrap(), whole);
            assert!(missing(a.read_section::<Vec<u16>>(&f, 0, 6)));
            assert!(missing(a.read_image::<Vec<u16>>(&f)));
            assert!(missing(a.read_image::<Vec<f64>>(&f)));
            let mut buf = [0u16; 6];
            let read = crate::compat::images::ReadImageIntoBuffer::read_section_into_buffer;
            assert!(missing(read(&f, &a, 0, &mut buf)));
        });
    }

    /// `file`'s last header, with each `(keyword, value)` of `lies` changed,
    /// and `kept` bytes of the data after it.
    fn lying(mut file: Vec<u8>, lies: &[(&str, &str)], kept: usize) -> Vec<u8> {
        let last = crate::hdu::parse_fits(&file).unwrap().hdus.pop().unwrap();
        for (keyword, value) in lies {
            let card = file[last.header_start..last.data_start]
                .chunks_mut(80)
                .find(|card| card.starts_with(format!("{keyword:<8}=").as_bytes()))
                .unwrap();
            card[10..30].copy_from_slice(format!("{value:>20}").as_bytes());
        }
        file.truncate(last.data_start + kept);
        file
    }

    /// A header claiming petabytes of data the file doesn't have costs no more
    /// than what is there: allocating what it claims would abort.
    #[test]
    fn a_header_claiming_too_much_data_allocates_nothing_for_it() {
        const HUGE: &str = "400000000000";
        let mut f = FitsFile::create_in_memory().unwrap();
        let desc = ImageDescription {
            data_type: ImageType::Double,
            dimensions: &[4, 5],
        };
        let hdu = f.create_image("LAST", &desc).unwrap();
        hdu.write_image(&mut f, &[1.5f64; 20]).unwrap();
        let image = lying(f.into_bytes().unwrap(), &[("NAXIS2", HUGE)], 100);
        opened_every_way(&image, |mut f| {
            let hdu = f.hdu("LAST").unwrap();
            let rows = 400_000_000_000;
            assert_eq!(hdu.read_row::<Vec<f64>>(&f, 1).unwrap(), [1.5; 5]);
            assert!(missing(hdu.read_image::<Vec<f64>>(&f)));
            assert!(missing(hdu.read_image::<Vec<f32>>(&f)));
            assert!(missing(hdu.read_rows::<Vec<f64>>(&f, 0, rows)));
            for columns in [0..1, 0..5] {
                let region = [&columns, &(0..rows)];
                assert!(missing(hdu.read_region::<Vec<f64>>(&f, &region)));
                assert!(hdu.write_region(&mut f, &region, &[0f64; 9]).is_err());
            }
        });

        let mut f = FitsFile::create_in_memory().unwrap();
        let columns = ["A", "B"].map(|name| {
            crate::compat::tables::ColumnDescription::new(name)
                .with_type(crate::compat::tables::ColumnDataType::Int)
                .create()
                .unwrap()
        });
        let hdu = f.create_table("LAST", &columns).unwrap();
        hdu.write_col(&mut f, "A", &[1i32, 2, 3]).unwrap();
        let table = f.into_bytes().unwrap();
        // The third row's A, but not its B.
        opened_every_way(&lying(table, &[("NAXIS2", HUGE)], 20), |mut f| {
            let hdu = f.hdu("LAST").unwrap();
            assert_eq!(
                hdu.read_col_range::<i32>(&f, "A", &(0..3)).unwrap(),
                [1, 2, 3]
            );
            assert!(missing(hdu.read_col_range::<i32>(&f, "B", &(0..3))));
            assert!(missing(hdu.read_col::<i32>(&f, "A")));
            assert!(missing(hdu.read_col::<f64>(&f, "A")));
            assert!(hdu
                .write_col_range(&mut f, "B", &[1, 2, 3], &(0..3))
                .is_err());
        });
    }

    /// Each tile of a compressed image reads if its bytes are there.
    #[test]
    fn a_compressed_image_cut_short_reads_the_tiles_it_has() {
        let pixels: Vec<i32> = (0..40 * 30).map(|i| i * i % 7919).collect();
        let tiles = crate::compress::TileCompression::new(crate::compress::Algorithm::Gzip)
            .tile_dims(&[16, 7]);
        let image = crate::compress::compress_image_hdu(&[40, 30], &pixels[..], &tiles, &[]);
        let mut bytes = FitsFile::create_in_memory().unwrap().into_bytes().unwrap();
        bytes.extend(image.unwrap());
        let hdu = crate::hdu::parse_fits(&bytes).unwrap().hdus.pop().unwrap();
        let data_len = hdu.data_len;
        for kept in (0..data_len).step_by(97).chain([data_len]) {
            let cut = &bytes[..hdu.data_start + kept];
            opened_every_way(cut, |f| {
                let hdu = f.hdu(1).unwrap();
                let whole = hdu.read_image::<Vec<i32>>(&f);
                assert_eq!(whole.is_ok(), kept == data_len);
                let mut read = 0;
                for (y, x) in (0..30).step_by(5).flat_map(|y| [(y, 3), (y, 20), (y, 39)]) {
                    let pixel = hdu.read_region::<Vec<i32>>(&f, &[&(x..x + 1), &(y..y + 1)]);
                    match pixel {
                        Ok(pixel) => {
                            read += 1;
                            assert_eq!(pixel, [pixels[y * 40 + x]]);
                        }
                        Err(Error::Fits(e)) => assert!([107, 108, 415].contains(&e.status)),
                        Err(e) => panic!("{e:?}"),
                    }
                }
                assert!(read > 0 || kept < data_len / 2, "{kept}");
            });
        }
    }

    /// Changes to a file cut short leave what is missing missing.
    #[test]
    fn a_file_cut_short_is_changed_only_where_it_has_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.fits");
        two_image_file(&path);
        let bytes = std::fs::read(&path).unwrap();
        let start = crate::hdu::parse_fits(&bytes).unwrap().hdus[1].data_start;
        let cut = &bytes[..start + 11];
        for edit in [FitsFile::edit, FitsFile::edit_in_place] {
            std::fs::write(&path, cut).unwrap();
            let mut f = edit(&path).unwrap();
            let a = f.hdu("A").unwrap();
            let desc = ImageDescription {
                data_type: ImageType::Short,
                dimensions: &[2],
            };
            let cut_short = |e: Error| e.to_string().contains("cut short");
            assert!(f.create_image("NEW", &desc).is_err_and(cut_short));
            assert!(f.create_table("NEW", &[]).is_err_and(cut_short));
            let written = a.write_section(&mut f, 3, 6, &[1u16, 2, 3]);
            assert!(written.is_err_and(cut_short));
            let written = a.write_region(&mut f, &[&(0..2), &(0..2)], &[1u16; 4]);
            assert!(written.is_err_and(cut_short));
            f.flush().unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), cut);

            a.write_section(&mut f, 3, 5, &[1u16, 2]).unwrap();
            // Enough keys to give both headers another block.
            for (hdu, i) in (0..50).flat_map(|i| [(0, i), (1, i)]) {
                let hdu = f.hdu(hdu).unwrap();
                hdu.write_key(&mut f, &format!("KEY{i}"), i as i64).unwrap();
            }
            f.flush().unwrap();
            let f = FitsFile::open(&path).unwrap();
            assert_eq!(f.byte_len(), cut.len() + 2 * 2880);
            let a = f.hdu("A").unwrap();
            assert_eq!(a.read_key::<i64>(&f, "KEY49").unwrap(), 49);
            assert_eq!(a.read_section::<Vec<u16>>(&f, 3, 5).unwrap(), [1, 2]);
            assert!(missing(a.read_section::<Vec<u16>>(&f, 3, 6)));
        }
    }

    #[test]
    fn create_writes_the_file_when_it_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.fits");
        let desc = ImageDescription {
            data_type: ImageType::Short,
            dimensions: &[3, 2],
        };
        let f = FitsFile::create(&path)
            .with_custom_primary(&desc)
            .open()
            .unwrap();
        assert!(path.exists());
        assert!(matches!(
            FitsFile::create(&path).open(),
            Err(Error::ExistingFile(_))
        ));
        let bytes = f.data().unwrap().to_vec();
        drop(f);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn overwrite_keeps_the_old_file_until_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.fits");
        std::fs::write(&path, b"old contents").unwrap();
        let f = FitsFile::create(&path).overwrite().open().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"old contents");
        f.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), f.data().unwrap());
    }

    #[test]
    fn durable_and_default_saves_write_the_same_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let desc = ImageDescription {
            data_type: ImageType::Short,
            dimensions: &[4, 3],
        };
        let mut saved = Vec::new();
        for durable in [false, true] {
            let path = dir.path().join(format!("{durable}.fits"));
            let mut f = FitsFile::create(&path)
                .with_custom_primary(&desc)
                .durable(durable)
                .open()
                .unwrap();
            assert_eq!(f.durable(), durable);
            let hdu = f.primary_hdu().unwrap();
            hdu.write_image(&mut f, &[7i16; 12]).unwrap();
            hdu.write_key(&mut f, "EXPTIME", 1.5).unwrap();
            drop(f);
            saved.push(std::fs::read(&path).unwrap());
        }
        assert_eq!(saved[0], saved[1]);

        let mut f = FitsFile::edit(dir.path().join("false.fits")).unwrap();
        assert!(!f.durable());
        f.set_durable(true);
        assert!(f.durable());
    }

    /// Each save renames a new file into place, so the inode tells whether a
    /// save happened.
    #[cfg(unix)]
    fn inode(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).unwrap().ino()
    }

    #[cfg(unix)]
    #[test]
    fn only_changed_files_are_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saves.fits");
        let desc = ImageDescription {
            data_type: ImageType::Short,
            dimensions: &[4, 3],
        };
        let mut f = FitsFile::create(&path)
            .with_custom_primary(&desc)
            .open()
            .unwrap();
        let hdu = f.primary_hdu().unwrap();
        hdu.write_key(&mut f, "A", 1i64).unwrap();
        // A new file is written by its first save, here the explicit flush.
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        f.flush().unwrap();
        let flushed = inode(&path);
        assert_eq!(std::fs::read(&path).unwrap(), f.data().unwrap());
        // Unchanged since the flush: neither flush nor drop saves again.
        f.flush().unwrap();
        drop(f);
        assert_eq!(inode(&path), flushed);

        // Opened for editing and left unchanged: not rewritten.
        drop(FitsFile::edit(&path).unwrap());
        assert_eq!(inode(&path), flushed);

        // Setting a key to the value it already has changes nothing either.
        let mut f = FitsFile::edit(&path).unwrap();
        let hdu = f.primary_hdu().unwrap();
        hdu.write_key(&mut f, "A", 1i64).unwrap();
        drop(f);
        assert_eq!(inode(&path), flushed);

        // Changed: saved on drop.
        let mut f = FitsFile::edit(&path).unwrap();
        let hdu = f.primary_hdu().unwrap();
        hdu.write_key(&mut f, "B", 2i64).unwrap();
        let bytes = f.data().unwrap().to_vec();
        drop(f);
        assert_ne!(inode(&path), flushed);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        // Changed after a flush: saved again on drop.
        let mut f = FitsFile::edit(&path).unwrap();
        let hdu = f.primary_hdu().unwrap();
        hdu.write_key(&mut f, "C", 3i64).unwrap();
        f.flush().unwrap();
        let after_flush = inode(&path);
        hdu.write_image(&mut f, &[5i16; 12]).unwrap();
        let bytes = f.data().unwrap().to_vec();
        drop(f);
        assert_ne!(inode(&path), after_flush);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    fn shape(f: &FitsFile, index: usize) -> Vec<usize> {
        match f.hdu(index).unwrap().info {
            crate::compat::hdu::HduInfo::ImageInfo { shape, .. } => shape,
            other => panic!("not an image: {other:?}"),
        }
    }

    fn index_of(f: &FitsFile) -> &DiskIndex {
        match &f.storage {
            Storage::Disk {
                index: Some(index), ..
            } => index,
            _ => panic!("a read-only file on disk"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn reopening_reuses_the_index_until_a_header_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two.fits");
        let (a, b) = two_image_file(&path);

        // A file modified just now isn't cached.
        let f = FitsFile::open(&path).unwrap();
        assert!(index_of(&f).cached.is_none());
        drop(f);
        let f = FitsFile::open(&path).unwrap();
        assert!(index_of(&f).cached.is_none());
        drop(f);

        set_modified(&path, an_hour_ago());
        drop(FitsFile::open(&path).unwrap());
        let f = FitsFile::open(&path).unwrap();
        assert!(index_of(&f).cached.is_some());
        assert_eq!(shape(&f, 1), [5, 7]);
        assert_eq!(f.hdu("B").unwrap().read_image::<Vec<u16>>(&f).unwrap(), b);
        drop(f);

        // Swap image A's axes in place, keeping the file's length, inode and
        // modification time: the cached index no longer matches its header.
        let mut bytes = std::fs::read(&path).unwrap();
        let card = |name: &str, value: i64| format!("{name:<8}= {value:>20}");
        for (from, to) in [
            (card("NAXIS1", 7), card("NAXIS1", 0)),
            (card("NAXIS2", 5), card("NAXIS2", 7)),
            (card("NAXIS1", 0), card("NAXIS1", 5)),
        ] {
            let at = bytes
                .windows(from.len())
                .position(|w| w == from.as_bytes())
                .unwrap();
            bytes[at..at + to.len()].copy_from_slice(to.as_bytes());
        }
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        std::io::Write::write_all(&mut file, &bytes).unwrap();
        file.set_modified(modified).unwrap();
        drop(file);

        let f = FitsFile::open(&path).unwrap();
        assert!(index_of(&f).cached.is_some());
        // By name, the primary HDU matches what was cached and A doesn't.
        assert_eq!(f.hdu("A").unwrap().number, 1);
        assert_eq!(shape(&f, 1), [7, 5]);
        let pixels = f.hdu(1).unwrap().read_image::<Vec<u16>>(&f).unwrap();
        assert_eq!(pixels, a);
        drop(f);
        // The file was walked again, and that walk is the one cached now.
        let f = FitsFile::open(&path).unwrap();
        assert_eq!(shape(&f, 1), [7, 5]);
    }

    fn an_hour_ago() -> std::time::SystemTime {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(now.as_secs() - 3600)
    }

    fn set_modified(path: &Path, when: std::time::SystemTime) {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(when).unwrap();
    }

    /// An empty primary HDU then, for 2 `hdus`, a 10x10 16-bit image `SCI`
    /// with `SEQ = seq`, or, for 3, two images without data, of the same
    /// total length.
    fn seq_file(seq: i64, hdus: usize) -> Vec<u8> {
        let header = |cards: &[String]| {
            let mut bytes: Vec<u8> = cards
                .iter()
                .chain([&"END".to_string()])
                .flat_map(|card| format!("{card:<80}").into_bytes())
                .collect();
            bytes.resize(bytes.len().next_multiple_of(2880), b' ');
            bytes
        };
        let card = |name: &str, value: &str| format!("{name:<8}= {value:>20}");
        let image = |data: bool| {
            let mut cards = vec!["XTENSION= 'IMAGE   '".to_string(), card("BITPIX", "16")];
            match data {
                true => cards.extend([
                    card("NAXIS", "2"),
                    card("NAXIS1", "10"),
                    card("NAXIS2", "10"),
                ]),
                false => cards.push(card("NAXIS", "0")),
            }
            cards.extend([
                card("PCOUNT", "0"),
                card("GCOUNT", "1"),
                "EXTNAME = 'SCI     '".to_string(),
                card("SEQ", &seq.to_string()),
            ]);
            let mut bytes = header(&cards);
            if data {
                bytes.extend([0u8; 2880]);
            }
            bytes
        };
        let mut bytes = header(&[
            card("SIMPLE", "T"),
            card("BITPIX", "8"),
            card("NAXIS", "0"),
            card("EXTEND", "T"),
        ]);
        match hdus {
            2 => bytes.extend(image(true)),
            _ => (0..2).for_each(|_| bytes.extend(image(false))),
        }
        bytes
    }

    /// How a file is rewritten with new contents of the same length.
    #[derive(Debug, Clone, Copy)]
    enum Rewrite {
        InPlace,
        RemoveAndWrite,
        RenameOver,
        Edit,
    }

    /// What modification time a rewritten file is left with.
    #[derive(Debug, Clone, Copy)]
    enum Modified {
        /// Whatever the filesystem gives it.
        Now,
        /// Now, to the whole second, as filesystems that keep whole seconds
        /// give it.
        WholeSecond,
        /// The same time, an hour ago, every time, as if the file's
        /// modification time were kept from elsewhere.
        Fixed,
    }

    fn rewrite(
        path: &Path,
        how: Rewrite,
        modified: Modified,
        fixed: std::time::SystemTime,
        seq: i64,
        hdus: usize,
    ) {
        let bytes = seq_file(seq, hdus);
        match how {
            Rewrite::InPlace => std::fs::write(path, &bytes).unwrap(),
            Rewrite::RemoveAndWrite => {
                std::fs::remove_file(path).unwrap();
                std::fs::write(path, &bytes).unwrap();
            }
            Rewrite::RenameOver => {
                let temp = path.with_extension("tmp");
                std::fs::write(&temp, &bytes).unwrap();
                std::fs::rename(&temp, path).unwrap();
            }
            Rewrite::Edit => {
                let mut f = FitsFile::edit(path).unwrap();
                let hdu = f.hdu("SCI").unwrap();
                hdu.write_key(&mut f, "SEQ", seq).unwrap();
            }
        }
        match modified {
            Modified::Now => {}
            Modified::WholeSecond => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap();
                set_modified(
                    path,
                    std::time::UNIX_EPOCH + std::time::Duration::from_secs(now.as_secs()),
                );
            }
            Modified::Fixed => set_modified(path, fixed),
        }
    }

    const MODIFIED: [Modified; 3] = [Modified::Now, Modified::WholeSecond, Modified::Fixed];

    /// A file rewritten with the same length, and maybe the same inode and
    /// modification time, reads as rewritten when reopened, however it was
    /// rewritten and whichever HDU is read first.
    #[test]
    fn reopening_a_rewritten_file_reads_the_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let fixed = an_hour_ago();
        for how in [
            Rewrite::InPlace,
            Rewrite::RemoveAndWrite,
            Rewrite::RenameOver,
            Rewrite::Edit,
        ] {
            for modified in MODIFIED {
                for by_name in [true, false] {
                    let path = dir
                        .path()
                        .join(format!("{how:?}-{modified:?}-{by_name}.fits"));
                    std::fs::write(&path, seq_file(0, 2)).unwrap();
                    for seq in 1..=20 {
                        rewrite(&path, how, modified, fixed, seq, 2);
                        let read = || {
                            let f = FitsFile::open(&path)?;
                            let hdu = match by_name {
                                true => f.hdu("SCI")?,
                                false => f.hdu(1)?,
                            };
                            hdu.read_key::<i64>(&f, "SEQ")
                        };
                        let what = format!("{how:?}, {modified:?}, by name {by_name}, SEQ {seq}");
                        assert_eq!(read().expect(&what), seq, "{what}");
                    }
                }
            }
        }
    }

    /// A file rewritten with another number of HDUs at the same length is
    /// counted anew when reopened, and its HDUs found by name.
    #[test]
    fn reopening_a_rewritten_file_counts_its_hdus_anew() {
        let dir = tempfile::tempdir().unwrap();
        let fixed = an_hour_ago();
        assert_eq!(seq_file(0, 2).len(), seq_file(0, 3).len());
        for modified in MODIFIED {
            let path = dir.path().join(format!("{modified:?}.fits"));
            std::fs::write(&path, seq_file(0, 3)).unwrap();
            for round in 0..20 {
                let hdus = 2 + round % 2;
                rewrite(&path, Rewrite::InPlace, modified, fixed, 0, hdus);
                let f = FitsFile::open(&path).unwrap();
                assert_eq!(f.num_hdus().unwrap(), hdus, "{modified:?}, round {round}");
                let f = FitsFile::open(&path).unwrap();
                assert_eq!(
                    f.hdu("SCI").unwrap().number,
                    1,
                    "{modified:?}, round {round}"
                );
                assert_eq!(f.iter().count(), hdus, "{modified:?}, round {round}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn saving_a_file_drops_it_from_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved.fits");
        std::fs::write(&path, seq_file(1, 2)).unwrap();
        set_modified(&path, an_hour_ago());
        drop(FitsFile::open(&path).unwrap());
        let key = FileKey::of(&std::fs::metadata(&path).unwrap()).unwrap();
        assert!(hdu_index::get(key).is_some());

        let mut f = FitsFile::edit(&path).unwrap();
        let hdu = f.hdu("SCI").unwrap();
        hdu.write_key(&mut f, "SEQ", 2).unwrap();
        f.flush().unwrap();
        assert!(hdu_index::get(key).is_none());
    }

    /// Whichever write fails, adding an HDU leaves the file, and what the
    /// handle has of it, as they were: short of its last HDU's padding, or
    /// with less or more filler after it than the new HDU takes.
    #[test]
    fn failing_to_add_an_hdu_leaves_the_file_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two.fits");
        two_image_file(&path);
        let whole = std::fs::read(&path).unwrap();
        let last = crate::hdu::parse_fits(&whole).unwrap().hdus.pop().unwrap();
        let unpadded = whole[..last.data_start + last.data_len].to_vec();
        let filled = |byte, len| [whole.clone(), vec![byte; len]].concat();
        let desc = ImageDescription {
            data_type: ImageType::Float,
            dimensions: &[4],
        };
        for bytes in [
            unpadded,
            filled(0, 100),
            filled(0, 20_000),
            filled(b' ', 4000),
            filled(b' ', 20_000),
        ] {
            let mut writes = 0;
            loop {
                std::fs::write(&path, &bytes).unwrap();
                let mut f = FitsFile::edit_in_place(&path).unwrap();
                let Storage::Disk { file, .. } = &mut f.storage else {
                    panic!("a file on disk")
                };
                file.moved.writes_before_failure = Some(writes);
                if f.create_image("NEW", &desc).is_ok() {
                    break;
                }
                assert_eq!(f.num_hdus().unwrap(), 3);
                assert!(std::fs::read(&path).unwrap() == bytes, "write {writes}");
                // Nothing in the way of trying again.
                assert_eq!(f.create_image("NEW", &desc).unwrap().number, 3);
                writes += 1;
            }
            assert!(writes > 0);
        }

        // Every write to a file opened for reading fails.
        std::fs::write(&path, &whole).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let meta = file.metadata().unwrap();
        let storage = Storage::in_place(file, &meta);
        let mut f = FitsFile::new(storage, path.clone(), FileOpenMode::ReadWrite);
        assert!(f.create_image("NEW", &desc).is_err());
        assert_eq!(f.byte_len(), whole.len());
        assert_eq!(f.num_hdus().unwrap(), 3);
        drop(f);
        assert_eq!(std::fs::read(&path).unwrap(), whole);
    }

    #[test]
    fn hdus_are_parsed_only_when_used() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two.fits");
        let (_, b) = two_image_file(&path);
        let f = FitsFile::open(&path).unwrap();
        assert_eq!(f.hdu(2).unwrap().read_image::<Vec<u16>>(&f).unwrap(), b);
        let parsed: Vec<bool> = index_of(&f)
            .headers
            .get()
            .unwrap()
            .hdus
            .iter()
            .map(|h| h.get().is_some())
            .collect();
        assert_eq!(parsed, [false, false, true]);
    }
}
