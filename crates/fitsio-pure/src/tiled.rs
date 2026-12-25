//! Tile-compressed image decompression for FITS.
//!
//! Supports RICE_1/RICE_ONE, GZIP_1, GZIP_2, HCOMPRESS_1, PLIO_1, and
//! NOCOMPRESS per the FITS tiled image compression convention.

use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;

use crate::endian::{read_f64_be, read_i32_be, read_i64_be};
use crate::error::{Error, Result};
use crate::hdu::{Hdu, HduInfo};
use crate::header::Card;
use crate::image::ImageData;
use crate::physical::for_each_run;
use crate::value::Value;

// ---------------------------------------------------------------------------
// Column layout helpers
// ---------------------------------------------------------------------------

/// A variable-length array column of the tile table.
struct HeapColumn {
    /// Byte offset of the descriptor within a table row.
    offset: usize,
    /// `Q` (64-bit) rather than `P` (32-bit) descriptor.
    wide: bool,
    /// Bytes per array element.
    elem_size: usize,
}

struct ColumnInfo {
    compressed_data: HeapColumn,
    /// cfitsio stores a tile it could not compress here, gzipped.
    gzip_data: Option<HeapColumn>,
    /// Pre-2011 cfitsio stored such a tile here, uncompressed.
    uncompressed_data: Option<HeapColumn>,
    zscale_offset: Option<usize>,
    zzero_offset: Option<usize>,
    zblank_offset: Option<usize>,
}

/// A numeric keyword's value, as `f64`.
fn card_float_value(cards: &[Card], keyword: &str) -> Option<f64> {
    cards.iter().find_map(|c| match c.value {
        Some(Value::Float(v)) if c.keyword_str() == keyword => Some(v),
        Some(Value::Integer(v)) if c.keyword_str() == keyword => Some(v as f64),
        _ => None,
    })
}

fn card_string_value(cards: &[Card], keyword: &str) -> Option<String> {
    cards.iter().find_map(|c| {
        if c.keyword_str() == keyword {
            match &c.value {
                Some(Value::String(s)) => Some(s.trim().into()),
                _ => None,
            }
        } else {
            None
        }
    })
}

/// Parse the binary table column layout to find the tile data columns and
/// the per-tile ZSCALE, ZZERO, and ZBLANK columns.
fn parse_column_layout(cards: &[Card], tfields: usize) -> Result<ColumnInfo> {
    use crate::bintable::BinaryColumnType;

    let mut columns = Vec::with_capacity(tfields);
    let mut offset = 0usize;
    for i in 1..=tfields {
        let name = card_string_value(cards, &alloc::format!("TTYPE{}", i)).unwrap_or_default();
        let tform = card_string_value(cards, &alloc::format!("TFORM{}", i))
            .ok_or(Error::InvalidHeader("missing TFORM in compressed image"))?;
        let (repeat, col_type) = crate::bintable::parse_tform_binary(&tform)?;
        let width = match col_type {
            BinaryColumnType::Bit => repeat.div_ceil(8),
            _ => repeat * crate::bintable::binary_type_byte_size(&col_type),
        };
        columns.push((name, offset, col_type));
        offset += width;
    }

    let find = |wanted: &str| columns.iter().find(|(name, ..)| name == wanted);
    let offset_of = |wanted: &str| find(wanted).map(|&(_, offset, _)| offset);
    let heap_column = |wanted: &str| -> Result<Option<HeapColumn>> {
        let Some((_, offset, col_type)) = find(wanted) else {
            return Ok(None);
        };
        let (wide, elem) = match col_type {
            BinaryColumnType::VarArrayP(elem) => (false, *elem),
            BinaryColumnType::VarArrayQ(elem) => (true, *elem),
            _ => {
                return Err(Error::InvalidHeader(
                    "tile data column is not a variable array",
                ))
            }
        };
        let elem_size = match elem {
            'B' => 1,
            'I' => 2,
            'J' | 'E' => 4,
            'K' | 'D' => 8,
            _ => return Err(Error::InvalidHeader("unsupported tile data element type")),
        };
        Ok(Some(HeapColumn {
            offset: *offset,
            wide,
            elem_size,
        }))
    };

    Ok(ColumnInfo {
        compressed_data: heap_column("COMPRESSED_DATA")?
            .ok_or(Error::InvalidHeader("missing COMPRESSED_DATA column"))?,
        gzip_data: heap_column("GZIP_COMPRESSED_DATA")?,
        uncompressed_data: heap_column("UNCOMPRESSED_DATA")?,
        zscale_offset: offset_of("ZSCALE"),
        zzero_offset: offset_of("ZZERO"),
        zblank_offset: offset_of("ZBLANK"),
    })
}

// ---------------------------------------------------------------------------
// P-descriptor / heap reading
// ---------------------------------------------------------------------------

/// Read a 32-bit P-descriptor: (element_count, heap_byte_offset).
fn read_p_descriptor(data: &[u8]) -> (usize, usize) {
    let count = read_i32_be(data) as u32 as usize;
    let offset = read_i32_be(&data[4..]) as u32 as usize;
    (count, offset)
}

/// Read a 64-bit Q-descriptor: (element_count, heap_byte_offset).
fn read_q_descriptor(data: &[u8]) -> (usize, usize) {
    let count = read_i64_be(data) as u64 as usize;
    let offset = read_i64_be(&data[8..]) as u64 as usize;
    (count, offset)
}

// ---------------------------------------------------------------------------
// Rice decompression
// ---------------------------------------------------------------------------

/// Position of the most significant 1-bit for each byte value 0..255.
const NONZERO_COUNT: [i32; 256] = [
    0, 1, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 4, 4, 4, 4, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5,
    6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6,
    7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
    7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
    8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8,
    8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8,
    8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8,
    8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8,
];

struct RiceParams {
    fsbits: i32,
    fsmax: i32,
    bbits: i32,
    bytes_per_val: usize,
}

impl RiceParams {
    fn for_bytepix(rice_bytepix: usize) -> Result<Self> {
        match rice_bytepix {
            1 => Ok(RiceParams {
                fsbits: 3,
                fsmax: 6,
                bbits: 8,
                bytes_per_val: 1,
            }),
            2 => Ok(RiceParams {
                fsbits: 4,
                fsmax: 14,
                bbits: 16,
                bytes_per_val: 2,
            }),
            4 => Ok(RiceParams {
                fsbits: 5,
                fsmax: 25,
                bbits: 32,
                bytes_per_val: 4,
            }),
            _ => Err(Error::UnsupportedCompression("unsupported Rice bytepix")),
        }
    }
}

/// Decompress Rice-encoded tile data into i32 pixel values.
fn rice_decompress(
    compressed: &[u8],
    num_pixels: usize,
    blocksize: usize,
    params: &RiceParams,
) -> Result<Vec<i32>> {
    if compressed.len() < params.bytes_per_val {
        return Err(Error::DecompressionError("Rice data too short"));
    }
    // Every block of `blocksize` pixels spends at least `fsbits` (3 or
    // more) bits on its code, so the data bounds the pixel count before the
    // output is allocated.
    let max_blocks = compressed.len().saturating_mul(8) / 3 + 1;
    if num_pixels > max_blocks.saturating_mul(blocksize.max(1)) {
        return Err(Error::DecompressionError(
            "Rice tile claims more pixels than its data can hold",
        ));
    }

    let mut output = Vec::new();
    output
        .try_reserve_exact(num_pixels)
        .map_err(|_| Error::InvalidHeader("image too large to allocate"))?;
    let mut pos = 0usize;

    // Read first pixel uncompressed (big-endian).
    // Unlike cfitsio which uses unsigned types, we track lastpix as i32.
    let lastpix: i32 = match params.bytes_per_val {
        1 => compressed[0] as i8 as i32,
        2 => {
            let v = ((compressed[0] as u16) << 8) | (compressed[1] as u16);
            v as i16 as i32
        }
        4 => read_i32_be(compressed),
        _ => return Err(Error::DecompressionError("unsupported Rice bytepix")),
    };
    pos += params.bytes_per_val;

    if num_pixels == 0 {
        return Ok(output);
    }
    if pos >= compressed.len() {
        output.resize(num_pixels, lastpix);
        return Ok(output);
    }

    // Initialize bit buffer
    let mut b: u32 = compressed[pos] as u32;
    pos += 1;
    // Reading past the end yields zero bits, as before, but fails the tile
    // afterwards, as cfitsio's end-of-stream check does.
    let mut overrun = false;
    let mut nbits: i32 = 8;
    let mut lastpix = lastpix;

    let nx = num_pixels as i32;
    let nblock = blocksize as i32;
    // Start at pixel 0 -- the first FS block includes pixel 0
    // which gets lastpix in the low-entropy case.
    let mut pixel_idx: i32 = 0;

    while pixel_idx < nx {
        let imax = (pixel_idx + nblock).min(nx);

        // Read FS value (fsbits bits)
        nbits -= params.fsbits;
        while nbits < 0 {
            if pos >= compressed.len() {
                overrun = true;
                b <<= 8;
            } else {
                b = (b << 8) | (compressed[pos] as u32);
                pos += 1;
            }
            nbits += 8;
        }
        let fs = ((b >> nbits) as i32) - 1;
        b &= (1u32 << nbits) - 1;

        if fs < 0 {
            // Low entropy: all diffs are 0, pixels identical to lastpix
            while pixel_idx < imax {
                output.push(lastpix);
                pixel_idx += 1;
            }
        } else if fs == params.fsmax {
            // High entropy: uncompressed differences (bbits per pixel)
            while pixel_idx < imax {
                // Read bbits bits
                let mut k = params.bbits - nbits;
                let mut diff = (b as u64) << k;

                k -= 8;
                while k >= 0 {
                    if pos < compressed.len() {
                        b = compressed[pos] as u32;
                        pos += 1;
                    } else {
                        overrun = true;
                        b = 0;
                    }
                    diff |= (b as u64) << k;
                    k -= 8;
                }

                if nbits > 0 {
                    if pos < compressed.len() {
                        b = compressed[pos] as u32;
                        pos += 1;
                    } else {
                        overrun = true;
                        b = 0;
                    }
                    diff |= (b >> (-k)) as u64;
                    b &= (1u32 << nbits) - 1;
                } else {
                    b = 0;
                }

                let mut diff = diff as u32;
                // Zigzag decode
                if (diff & 1) == 0 {
                    diff >>= 1;
                } else {
                    diff = !(diff >> 1);
                }
                lastpix = (diff as i32).wrapping_add(lastpix);
                output.push(lastpix);
                pixel_idx += 1;
            }
        } else {
            // Normal Rice encoding
            while pixel_idx < imax {
                // Count leading zeros
                while b == 0 {
                    nbits += 8;
                    if pos < compressed.len() {
                        b = compressed[pos] as u32;
                        pos += 1;
                    } else {
                        overrun = true;
                        b = 0;
                        break;
                    }
                }
                let nzero = nbits - NONZERO_COUNT[b as usize & 0xFF];
                nbits -= nzero + 1;
                if !(0..=31).contains(&nbits) {
                    // Data exhausted mid-stream; fill remaining with lastpix.
                    while pixel_idx < imax {
                        output.push(lastpix);
                        pixel_idx += 1;
                    }
                    break;
                }
                b ^= 1u32 << nbits;

                // Read fs trailing bits
                nbits -= fs;
                while nbits < 0 {
                    if pos < compressed.len() {
                        b = (b << 8) | (compressed[pos] as u32);
                        pos += 1;
                    } else {
                        overrun = true;
                        b <<= 8;
                    }
                    nbits += 8;
                }

                let mut diff = ((nzero as u32) << fs) | (b >> nbits);
                b &= (1u32 << nbits) - 1;

                // Zigzag decode
                if (diff & 1) == 0 {
                    diff >>= 1;
                } else {
                    diff = !(diff >> 1);
                }
                lastpix = (diff as i32).wrapping_add(lastpix);
                output.push(lastpix);
                pixel_idx += 1;
            }
        }
    }

    if overrun {
        return Err(Error::DecompressionError("truncated Rice data"));
    }
    Ok(output)
}

// ---------------------------------------------------------------------------
// GZIP decompression
// ---------------------------------------------------------------------------

/// Inflate gzip-compressed tile data.
fn gzip_decompress(compressed: &[u8]) -> Result<Vec<u8>> {
    // Try gzip format first (magic bytes 1f 8b), then zlib, then raw deflate.
    if crate::gzip::is_gzip(compressed) {
        return crate::gzip::decompress(compressed);
    }
    miniz_oxide::inflate::decompress_to_vec_zlib(compressed)
        .or_else(|_| miniz_oxide::inflate::decompress_to_vec(compressed))
        .map_err(|_| Error::DecompressionError("zlib/deflate inflate failed"))
}

/// Convert big-endian decompressed bytes to i16 values.
fn bytes_to_i16(data: &[u8]) -> Vec<i16> {
    data.chunks_exact(2)
        .map(|c| i16::from_be_bytes([c[0], c[1]]))
        .collect()
}

/// Convert big-endian decompressed bytes to i32 values.
fn bytes_to_i32(data: &[u8]) -> Vec<i32> {
    data.chunks_exact(4)
        .map(|c| i32::from_be_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Convert big-endian decompressed bytes to i64 values.
fn bytes_to_i64(data: &[u8]) -> Vec<i64> {
    data.chunks_exact(8)
        .map(|c| i64::from_be_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]))
        .collect()
}

/// Convert big-endian decompressed bytes to f32 values.
fn bytes_to_f32(data: &[u8]) -> Vec<f32> {
    data.chunks_exact(4)
        .map(|c| f32::from_be_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Convert big-endian decompressed bytes to f64 values.
fn bytes_to_f64(data: &[u8]) -> Vec<f64> {
    data.chunks_exact(8)
        .map(|c| f64::from_be_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]))
        .collect()
}

/// Undo GZIP_2 byte shuffling of `pixels` elements.
///
/// GZIP_2 stores the most significant byte of every element, then the next
/// byte plane, and so on. The element width is implied by the tile length.
fn unshuffle(data: &[u8], pixels: usize) -> Vec<u8> {
    if pixels == 0 || !data.len().is_multiple_of(pixels) {
        return data.to_vec();
    }
    let width = data.len() / pixels;
    let mut out = alloc::vec![0u8; data.len()];
    for (plane, bytes) in data.chunks_exact(pixels).enumerate() {
        for (i, &b) in bytes.iter().enumerate() {
            out[i * width + plane] = b;
        }
    }
    out
}

/// Tile codecs whose output is plain big-endian pixel bytes.
#[derive(Clone, Copy)]
enum ByteCodec {
    /// GZIP_1
    Gzip,
    /// GZIP_2: gzip over byte-shuffled pixels.
    ShuffledGzip,
    /// NOCOMPRESS: the tile is stored as-is.
    Raw,
}

impl ByteCodec {
    fn decode(self, tile: &[u8], pixels: usize) -> Result<Vec<u8>> {
        match self {
            ByteCodec::Gzip => gzip_decompress(tile),
            ByteCodec::ShuffledGzip => Ok(unshuffle(&gzip_decompress(tile)?, pixels)),
            ByteCodec::Raw => Ok(tile.to_vec()),
        }
    }
}

/// The pixel type of a compressed image's values, from `ZBITPIX`.
#[derive(Clone, Copy)]
enum Kind {
    U8,
    I16,
    I32,
    I64,
    F32,
    F64,
}

impl Kind {
    fn from_zbitpix(zbitpix: i64) -> Result<Self> {
        Ok(match zbitpix {
            8 => Kind::U8,
            16 => Kind::I16,
            32 => Kind::I32,
            64 => Kind::I64,
            -32 => Kind::F32,
            -64 => Kind::F64,
            other => return Err(Error::InvalidBitpix(other)),
        })
    }

    /// Big-endian bytes as pixels of this kind.
    fn decode_be(self, data: &[u8]) -> ImageData {
        match self {
            Kind::U8 => ImageData::U8(data.to_vec()),
            Kind::I16 => ImageData::I16(bytes_to_i16(data)),
            Kind::I32 => ImageData::I32(bytes_to_i32(data)),
            Kind::I64 => ImageData::I64(bytes_to_i64(data)),
            Kind::F32 => ImageData::F32(bytes_to_f32(data)),
            Kind::F64 => ImageData::F64(bytes_to_f64(data)),
        }
    }
}

/// `n` zeros, or an error rather than an abort when a header claims more
/// pixels than can be allocated. The memory comes zeroed from the allocator,
/// so pages a failed decode never reaches are never touched.
pub(crate) fn try_zeroed<T: bytemuck::Zeroable>(n: usize) -> Result<Vec<T>> {
    bytemuck::allocation::try_zeroed_vec(n)
        .map_err(|_| Error::InvalidHeader("image too large to allocate"))
}

/// The pixel count of compressed image `hdu`, after checking its geometry
/// against its tile table: `ZTILEn` must cut `ZNAXISn` into exactly as many
/// tiles as the table has rows. A header whose `ZNAXISn` was edited without
/// the table (or whose table was truncated) fails here, before anything is
/// allocated for it, rather than decoding into a mostly-fill image.
pub(crate) fn checked_pixels(hdu: &Hdu) -> Result<usize> {
    let HduInfo::CompressedImage {
        znaxes,
        ztile,
        naxis2,
        ..
    } = &hdu.info
    else {
        return Err(Error::InvalidHeader("not a compressed image HDU"));
    };
    if znaxes.is_empty() {
        return Ok(0);
    }
    let pixels = znaxes
        .iter()
        .try_fold(1usize, |acc, &n| acc.checked_mul(n))
        .ok_or(Error::InvalidHeader("ZNAXISn product overflows"))?;
    if pixels == 0 {
        return Ok(0);
    }
    let tiles = TileGrid::new(znaxes, ztile)
        .counts
        .iter()
        .try_fold(1usize, |acc, &c| acc.checked_mul(c));
    if tiles != Some(*naxis2) {
        return Err(Error::InvalidHeader(
            "tile count from ZNAXISn/ZTILEn does not match NAXIS2",
        ));
    }
    Ok(pixels)
}

/// A pixel type of a decoded tile, taken out of its [`ImageData`].
trait TileValue: Copy + Default + Send + Sync + bytemuck::Zeroable {
    fn take(values: ImageData) -> Option<Vec<Self>>;
}

macro_rules! tile_value {
    ($($t:ty => $variant:ident),* $(,)?) => {
        $(impl TileValue for $t {
            fn take(values: ImageData) -> Option<Vec<Self>> {
                match values {
                    ImageData::$variant(v) => Some(v),
                    _ => None,
                }
            }
        })*
    };
}

tile_value!(u8 => U8, i16 => I16, i32 => I32, i64 => I64, f32 => F32, f64 => F64);

// ---------------------------------------------------------------------------
// Tile geometry
// ---------------------------------------------------------------------------

/// The tile grid of a compressed image: how `ZTILEn` tiles the `ZNAXISn` image.
///
/// Tiles are stored one per binary-table row in raster order, fastest axis
/// first. A tile is a *rectangle* of the image, so reassembly is a 2-D scatter,
/// not an append: only when `ZTILE1 == ZNAXIS1` does a tile span whole image
/// rows and appending happen to give the right answer.
struct TileGrid {
    /// Image dimensions (`ZNAXISn`), fastest axis first.
    dims: Vec<usize>,
    /// Tile dimensions (`ZTILEn`), fastest axis first.
    tile: Vec<usize>,
    /// Number of tiles along each axis.
    counts: Vec<usize>,
}

impl TileGrid {
    fn new(dims: &[usize], tile: &[usize]) -> Self {
        // A missing or zero ZTILEn defaults to the full axis length, matching
        // the convention's "one tile spans the axis" reading.
        let tile: Vec<usize> = dims
            .iter()
            .enumerate()
            .map(|(i, &d)| match tile.get(i) {
                Some(&t) if t > 0 => t.min(d),
                _ => d,
            })
            .collect();
        let counts = dims
            .iter()
            .zip(&tile)
            .map(|(&d, &t)| d.div_ceil(t))
            .collect();
        Self {
            dims: dims.to_vec(),
            tile,
            counts,
        }
    }

    /// Total number of tiles in the grid.
    fn len(&self) -> usize {
        self.counts.iter().product()
    }

    /// Grid coordinate of tile `index`, fastest axis first.
    fn coord(&self, index: usize) -> Vec<usize> {
        let mut rest = index;
        self.counts
            .iter()
            .map(|&c| {
                let v = rest % c;
                rest /= c;
                v
            })
            .collect()
    }

    /// Extent of tile `index` along each axis. Edge tiles are *clipped* to the
    /// image, so they hold fewer pixels than `ZTILEn` implies.
    fn extent(&self, index: usize) -> Vec<usize> {
        let coord = self.coord(index);
        coord
            .iter()
            .enumerate()
            .map(|(ax, &c)| {
                let start = c * self.tile[ax];
                self.tile[ax].min(self.dims[ax].saturating_sub(start))
            })
            .collect()
    }

    /// Number of pixels actually stored in tile `index`.
    fn tile_pixels(&self, index: usize) -> usize {
        self.extent(index).iter().product()
    }

    /// Image coordinates of the first pixel of tile `index`.
    fn origin(&self, index: usize) -> Vec<usize> {
        self.coord(index)
            .iter()
            .zip(&self.tile)
            .map(|(&c, &t)| c * t)
            .collect()
    }

    /// Whether each tile holds any pixel of `runs`, each `(first pixel,
    /// count)` in the flat image and inside it.
    #[cfg(feature = "compat")]
    fn holding(&self, runs: &[(usize, usize)]) -> Vec<bool> {
        let mut holds = alloc::vec![false; self.len()];
        for &(first, count) in runs.iter().filter(|&&(_, count)| count > 0) {
            self.mark(self.dims.len() - 1, first..first + count, &mut holds);
        }
        holds
    }

    /// Mark in `holds`, the tiles of a slice of the image along its axes up to
    /// `ax`, those that hold any of `pixels`, which isn't empty.
    ///
    /// Whole slices along `ax` are marked together, so the cost depends on the
    /// tiles and not on the pixels, of which a header can claim any number.
    #[cfg(feature = "compat")]
    fn mark(&self, ax: usize, pixels: Range<usize>, holds: &mut [bool]) {
        let slice: usize = self.dims[..ax].iter().product();
        let slice_tiles: usize = self.counts[..ax].iter().product();
        let first_tile = |at: usize| at / self.tile[ax] * slice_tiles;
        let (first, last) = (pixels.start / slice, (pixels.end - 1) / slice);
        let (from, to) = (pixels.start % slice, (pixels.end - 1) % slice + 1);
        if ax == 0 {
            holds[first_tile(first)..first_tile(last) + 1].fill(true);
        } else if first == last {
            self.mark(ax - 1, from..to, &mut holds[first_tile(first)..]);
        } else {
            self.mark(ax - 1, from..slice, &mut holds[first_tile(first)..]);
            if last - first > 1 {
                holds[first_tile(first + 1)..first_tile(last - 1) + slice_tiles].fill(true);
            }
            self.mark(ax - 1, 0..to, &mut holds[first_tile(last)..]);
        }
    }

    /// The tiles overlapping the box `bounds`, in table order.
    fn overlapping(&self, bounds: &[Range<usize>]) -> Vec<usize> {
        if bounds.iter().any(|r| r.is_empty()) {
            return Vec::new();
        }
        let ranges: Vec<Range<usize>> = bounds
            .iter()
            .zip(&self.tile)
            .map(|(r, &t)| r.start / t..(r.end - 1) / t + 1)
            .collect();
        let mut tiles = Vec::new();
        let mut coord: Vec<usize> = ranges.iter().map(|r| r.start).collect();
        loop {
            let mut index = 0;
            for ax in (0..coord.len()).rev() {
                index = index * self.counts[ax] + coord[ax];
            }
            tiles.push(index);
            let mut ax = 0;
            loop {
                if ax == coord.len() {
                    return tiles;
                }
                coord[ax] += 1;
                if coord[ax] < ranges[ax].end {
                    break;
                }
                coord[ax] = ranges[ax].start;
                ax += 1;
            }
        }
    }

    /// The box `bounds` split into slabs, each a contiguous stretch of the
    /// box's flat pixels that its own tiles fill: one per tile coordinate
    /// along the slowest axis the box is longer than one pixel on.
    fn slabs(&self, bounds: &[Range<usize>]) -> Vec<Slab> {
        if bounds.is_empty() || bounds.iter().any(|r| r.is_empty()) {
            return Vec::new();
        }
        let axis = bounds.iter().rposition(|r| r.len() > 1).unwrap_or(0);
        let inner: usize = bounds[..axis].iter().map(|r| r.len()).product();
        let step = self.tile[axis];
        let mut slabs = Vec::new();
        let mut start = bounds[axis].start;
        while start < bounds[axis].end {
            let end = ((start / step + 1) * step).min(bounds[axis].end);
            let mut slab = bounds.to_vec();
            slab[axis] = start..end;
            slabs.push(Slab {
                len: inner * (end - start),
                rows: self.overlapping(&slab),
                bounds: slab,
            });
            start = end;
        }
        slabs
    }

    /// The output split into bands that tiles fill independently: one band
    /// per tile coordinate along the slowest axis longer than one pixel. A
    /// band is a contiguous slab of the image, and its tiles are consecutive
    /// rows of the table. Returns the pixels per band and the tiles per band.
    fn bands(&self) -> (usize, usize) {
        let Some(axis) = self.dims.iter().rposition(|&d| d > 1) else {
            return (
                self.dims.iter().product::<usize>().max(1),
                self.len().max(1),
            );
        };
        let stride: usize = self.dims[..axis].iter().product();
        let tiles: usize = self.counts[..axis].iter().product();
        ((self.tile[axis] * stride).max(1), tiles.max(1))
    }

    /// Scatter one decoded tile into `dst`, the part of the flat image buffer
    /// that starts at pixel `base` and holds the tile.
    ///
    /// The fastest axis of a tile is contiguous in both source and destination,
    /// so each tile row is a single copy; the loop walks the higher axes.
    fn blit<T: Copy>(&self, index: usize, src: &[T], dst: &mut [T], base: usize) {
        let coord = self.coord(index);
        let extent = self.extent(index);
        let run = extent[0].min(src.len());
        if run == 0 {
            return;
        }
        // Strides of the flat image buffer, fastest axis first.
        let mut strides = Vec::with_capacity(self.dims.len());
        let mut s = 1usize;
        for &d in &self.dims {
            strides.push(s);
            s *= d;
        }
        // Offset of the tile's origin in the image.
        let origin: usize = coord
            .iter()
            .enumerate()
            .map(|(ax, &c)| c * self.tile[ax] * strides[ax])
            .sum();

        let rows: usize = extent[1..].iter().product();
        let mut higher = alloc::vec![0usize; extent.len().saturating_sub(1)];
        for r in 0..rows {
            let src_off = r * extent[0];
            if src_off >= src.len() {
                break;
            }
            let dst_off = origin
                + higher
                    .iter()
                    .enumerate()
                    .map(|(i, &h)| h * strides[i + 1])
                    .sum::<usize>();
            let dst_off = dst_off - base;
            let n = run
                .min(src.len() - src_off)
                .min(dst.len().saturating_sub(dst_off));
            if n > 0 {
                dst[dst_off..dst_off + n].copy_from_slice(&src[src_off..src_off + n]);
            }
            // Odometer over the higher axes of this tile.
            for (i, h) in higher.iter_mut().enumerate() {
                *h += 1;
                if *h < extent[i + 1] {
                    break;
                }
                *h = 0;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Top-level decompression
// ---------------------------------------------------------------------------

/// Read and decompress a tile-compressed FITS image.
///
/// The HDU must have `HduInfo::CompressedImage`. This function extracts
/// each compressed tile from the binary table heap, decompresses it, and
/// reassembles the full image.
pub fn read_tiled_image(fits_data: &[u8], hdu: &Hdu) -> Result<ImageData> {
    let HduInfo::CompressedImage { zbitpix, .. } = &hdu.info else {
        return Err(Error::InvalidHeader("not a compressed image HDU"));
    };
    let kind = Kind::from_zbitpix(*zbitpix)?;
    if checked_pixels(hdu)? == 0 {
        return Ok(kind.decode_be(&[]));
    }

    let rows = in_data(fits_data, hdu.data_start, 0, Tiles::rows_len(hdu)?)?;
    let tiles = Tiles::new(hdu, rows)?;
    tiles.image(fits_data, &|_| true)
}

/// [`read_tiled_image`] of the pixels `runs`, each `(first pixel, count)` in
/// the flat image, decoding only the tiles that hold them: the other tiles'
/// pixels are zeros, for the caller not to use. `present(offset, len)` fails
/// if any of those bytes of the data unit, which hold a tile, aren't there.
#[cfg(feature = "compat")]
pub(crate) fn read_tiled_runs<E: From<Error>>(
    fits_data: &[u8],
    hdu: &Hdu,
    runs: &[(usize, usize)],
    present: impl Fn(usize, usize) -> core::result::Result<(), E>,
) -> core::result::Result<ImageData, E> {
    if checked_pixels(hdu)? == 0 {
        return Ok(read_tiled_image(fits_data, hdu)?);
    }
    let rows = in_data(fits_data, hdu.data_start, 0, Tiles::rows_len(hdu)?)?;
    let tiles = Tiles::new(hdu, rows)?;
    let wanted = tiles.grid.holding(runs);
    for row in (0..wanted.len()).filter(|&row| wanted[row]) {
        let span = tiles.span(row)?;
        present(span.offset, span.len)?;
    }
    Ok(tiles.image(fits_data, &|row| wanted[row])?)
}

/// `len` bytes at `offset` into the data unit that starts at `start`.
fn in_data(fits_data: &[u8], start: usize, offset: usize, len: usize) -> Result<&[u8]> {
    let from = start.checked_add(offset).ok_or(Error::UnexpectedEof)?;
    let to = from.checked_add(len).ok_or(Error::UnexpectedEof)?;
    fits_data.get(from..to).ok_or(Error::UnexpectedEof)
}

/// The bytes of a tile: given its table row, and its offset and length in the
/// data unit, the tile's bytes.
pub(crate) type TileBytes<'b> = dyn Fn(usize, usize, usize) -> Result<&'b [u8]> + Sync + 'b;

/// One slab of a region read: a contiguous stretch of the output (`len`
/// pixels, the box `bounds`) that the tiles at table rows `rows` fill.
pub(crate) struct Slab {
    bounds: Vec<Range<usize>>,
    pub(crate) len: usize,
    pub(crate) rows: Vec<usize>,
}

/// How a tile's compressed bytes decode.
enum Codec {
    Bytes(ByteCodec),
    Rice {
        params: RiceParams,
        blocksize: usize,
    },
    Hcompress {
        smooth: bool,
        /// Decode in 64-bit arithmetic.
        wide: bool,
        /// The range values are clipped to.
        range: Option<(i32, i32)>,
    },
    Plio {
        /// Subtracted from every decoded value.
        offset: i32,
    },
}

/// The column of the tile table a tile's bytes are in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TileColumn {
    Compressed,
    Uncompressed,
    Gzip,
}

/// Where one tile's bytes lie in the data unit.
#[derive(Clone, Copy)]
pub(crate) struct TileSpan {
    /// Offset from the start of the data unit.
    pub(crate) offset: usize,
    pub(crate) len: usize,
    column: TileColumn,
}

/// The tiles of a tile-compressed image, each decodable on its own from its
/// bytes, given the rows of the tile table.
pub(crate) struct Tiles<'a> {
    hdu: &'a Hdu,
    /// The table's rows: the first `NAXIS1 * NAXIS2` bytes of the data unit.
    rows: &'a [u8],
    grid: TileGrid,
    kind: Kind,
    naxis1: usize,
    naxis2: usize,
    /// Where the heap starts in the data unit.
    theap: usize,
    columns: ColumnInfo,
    codec: Codec,
    quantized: bool,
    dither: Dither,
}

impl<'a> Tiles<'a> {
    /// The length of the tile table's rows, which [`Tiles::new`] needs.
    pub(crate) fn rows_len(hdu: &Hdu) -> Result<usize> {
        match &hdu.info {
            HduInfo::CompressedImage { naxis1, naxis2, .. } => naxis1
                .checked_mul(*naxis2)
                .ok_or(Error::InvalidHeader("tile table too large")),
            _ => Err(Error::InvalidHeader("not a compressed image HDU")),
        }
    }

    /// The tiles of compressed image `hdu`, whose table rows are `rows`.
    pub(crate) fn new(hdu: &'a Hdu, rows: &'a [u8]) -> Result<Self> {
        let HduInfo::CompressedImage {
            zbitpix,
            znaxes,
            zcmptype,
            ztile,
            blocksize,
            rice_bytepix,
            naxis1,
            naxis2,
            tfields,
            ..
        } = &hdu.info
        else {
            return Err(Error::InvalidHeader("not a compressed image HDU"));
        };
        let zbitpix = *zbitpix;
        let kind = Kind::from_zbitpix(zbitpix)?;
        checked_pixels(hdu)?;
        let codec = match zcmptype.as_str() {
            "RICE_1" | "RICE_ONE" => Codec::Rice {
                params: RiceParams::for_bytepix(*rice_bytepix)?,
                blocksize: *blocksize,
            },
            "HCOMPRESS_1" => Codec::Hcompress {
                smooth: compression_parameter(&hdu.cards, "SMOOTH").unwrap_or(0) != 0,
                // cfitsio decodes 8- and 16-bit images in 32-bit arithmetic
                // and everything else in 64-bit.
                wide: !matches!(zbitpix, 8 | 16),
                // Lossy HCOMPRESS can decode just outside an 8- or 16-bit
                // range, near saturation. cfitsio clips those values to the
                // range rather than failing, so they must not wrap. RICE
                // relies on the wrap, so this stays here.
                range: match zbitpix {
                    8 => Some((0, u8::MAX as i32)),
                    16 => Some((i16::MIN as i32, i16::MAX as i32)),
                    _ => None,
                },
            },
            // cfitsio offsets unsigned 16-bit pixels by 32768 before PLIO
            // compression, because PLIO cannot encode negative values.
            "PLIO_1" => Codec::Plio {
                offset: if zbitpix == 16 && card_float_value(&hdu.cards, "BZERO") == Some(32768.0) {
                    32768
                } else {
                    0
                },
            },
            "GZIP_1" => Codec::Bytes(ByteCodec::Gzip),
            "GZIP_2" => Codec::Bytes(ByteCodec::ShuffledGzip),
            "NOCOMPRESS" => Codec::Bytes(ByteCodec::Raw),
            _ => return Err(Error::UnsupportedCompression("unrecognized ZCMPTYPE")),
        };
        let columns = parse_column_layout(&hdu.cards, *tfields)?;
        // A float image is quantized when it has ZSCALE and ZZERO, as
        // per-tile columns or, when constant, header keywords, unless
        // `ZQUANTIZ = 'NONE'` says the tiles hold the floats themselves.
        let quantized = (zbitpix == -32 || zbitpix == -64)
            && card_string_value(&hdu.cards, "ZQUANTIZ").as_deref() != Some("NONE")
            && (columns.zscale_offset.is_some()
                || card_float_value(&hdu.cards, "ZSCALE").is_some())
            && (columns.zzero_offset.is_some() || card_float_value(&hdu.cards, "ZZERO").is_some());
        if !quantized && zbitpix < 0 && !matches!(codec, Codec::Bytes(_)) {
            return Err(Error::DecompressionError(
                "floating-point tiles coded as integers need ZSCALE/ZZERO",
            ));
        }
        if rows.len() < Self::rows_len(hdu)? {
            return Err(Error::UnexpectedEof);
        }
        // The heap starts `THEAP` bytes into the data unit: right after the
        // rows unless a gap precedes it.
        let theap = match card_float_value(&hdu.cards, "THEAP") {
            Some(theap) if theap >= 0.0 => theap as usize,
            _ => naxis1 * naxis2,
        };
        Ok(Tiles {
            hdu,
            rows,
            grid: TileGrid::new(znaxes, ztile),
            kind,
            naxis1: *naxis1,
            naxis2: *naxis2,
            theap,
            columns,
            codec,
            quantized,
            dither: Dither::from_cards(&hdu.cards),
        })
    }

    /// Where the bytes of the tile at table row `row` are. A tile with an
    /// empty `COMPRESSED_DATA` entry is one cfitsio could not compress (e.g. a
    /// constant float tile), stored unquantized in a fallback column.
    pub(crate) fn span(&self, row: usize) -> Result<TileSpan> {
        if row >= self.naxis2 {
            return Err(Error::InvalidHeader("tile past the end of the table"));
        }
        let at = |column: &HeapColumn, which: TileColumn| -> Result<TileSpan> {
            let pos = row * self.naxis1 + column.offset;
            let desc = self
                .rows
                .get(pos..pos + if column.wide { 16 } else { 8 })
                .ok_or(Error::UnexpectedEof)?;
            let (count, heap_offset) = if column.wide {
                read_q_descriptor(desc)
            } else {
                read_p_descriptor(desc)
            };
            Ok(TileSpan {
                offset: self
                    .theap
                    .checked_add(heap_offset)
                    .ok_or(Error::UnexpectedEof)?,
                len: count
                    .checked_mul(column.elem_size)
                    .ok_or(Error::UnexpectedEof)?,
                column: which,
            })
        };
        let span = at(&self.columns.compressed_data, TileColumn::Compressed)?;
        if span.len > 0 {
            Ok(span)
        } else if let Some(column) = &self.columns.uncompressed_data {
            at(column, TileColumn::Uncompressed)
        } else if let Some(column) = &self.columns.gzip_data {
            at(column, TileColumn::Gzip)
        } else {
            Err(Error::DecompressionError("empty tile"))
        }
    }

    /// Decodes the tile at table row `row` into its pixels, in tile-local
    /// raster order.
    fn decode(&self, row: usize, bytes: &TileBytes<'_>) -> Result<ImageData> {
        let pixels = self.grid.tile_pixels(row);
        let span = self.span(row)?;
        let data = bytes(row, span.offset, span.len)?;
        let values = match span.column {
            TileColumn::Uncompressed => self.kind.decode_be(data),
            TileColumn::Gzip => self.kind.decode_be(&gzip_decompress(data)?),
            TileColumn::Compressed => self.decode_compressed(row, data, pixels)?,
        };
        // A tile short of its pixels would leave fill in the image.
        if crate::image::image_len(&values) != pixels {
            return Err(Error::DecompressionError(
                "tile holds the wrong number of pixels",
            ));
        }
        Ok(values)
    }

    fn decode_compressed(&self, row: usize, data: &[u8], pixels: usize) -> Result<ImageData> {
        let ints = match &self.codec {
            Codec::Bytes(codec) => {
                let raw = codec.decode(data, pixels)?;
                if self.quantized {
                    return Ok(self.dequantize(row, &quantized_ints(&raw, pixels)?));
                }
                // cfitsio may encode 8- and 16-bit GZIP tiles as i32; detect
                // by decompressed length and narrow, otherwise take the bytes
                // as they are.
                let wide = raw.len() == pixels * 4;
                return Ok(match self.kind {
                    Kind::U8 if wide => {
                        ImageData::U8(bytes_to_i32(&raw).iter().map(|&v| v as u8).collect())
                    }
                    Kind::I16 if wide => {
                        ImageData::I16(bytes_to_i32(&raw).iter().map(|&v| v as i16).collect())
                    }
                    kind => kind.decode_be(&raw),
                });
            }
            Codec::Rice { params, blocksize } => rice_decompress(data, pixels, *blocksize, params)?,
            Codec::Hcompress {
                smooth,
                wide,
                range,
            } => {
                let mut values = crate::hdecompress::decompress(data, pixels, *smooth, *wide)?;
                if let Some((lo, hi)) = *range {
                    values.iter_mut().for_each(|v| *v = (*v).clamp(lo, hi));
                }
                values
            }
            Codec::Plio { offset } => {
                let mut values = plio_decompress(data, pixels)?;
                values.iter_mut().for_each(|value| *value -= offset);
                values
            }
        };
        if self.quantized {
            return Ok(self.dequantize(row, &ints));
        }
        Ok(match self.kind {
            Kind::U8 => ImageData::U8(ints.iter().map(|&v| v as u8).collect()),
            Kind::I16 => ImageData::I16(ints.iter().map(|&v| v as i16).collect()),
            Kind::I64 => ImageData::I64(ints.iter().map(|&v| v as i64).collect()),
            // Unquantized float tiles were rejected in `new`.
            _ => ImageData::I32(ints),
        })
    }

    /// Restores the floats of a quantized tile.
    fn dequantize(&self, row: usize, ints: &[i32]) -> ImageData {
        let quant = TileQuant::read(
            &self.hdu.cards,
            &self.rows[row * self.naxis1..],
            &self.columns,
        );
        let values = self.dither.dequantize(row, ints, &quant);
        match self.kind {
            Kind::F32 => ImageData::F32(values.iter().map(|&v| v as f32).collect()),
            _ => ImageData::F64(values),
        }
    }

    /// The whole image, from the file's bytes, with the tiles at the table
    /// rows that aren't `wanted` left as zeros.
    fn image(
        &self,
        fits_data: &[u8],
        wanted: &(dyn Fn(usize) -> bool + Sync),
    ) -> Result<ImageData> {
        let start = self.hdu.data_start;
        let bytes = |_row: usize, offset: usize, len: usize| in_data(fits_data, start, offset, len);
        Ok(match self.kind {
            Kind::U8 => ImageData::U8(self.scatter(&bytes, wanted)?),
            Kind::I16 => ImageData::I16(self.scatter(&bytes, wanted)?),
            Kind::I32 => ImageData::I32(self.scatter(&bytes, wanted)?),
            Kind::I64 => ImageData::I64(self.scatter(&bytes, wanted)?),
            Kind::F32 => ImageData::F32(self.scatter(&bytes, wanted)?),
            Kind::F64 => ImageData::F64(self.scatter(&bytes, wanted)?),
        })
    }

    /// Decodes the tiles at the table rows `wanted` and scatters them into a
    /// flat image, zeros elsewhere.
    ///
    /// Reassembly is a scatter rather than an append because a tile is a
    /// rectangle: appending is only correct in the special case
    /// `ZTILE1 == ZNAXIS1`, where a tile happens to span whole image rows.
    fn scatter<T: TileValue>(
        &self,
        bytes: &TileBytes<'_>,
        wanted: &(dyn Fn(usize) -> bool + Sync),
    ) -> Result<Vec<T>> {
        let rows = self.grid.len();
        let mut output = try_zeroed(checked_pixels(self.hdu)?)?;
        // Each band of the output is filled by its own run of tiles, so bands
        // decode independently (in parallel with the `parallel` feature).
        let (band_len, tiles_per_band) = self.grid.bands();
        crate::par::try_chunks_mut(&mut output, band_len, |start, band| {
            let first = start / band_len * tiles_per_band;
            let band_rows = first..(first + tiles_per_band).min(rows);
            for row in band_rows.filter(|&row| wanted(row)) {
                let values = T::take(self.decode(row, bytes)?)
                    .ok_or(Error::DecompressionError("tile decoded to the wrong type"))?;
                self.grid.blit(row, &values, band, start);
            }
            Ok::<(), Error>(())
        })?;
        Ok(output)
    }

    /// The box `bounds` of the image as slabs, in output order, for
    /// [`Tiles::fill_slabs`].
    pub(crate) fn slabs(&self, bounds: &[Range<usize>]) -> Vec<Slab> {
        self.grid.slabs(bounds)
    }

    /// Fills `out`, the concatenated pixels of `slabs`, decoding each slab's
    /// tiles with `bytes` and writing their pixels with `put(tile, at, dst)`,
    /// which converts the `dst.len()` pixels of `tile` from index `at`.
    /// Slabs fill in parallel with the `parallel` feature.
    pub(crate) fn fill_slabs<T: Send>(
        &self,
        slabs: &[Slab],
        out: &mut [T],
        bytes: &TileBytes<'_>,
        put: &(dyn Fn(&ImageData, usize, &mut [T]) + Sync),
    ) -> Result<()> {
        let mut jobs = Vec::with_capacity(slabs.len());
        let mut rest = out;
        for slab in slabs {
            let (dst, tail) = core::mem::take(&mut rest).split_at_mut(slab.len);
            jobs.push((slab, dst));
            rest = tail;
        }
        crate::par::try_for_each(jobs, |(slab, dst)| {
            let starts: Vec<usize> = slab.bounds.iter().map(|r| r.start).collect();
            let lens: Vec<usize> = slab.bounds.iter().map(|r| r.len()).collect();
            for &row in &slab.rows {
                let values = self.decode(row, bytes)?;
                let origin = self.grid.origin(row);
                let extent = self.grid.extent(row);
                let rect: Vec<Range<usize>> = slab
                    .bounds
                    .iter()
                    .zip(origin.iter().zip(&extent))
                    .map(|(r, (&o, &e))| r.start.max(o)..r.end.min(o + e))
                    .collect();
                for_each_run(&rect, &origin, &extent, &starts, &lens, |src, at, len| {
                    put(&values, src, &mut dst[at..at + len]);
                    Ok(())
                })?;
            }
            Ok(())
        })
    }

    /// [`Tiles::fill_slabs`] over all of the box `bounds`.
    pub(crate) fn fill<T: Send>(
        &self,
        bounds: &[Range<usize>],
        out: &mut [T],
        bytes: &TileBytes<'_>,
        put: &(dyn Fn(&ImageData, usize, &mut [T]) + Sync),
    ) -> Result<()> {
        self.fill_slabs(&self.slabs(bounds), out, bytes, put)
    }
}

/// The header of the image that tile-compressed HDU `hdu` holds, as cfitsio
/// presents it when it decompresses one (`fits_img_decompress_header`), without
/// `END`.
///
/// The compressed HDU's header is the binary table's. Its cards are kept in
/// their order, except that:
/// - `ZSIMPLE`, `ZTENSION`, `ZBITPIX`, `ZNAXIS`, `ZNAXISn`, `ZEXTEND`,
///   `ZBLOCKED`, `ZPCOUNT` and `ZGCOUNT` become the image's own `SIMPLE`,
///   `XTENSION`, `BITPIX` and so on, and `ZHECKSUM`/`ZDATASUM` its
///   `CHECKSUM`/`DATASUM`;
/// - the table's structure (`XTENSION`, `BITPIX`, `NAXISn`, `PCOUNT`,
///   `GCOUNT`, `TFIELDS`, `TTYPEn`, `TFORMn`, `THEAP`), its checksums, and the
///   compression keywords (`ZIMAGE`, `ZCMPTYPE`, `ZTILEn`, `ZNAMEn`, `ZVALn`,
///   `ZQUANTIZ`, `ZDITHER0`, `ZBLANK`) are dropped;
/// - `EXTNAME = 'COMPRESSED_IMAGE'`, the name compressors give the table, is
///   dropped; any other `EXTNAME` is kept.
///
/// So an image compressed from a primary HDU (`ZSIMPLE`) gets a primary
/// header, and one from an extension (`ZTENSION`) an `IMAGE` extension
/// header: the header `funpack` writes for it. Without either, the image
/// becomes a primary HDU, as `funpack` writes it too: the header starts with
/// the cards cfitsio writes for a new primary image, from `ZBITPIX` and
/// `ZNAXISn`, and the `Z` cards that would give them are dropped.
pub fn uncompressed_header(hdu: &Hdu) -> Result<Vec<Card>> {
    let HduInfo::CompressedImage {
        zbitpix, znaxes, ..
    } = &hdu.info
    else {
        return Err(Error::InvalidHeader("not a compressed image HDU"));
    };
    let cards = || hdu.cards.iter().take_while(|c| c.keyword_str() != "END");
    let has = |keyword: &str| cards().any(|c| c.keyword_str() == keyword);
    let written = !has("ZSIMPLE") && !has("ZTENSION");
    let mut out = match written {
        true => primary_image_cards(*zbitpix, znaxes)?,
        false => Vec::new(),
    };
    for card in cards() {
        let keyword = card.keyword_str();
        match uncompressed_keyword(keyword) {
            Some(Some(_)) | Some(None) if written => {}
            Some(Some(renamed)) => {
                let mut card = card.clone();
                card.keyword = [b' '; 8];
                card.keyword[..renamed.len()].copy_from_slice(renamed.as_bytes());
                out.push(card);
            }
            Some(None) => {}
            None => {
                let compressed_name = matches!(
                    &card.value,
                    Some(Value::String(s)) if s.trim_end() == "COMPRESSED_IMAGE"
                );
                if !(keyword == "EXTNAME" && compressed_name) {
                    out.push(card.clone());
                }
            }
        }
    }
    Ok(out)
}

/// What cfitsio's `imcomp_copy_comp2img` makes of a compressed HDU's
/// `keyword`: `Some(Some(name))` to rename it, `Some(None)` to drop it, `None`
/// to keep it. The renamed `Z` keywords are the image's required ones, which
/// are dropped instead when they're written afresh.
fn uncompressed_keyword(keyword: &str) -> Option<Option<String>> {
    let indexed = |prefix: &str| {
        keyword
            .strip_prefix(prefix)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let renamed = match keyword {
        "ZSIMPLE" | "ZBITPIX" | "ZNAXIS" | "ZEXTEND" | "ZBLOCKED" | "ZPCOUNT" | "ZGCOUNT" => {
            Some(String::from(&keyword[1..]))
        }
        "ZTENSION" => Some(String::from("XTENSION")),
        "ZHECKSUM" => Some(String::from("CHECKSUM")),
        "ZDATASUM" => Some(String::from("DATASUM")),
        _ if indexed("ZNAXIS") => Some(String::from(&keyword[1..])),
        _ => None,
    };
    if renamed.is_some() {
        return Some(renamed);
    }
    let dropped = matches!(
        keyword,
        "XTENSION"
            | "BITPIX"
            | "NAXIS"
            | "PCOUNT"
            | "GCOUNT"
            | "TFIELDS"
            | "THEAP"
            | "ZIMAGE"
            | "ZQUANTIZ"
            | "ZDITHER0"
            | "ZCMPTYPE"
            | "ZBLANK"
            | "CHECKSUM"
            | "DATASUM"
    ) || ["NAXIS", "TTYPE", "TFORM", "ZTILE", "ZNAME", "ZVAL"]
        .iter()
        .any(|prefix| indexed(prefix));
    dropped.then_some(None)
}

/// The cards cfitsio writes for a new primary image (`ffcrim` into an empty
/// file).
fn primary_image_cards(bitpix: i64, naxes: &[usize]) -> Result<Vec<Card>> {
    let card = |keyword: &str, value: Value, comment: &str| -> Result<Card> {
        let mut card = Card::new(keyword, value)?;
        card.comment = Some(String::from(comment));
        Ok(card)
    };
    let mut cards = alloc::vec![
        card(
            "SIMPLE",
            Value::Logical(true),
            "file does conform to FITS standard"
        )?,
        card(
            "BITPIX",
            Value::Integer(bitpix),
            "number of bits per data pixel"
        )?,
        card(
            "NAXIS",
            Value::Integer(naxes.len() as i64),
            "number of data axes"
        )?,
    ];
    for (i, &len) in naxes.iter().enumerate() {
        cards.push(card(
            &alloc::format!("NAXIS{}", i + 1),
            Value::Integer(len as i64),
            &alloc::format!("length of data axis {}", i + 1),
        )?);
    }
    cards.push(card(
        "EXTEND",
        Value::Logical(true),
        "FITS dataset may contain extensions",
    )?);
    for text in crate::primary::FITS_DEFINITION_COMMENTS {
        cards.push(Card {
            keyword: *b"COMMENT ",
            value: None,
            comment: Some(String::from(text)),
        });
    }
    Ok(cards)
}

/// The value of the compression parameter named `name`: the `ZVALn` of the
/// `ZNAMEn` that names it. A logical is 1 or 0: astropy writes `SMOOTH` as
/// `T`, cfitsio as `1`.
fn compression_parameter(cards: &[Card], name: &str) -> Option<i64> {
    (1..=9).find_map(|n| {
        let named = card_string_value(cards, &alloc::format!("ZNAME{n}"))?;
        if !named.eq_ignore_ascii_case(name) {
            return None;
        }
        cards.iter().find_map(|c| match &c.value {
            Some(Value::Integer(v)) if c.keyword_str() == alloc::format!("ZVAL{n}") => Some(*v),
            Some(Value::Float(v)) if c.keyword_str() == alloc::format!("ZVAL{n}") => {
                Some(*v as i64)
            }
            Some(Value::Logical(v)) if c.keyword_str() == alloc::format!("ZVAL{n}") => {
                Some(i64::from(*v))
            }
            _ => None,
        })
    })
}

/// cfitsio's `pl_l2pi`: decode an IRAF PLIO line list, big-endian 16-bit
/// words, into `npix` pixels.
fn plio_decompress(data: &[u8], npix: usize) -> Result<Vec<i32>> {
    let bad = || Error::DecompressionError("bad PLIO_1 line list");
    let ll: Vec<i32> = data
        .chunks_exact(2)
        .map(|w| i32::from(i16::from_be_bytes([w[0], w[1]])))
        .collect();
    // 1-based, as the line list's own indices are.
    let word = |i: usize| {
        i.checked_sub(1)
            .and_then(|i| ll.get(i).copied())
            .ok_or_else(bad)
    };
    let (lllen, llfirt) = if word(3)? > 0 {
        (word(3)?, 4)
    } else {
        ((word(5)? << 15) + word(4)?, word(2)? + 1)
    };
    let mut px = try_zeroed(npix)?;
    if npix == 0 || lllen <= 0 {
        return Ok(px);
    }
    let (llfirt, lllen) = (usize::try_from(llfirt).map_err(|_| bad())?, lllen as usize);
    let xe = npix as i64;
    let (mut op, mut x1, mut pv) = (1i64, 1i64, 1i32);
    let mut set = |at: i64, v: i32| -> Result<()> {
        let slot = usize::try_from(at - 1)
            .ok()
            .and_then(|i| px.get_mut(i))
            .ok_or_else(bad)?;
        *slot = v;
        Ok(())
    };
    let mut skip = false;
    for ip in llfirt..=lllen {
        if skip {
            skip = false;
            continue;
        }
        let w = word(ip)?;
        let (opcode, data) = (w / 4096, w & 4095);
        match opcode {
            // A run of zeros (0), of the value (4), or of zeros ending in
            // the value (5).
            0 | 4 | 5 => {
                let x2 = x1 + i64::from(data) - 1;
                let i1 = x1.max(1);
                let i2 = x2.min(xe);
                let np = i2 - i1 + 1;
                if np > 0 {
                    let otop = op + np - 1;
                    for i in op..=otop {
                        set(i, if opcode == 4 { pv } else { 0 })?;
                    }
                    if opcode == 5 && i2 == x2 {
                        set(otop, pv)?;
                    }
                    op = otop + 1;
                }
                x1 = x2 + 1;
            }
            1 => {
                pv = (word(ip + 1)? << 12).wrapping_add(data);
                skip = true;
            }
            2 => pv = pv.wrapping_add(data),
            3 => pv = pv.wrapping_sub(data),
            // Change the value, then output one pixel of it.
            6 | 7 => {
                pv = if opcode == 6 {
                    pv.wrapping_add(data)
                } else {
                    pv.wrapping_sub(data)
                };
                if x1 >= 1 && x1 <= xe {
                    set(op, pv)?;
                    op += 1;
                }
                x1 += 1;
            }
            _ => {}
        }
        if x1 > xe {
            break;
        }
    }
    Ok(px)
}

/// The quantized integers of a gzip or uncompressed float tile of `pixels`
/// pixels: 32-bit as cfitsio writes them, or 16-bit as some writers do.
fn quantized_ints(raw: &[u8], pixels: usize) -> Result<Vec<i32>> {
    if raw.len() == pixels * 4 {
        Ok(bytes_to_i32(raw))
    } else if raw.len() == pixels * 2 {
        Ok(bytes_to_i16(raw).into_iter().map(i32::from).collect())
    } else {
        Err(Error::DecompressionError(
            "quantized tile's byte count doesn't match its pixels",
        ))
    }
}

/// Length of cfitsio's dither random table (`N_RANDOM`).
pub(crate) const N_RANDOM: usize = 10_000;

/// Quantized value that `SUBTRACTIVE_DITHER_2` reserves for an exact 0.0.
const ZERO_VALUE: i32 = -2_147_483_646;

/// How quantized floats were dithered, from `ZQUANTIZ` and `ZDITHER0`.
enum Dither {
    None,
    Subtractive {
        /// `ZDITHER0`, the 1-based seed of the first tile.
        seed: usize,
        /// `SUBTRACTIVE_DITHER_2`, which keeps exact zeros undithered.
        keep_zero: bool,
        table: Vec<f32>,
    },
}

impl Dither {
    fn from_cards(cards: &[Card]) -> Self {
        let method = card_string_value(cards, "ZQUANTIZ");
        let keep_zero = match method.as_deref() {
            Some("SUBTRACTIVE_DITHER_1") => false,
            Some("SUBTRACTIVE_DITHER_2") => true,
            _ => return Dither::None,
        };
        let seed = cards
            .iter()
            .find(|c| c.keyword_str() == "ZDITHER0")
            .and_then(|c| match c.value {
                Some(Value::Integer(n)) if n > 0 => Some(n as usize),
                _ => None,
            })
            .unwrap_or(1);
        Dither::Subtractive {
            seed,
            keep_zero,
            table: dither_table(),
        }
    }

    /// Restore physical values for one tile (0-based `tile`); null pixels
    /// become NaN.
    fn dequantize(&self, tile: usize, vals: &[i32], quant: &TileQuant) -> Vec<f64> {
        let &TileQuant { scale, zero, blank } = quant;
        match self {
            Dither::None => vals
                .iter()
                .map(|&iv| {
                    if Some(iv) == blank {
                        f64::NAN
                    } else {
                        zero + scale * iv as f64
                    }
                })
                .collect(),
            Dither::Subtractive {
                seed,
                keep_zero,
                table,
            } => {
                let mut iseed = (tile + seed - 1) % N_RANDOM;
                let mut next = (table[iseed] * 500.0) as usize;
                vals.iter()
                    .map(|&iv| {
                        let v = if Some(iv) == blank {
                            f64::NAN
                        } else if *keep_zero && iv == ZERO_VALUE {
                            0.0
                        } else {
                            (iv as f64 - table[next] as f64 + 0.5) * scale + zero
                        };
                        next += 1;
                        if next == N_RANDOM {
                            iseed = (iseed + 1) % N_RANDOM;
                            next = (table[iseed] * 500.0) as usize;
                        }
                        v
                    })
                    .collect()
            }
        }
    }
}

/// cfitsio's `fits_init_randoms`: a Park–Miller sequence scaled to (0, 1).
pub(crate) fn dither_table() -> Vec<f32> {
    let a = 16807.0f64;
    let m = 2_147_483_647.0f64;
    let mut seed = 1.0f64;
    (0..N_RANDOM)
        .map(|_| {
            let temp = a * seed;
            seed = temp - m * ((temp / m) as i64) as f64;
            (seed / m) as f32
        })
        .collect()
}

/// Per-tile quantization: ZSCALE, ZZERO, and the integer marking a null
/// pixel (the tile's `ZBLANK` column, else the `ZBLANK` header keyword).
struct TileQuant {
    scale: f64,
    zero: f64,
    blank: Option<i32>,
}

impl TileQuant {
    /// The quantization of the tile whose table row starts `row`.
    fn read(cards: &[Card], row: &[u8], col_info: &ColumnInfo) -> Self {
        let header_blank = cards.iter().find_map(|c| match c.value {
            Some(Value::Integer(n)) if c.keyword_str() == "ZBLANK" => Some(n as i32),
            _ => None,
        });
        // A column per tile, else a header keyword for every tile.
        let value = |column: Option<usize>, keyword: &str| match column {
            Some(offset) => read_f64_be(&row[offset..]),
            None => card_float_value(cards, keyword).unwrap_or(0.0),
        };
        TileQuant {
            scale: value(col_info.zscale_offset, "ZSCALE"),
            zero: value(col_info.zzero_offset, "ZZERO"),
            blank: col_info
                .zblank_offset
                .map(|off| read_i32_be(&row[off..]))
                .or(header_blank),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "compat")]
    #[test]
    fn runs_mark_the_tiles_that_hold_their_pixels() {
        let grids: [(&[usize], &[usize]); 5] = [
            (&[11], &[4]),
            (&[7, 5], &[3, 2]),
            (&[1, 6], &[1, 4]),
            (&[5, 4, 3], &[2, 3, 2]),
            (&[3, 1, 4, 2], &[3, 1, 3, 1]),
        ];
        for (dims, tile) in grids {
            let grid = TileGrid::new(dims, tile);
            let pixels: usize = dims.iter().product();
            let tile_of = |pixel: usize| {
                let (mut rest, mut stride, mut index) = (pixel, 1, 0);
                for ax in 0..dims.len() {
                    index += rest % dims[ax] / tile[ax] * stride;
                    rest /= dims[ax];
                    stride *= grid.counts[ax];
                }
                index
            };
            for first in 0..pixels {
                for count in 0..=pixels - first {
                    let mut expected = alloc::vec![false; grid.len()];
                    (first..first + count).for_each(|pixel| expected[tile_of(pixel)] = true);
                    let held = grid.holding(&[(first, count)]);
                    assert_eq!(held, expected, "{dims:?} {tile:?} {first} {count}");
                }
            }
        }
    }

    /// Walking the pixels a header claims would take hours.
    #[cfg(feature = "compat")]
    #[test]
    fn marking_tiles_costs_nothing_per_pixel_claimed() {
        const HUGE: usize = 1 << 50;
        for dims in [&[1, HUGE][..], &[1, 1, HUGE], &[2, HUGE, 2]] {
            let grid = TileGrid::new(dims, dims);
            let pixels = dims.iter().product();
            assert_eq!(grid.holding(&[(0, pixels)]), [true]);
            assert_eq!(grid.holding(&[(1, pixels - 1)]), [true]);
        }
    }

    #[test]
    fn test_rice_params() {
        let p8 = RiceParams::for_bytepix(1).unwrap();
        assert_eq!(p8.fsbits, 3);
        assert_eq!(p8.fsmax, 6);

        let p16 = RiceParams::for_bytepix(2).unwrap();
        assert_eq!(p16.fsbits, 4);
        assert_eq!(p16.fsmax, 14);

        let p32 = RiceParams::for_bytepix(4).unwrap();
        assert_eq!(p32.fsbits, 5);
        assert_eq!(p32.fsmax, 25);
    }

    #[test]
    fn test_p_descriptor() {
        let mut data = [0u8; 8];
        data[0..4].copy_from_slice(&100u32.to_be_bytes());
        data[4..8].copy_from_slice(&200u32.to_be_bytes());
        let (count, offset) = read_p_descriptor(&data);
        assert_eq!(count, 100);
        assert_eq!(offset, 200);
    }

    #[test]
    fn test_nonzero_count_table() {
        assert_eq!(NONZERO_COUNT[0], 0);
        assert_eq!(NONZERO_COUNT[1], 1);
        assert_eq!(NONZERO_COUNT[2], 2);
        assert_eq!(NONZERO_COUNT[3], 2);
        assert_eq!(NONZERO_COUNT[128], 8);
        assert_eq!(NONZERO_COUNT[255], 8);
    }

    #[test]
    fn test_rice_low_entropy() {
        // Construct a Rice-compressed stream: first pixel = 42 (i16),
        // then one block of all-zeros (fs = -1, encoded as fs+1 = 0).
        let params = RiceParams::for_bytepix(2).unwrap();
        let blocksize = 4;

        // First pixel: 42 as big-endian i16
        let mut data = vec![0u8, 42];
        // FS value: 0 means fs = -1 (low entropy). FSBITS=4 so we need 4 bits = 0000.
        // Pack 0000_0000 into one byte (the 4 fs bits are 0000, rest is padding)
        data.push(0x00);

        let result = rice_decompress(&data, 5, blocksize, &params).unwrap();
        assert_eq!(result, vec![42, 42, 42, 42, 42]);
    }

    #[test]
    fn test_dither_table_matches_cfitsio() {
        let table = dither_table();
        assert_eq!(table.len(), N_RANDOM);
        // cfitsio's fits_init_randoms checks that the 10000th seed is 1043618065.
        let last = (table[N_RANDOM - 1] as f64 * 2_147_483_647.0).round();
        assert!((last - 1_043_618_065.0).abs() < 256.0);
    }

    fn quantize_cards(method: &str, seed: i64) -> Vec<Card> {
        vec![
            Card {
                keyword: *b"ZQUANTIZ",
                value: Some(Value::String(method.into())),
                comment: None,
            },
            Card {
                keyword: *b"ZDITHER0",
                value: Some(Value::Integer(seed)),
                comment: None,
            },
        ]
    }

    #[test]
    fn test_dequantize_subtractive_dither_1() {
        let dither = Dither::from_cards(&quantize_cards("SUBTRACTIVE_DITHER_1", 3));
        let table = dither_table();
        // Tile 1 with ZDITHER0 = 3 starts at iseed = 3.
        let next = (table[3] * 500.0) as usize;
        let out = dither.dequantize(1, &[10, -4], &quant(2.0, 100.0, None));
        assert_eq!(out[0], (10.0 - table[next] as f64 + 0.5) * 2.0 + 100.0);
        assert_eq!(out[1], (-4.0 - table[next + 1] as f64 + 0.5) * 2.0 + 100.0);
    }

    #[test]
    fn test_dequantize_subtractive_dither_2_keeps_zero() {
        let dither = Dither::from_cards(&quantize_cards("SUBTRACTIVE_DITHER_2", 1));
        let out = dither.dequantize(0, &[ZERO_VALUE, 7], &quant(0.5, 10.0, None));
        assert_eq!(out[0], 0.0);
        assert_ne!(out[1], 10.0 + 0.5 * 7.0);
    }

    #[test]
    fn test_dequantize_no_dither() {
        let dither = Dither::from_cards(&quantize_cards("NO_DITHER", 1));
        assert_eq!(
            dither.dequantize(0, &[4], &quant(0.5, 10.0, None)),
            vec![12.0]
        );
    }

    #[test]
    fn test_dequantize_zblank_is_nan() {
        for method in ["NO_DITHER", "SUBTRACTIVE_DITHER_1", "SUBTRACTIVE_DITHER_2"] {
            let dither = Dither::from_cards(&quantize_cards(method, 1));
            let out = dither.dequantize(0, &[i32::MIN, 4], &quant(0.5, 10.0, Some(i32::MIN)));
            assert!(out[0].is_nan(), "{method}");
            assert!(out[1].is_finite(), "{method}");
        }
    }

    #[test]
    fn test_unshuffle() {
        // Two i16 values 0x0102, 0x0304 shuffled as MSBs then LSBs.
        assert_eq!(unshuffle(&[1, 3, 2, 4], 2), vec![1, 2, 3, 4]);
        // One i32 per pixel: four byte planes.
        let shuffled = [0xA0, 0xB0, 0xA1, 0xB1, 0xA2, 0xB2, 0xA3, 0xB3];
        assert_eq!(
            unshuffle(&shuffled, 2),
            vec![0xA0, 0xA1, 0xA2, 0xA3, 0xB0, 0xB1, 0xB2, 0xB3]
        );
        // One byte per pixel is the identity.
        assert_eq!(unshuffle(&[7, 8, 9], 3), vec![7, 8, 9]);
    }

    fn quant(scale: f64, zero: f64, blank: Option<i32>) -> TileQuant {
        TileQuant { scale, zero, blank }
    }

    fn string_card(keyword: &str, value: &str) -> Card {
        let mut kw = [b' '; 8];
        kw[..keyword.len()].copy_from_slice(keyword.as_bytes());
        Card {
            keyword: kw,
            value: Some(Value::String(value.into())),
            comment: None,
        }
    }

    fn integer_card(keyword: &str, value: i64) -> Card {
        let mut kw = [b' '; 8];
        kw[..keyword.len()].copy_from_slice(keyword.as_bytes());
        Card {
            keyword: kw,
            value: Some(Value::Integer(value)),
            comment: None,
        }
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        miniz_oxide::deflate::compress_to_vec_zlib(data, 6)
    }

    /// Build a one-tile-per-row compressed image HDU over `rows` of
    /// `(column name, tile bytes)` plus optional fixed ZSCALE/ZZERO columns.
    fn tiled_hdu(
        zcmptype: &str,
        zbitpix: i64,
        width: usize,
        heap_columns: &[(&str, &str)],
        rows: &[Vec<Vec<u8>>],
        quant: Option<(f64, f64)>,
        extra: Vec<Card>,
    ) -> (Vec<u8>, Hdu) {
        let mut cards = vec![
            string_card("ZQUANTIZ", "NO_DITHER"),
            integer_card("ZVAL1", 32),
            integer_card("ZVAL2", 4),
        ];
        cards.extend(extra);
        let mut naxis1 = 0;
        for (i, (name, tform)) in heap_columns.iter().enumerate() {
            cards.push(string_card(&alloc::format!("TTYPE{}", i + 1), name));
            cards.push(string_card(&alloc::format!("TFORM{}", i + 1), tform));
            naxis1 += 8;
        }
        let mut tfields = heap_columns.len();
        if quant.is_some() {
            for name in ["ZSCALE", "ZZERO"] {
                tfields += 1;
                cards.push(string_card(&alloc::format!("TTYPE{tfields}"), name));
                cards.push(string_card(&alloc::format!("TFORM{tfields}"), "1D"));
                naxis1 += 8;
            }
        }

        let mut table = Vec::new();
        let mut heap = Vec::new();
        for row in rows {
            for (bytes, (_, tform)) in row.iter().zip(heap_columns) {
                let elem = if tform.contains("PI") { 2 } else { 1 };
                table.extend_from_slice(&((bytes.len() / elem) as u32).to_be_bytes());
                table.extend_from_slice(&(heap.len() as u32).to_be_bytes());
                heap.extend_from_slice(bytes);
            }
            if let Some((scale, zero)) = quant {
                table.extend_from_slice(&scale.to_be_bytes());
                table.extend_from_slice(&zero.to_be_bytes());
            }
        }
        table.extend(heap);

        let hdu = Hdu {
            info: HduInfo::CompressedImage {
                zbitpix,
                znaxes: vec![width, rows.len()],
                zcmptype: zcmptype.into(),
                ztile: vec![width, 1],
                blocksize: 32,
                rice_bytepix: 4,
                naxis1,
                naxis2: rows.len(),
                pcount: 0,
                tfields,
            },
            header_start: 0,
            data_start: 0,
            data_len: table.len(),
            cards,
        };
        (table, hdu)
    }

    fn i16_be(vals: &[i16]) -> Vec<u8> {
        vals.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    fn plio_literal_tile(values: &[u16]) -> Vec<u8> {
        let mut words = vec![0i16, 0, 0];
        for value in values {
            words.extend_from_slice(&[
                0x1000 | (value & 0x0fff) as i16,
                (value >> 12) as i16,
                0x6000,
            ]);
        }
        words[2] = words.len() as i16;
        words.iter().flat_map(|word| word.to_be_bytes()).collect()
    }

    #[test]
    fn test_gzip2_unshuffles_i16() {
        let vals = [0x0102i16, -3, 0x7f00];
        let shuffled = unshuffle_inverse(&i16_be(&vals), 2);
        let (data, hdu) = tiled_hdu(
            "GZIP_2",
            16,
            3,
            &[("COMPRESSED_DATA", "1PB")],
            &[vec![gzip(&shuffled)]],
            None,
            vec![],
        );
        match read_tiled_image(&data, &hdu).unwrap() {
            ImageData::I16(v) => assert_eq!(v, vals),
            other => panic!("expected I16, got {other:?}"),
        }
    }

    /// GZIP_2's encoder: byte plane `k` of every element, in turn.
    fn unshuffle_inverse(data: &[u8], width: usize) -> Vec<u8> {
        (0..width)
            .flat_map(|k| data.iter().skip(k).step_by(width).copied())
            .collect()
    }

    #[test]
    fn test_nocompress_reads_raw_pixels() {
        let vals = [5i16, -6, 7, 300];
        let (data, hdu) = tiled_hdu(
            "NOCOMPRESS",
            16,
            2,
            &[("COMPRESSED_DATA", "1PB")],
            &[vec![i16_be(&vals[..2])], vec![i16_be(&vals[2..])]],
            None,
            vec![],
        );
        match read_tiled_image(&data, &hdu).unwrap() {
            ImageData::I16(v) => assert_eq!(v, vals),
            other => panic!("expected I16, got {other:?}"),
        }
    }

    #[test]
    fn test_plio_unsigned_16_undoes_cfitsio_offset() {
        let (data, hdu) = tiled_hdu(
            "PLIO_1",
            16,
            3,
            &[("COMPRESSED_DATA", "1PB")],
            &[vec![plio_literal_tile(&[0, 32768, u16::MAX])]],
            None,
            vec![integer_card("BZERO", 32768)],
        );

        match read_tiled_image(&data, &hdu).unwrap() {
            ImageData::I16(values) => assert_eq!(values, [i16::MIN, 0, i16::MAX]),
            other => panic!("expected I16, got {other:?}"),
        }

        let (data, hdu) = tiled_hdu(
            "PLIO_1",
            16,
            3,
            &[("COMPRESSED_DATA", "1PB")],
            &[vec![plio_literal_tile(&[0, 1000, 2000])]],
            None,
            vec![],
        );

        match read_tiled_image(&data, &hdu).unwrap() {
            ImageData::I16(values) => assert_eq!(values, [0, 1000, 2000]),
            other => panic!("expected I16, got {other:?}"),
        }
    }

    #[test]
    fn test_empty_tile_falls_back_to_gzip_column() {
        let pixels: Vec<u8> = [5.0f32, 5.0].iter().flat_map(|v| v.to_be_bytes()).collect();
        let (data, hdu) = tiled_hdu(
            "RICE_1",
            -32,
            2,
            &[("COMPRESSED_DATA", "1PB"), ("GZIP_COMPRESSED_DATA", "1PB")],
            &[vec![vec![], gzip(&pixels)]],
            Some((0.0, 0.0)),
            vec![],
        );
        match read_tiled_image(&data, &hdu).unwrap() {
            ImageData::F32(v) => assert_eq!(v, [5.0, 5.0]),
            other => panic!("expected F32, got {other:?}"),
        }
    }

    #[test]
    fn test_empty_tile_falls_back_to_uncompressed_column() {
        let (data, hdu) = tiled_hdu(
            "RICE_1",
            16,
            2,
            &[("COMPRESSED_DATA", "1PB"), ("UNCOMPRESSED_DATA", "1PI")],
            &[vec![vec![], i16_be(&[-9, 12])]],
            None,
            vec![],
        );
        match read_tiled_image(&data, &hdu).unwrap() {
            ImageData::I16(v) => assert_eq!(v, [-9, 12]),
            other => panic!("expected I16, got {other:?}"),
        }
    }

    #[test]
    fn test_empty_tile_without_fallback_is_an_error() {
        let (data, hdu) = tiled_hdu(
            "RICE_1",
            16,
            2,
            &[("COMPRESSED_DATA", "1PB")],
            &[vec![vec![]]],
            None,
            vec![],
        );
        assert!(matches!(
            read_tiled_image(&data, &hdu),
            Err(Error::DecompressionError(_))
        ));
    }

    #[test]
    fn test_header_zblank_reads_as_nan() {
        let ints: Vec<u8> = [i32::MIN, 4].iter().flat_map(|v| v.to_be_bytes()).collect();
        let (data, hdu) = tiled_hdu(
            "GZIP_1",
            -32,
            2,
            &[("COMPRESSED_DATA", "1PB")],
            &[vec![gzip(&ints)]],
            Some((0.5, 10.0)),
            vec![integer_card("ZBLANK", i32::MIN as i64)],
        );
        match read_tiled_image(&data, &hdu).unwrap() {
            ImageData::F32(v) => {
                assert!(v[0].is_nan());
                assert_eq!(v[1], 12.0);
            }
            other => panic!("expected F32, got {other:?}"),
        }
    }

    /// An image compressed from an extension gets its own extension header:
    /// the `Z` cards renamed, the table's and the compression's dropped, and
    /// everything else kept in order (#201).
    #[test]
    fn test_uncompressed_header_of_a_compressed_extension() {
        let (_, mut hdu) = tiled_hdu(
            "RICE_1",
            16,
            2,
            &[("COMPRESSED_DATA", "1PB")],
            &[vec![vec![]]],
            None,
            vec![],
        );
        let structure = [
            string_card("XTENSION", "BINTABLE"),
            integer_card("BITPIX", 8),
            integer_card("NAXIS", 2),
            integer_card("NAXIS1", 8),
            integer_card("NAXIS2", 1),
            integer_card("PCOUNT", 0),
            integer_card("GCOUNT", 1),
            integer_card("TFIELDS", 1),
            string_card("ZCMPTYPE", "RICE_1"),
            integer_card("ZTILE1", 2),
        ];
        hdu.cards.splice(0..0, structure);
        hdu.cards.extend([
            string_card("ZTENSION", "IMAGE"),
            integer_card("ZBITPIX", 16),
            integer_card("ZNAXIS", 2),
            integer_card("ZNAXIS1", 2),
            integer_card("ZNAXIS2", 1),
            integer_card("ZPCOUNT", 0),
            integer_card("ZGCOUNT", 1),
            string_card("EXTNAME", "SCI"),
            string_card("OBJECT", "M13"),
            string_card("ZHECKSUM", "abc"),
            string_card("CHECKSUM", "def"),
            Card {
                keyword: *b"END     ",
                value: None,
                comment: None,
            },
        ]);
        let header = uncompressed_header(&hdu).unwrap();
        let keywords: Vec<&str> = header.iter().map(Card::keyword_str).collect();
        assert_eq!(
            keywords,
            [
                "XTENSION", "BITPIX", "NAXIS", "NAXIS1", "NAXIS2", "PCOUNT", "GCOUNT", "EXTNAME",
                "OBJECT", "CHECKSUM"
            ]
        );
        assert_eq!(header[0].value, Some(Value::String("IMAGE".into())));
        assert_eq!(header[1].value, Some(Value::Integer(16)));
        assert_eq!(header[9].value, Some(Value::String("abc".into())));
    }

    /// Without `ZSIMPLE` or `ZTENSION`, the image gets a new primary header,
    /// and `EXTNAME = 'COMPRESSED_IMAGE'` goes; a plain image isn't
    /// compressed.
    #[test]
    fn test_uncompressed_header_without_zsimple_or_ztension() {
        let (_, mut hdu) = tiled_hdu(
            "GZIP_1",
            -32,
            3,
            &[("COMPRESSED_DATA", "1PB")],
            &[vec![vec![]], vec![vec![]]],
            None,
            vec![
                string_card("EXTNAME", "COMPRESSED_IMAGE"),
                integer_card("ZBITPIX", -32),
                string_card("OBSERVER", "Hubble"),
            ],
        );
        let header = uncompressed_header(&hdu).unwrap();
        let keywords: Vec<&str> = header.iter().map(Card::keyword_str).collect();
        assert_eq!(
            keywords,
            [
                "SIMPLE", "BITPIX", "NAXIS", "NAXIS1", "NAXIS2", "EXTEND", "COMMENT", "COMMENT",
                "OBSERVER"
            ]
        );
        assert_eq!(header[1].value, Some(Value::Integer(-32)));
        assert_eq!(header[3].value, Some(Value::Integer(3)));
        assert_eq!(header[4].value, Some(Value::Integer(2)));

        hdu.info = HduInfo::Primary {
            bitpix: 8,
            naxes: Vec::new(),
        };
        assert!(uncompressed_header(&hdu).is_err());
    }

    /// Tiles are read from where `THEAP` puts the heap, past a gap after the
    /// rows, not from right after the rows (#204).
    #[test]
    fn test_tiles_are_read_from_the_heap_theap_points_at() {
        let rows: Vec<Vec<Vec<u8>>> = [[1i16, -2], [300, 4]]
            .iter()
            .map(|row| vec![gzip(&i16_be(row))])
            .collect();
        let (table, mut hdu) = tiled_hdu(
            "GZIP_1",
            16,
            2,
            &[("COMPRESSED_DATA", "1PB")],
            &rows,
            None,
            vec![],
        );
        // Junk where the heap would be without THEAP, then the heap.
        let rows_len = 8 * rows.len();
        let gap = [0xab; 24];
        let data = [&table[..rows_len], &gap, &table[rows_len..]].concat();
        hdu.cards
            .push(integer_card("THEAP", (rows_len + gap.len()) as i64));
        hdu.data_len = data.len();
        match read_tiled_image(&data, &hdu).unwrap() {
            ImageData::I16(v) => assert_eq!(v, [1, -2, 300, 4]),
            other => panic!("expected I16, got {other:?}"),
        }
    }

    #[test]
    fn test_unsupported_codecs_are_named() {
        let (data, hdu) = tiled_hdu(
            "RICE_2",
            16,
            1,
            &[("COMPRESSED_DATA", "1PB")],
            &[vec![vec![0, 1]]],
            None,
            vec![],
        );
        match read_tiled_image(&data, &hdu) {
            Err(Error::UnsupportedCompression(m)) => assert_eq!(m, "unrecognized ZCMPTYPE"),
            other => panic!("expected UnsupportedCompression, got {other:?}"),
        }
    }

    #[test]
    fn test_corrupt_hcompress_and_plio_tiles_are_errors() {
        for (zcmptype, tile) in [
            ("HCOMPRESS_1", vec![0u8, 1]),
            // Magic and a header claiming a 3x5 tile for a 1-pixel image.
            (
                "HCOMPRESS_1",
                [
                    &[0xDD, 0x99][..],
                    &3i32.to_be_bytes(),
                    &5i32.to_be_bytes(),
                    &[0; 15],
                ]
                .concat(),
            ),
            ("PLIO_1", vec![0u8, 1]),
        ] {
            let (data, hdu) = tiled_hdu(
                zcmptype,
                16,
                1,
                &[("COMPRESSED_DATA", "1PB")],
                &[vec![tile]],
                None,
                vec![],
            );
            match read_tiled_image(&data, &hdu) {
                Err(Error::DecompressionError(_)) => {}
                other => panic!("{zcmptype}: expected DecompressionError, got {other:?}"),
            }
        }
    }
}
