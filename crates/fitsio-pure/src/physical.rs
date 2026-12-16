//! Physical image reads: BSCALE/BZERO applied, straight into `f32` or `f64`,
//! for a whole image or a region of it.

use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use crate::error::{Error, Result};
use crate::hdu::{Hdu, HduInfo};
use crate::header::Card;
use crate::image::ImageData;
use crate::image::{bytes_per_pixel, extract_blank, extract_bscale_bzero, image_dimensions};
use crate::tiled::Tiles;

/// An output type of physical reads: `f32` or `f64`.
///
/// Every value is computed in `f64` as `BZERO + BSCALE * pixel` and then
/// converted, so an `f32` read gives the `f64` read's values rounded once.
pub trait Physical: sealed::Value {}

impl Physical for f32 {}
impl Physical for f64 {}

mod sealed {
    pub trait Value: Copy + Default + Send + Sync + bytemuck::Zeroable + 'static {
        const NAN: Self;
        fn from_f64(v: f64) -> Self;
        fn from_f32(v: f32) -> Self;
    }

    impl Value for f32 {
        const NAN: Self = f32::NAN;
        #[inline]
        fn from_f64(v: f64) -> Self {
            v as f32
        }
        #[inline]
        fn from_f32(v: f32) -> Self {
            v
        }
    }

    impl Value for f64 {
        const NAN: Self = f64::NAN;
        #[inline]
        fn from_f64(v: f64) -> Self {
            v
        }
        #[inline]
        fn from_f32(v: f32) -> Self {
            v as f64
        }
    }
}

/// What a physical read makes of undefined pixels: integer pixels equal to
/// `BLANK`, and NaN pixels of a float image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Blank {
    /// `BLANK` pixels become NaN, as do NaN float pixels, which all read as
    /// the canonical NaN. Values are those of
    /// [`read_image_physical_f32`](crate::image::read_image_physical_f32) and
    /// [`read_image_physical`](crate::image::read_image_physical): every pixel
    /// goes through `BZERO + BSCALE * pixel`, so an unscaled float image's
    /// `-0.0` reads as `+0.0`.
    #[default]
    Nan,
    /// `BLANK` is ignored: those pixels are scaled like any other, as cfitsio's
    /// `fits_read_img` gives them with a null value of 0 (and `compat` reads).
    /// An unscaled float image is copied bit for bit (cast between widths),
    /// keeping `-0.0` and NaN payloads; a scaled one reads as with
    /// [`Blank::Nan`].
    Keep,
    /// [`Blank::Nan`] for a scaled image (`BSCALE != 1` or `BZERO != 0`),
    /// [`Blank::Keep`] for an unscaled one, as astropy reads them.
    NanIfScaled,
}

/// The part of an image a physical read returns.
///
/// Axes count fastest first, as `NAXISn` does: axis 0 is `NAXIS1`, the
/// position within a row. The pixels come back flat in the same order, with
/// the region's shape ([`Region::shape`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Region {
    /// Every pixel.
    #[default]
    Whole,
    /// One 2-D plane: all of axes 0 and 1 at index `n` of the rest, counted
    /// over axes 2 and up together, axis 2 fastest. Plane 0 is the first
    /// `NAXIS1 * NAXIS2` pixels; a 1-D or 2-D image has only plane 0.
    Plane(usize),
    /// Rows `rows` (indices along axis 1) of plane `plane`, each row whole.
    Rows {
        /// The plane, as in [`Region::Plane`].
        plane: usize,
        /// The rows, 0-based along `NAXIS2`.
        rows: Range<usize>,
    },
    /// A box: one 0-based range per axis, fastest first.
    Box(Vec<Range<usize>>),
}

impl Region {
    /// The region as one range per axis of an image of dimensions `naxes`
    /// (fastest first). Errors with [`Error::InvalidValue`] if it doesn't fit
    /// the image.
    pub fn bounds(&self, naxes: &[usize]) -> Result<Vec<Range<usize>>> {
        let full = || naxes.iter().map(|&n| 0..n).collect::<Vec<_>>();
        let plane = |n: usize, bounds: &mut Vec<Range<usize>>| -> Result<()> {
            let mut rest = n;
            for (ax, &len) in naxes.iter().enumerate().skip(2) {
                if len == 0 {
                    return Err(Error::InvalidValue);
                }
                bounds[ax] = rest % len..rest % len + 1;
                rest /= len;
            }
            if rest != 0 {
                return Err(Error::InvalidValue);
            }
            Ok(())
        };
        let bounds = match self {
            Region::Whole => full(),
            Region::Plane(n) => {
                let mut bounds = full();
                plane(*n, &mut bounds)?;
                bounds
            }
            Region::Rows { plane: n, rows } => {
                if naxes.len() < 2 || rows.start > rows.end || rows.end > naxes[1] {
                    return Err(Error::InvalidValue);
                }
                let mut bounds = full();
                plane(*n, &mut bounds)?;
                bounds[1] = rows.clone();
                bounds
            }
            Region::Box(ranges) => {
                let fits = ranges.len() == naxes.len()
                    && ranges
                        .iter()
                        .zip(naxes)
                        .all(|(r, &n)| r.start <= r.end && r.end <= n);
                if !fits {
                    return Err(Error::InvalidValue);
                }
                ranges.clone()
            }
        };
        Ok(bounds)
    }

    /// The region's dimensions in an image of dimensions `naxes`, fastest
    /// first.
    pub fn shape(&self, naxes: &[usize]) -> Result<Vec<usize>> {
        Ok(self.bounds(naxes)?.iter().map(|r| r.len()).collect())
    }
}

/// The number of pixels in a box; none without axes.
pub(crate) fn box_len(bounds: &[Range<usize>]) -> usize {
    if bounds.is_empty() {
        0
    } else {
        bounds.iter().map(|r| r.len()).product()
    }
}

/// Reads the physical values of `region` of image HDU `hdu` (plain or
/// tile-compressed): `BZERO + BSCALE * pixel`, with undefined pixels as
/// `blank` says.
///
/// With [`Region::Whole`] and [`Blank::Nan`], the `f32` values are
/// [`read_image_physical_f32`](crate::image::read_image_physical_f32)'s and
/// the `f64` ones [`read_image_physical`](crate::image::read_image_physical)'s,
/// bit for bit; a region gives the same values as slicing those. A
/// tile-compressed image decodes only the tiles the region overlaps, each
/// straight into the output, so no copy of the whole image is made.
pub fn read_physical<T: Physical>(
    fits_data: &[u8],
    hdu: &Hdu,
    region: &Region,
    blank: Blank,
) -> Result<Vec<T>> {
    let bounds = region.bounds(&image_dimensions(hdu)?)?;
    check_header(fits_data, hdu)?;
    let mut out = crate::tiled::try_zeroed(box_len(&bounds))?;
    read_physical_into(fits_data, hdu, region, blank, &mut out)?;
    Ok(out)
}

/// Checks image `hdu`'s header against `fits_data` before anything is
/// allocated from it: a plain image's pixels must all be there, and a
/// tile-compressed image's geometry must match its table, whose rows must be
/// there.
pub(crate) fn check_header(fits_data: &[u8], hdu: &Hdu) -> Result<()> {
    if let HduInfo::CompressedImage { .. } = hdu.info {
        crate::tiled::checked_pixels(hdu)?;
        data_slice(fits_data, hdu.data_start, 0, Tiles::rows_len(hdu)?)?;
    } else {
        plain_data(fits_data, hdu)?;
    }
    Ok(())
}

/// The pixel bytes of plain image `hdu`, with its BITPIX and dimensions.
fn plain_data<'a>(fits_data: &'a [u8], hdu: &Hdu) -> Result<(i64, Vec<usize>, &'a [u8])> {
    let (bitpix, naxes) = plain_layout(hdu)?;
    let len = naxes
        .iter()
        .try_fold(bytes_per_pixel(bitpix)?, |acc, &n| acc.checked_mul(n))
        .ok_or(Error::InvalidHeader("image size overflows"))?;
    let data = data_slice(fits_data, hdu.data_start, 0, len)?;
    Ok((bitpix, naxes, data))
}

/// [`read_physical`] into `out`, which must hold exactly the region's pixel
/// count, else [`Error::InvalidValue`].
pub fn read_physical_into<T: Physical>(
    fits_data: &[u8],
    hdu: &Hdu,
    region: &Region,
    blank: Blank,
    out: &mut [T],
) -> Result<()> {
    let bounds = region.bounds(&image_dimensions(hdu)?)?;
    if out.len() != box_len(&bounds) {
        return Err(Error::InvalidValue);
    }
    if out.is_empty() {
        return Ok(());
    }
    check_header(fits_data, hdu)?;
    fill(
        fits_data,
        hdu,
        &bounds,
        &Scaling::new(&hdu.cards, blank),
        out,
    )
}

/// Fills `out` with the box `bounds` of image `hdu`, scaled by `scaling`.
pub(crate) fn fill<T: Physical>(
    fits_data: &[u8],
    hdu: &Hdu,
    bounds: &[Range<usize>],
    scaling: &Scaling,
    out: &mut [T],
) -> Result<()> {
    if let HduInfo::CompressedImage { .. } = hdu.info {
        let rows = data_slice(fits_data, hdu.data_start, 0, Tiles::rows_len(hdu)?)?;
        let tiles = Tiles::new(hdu, rows)?;
        let bytes = |_row: usize, offset: usize, len: usize| {
            data_slice(fits_data, hdu.data_start, offset, len)
        };
        return tiles.fill(bounds, out, &bytes, &|values, at, dst| {
            scaling.convert(values, at, dst)
        });
    }
    let (bitpix, naxes, data) = plain_data(fits_data, hdu)?;
    let bpp = bytes_per_pixel(bitpix)?;
    let origin = vec![0; naxes.len()];
    let starts: Vec<usize> = bounds.iter().map(|r| r.start).collect();
    let lens: Vec<usize> = bounds.iter().map(|r| r.len()).collect();
    for_each_run(bounds, &origin, &naxes, &starts, &lens, |src, dst, len| {
        scaling.convert_be(
            bitpix,
            &data[src * bpp..(src + len) * bpp],
            &mut out[dst..dst + len],
        )
    })
}

/// `len` bytes at `offset` into the data unit that starts at `start`.
fn data_slice(fits_data: &[u8], start: usize, offset: usize, len: usize) -> Result<&[u8]> {
    let from = start.checked_add(offset).ok_or(Error::UnexpectedEof)?;
    let to = from.checked_add(len).ok_or(Error::UnexpectedEof)?;
    fits_data.get(from..to).ok_or(Error::UnexpectedEof)
}

/// BITPIX and dimensions of a plain (uncompressed) image HDU.
pub(crate) fn plain_layout(hdu: &Hdu) -> Result<(i64, Vec<usize>)> {
    match &hdu.info {
        HduInfo::Primary { bitpix, naxes } | HduInfo::Image { bitpix, naxes } => {
            Ok((*bitpix, naxes.clone()))
        }
        _ => Err(Error::InvalidHeader("not an image HDU")),
    }
}

/// Calls `f(src, dst, len)` for each run of `rect` (a box in image
/// coordinates) that is contiguous along axis 0 in two rasters: `src`, of
/// dimensions `src_dims` with its first pixel at `src_origin`, and `dst`
/// likewise. `src` and `dst` are pixel indices into each. Leading axes both
/// rasters hold whole are merged into one run.
pub(crate) fn for_each_run(
    rect: &[Range<usize>],
    src_origin: &[usize],
    src_dims: &[usize],
    dst_origin: &[usize],
    dst_dims: &[usize],
    mut f: impl FnMut(usize, usize, usize) -> Result<()>,
) -> Result<()> {
    if box_len(rect) == 0 {
        return Ok(());
    }
    let strides = |dims: &[usize]| {
        let mut s = 1;
        dims.iter()
            .map(|&d| {
                let stride = s;
                s *= d;
                stride
            })
            .collect::<Vec<_>>()
    };
    let (src_strides, dst_strides) = (strides(src_dims), strides(dst_dims));
    let whole = |ax: usize| {
        let r = &rect[ax];
        r.start == src_origin[ax]
            && r.len() == src_dims[ax]
            && r.start == dst_origin[ax]
            && r.len() == dst_dims[ax]
    };
    // Axes below `merged` are whole in both rasters, so a run spans them and
    // axis `merged` too.
    let merged = (0..rect.len() - 1)
        .find(|&ax| !whole(ax))
        .unwrap_or(rect.len() - 1);
    let run: usize = rect[..=merged].iter().map(|r| r.len()).product();
    let mut coord: Vec<usize> = rect.iter().map(|r| r.start).collect();
    loop {
        let index = |origin: &[usize], strides: &[usize]| -> usize {
            coord
                .iter()
                .zip(origin)
                .zip(strides)
                .map(|((&c, &o), &s)| (c - o) * s)
                .sum()
        };
        f(
            index(src_origin, &src_strides),
            index(dst_origin, &dst_strides),
            run,
        )?;
        // Odometer over the axes above the run.
        let mut ax = merged + 1;
        loop {
            if ax == rect.len() {
                return Ok(());
            }
            coord[ax] += 1;
            if coord[ax] < rect[ax].end {
                break;
            }
            coord[ax] = rect[ax].start;
            ax += 1;
        }
    }
}

/// How a physical read turns stored pixels into values: the image's
/// `BSCALE`/`BZERO`, and its `BLANK` under the read's [`Blank`] policy.
pub(crate) struct Scaling {
    bscale: f64,
    bzero: f64,
    /// Integer pixels equal to this (cast to the pixel type) read as NaN.
    blank: Option<i64>,
    /// Float pixels are copied, not scaled: the image is unscaled and the
    /// policy keeps blanks. Otherwise NaN float pixels read as the canonical
    /// NaN.
    raw_floats: bool,
}

impl Scaling {
    pub(crate) fn new(cards: &[Card], policy: Blank) -> Self {
        let (bscale, bzero) = extract_bscale_bzero(cards);
        let scaled = bscale != 1.0 || bzero != 0.0;
        let nan = match policy {
            Blank::Nan => true,
            Blank::Keep => false,
            Blank::NanIfScaled => scaled,
        };
        Scaling {
            bscale,
            bzero,
            blank: if nan { extract_blank(cards) } else { None },
            raw_floats: !nan && !scaled,
        }
    }

    /// Converts big-endian pixels of `bitpix` into `dst`, one per pixel, in
    /// chunks (on all cores with the `parallel` feature).
    pub(crate) fn convert_be<T: Physical>(
        &self,
        bitpix: i64,
        raw: &[u8],
        dst: &mut [T],
    ) -> Result<()> {
        match bitpix {
            8 => self.be::<u8, T>(raw, dst),
            16 => self.be::<i16, T>(raw, dst),
            32 => self.be::<i32, T>(raw, dst),
            64 => self.be::<i64, T>(raw, dst),
            -32 => self.be::<f32, T>(raw, dst),
            -64 => self.be::<f64, T>(raw, dst),
            other => return Err(Error::InvalidBitpix(other)),
        }
        Ok(())
    }

    fn be<P: Raw, T: Physical>(&self, raw: &[u8], dst: &mut [T]) {
        crate::par::chunks_mut(dst, crate::par::PIXEL_CHUNK, |start, chunk| {
            let src = &raw[start * P::SIZE..(start + chunk.len()) * P::SIZE];
            for (o, b) in chunk.iter_mut().zip(src.chunks_exact(P::SIZE)) {
                *o = P::from_be(b).physical(self);
            }
        });
    }

    /// Converts `dst.len()` decoded pixels of `values`, from index `at`, into
    /// `dst`.
    pub(crate) fn convert<T: Physical>(&self, values: &ImageData, at: usize, dst: &mut [T]) {
        fn run<P: Raw, T: Physical>(s: &Scaling, src: &[P], dst: &mut [T]) {
            for (o, &p) in dst.iter_mut().zip(src) {
                *o = p.physical(s);
            }
        }
        let end = at + dst.len();
        match values {
            ImageData::U8(v) => run(self, &v[at..end], dst),
            ImageData::I16(v) => run(self, &v[at..end], dst),
            ImageData::I32(v) => run(self, &v[at..end], dst),
            ImageData::I64(v) => run(self, &v[at..end], dst),
            ImageData::F32(v) => run(self, &v[at..end], dst),
            ImageData::F64(v) => run(self, &v[at..end], dst),
        }
    }
}

/// A stored pixel type.
trait Raw: Copy + Send + Sync {
    const SIZE: usize;
    fn from_be(bytes: &[u8]) -> Self;
    fn physical<T: Physical>(self, s: &Scaling) -> T;
}

macro_rules! raw_int {
    ($($t:ty),*) => {$(
        impl Raw for $t {
            const SIZE: usize = core::mem::size_of::<$t>();
            #[inline]
            fn from_be(bytes: &[u8]) -> Self {
                <$t>::from_be_bytes(bytes.try_into().expect("pixel-sized chunk"))
            }
            #[inline]
            fn physical<T: Physical>(self, s: &Scaling) -> T {
                match s.blank {
                    Some(b) if self == b as $t => T::NAN,
                    _ => T::from_f64(s.bzero + s.bscale * self as f64),
                }
            }
        }
    )*};
}

raw_int!(u8, i16, i32, i64);

impl Raw for f32 {
    const SIZE: usize = 4;
    #[inline]
    fn from_be(bytes: &[u8]) -> Self {
        f32::from_be_bytes(bytes.try_into().expect("pixel-sized chunk"))
    }
    #[inline]
    fn physical<T: Physical>(self, s: &Scaling) -> T {
        if s.raw_floats {
            T::from_f32(self)
        } else if self.is_nan() {
            T::NAN
        } else {
            T::from_f64(s.bzero + s.bscale * self as f64)
        }
    }
}

impl Raw for f64 {
    const SIZE: usize = 8;
    #[inline]
    fn from_be(bytes: &[u8]) -> Self {
        f64::from_be_bytes(bytes.try_into().expect("pixel-sized chunk"))
    }
    #[inline]
    fn physical<T: Physical>(self, s: &Scaling) -> T {
        if s.raw_floats {
            T::from_f64(self)
        } else if self.is_nan() {
            T::NAN
        } else {
            T::from_f64(s.bzero + s.bscale * self)
        }
    }
}
