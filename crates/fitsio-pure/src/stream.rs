//! Streaming FITS reading over [`std::io::Read`].
//!
//! [`FitsReader`](crate::stream::FitsReader) walks a FITS stream one HDU at a time without holding the
//! file in memory. Each call to [`FitsReader::next_hdu`](crate::stream::FitsReader::next_hdu) reads only the next
//! header, so the cards, [`HduInfo`](crate::hdu::HduInfo) and image dimensions of an HDU are
//! available without touching its data unit. The data unit can then be
//! skipped, or an image decoded from it in fixed-size chunks straight into
//! typed pixels.
//!
//! HDU discovery follows [`parse_fits`](crate::hdu::parse_fits): the first HDU
//! must be primary, a later header that cannot be parsed ends the file, and
//! trailing padding may be missing after the last data unit. The [`Hdu`](crate::hdu::Hdu)s
//! yielded are the ones `parse_fits` returns for the same bytes, with offsets
//! counted from where the reader started.
//!
//! [`FitsReader::read_physical`](crate::stream::FitsReader::read_physical)
//! reads scaled values, of the whole image or a region, with peak memory the
//! output plus about 1 MiB, tile-compressed or not. The raw-pixel reads
//! ([`read_image`](crate::stream::FitsReader::read_image) and the `_into`
//! forms) decode a tile-compressed image by reading its compressed data unit
//! (table and heap) into memory, so their peak memory is the compressed size
//! plus the output.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;
use std::vec;
use std::vec::Vec;

use crate::block::{padded_byte_len, BLOCK_SIZE};
use crate::error::{Error, Result};
use crate::hdu::{
    compute_data_byte_len, holds_image, is_primary_hdu, parse_hdu_info, Hdu, HduInfo,
};
use crate::header::{header_byte_len, parse_header_blocks, Card};
use crate::image::{bytes_per_pixel, image_dimensions, Blank, ImageData, Physical, Region};
use crate::physical::{box_len, for_each_run, plain_layout, Scaling};
use crate::tiled::{checked_pixels, try_zeroed, TileSpan, Tiles};

/// Bytes of the data unit read and converted at a time.
const CHUNK_SIZE: usize = 1 << 20;

/// Bytes of compressed tiles in a batch of a tile-compressed read. Two
/// batches are held at once: one decoding while the next is read. Big enough
/// that a batch keeps every core busy.
const TILE_BATCH: usize = 1 << 22;

/// The tiles of a batch, read in one go.
struct TileBatch {
    bytes: Vec<u8>,
    /// Each tile's table row and offset in `bytes`, sorted by row.
    index: Vec<(usize, usize)>,
}

impl TileBatch {
    /// The `len` bytes of the tile at table row `row`.
    fn tile(&self, row: usize, len: usize) -> Result<&[u8]> {
        let i = self
            .index
            .binary_search_by_key(&row, |&(r, _)| r)
            .map_err(|_| Error::DecompressionError("tile not read"))?;
        let at = self.index[i].1;
        Ok(&self.bytes[at..at + len])
    }
}

/// Moves a seekable reader forward by `n` bytes.
type SkipFn<R> = fn(&mut R, u64) -> io::Result<()>;

fn seek_forward<R: Seek>(inner: &mut R, n: u64) -> io::Result<()> {
    let n = i64::try_from(n).map_err(|_| io::Error::other("seek distance overflows i64"))?;
    inner.seek(SeekFrom::Current(n)).map(|_| ())
}

fn to_usize(n: u64) -> Result<usize> {
    usize::try_from(n).map_err(|_| Error::InvalidHeader("file offset exceeds usize"))
}

fn alloc_error<E>(_: E) -> Error {
    Error::InvalidHeader("data unit too large to allocate")
}

/// A FITS file read one HDU at a time from any [`Read`].
///
/// ```no_run
/// use fitsio_pure::hdu::HduInfo;
/// use fitsio_pure::stream::FitsReader;
///
/// let mut reader = FitsReader::open("image.fits")?;
/// while let Some(hdu) = reader.next_hdu()? {
///     if let HduInfo::Image { naxes, .. } = &hdu.info {
///         println!("image extension {naxes:?}");
///         let pixels = reader.read_image()?;
///     }
/// }
/// # Ok::<(), fitsio_pure::Error>(())
/// ```
pub struct FitsReader<R> {
    inner: R,
    /// Bytes consumed from `inner` since the reader was created.
    pos: u64,
    /// Total bytes `inner` will yield, when known.
    len: Option<u64>,
    /// Seek-based skipping, set when `inner` is [`Seek`].
    skip: Option<SkipFn<R>>,
    current: Option<Hdu>,
    /// HDUs read so far.
    count: usize,
    /// Unread bytes of the current data unit.
    data_left: u64,
    /// Unread padding after the current data unit.
    pad_left: u64,
    done: bool,
}

impl<R: Read> FitsReader<R> {
    /// Reads FITS from `inner`, whose length is unknown.
    ///
    /// Data units are skipped by reading and discarding them. A truncated data
    /// unit is only detected when it is read or skipped; prefer
    /// [`with_len`](Self::with_len), [`seekable`](Self::seekable) or
    /// [`open`](FitsReader::open) when the length is available, so a declared
    /// size larger than the input is rejected before anything is allocated.
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            pos: 0,
            len: None,
            skip: None,
            current: None,
            count: 0,
            data_left: 0,
            pad_left: 0,
            done: false,
        }
    }

    /// Reads FITS from `inner`, which will yield exactly `len` bytes.
    ///
    /// Each HDU's declared data size is checked against `len` when its header
    /// is read, so a truncated or hostile file is an error before any pixel
    /// buffer is allocated.
    pub fn with_len(inner: R, len: u64) -> Self {
        Self {
            len: Some(len),
            ..Self::new(inner)
        }
    }

    /// Reads the next HDU's header, skipping whatever is left of the current
    /// HDU's data unit first.
    ///
    /// Only header blocks are read: the reader is left at the start of the new
    /// HDU's data unit. Returns `Ok(None)` at the end of the file, or when a
    /// header after the first cannot be parsed, as
    /// [`parse_fits`](crate::hdu::parse_fits) does.
    pub fn next_hdu(&mut self) -> Result<Option<&Hdu>> {
        if self.done {
            return Ok(None);
        }
        if self.count > 0 {
            self.skip_data()?;
        }
        self.current = None;
        let first = self.count == 0;
        let header_start = self.pos;

        let raw = match self.read_header_bytes()? {
            Some(raw) => raw,
            None if first => return Err(Error::UnexpectedEof),
            None => {
                self.done = true;
                return Ok(None);
            }
        };
        let parsed = parse_header_blocks(&raw).and_then(|cards| {
            let is_primary = first && is_primary_hdu(&cards);
            if first && !is_primary {
                return Err(Error::InvalidHeader("first HDU must be primary"));
            }
            let info = parse_hdu_info(&cards, is_primary)?;
            let data_len = compute_data_byte_len(&cards, is_primary)?;
            Ok((cards, info, data_len))
        });
        let (cards, info, data_len) = match parsed {
            Ok(parsed) => parsed,
            Err(e) if first => return Err(e),
            Err(_) => {
                self.done = true;
                return Ok(None);
            }
        };

        let data_start = self.pos;
        if let Some(len) = self.len {
            let data_end = data_start
                .checked_add(data_len as u64)
                .ok_or(Error::InvalidHeader("data size overflow"))?;
            if data_len > 0 && data_end > len {
                return Err(Error::UnexpectedEof);
            }
        }

        self.count += 1;
        self.data_left = data_len as u64;
        self.pad_left = (padded_byte_len(data_len) - data_len) as u64;
        self.current = Some(Hdu {
            info,
            header_start: to_usize(header_start)?,
            data_start: to_usize(data_start)?,
            data_len,
            cards,
        });
        Ok(self.current.as_ref())
    }

    /// The HDU whose header was read last, if any.
    pub fn current(&self) -> Option<&Hdu> {
        self.current.as_ref()
    }

    /// Moves past the rest of the current data unit and its padding without
    /// keeping any of it.
    ///
    /// Seekable readers seek; others read and discard. Missing padding at the
    /// end of the file is allowed; missing data is [`Error::UnexpectedEof`].
    /// Does nothing before the first HDU or after the data has been skipped.
    pub fn skip_data(&mut self) -> Result<()> {
        let data_left = self.data_left;
        let skipped = self.discard(data_left)?;
        self.data_left -= skipped;
        if skipped < data_left {
            return Err(Error::UnexpectedEof);
        }
        let pad_left = self.pad_left;
        self.discard(pad_left)?;
        self.pad_left = 0;
        Ok(())
    }

    /// Decodes the current HDU's image into native-endian pixels typed by
    /// BITPIX.
    ///
    /// Gives the same result as [`read_image_data`](crate::image::read_image_data).
    /// The data unit is read in 1 MiB chunks and converted into the output as
    /// it arrives, so peak memory is the output plus one chunk. The padding
    /// after the data unit is not read. BSCALE/BZERO are not applied.
    ///
    /// Tile-compressed images are read whole and decompressed (see the
    /// [module docs](crate::stream)). Errors if the HDU is not an image, or its data has
    /// already been read or skipped.
    pub fn read_image(&mut self) -> Result<ImageData> {
        let (bitpix, npixels) = match self.image_layout()? {
            Layout::Plain { bitpix, npixels } => (bitpix, npixels),
            Layout::Compressed => return self.read_compressed(),
        };
        Ok(match bitpix {
            8 => ImageData::U8(self.read_pixels(npixels)?),
            16 => ImageData::I16(self.read_pixels(npixels)?),
            32 => ImageData::I32(self.read_pixels(npixels)?),
            64 => ImageData::I64(self.read_pixels(npixels)?),
            -32 => ImageData::F32(self.read_pixels(npixels)?),
            -64 => ImageData::F64(self.read_pixels(npixels)?),
            other => return Err(Error::InvalidBitpix(other)),
        })
    }

    /// Decodes the current HDU's image into `buf`, converting each pixel to
    /// `f32`.
    ///
    /// `buf` must hold exactly the image's pixel count, else
    /// [`Error::InvalidValue`]. Gives the same values as
    /// [`read_image_data_into_f32`](crate::image::read_image_data_into_f32),
    /// reading in chunks as [`read_image`](Self::read_image) does.
    pub fn read_image_into_f32(&mut self, buf: &mut [f32]) -> Result<()> {
        self.read_image_into(buf)
    }

    /// Decodes the current HDU's image into `buf`, converting each pixel to
    /// `f64`.
    ///
    /// `buf` must hold exactly the image's pixel count, else
    /// [`Error::InvalidValue`]. Gives the same values as
    /// [`read_image_data_into_f64`](crate::image::read_image_data_into_f64).
    pub fn read_image_into_f64(&mut self, buf: &mut [f64]) -> Result<()> {
        self.read_image_into(buf)
    }

    /// Reads the physical values of `region` of the current image:
    /// `BZERO + BSCALE * pixel`, with undefined pixels as `blank` says.
    ///
    /// The values are those of [`read_physical`](crate::image::read_physical)
    /// for the same bytes. Only what the region needs is read: the runs of
    /// pixels it holds of a plain image, and the table rows and overlapping
    /// tiles of a tile-compressed one, each converted or decoded straight into
    /// the output. Seekable readers seek past the rest; others read and
    /// discard it. Peak memory is the output plus a chunk of about 1 MiB (and
    /// a tile-compressed image's table rows and the tiles being decoded). A
    /// tile-compressed image whose tiles are not stored in table order is read
    /// whole instead, as [`read_image`](Self::read_image) does.
    ///
    /// Errors if the HDU is not an image, the region doesn't fit it, or its
    /// data has already been read or skipped. Afterwards the rest of the data
    /// unit is unread, and [`next_hdu`](Self::next_hdu) moves past it.
    pub fn read_physical<T: Physical>(&mut self, region: &Region, blank: Blank) -> Result<Vec<T>> {
        let hdu = self.current_hdu()?;
        let n = box_len(&region.bounds(&image_dimensions(hdu)?)?);
        if let HduInfo::CompressedImage { .. } = hdu.info {
            checked_pixels(hdu)?;
        }
        let mut out = try_zeroed(n)?;
        self.read_physical_into(region, blank, &mut out)?;
        Ok(out)
    }

    /// [`read_physical`](Self::read_physical) into `out`, which must hold
    /// exactly the region's pixel count, else [`Error::InvalidValue`].
    pub fn read_physical_into<T: Physical>(
        &mut self,
        region: &Region,
        blank: Blank,
        out: &mut [T],
    ) -> Result<()> {
        let layout = self.image_layout()?;
        let hdu = self.current_hdu()?.clone();
        let bounds = region.bounds(&image_dimensions(&hdu)?)?;
        if out.len() != box_len(&bounds) {
            return Err(Error::InvalidValue);
        }
        if out.is_empty() {
            return Ok(());
        }
        let scaling = Scaling::new(&hdu.cards, blank);
        match layout {
            Layout::Plain { .. } => self.physical_plain(&hdu, &bounds, &scaling, out),
            Layout::Compressed => self.physical_tiles(&hdu, &bounds, &scaling, out),
        }
    }

    /// Reads headers until one whose HDU holds an image with pixels: a primary
    /// or `IMAGE` extension with every `NAXISn` above zero, or a
    /// tile-compressed image. Returns `Ok(None)` at the end of the file.
    pub fn next_image_hdu(&mut self) -> Result<Option<&Hdu>> {
        loop {
            match self.next_hdu()? {
                None => return Ok(None),
                Some(hdu) if holds_image(hdu) => break,
                Some(_) => {}
            }
        }
        Ok(self.current.as_ref())
    }

    /// Returns the underlying reader, positioned wherever reading stopped.
    pub fn into_inner(self) -> R {
        self.inner
    }

    fn read_image_into<O: Output>(&mut self, buf: &mut [O]) -> Result<()> {
        let (bitpix, npixels) = match self.image_layout()? {
            Layout::Plain { bitpix, npixels } => (bitpix, npixels),
            Layout::Compressed => {
                if buf.len() != compressed_pixel_count(self.current_hdu()?) {
                    return Err(Error::InvalidValue);
                }
                return match self.read_compressed()? {
                    ImageData::U8(v) => fill_from(buf, &v),
                    ImageData::I16(v) => fill_from(buf, &v),
                    ImageData::I32(v) => fill_from(buf, &v),
                    ImageData::I64(v) => fill_from(buf, &v),
                    ImageData::F32(v) => fill_from(buf, &v),
                    ImageData::F64(v) => fill_from(buf, &v),
                };
            }
        };
        if buf.len() != npixels {
            return Err(Error::InvalidValue);
        }
        match bitpix {
            8 => self.fill_pixels::<u8, O>(buf),
            16 => self.fill_pixels::<i16, O>(buf),
            32 => self.fill_pixels::<i32, O>(buf),
            64 => self.fill_pixels::<i64, O>(buf),
            -32 => self.fill_pixels::<f32, O>(buf),
            -64 => self.fill_pixels::<f64, O>(buf),
            other => Err(Error::InvalidBitpix(other)),
        }
    }

    fn current_hdu(&self) -> Result<&Hdu> {
        self.current
            .as_ref()
            .ok_or(Error::InvalidHeader("no current HDU"))
    }

    /// The shape of the current image, checking its data is still unread.
    fn image_layout(&self) -> Result<Layout> {
        let hdu = self.current_hdu()?;
        if self.data_left != hdu.data_len as u64 {
            return Err(Error::InvalidHeader("data unit already read"));
        }
        match &hdu.info {
            HduInfo::Primary { bitpix, .. } | HduInfo::Image { bitpix, .. } => {
                let bpp = bytes_per_pixel(*bitpix)?;
                Ok(Layout::Plain {
                    bitpix: *bitpix,
                    npixels: hdu.data_len / bpp,
                })
            }
            HduInfo::CompressedImage { .. } => Ok(Layout::Compressed),
            _ => Err(Error::InvalidHeader("not an image HDU")),
        }
    }

    /// Reads the whole tile-compressed data unit and decompresses it.
    fn read_compressed(&mut self) -> Result<ImageData> {
        let mut hdu = self.current_hdu()?.clone();
        let raw = self.read_rest(Vec::new())?;
        hdu.data_start = 0;
        crate::tiled::read_tiled_image(&raw, &hdu)
    }

    /// Appends the rest of the current data unit to `raw`, with as much of
    /// its padding as the input has.
    fn read_rest(&mut self, mut raw: Vec<u8>) -> Result<Vec<u8>> {
        let left = to_usize(self.data_left)?;
        let initial = if self.len.is_some() {
            left
        } else {
            left.min(CHUNK_SIZE)
        };
        raw.try_reserve_exact(initial).map_err(alloc_error)?;
        self.stream_data(left, |chunk| {
            raw.try_reserve(chunk.len()).map_err(alloc_error)?;
            raw.extend_from_slice(chunk);
            Ok(())
        })?;
        // The padding too, as far as the input has it. Some writers read
        // `PCOUNT` as the heap's size from `THEAP`, not, as the standard has
        // it, as the gap's and the heap's, so a heap after a gap can run into
        // the padding.
        let start = raw.len();
        let pad = self.pad_left as usize;
        raw.try_reserve_exact(pad).map_err(alloc_error)?;
        raw.resize(start + pad, 0);
        let read = self.read_full(&mut raw[start..])?;
        raw.truncate(start + read);
        self.pad_left -= read as u64;
        Ok(raw)
    }

    /// Fills `out` with the box `bounds` of the current plain image, reading
    /// only the runs of pixels the box holds.
    fn physical_plain<T: Physical>(
        &mut self,
        hdu: &Hdu,
        bounds: &[Range<usize>],
        scaling: &Scaling,
        out: &mut [T],
    ) -> Result<()> {
        let (bitpix, naxes) = plain_layout(hdu)?;
        let bpp = bytes_per_pixel(bitpix)?;
        let origin = vec![0; naxes.len()];
        let starts: Vec<usize> = bounds.iter().map(|r| r.start).collect();
        let lens: Vec<usize> = bounds.iter().map(|r| r.len()).collect();
        for_each_run(bounds, &origin, &naxes, &starts, &lens, |src, dst, len| {
            self.seek_data(src * bpp)?;
            let mut filled = dst;
            self.stream_data(len * bpp, |chunk| {
                let n = chunk.len() / bpp;
                scaling.convert_be(bitpix, chunk, &mut out[filled..filled + n])?;
                filled += n;
                Ok(())
            })
        })
    }

    /// Fills `out` with the box `bounds` of the current tile-compressed
    /// image. Only the table rows and the tiles overlapping the box are
    /// read, about [`TILE_BATCH`] bytes of tiles at a time, each batch decoded
    /// straight into `out` while the next is read.
    fn physical_tiles<T: Physical>(
        &mut self,
        hdu: &Hdu,
        bounds: &[Range<usize>],
        scaling: &Scaling,
        out: &mut [T],
    ) -> Result<()> {
        let mut rows = Vec::new();
        let rows_len = Tiles::rows_len(hdu)?;
        rows.try_reserve_exact(rows_len).map_err(alloc_error)?;
        rows.resize(rows_len, 0u8);
        self.read_data(&mut rows)?;
        let tiles = Tiles::new(hdu, &rows)?;
        let slabs = tiles.slabs(bounds);
        // The tiles each slab needs, in slab order: the order they are read.
        let mut spans = Vec::new();
        for (i, slab) in slabs.iter().enumerate() {
            for &row in &slab.rows {
                spans.push((i, row, tiles.span(row)?));
            }
        }
        let forward = spans.first().is_none_or(|&(_, _, s)| s.offset >= rows_len)
            && spans
                .windows(2)
                .all(|w| w[0].2.offset + w[0].2.len <= w[1].2.offset);
        if !forward {
            // A heap whose tiles are out of order or shared can't be read
            // front to back: read the rest of the data unit and decode from
            // memory.
            drop(tiles);
            let raw = self.read_rest(rows)?;
            let mut hdu = hdu.clone();
            hdu.data_start = 0;
            return crate::physical::fill(&raw, &hdu, bounds, scaling, out);
        }

        // Batches of whole slabs whose tiles hold about TILE_BATCH bytes.
        let mut batches = Vec::new();
        let (mut slab, mut next) = (0, 0);
        while slab < slabs.len() {
            let (first_slab, first_span) = (slab, next);
            let mut bytes = 0;
            while slab < slabs.len() && (slab == first_slab || bytes < TILE_BATCH) {
                while next < spans.len() && spans[next].0 == slab {
                    bytes += spans[next].2.len;
                    next += 1;
                }
                slab += 1;
            }
            batches.push((first_slab..slab, &spans[first_span..next], bytes));
        }

        let put = |values: &ImageData, at: usize, dst: &mut [T]| scaling.convert(values, at, dst);
        let (tiles, put) = (&tiles, &put);
        let Some((_, first, bytes)) = batches.first() else {
            return Ok(());
        };
        let mut current = self.read_batch(first, *bytes, Vec::new())?;
        let mut spare = Vec::new();
        let mut rest = out;
        for (k, (slab_range, _, _)) in batches.iter().enumerate() {
            let batch = &slabs[slab_range.clone()];
            let len: usize = batch.iter().map(|s| s.len).sum();
            let (dst, tail) = core::mem::take(&mut rest).split_at_mut(len);
            rest = tail;
            let following = batches.get(k + 1);
            // Read the next batch while this one decodes.
            let (read, (filled, done)) = crate::par::overlap(
                || {
                    following
                        .map(|&(_, spans, bytes)| {
                            self.read_batch(spans, bytes, core::mem::take(&mut spare))
                        })
                        .transpose()
                },
                move || {
                    let lookup = |row: usize, _offset: usize, len: usize| current.tile(row, len);
                    let filled = tiles.fill_slabs(batch, dst, &lookup, put);
                    (filled, current)
                },
            );
            filled?;
            spare = done.bytes;
            match read? {
                Some(batch) => current = batch,
                None => break,
            }
        }
        Ok(())
    }

    /// Reads the tiles `spans` (holding `bytes` in all) into `buf`.
    fn read_batch(
        &mut self,
        spans: &[(usize, usize, TileSpan)],
        bytes: usize,
        mut buf: Vec<u8>,
    ) -> Result<TileBatch> {
        buf.clear();
        let mut index = Vec::new();
        index.try_reserve_exact(spans.len()).map_err(alloc_error)?;
        if let (Some(first), Some(last)) = (spans.first(), spans.last()) {
            let (start, end) = (first.2.offset, last.2.offset + last.2.len);
            if end - start <= 2 * bytes {
                // Gaps are small: read the batch's whole range at once.
                buf.try_reserve(end - start).map_err(alloc_error)?;
                buf.resize(end - start, 0);
                self.seek_data(start)?;
                self.read_data(&mut buf)?;
                index.extend(spans.iter().map(|&(_, row, s)| (row, s.offset - start)));
            } else {
                buf.try_reserve(bytes).map_err(alloc_error)?;
                for &(_, row, span) in spans {
                    self.seek_data(span.offset)?;
                    let at = buf.len();
                    buf.resize(at + span.len, 0);
                    self.read_data(&mut buf[at..])?;
                    index.push((row, at));
                }
            }
        }
        index.sort_unstable();
        Ok(TileBatch { bytes: buf, index })
    }

    /// Moves forward to byte `offset` of the current data unit, or past its
    /// end into the padding.
    fn seek_data(&mut self, offset: usize) -> Result<()> {
        let data_len = self.current_hdu()?.data_len as u64;
        let pad_len = (padded_byte_len(data_len as usize) as u64) - data_len;
        let at = (data_len - self.data_left) + (pad_len - self.pad_left);
        let gap = (offset as u64)
            .checked_sub(at)
            .ok_or(Error::InvalidHeader("data read out of order"))?;
        let in_data = gap.min(self.data_left);
        let moved = self.discard(in_data)?;
        self.data_left -= moved;
        if moved < in_data {
            return Err(Error::UnexpectedEof);
        }
        let in_pad = gap - in_data;
        if in_pad > 0 {
            if in_pad > self.pad_left {
                return Err(Error::UnexpectedEof);
            }
            let moved = self.discard(in_pad)?;
            self.pad_left -= moved;
            if moved < in_pad {
                return Err(Error::UnexpectedEof);
            }
        }
        Ok(())
    }

    /// Fills `buf` from the current data unit, running on into its padding.
    fn read_data(&mut self, buf: &mut [u8]) -> Result<()> {
        let in_data = buf.len().min(to_usize(self.data_left)?);
        let n = self.read_full(&mut buf[..in_data])?;
        self.data_left -= n as u64;
        if n < in_data {
            return Err(Error::UnexpectedEof);
        }
        let rest = &mut buf[in_data..];
        if !rest.is_empty() {
            if rest.len() as u64 > self.pad_left {
                return Err(Error::UnexpectedEof);
            }
            let n = self.read_full(rest)?;
            self.pad_left -= n as u64;
            if n < rest.len() {
                return Err(Error::UnexpectedEof);
            }
        }
        Ok(())
    }

    /// Reads `npixels` big-endian values of `T` from the data unit.
    ///
    /// With a known length the output is reserved up front (the size has been
    /// checked against the input). Otherwise it grows as data arrives, so a
    /// header declaring more data than the stream holds cannot force a large
    /// allocation.
    fn read_pixels<T: Pixel>(&mut self, npixels: usize) -> Result<Vec<T>> {
        let mut out: Vec<T> = Vec::new();
        let initial = if self.len.is_some() {
            npixels
        } else {
            npixels.min(CHUNK_SIZE / T::SIZE)
        };
        out.try_reserve_exact(initial).map_err(alloc_error)?;
        self.stream_data(npixels * T::SIZE, |chunk| {
            out.try_reserve(chunk.len() / T::SIZE)
                .map_err(alloc_error)?;
            out.extend(chunk.chunks_exact(T::SIZE).map(T::from_be));
            Ok(())
        })?;
        Ok(out)
    }

    /// Reads `buf.len()` big-endian values of `T` into `buf`, converted.
    fn fill_pixels<T: Pixel, O: Output>(&mut self, buf: &mut [O]) -> Result<()> {
        let nbytes = buf.len() * T::SIZE;
        let mut filled = 0;
        self.stream_data(nbytes, |chunk| {
            let n = chunk.len() / T::SIZE;
            for (slot, bytes) in buf[filled..filled + n]
                .iter_mut()
                .zip(chunk.chunks_exact(T::SIZE))
            {
                *slot = O::from_pixel(T::from_be(bytes));
            }
            filled += n;
            Ok(())
        })
    }

    /// Reads `nbytes` of the current data unit in chunks of at most
    /// [`CHUNK_SIZE`], passing each to `f`.
    fn stream_data(&mut self, nbytes: usize, mut f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        if nbytes as u64 > self.data_left {
            return Err(Error::UnexpectedEof);
        }
        let mut buf = Vec::new();
        buf.try_reserve_exact(nbytes.min(CHUNK_SIZE))
            .map_err(alloc_error)?;
        buf.resize(nbytes.min(CHUNK_SIZE), 0u8);
        let mut left = nbytes;
        while left > 0 {
            let chunk = &mut buf[..left.min(CHUNK_SIZE)];
            let n = self.read_full(chunk)?;
            self.data_left -= n as u64;
            if n < chunk.len() {
                return Err(Error::UnexpectedEof);
            }
            f(chunk)?;
            left -= n;
        }
        Ok(())
    }

    /// Reads header blocks until one holds END. `None` if the input ends
    /// first.
    fn read_header_bytes(&mut self) -> Result<Option<Vec<u8>>> {
        let mut raw = Vec::new();
        loop {
            let start = raw.len();
            raw.resize(start + BLOCK_SIZE, 0u8);
            if self.read_full(&mut raw[start..])? < BLOCK_SIZE {
                return Ok(None);
            }
            if header_byte_len(&raw[start..]).is_ok() {
                return Ok(Some(raw));
            }
        }
    }

    /// Fills as much of `buf` as the input allows, returning the count read.
    fn read_full(&mut self, buf: &mut [u8]) -> Result<usize> {
        let mut filled = 0;
        while filled < buf.len() {
            match self.inner.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.pos += filled as u64;
        Ok(filled)
    }

    /// Moves forward up to `n` bytes, stopping at the end of the input.
    /// Returns how far it moved.
    fn discard(&mut self, n: u64) -> Result<u64> {
        if n == 0 {
            return Ok(0);
        }
        let moved = match (self.skip, self.len) {
            (Some(skip), Some(len)) => {
                let k = n.min(len.saturating_sub(self.pos));
                skip(&mut self.inner, k)?;
                k
            }
            _ => io::copy(&mut (&mut self.inner).take(n), &mut io::sink())?,
        };
        self.pos += moved;
        Ok(moved)
    }
}

impl<R: Read + Seek> FitsReader<R> {
    /// Reads FITS from a seekable `inner`, starting at its current position.
    ///
    /// The length is taken from the stream, so declared data sizes are
    /// checked before allocating, and data units are skipped by seeking.
    pub fn seekable(mut inner: R) -> Result<Self> {
        let start = inner.stream_position()?;
        let end = inner.seek(SeekFrom::End(0))?;
        inner.seek(SeekFrom::Start(start))?;
        let mut reader = Self::with_len(inner, end.saturating_sub(start));
        reader.skip = Some(seek_forward::<R>);
        Ok(reader)
    }
}

impl FitsReader<File> {
    /// Opens the FITS file at `path` for streaming reads.
    ///
    /// Gzip-compressed files are not decompressed; open them with
    /// `compat::FitsFile` or decompress them first.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::seekable(File::open(path)?)
    }
}

impl<'a> FitsReader<io::Cursor<&'a [u8]>> {
    /// Reads FITS from bytes already in memory, with the same bounds checks as
    /// a file. The caller still holds `data`, so this saves no memory over
    /// [`parse_fits`](crate::hdu::parse_fits); it is for code that serves
    /// both files and buffers through one path.
    pub fn from_slice(data: &'a [u8]) -> Self {
        let mut reader = Self::with_len(io::Cursor::new(data), data.len() as u64);
        reader.skip = Some(seek_forward);
        reader
    }
}

/// Reads only the primary header from `reader`: its cards, [`HduInfo`] and
/// data size, without reading the data unit.
///
/// The returned [`Hdu`]'s offsets are counted from where `reader` started.
pub fn read_primary_header<R: Read>(reader: R) -> Result<Hdu> {
    let mut reader = FitsReader::new(reader);
    reader.next_hdu()?;
    reader.current.take().ok_or(Error::UnexpectedEof)
}

/// The keyword cards of the primary header, read without the data unit.
pub fn read_header<R: Read>(reader: R) -> Result<Vec<Card>> {
    read_primary_header(reader).map(|hdu| hdu.cards)
}

enum Layout {
    Plain { bitpix: i64, npixels: usize },
    Compressed,
}

fn compressed_pixel_count(hdu: &Hdu) -> usize {
    match &hdu.info {
        HduInfo::CompressedImage { znaxes, .. } => znaxes.iter().product(),
        _ => 0,
    }
}

fn fill_from<T: Pixel, O: Output>(buf: &mut [O], src: &[T]) -> Result<()> {
    if buf.len() != src.len() {
        return Err(Error::InvalidValue);
    }
    for (slot, &p) in buf.iter_mut().zip(src) {
        *slot = O::from_pixel(p);
    }
    Ok(())
}

/// A FITS pixel type stored big-endian on disk.
trait Pixel: Copy {
    const SIZE: usize;
    fn from_be(bytes: &[u8]) -> Self;
    fn to_f32(self) -> f32;
    fn to_f64(self) -> f64;
}

/// An element type of a caller-provided output buffer.
trait Output: Copy {
    fn from_pixel<T: Pixel>(p: T) -> Self;
}

impl Output for f32 {
    #[inline]
    fn from_pixel<T: Pixel>(p: T) -> Self {
        p.to_f32()
    }
}

impl Output for f64 {
    #[inline]
    fn from_pixel<T: Pixel>(p: T) -> Self {
        p.to_f64()
    }
}

macro_rules! pixel {
    ($($t:ty),*) => {$(
        impl Pixel for $t {
            const SIZE: usize = core::mem::size_of::<$t>();
            #[inline]
            fn from_be(bytes: &[u8]) -> Self {
                let mut b = [0u8; core::mem::size_of::<$t>()];
                b.copy_from_slice(bytes);
                <$t>::from_be_bytes(b)
            }
            #[inline]
            fn to_f32(self) -> f32 {
                self as f32
            }
            #[inline]
            fn to_f64(self) -> f64 {
                self as f64
            }
        }
    )*};
}

pixel!(u8, i16, i32, i64, f32, f64);
