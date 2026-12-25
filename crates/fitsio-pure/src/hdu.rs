use alloc::string::String;
use alloc::vec::Vec;

use crate::block::{padded_byte_len, BLOCK_SIZE};
use crate::error::{Error, Result};
use crate::header::{header_byte_len, parse_header_blocks, Card};
use crate::value::Value;

/// Describes the kind and shape of data in a single HDU.
#[derive(Debug, Clone, PartialEq)]
pub enum HduInfo {
    /// Primary HDU containing image data.
    Primary {
        /// BITPIX value (8, 16, 32, 64, -32, -64).
        bitpix: i64,
        /// Axis dimensions (NAXIS1, NAXIS2, ...).
        naxes: Vec<usize>,
    },
    /// Image extension (XTENSION = 'IMAGE').
    Image {
        /// BITPIX value.
        bitpix: i64,
        /// Axis dimensions.
        naxes: Vec<usize>,
    },
    /// ASCII table extension (XTENSION = 'TABLE').
    AsciiTable {
        /// Row width in bytes.
        naxis1: usize,
        /// Number of rows.
        naxis2: usize,
        /// Number of columns.
        tfields: usize,
    },
    /// Binary table extension (XTENSION = 'BINTABLE').
    BinaryTable {
        /// Row width in bytes.
        naxis1: usize,
        /// Number of rows.
        naxis2: usize,
        /// Size of the variable-length array heap in bytes.
        pcount: usize,
        /// Number of columns.
        tfields: usize,
    },
    /// Random groups structure (primary HDU with GROUPS=T, NAXIS1=0).
    RandomGroups {
        /// BITPIX value.
        bitpix: i64,
        /// Group dimensions (NAXIS2..NAXISm, excluding NAXIS1=0).
        naxes: Vec<usize>,
        /// Number of parameters per group.
        pcount: usize,
        /// Number of groups.
        gcount: usize,
    },
    /// Tile-compressed image stored as a binary table (ZIMAGE=T).
    CompressedImage {
        /// Original image BITPIX before compression.
        zbitpix: i64,
        /// Original image dimensions.
        znaxes: Vec<usize>,
        /// Compression algorithm name (e.g. "RICE_1", "GZIP_1").
        zcmptype: String,
        /// Tile dimensions for compression.
        ztile: Vec<usize>,
        /// Rice compression block size (ZVAL1).
        blocksize: usize,
        /// Rice bytes per pixel (ZVAL2).
        rice_bytepix: usize,
        /// Underlying binary table row width.
        naxis1: usize,
        /// Underlying binary table row count (number of tiles).
        naxis2: usize,
        /// Heap size for variable-length compressed data.
        pcount: usize,
        /// Number of columns in the underlying binary table.
        tfields: usize,
    },
}

/// A single Header Data Unit parsed from a FITS byte stream.
#[derive(Debug, Clone)]
pub struct Hdu {
    /// Parsed metadata describing the HDU type and shape.
    pub info: HduInfo,
    /// Byte offset where the header begins in the FITS stream.
    pub header_start: usize,
    /// Byte offset where the data segment begins.
    pub data_start: usize,
    /// Length of the data segment in bytes (unpadded).
    pub data_len: usize,
    /// All header cards parsed from this HDU.
    pub cards: Vec<Card>,
}

/// A collection of HDUs parsed from a complete FITS file.
#[derive(Debug, Clone)]
pub struct FitsData {
    /// All HDUs in the file, with the primary HDU at index 0.
    pub hdus: Vec<Hdu>,
}

impl Hdu {
    /// Build an HDU from header cards a caller has parsed itself, for
    /// decoding a data unit with [`crate::image::read_image_data`] and the
    /// other readers without parsing the whole file with [`parse_fits`].
    ///
    /// `header_start` and `data_start` are byte offsets into the buffer the
    /// readers are given; for a bare data unit `data_start` is 0. The HDU's
    /// shape and data size come from the cards, as `parse_fits` derives them;
    /// an extension without `PCOUNT` or `GCOUNT`, as hand-built test headers
    /// often are, reads them as 0 and 1. An `END` card is optional.
    pub fn from_cards(cards: Vec<Card>, header_start: usize, data_start: usize) -> Result<Hdu> {
        let is_primary = is_primary_hdu(&cards);
        let defaults = [("PCOUNT", 0), ("GCOUNT", 1)]
            .into_iter()
            .filter(|(key, _)| !is_primary && card_integer_value(&cards, key).is_none())
            .map(|(key, value)| Card::new(key, Value::Integer(value)))
            .collect::<Result<Vec<Card>>>()?;
        let (info, data_len) = if defaults.is_empty() {
            (
                parse_hdu_info(&cards, is_primary)?,
                compute_data_byte_len(&cards, is_primary)?,
            )
        } else {
            let mut full = cards.clone();
            full.extend(defaults);
            (
                parse_hdu_info(&full, is_primary)?,
                compute_data_byte_len(&full, is_primary)?,
            )
        };
        Ok(Hdu {
            info,
            header_start,
            data_start,
            data_len,
            cards,
        })
    }
}

impl FitsData {
    /// Returns the primary (first) HDU.
    pub fn primary(&self) -> &Hdu {
        &self.hdus[0]
    }

    /// Returns the HDU at the given index, or `None` if out of bounds.
    pub fn get(&self, index: usize) -> Option<&Hdu> {
        self.hdus.get(index)
    }

    /// Finds the first HDU whose EXTNAME matches `name`.
    pub fn find_by_name(&self, name: &str) -> Option<&Hdu> {
        self.hdus.iter().find(|hdu| {
            card_string_value(&hdu.cards, "EXTNAME")
                .map(|s| s == name)
                .unwrap_or(false)
        })
    }

    /// Finds the first HDU holding an image with pixels: a primary or `IMAGE`
    /// extension with every `NAXISn` above zero, or a tile-compressed image.
    /// An empty primary followed by image extensions gives the first
    /// extension.
    pub fn first_image(&self) -> Option<&Hdu> {
        self.hdus.iter().find(|hdu| holds_image(hdu))
    }

    /// Returns the number of HDUs.
    pub fn len(&self) -> usize {
        self.hdus.len()
    }

    /// Returns `true` if the file contains no HDUs.
    pub fn is_empty(&self) -> bool {
        self.hdus.is_empty()
    }

    /// Iterates over all HDUs in order.
    pub fn iter(&self) -> impl Iterator<Item = &Hdu> {
        self.hdus.iter()
    }
}

/// Whether `hdu` holds an image with pixels, as [`FitsData::first_image`]
/// looks for.
pub(crate) fn holds_image(hdu: &Hdu) -> bool {
    match &hdu.info {
        HduInfo::Primary { naxes, .. }
        | HduInfo::Image { naxes, .. }
        | HduInfo::CompressedImage { znaxes: naxes, .. } => {
            !naxes.is_empty() && naxes.iter().all(|&n| n > 0)
        }
        _ => false,
    }
}

fn card_integer_value(cards: &[Card], keyword: &str) -> Option<i64> {
    cards.iter().find_map(|c| {
        if c.keyword_str() == keyword {
            match &c.value {
                Some(Value::Integer(n)) => Some(*n),
                _ => None,
            }
        } else {
            None
        }
    })
}

const NEGATIVE_COUNT: Error =
    Error::InvalidHeader("NAXIS, NAXISn, PCOUNT, GCOUNT, TFIELDS or a Z- count is negative");

/// A count from a structural keyword (`NAXISn`, `PCOUNT`, `GCOUNT`,
/// `TFIELDS`, …): `missing` when the card is absent, an error when negative.
fn card_count(cards: &[Card], keyword: &str, missing: &'static str) -> Result<usize> {
    let n = card_integer_value(cards, keyword).ok_or(Error::MissingKeyword(missing))?;
    usize::try_from(n).map_err(|_| NEGATIVE_COUNT)
}

/// [`card_count`] with `default` for an absent card.
fn card_count_or(cards: &[Card], keyword: &str, default: usize) -> Result<usize> {
    match card_integer_value(cards, keyword) {
        Some(n) => usize::try_from(n).map_err(|_| NEGATIVE_COUNT),
        None => Ok(default),
    }
}

/// `NAXIS` or `ZNAXIS`: 0 to 999, as the standard allows.
fn card_naxis(cards: &[Card], keyword: &'static str) -> Result<usize> {
    let naxis = card_count(cards, keyword, keyword)?;
    if naxis > 999 {
        return Err(Error::InvalidHeader("NAXIS is more than 999"));
    }
    Ok(naxis)
}

/// The `NAXISn` (or `ZNAXISn`) lengths for `n` from 1 to `naxis`.
fn card_axes(
    cards: &[Card],
    prefix: &str,
    naxis: usize,
    missing: &'static str,
) -> Result<Vec<usize>> {
    (1..=naxis)
        .map(|i| card_count(cards, &alloc::format!("{prefix}{i}"), missing))
        .collect()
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

fn card_logical_value(cards: &[Card], keyword: &str) -> Option<bool> {
    cards.iter().find_map(|c| {
        if c.keyword_str() == keyword {
            match &c.value {
                Some(Value::Logical(b)) => Some(*b),
                _ => None,
            }
        } else {
            None
        }
    })
}

pub(crate) fn is_primary_hdu(cards: &[Card]) -> bool {
    cards
        .first()
        .map(|c| c.keyword_str() == "SIMPLE")
        .unwrap_or(false)
}

pub(crate) fn compute_data_byte_len(cards: &[Card], is_primary: bool) -> Result<usize> {
    let bitpix = card_integer_value(cards, "BITPIX").ok_or(Error::MissingKeyword("BITPIX"))?;
    let naxis = card_naxis(cards, "NAXIS")?;

    if naxis == 0 {
        return Ok(0);
    }

    let bytes_per_value = (bitpix.unsigned_abs() as usize) / 8;

    let dims = card_axes(cards, "NAXIS", naxis, "NAXISn")?;

    // Random groups: primary HDU with NAXIS1=0 and GROUPS=T
    if is_primary && dims[0] == 0 && card_logical_value(cards, "GROUPS") == Some(true) {
        let pcount = card_count(cards, "PCOUNT", "PCOUNT")?;
        let gcount = card_count(cards, "GCOUNT", "GCOUNT")?;

        // Product of NAXIS2 * NAXIS3 * ... * NAXISm
        let mut product: usize = 1;
        for &d in &dims[1..] {
            product = product
                .checked_mul(d)
                .ok_or(Error::InvalidHeader("NAXIS overflow"))?;
        }

        // Nbytes = bytes_per_value * GCOUNT * (PCOUNT + product)
        let group_size = pcount
            .checked_add(product)
            .ok_or(Error::InvalidHeader("random groups size overflow"))?;
        let data_bytes = bytes_per_value
            .checked_mul(gcount)
            .ok_or(Error::InvalidHeader("random groups size overflow"))?
            .checked_mul(group_size)
            .ok_or(Error::InvalidHeader("random groups size overflow"))?;
        return Ok(data_bytes);
    }

    let total_pixels: usize = dims
        .iter()
        .try_fold(1usize, |acc, &d| acc.checked_mul(d))
        .ok_or(Error::InvalidHeader("pixel count overflow"))?;

    let pcount = if is_primary {
        0
    } else {
        card_count_or(cards, "PCOUNT", 0)?
    };

    let gcount = if is_primary {
        1
    } else {
        let g = card_count_or(cards, "GCOUNT", 1)?;
        if g == 0 {
            1
        } else {
            g
        }
    };

    let data_bytes = gcount
        .checked_mul(
            total_pixels
                .checked_mul(bytes_per_value)
                .ok_or(Error::InvalidHeader("data size overflow"))?,
        )
        .ok_or(Error::InvalidHeader("data size overflow"))?
        .checked_add(
            gcount
                .checked_mul(pcount)
                .ok_or(Error::InvalidHeader("data size overflow"))?,
        )
        .ok_or(Error::InvalidHeader("data size overflow"))?;

    Ok(data_bytes)
}

pub(crate) fn parse_hdu_info(cards: &[Card], is_primary: bool) -> Result<HduInfo> {
    if is_primary {
        let bitpix = card_integer_value(cards, "BITPIX").ok_or(Error::MissingKeyword("BITPIX"))?;
        let naxis = card_naxis(cards, "NAXIS")?;
        let naxes = card_axes(cards, "NAXIS", naxis, "NAXISn")?;

        if naxis > 0 && naxes[0] == 0 && card_logical_value(cards, "GROUPS") == Some(true) {
            let pcount = card_count(cards, "PCOUNT", "PCOUNT")?;
            let gcount = card_count(cards, "GCOUNT", "GCOUNT")?;
            return Ok(HduInfo::RandomGroups {
                bitpix,
                naxes: naxes[1..].to_vec(),
                pcount,
                gcount,
            });
        }

        return Ok(HduInfo::Primary { bitpix, naxes });
    }

    let xtension = card_string_value(cards, "XTENSION").ok_or(Error::MissingKeyword("XTENSION"))?;
    match xtension.as_str() {
        "IMAGE" => {
            let bitpix =
                card_integer_value(cards, "BITPIX").ok_or(Error::MissingKeyword("BITPIX"))?;
            let naxis = card_naxis(cards, "NAXIS")?;
            let naxes = card_axes(cards, "NAXIS", naxis, "NAXISn")?;
            Ok(HduInfo::Image { bitpix, naxes })
        }
        "TABLE" => {
            let naxis1 = card_count(cards, "NAXIS1", "NAXIS1")?;
            let naxis2 = card_count(cards, "NAXIS2", "NAXIS2")?;
            let tfields = card_count(cards, "TFIELDS", "TFIELDS")?;
            Ok(HduInfo::AsciiTable {
                naxis1,
                naxis2,
                tfields,
            })
        }
        "BINTABLE" => {
            let naxis1 = card_count(cards, "NAXIS1", "NAXIS1")?;
            let naxis2 = card_count(cards, "NAXIS2", "NAXIS2")?;
            let pcount = card_count(cards, "PCOUNT", "PCOUNT")?;
            let tfields = card_count(cards, "TFIELDS", "TFIELDS")?;

            if card_logical_value(cards, "ZIMAGE") == Some(true) {
                let zbitpix =
                    card_integer_value(cards, "ZBITPIX").ok_or(Error::MissingKeyword("ZBITPIX"))?;
                let znaxis = card_naxis(cards, "ZNAXIS")?;
                let znaxes = card_axes(cards, "ZNAXIS", znaxis, "ZNAXISn")?;
                let zcmptype = card_string_value(cards, "ZCMPTYPE")
                    .ok_or(Error::MissingKeyword("ZCMPTYPE"))?;
                let mut ztile = Vec::with_capacity(znaxis);
                for i in 1..=znaxis {
                    let kw = alloc::format!("ZTILE{}", i);
                    let default = if i == 1 && !znaxes.is_empty() {
                        znaxes[0]
                    } else {
                        1
                    };
                    ztile.push(card_count_or(cards, &kw, default)?);
                }
                let mut blocksize = card_count_or(cards, "ZVAL1", 32)?;
                let mut rice_bytepix = card_count_or(cards, "ZVAL2", 4)?;
                // cfitsio compatibility: if blocksize < 16 and bytepix > 8, values are swapped
                if blocksize < 16 && rice_bytepix > 8 {
                    core::mem::swap(&mut blocksize, &mut rice_bytepix);
                }
                return Ok(HduInfo::CompressedImage {
                    zbitpix,
                    znaxes,
                    zcmptype,
                    ztile,
                    blocksize,
                    rice_bytepix,
                    naxis1,
                    naxis2,
                    pcount,
                    tfields,
                });
            }

            Ok(HduInfo::BinaryTable {
                naxis1,
                naxis2,
                pcount,
                tfields,
            })
        }
        other => Err(Error::UnsupportedExtension(
            if other.starts_with("A3DTABLE") {
                "A3DTABLE"
            } else if other.starts_with("FOREIGN") {
                "FOREIGN"
            } else {
                "unknown XTENSION"
            },
        )),
    }
}

/// Parse a complete FITS byte stream into a [`FitsData`] containing all HDUs.
pub fn parse_fits(data: &[u8]) -> Result<FitsData> {
    parse_fits_headers(data.len(), |offset, buf| {
        buf.copy_from_slice(&data[offset..offset + buf.len()]);
        Ok(())
    })
}

/// Parse the HDUs of a FITS file `len` bytes long, reading only its headers.
///
/// `read_at(offset, buf)` fills `buf` with the bytes at `offset`; it is only
/// asked for whole header blocks inside the file, so a file on disk can be
/// parsed without reading its data units. The result is the same as
/// [`parse_fits`] on the whole file.
pub fn parse_fits_headers<R>(len: usize, read_at: R) -> Result<FitsData>
where
    R: FnMut(usize, &mut [u8]) -> Result<()>,
{
    let parsed = parse_cut_fits_headers(len, read_at)?;
    match parsed.hdus.last() {
        Some(last) if last.data_len > 0 && last.data_start + last.data_len > len => {
            Err(Error::UnexpectedEof)
        }
        _ => Ok(parsed),
    }
}

/// [`parse_fits_headers`] of a file that may end before its last HDU's data
/// unit does. That HDU is found like any other, so its `data_len` can run
/// past the end of the file.
pub(crate) fn parse_cut_fits_headers<R>(len: usize, read_at: R) -> Result<FitsData>
where
    R: FnMut(usize, &mut [u8]) -> Result<()>,
{
    let hdus = walk_headers(len, read_at, |header| {
        Ok((parse_header_blocks(header)?, ()))
    })?;
    Ok(FitsData {
        hdus: hdus.into_iter().map(|(hdu, ())| hdu).collect(),
    })
}

/// Where an HDU lies in a file and what it holds, from a skim of its header.
#[cfg(feature = "compat")]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HduSpan {
    pub(crate) info: HduInfo,
    pub(crate) header_start: usize,
    pub(crate) data_start: usize,
    pub(crate) data_len: usize,
    /// [`header_hash`] of the header's bytes, `header_start..data_start`.
    pub(crate) header_hash: u64,
}

/// [`parse_cut_fits_headers`], decoding only the cards that say where each HDU
/// lies and what it holds: the same HDUs, offsets and [`HduInfo`]s, and the
/// same errors, without each header's other cards.
#[cfg(feature = "compat")]
pub(crate) fn scan_fits_headers<R>(len: usize, read_at: R) -> Result<Vec<HduSpan>>
where
    R: FnMut(usize, &mut [u8]) -> Result<()>,
{
    let hdus = walk_headers(len, read_at, |header| {
        Ok((
            crate::header::skim_header_blocks(header)?,
            header_hash(header),
        ))
    })?;
    Ok(hdus
        .into_iter()
        .map(|(hdu, header_hash)| HduSpan {
            info: hdu.info,
            header_start: hdu.header_start,
            data_start: hdu.data_start,
            data_len: hdu.data_len,
            header_hash,
        })
        .collect())
}

/// A 64-bit hash of a header's bytes, to tell whether it changed, eight
/// bytes at a time (as `FxHash` mixes them).
#[cfg(feature = "compat")]
pub(crate) fn header_hash(header: &[u8]) -> u64 {
    let mix =
        |hash: u64, word: u64| (hash.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
    let words = header.chunks_exact(8);
    let mut tail = [0u8; 8];
    tail[..words.remainder().len()].copy_from_slice(words.remainder());
    let hash = words.fold(header.len() as u64, |hash, word| {
        mix(hash, u64::from_le_bytes(word.try_into().expect("8 bytes")))
    });
    mix(hash, u64::from_le_bytes(tail))
}

/// Walks the HDUs of a FITS file `len` bytes long, header by header, with
/// `decode` reading each header's cards (and anything else wanted from its
/// bytes). Which HDUs a file has, and which headers are errors, are decided
/// here, from what `decode` gives. Only the last HDU's data unit can run past
/// the end of the file.
fn walk_headers<R, D, T>(len: usize, mut read_at: R, mut decode: D) -> Result<Vec<(Hdu, T)>>
where
    R: FnMut(usize, &mut [u8]) -> Result<()>,
    D: FnMut(&[u8]) -> Result<(Vec<Card>, T)>,
{
    if len < BLOCK_SIZE {
        return Err(Error::UnexpectedEof);
    }

    let mut hdus: Vec<(Hdu, T)> = Vec::new();
    let mut offset: usize = 0;
    let mut header_data = Vec::new();

    while len - offset >= BLOCK_SIZE {
        // Read whole blocks until one holds the END card.
        header_data.clear();
        let mut found_end = false;
        while !found_end && len - offset - header_data.len() >= BLOCK_SIZE {
            let block_start = header_data.len();
            header_data.resize(block_start + BLOCK_SIZE, 0);
            read_at(offset + block_start, &mut header_data[block_start..])?;
            found_end = header_byte_len(&header_data[block_start..]).is_ok();
        }
        if !found_end {
            if !hdus.is_empty() {
                break;
            }
            return Err(Error::UnexpectedEof);
        }
        let (hdu, extra) = match read_hdu(&header_data, offset, hdus.is_empty(), &mut decode) {
            Ok(read) => read,
            Err(_) if !hdus.is_empty() => break,
            Err(e) => return Err(e),
        };

        // The last block's padding may be missing: many real-world files
        // (HiPS tiles from Aladin/Hipsgen) omit it.
        offset = hdu.data_start + padded_byte_len(hdu.data_len);
        hdus.push((hdu, extra));
        if offset >= len {
            break;
        }
    }

    if hdus.is_empty() {
        return Err(Error::InvalidHeader("no valid HDUs found"));
    }

    Ok(hdus)
}

/// The HDU whose header, up to the end of the block with its `END` card, is
/// `header`, at `offset` of a file whose `first` HDU it is or isn't.
fn read_hdu<D, T>(header: &[u8], offset: usize, first: bool, mut decode: D) -> Result<(Hdu, T)>
where
    D: FnMut(&[u8]) -> Result<(Vec<Card>, T)>,
{
    let (cards, extra) = decode(header)?;
    let is_primary = first && is_primary_hdu(&cards);
    if first && !is_primary {
        return Err(Error::InvalidHeader("first HDU must be primary"));
    }
    let info = parse_hdu_info(&cards, is_primary)?;
    let data_start = offset + header.len();
    let data_len = compute_data_byte_len(&cards, is_primary)?;
    // So that offsets into the data unit and its padding can't overflow.
    data_len
        .checked_next_multiple_of(BLOCK_SIZE)
        .and_then(|padded| padded.checked_add(data_start))
        .ok_or(Error::InvalidHeader("data size overflow"))?;
    let hdu = Hdu {
        info,
        header_start: offset,
        data_start,
        data_len,
        cards,
    };
    Ok((hdu, extra))
}

/// The HDU [`parse_fits_headers`] finds at `offset` of a file with `header`
/// written there, if it is one and `header` is the whole of its header.
#[cfg(feature = "compat")]
pub(crate) fn hdu_of_header(header: &[u8], offset: usize, first: bool) -> Option<Hdu> {
    if header_byte_len(header).ok()? != header.len() {
        return None;
    }
    let decode = |header: &[u8]| Ok((parse_header_blocks(header)?, ()));
    read_hdu(header, offset, first, decode)
        .ok()
        .map(|(hdu, ())| hdu)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::BLOCK_SIZE;
    use crate::header::{serialize_header, Card};
    use crate::value::Value;
    use alloc::string::String;
    use alloc::vec;

    fn make_keyword(name: &str) -> [u8; 8] {
        let mut k = [b' '; 8];
        let bytes = name.as_bytes();
        let len = bytes.len().min(8);
        k[..len].copy_from_slice(&bytes[..len]);
        k
    }

    fn card(keyword: &str, value: Value) -> Card {
        Card {
            keyword: make_keyword(keyword),
            value: Some(value),
            comment: None,
        }
    }

    fn primary_header_naxis0() -> Vec<Card> {
        vec![
            card("SIMPLE", Value::Logical(true)),
            card("BITPIX", Value::Integer(8)),
            card("NAXIS", Value::Integer(0)),
        ]
    }

    fn primary_header_image(bitpix: i64, dims: &[usize]) -> Vec<Card> {
        let mut cards = vec![
            card("SIMPLE", Value::Logical(true)),
            card("BITPIX", Value::Integer(bitpix)),
            card("NAXIS", Value::Integer(dims.len() as i64)),
        ];
        for (i, &d) in dims.iter().enumerate() {
            let kw = alloc::format!("NAXIS{}", i + 1);
            cards.push(card(&kw, Value::Integer(d as i64)));
        }
        cards
    }

    fn image_extension_header(bitpix: i64, dims: &[usize], extname: Option<&str>) -> Vec<Card> {
        let mut cards = vec![
            card("XTENSION", Value::String(String::from("IMAGE"))),
            card("BITPIX", Value::Integer(bitpix)),
            card("NAXIS", Value::Integer(dims.len() as i64)),
        ];
        for (i, &d) in dims.iter().enumerate() {
            let kw = alloc::format!("NAXIS{}", i + 1);
            cards.push(card(&kw, Value::Integer(d as i64)));
        }
        cards.push(card("PCOUNT", Value::Integer(0)));
        cards.push(card("GCOUNT", Value::Integer(1)));
        if let Some(name) = extname {
            cards.push(card("EXTNAME", Value::String(String::from(name))));
        }
        cards
    }

    fn bintable_extension_header(
        naxis1: usize,
        naxis2: usize,
        pcount: usize,
        tfields: usize,
        extname: Option<&str>,
    ) -> Vec<Card> {
        let mut cards = vec![
            card("XTENSION", Value::String(String::from("BINTABLE"))),
            card("BITPIX", Value::Integer(8)),
            card("NAXIS", Value::Integer(2)),
            card("NAXIS1", Value::Integer(naxis1 as i64)),
            card("NAXIS2", Value::Integer(naxis2 as i64)),
            card("PCOUNT", Value::Integer(pcount as i64)),
            card("GCOUNT", Value::Integer(1)),
            card("TFIELDS", Value::Integer(tfields as i64)),
        ];
        if let Some(name) = extname {
            cards.push(card("EXTNAME", Value::String(String::from(name))));
        }
        cards
    }

    fn build_fits_bytes(header_cards: &[Card], data_bytes: usize) -> Vec<u8> {
        let header = serialize_header(header_cards).unwrap();
        let padded_data = padded_byte_len(data_bytes);
        let mut result = Vec::with_capacity(header.len() + padded_data);
        result.extend_from_slice(&header);
        result.resize(header.len() + padded_data, 0u8);
        result
    }

    #[test]
    fn parse_minimal_primary_naxis0() {
        let cards = primary_header_naxis0();
        let data = build_fits_bytes(&cards, 0);
        let fits = parse_fits(&data).unwrap();

        assert_eq!(fits.len(), 1);
        assert!(!fits.is_empty());
        let primary = fits.primary();
        assert_eq!(primary.header_start, 0);
        assert_eq!(primary.data_start, BLOCK_SIZE);
        assert_eq!(primary.data_len, 0);
        match &primary.info {
            HduInfo::Primary { bitpix, naxes } => {
                assert_eq!(*bitpix, 8);
                assert!(naxes.is_empty());
            }
            other => panic!("Expected Primary, got {:?}", other),
        }
    }

    #[test]
    fn parse_primary_with_image_data() {
        let dims = [100, 200];
        let bitpix: i64 = 16;
        let cards = primary_header_image(bitpix, &dims);
        let data_bytes = 100 * 200 * 2; // 16 bits = 2 bytes per pixel
        let data = build_fits_bytes(&cards, data_bytes);
        let fits = parse_fits(&data).unwrap();

        assert_eq!(fits.len(), 1);
        let primary = fits.primary();
        assert_eq!(primary.data_len, data_bytes);
        assert_eq!(primary.header_start, 0);
        assert_eq!(primary.data_start, BLOCK_SIZE);
        match &primary.info {
            HduInfo::Primary { bitpix, naxes } => {
                assert_eq!(*bitpix, 16);
                assert_eq!(naxes, &[100, 200]);
            }
            other => panic!("Expected Primary, got {:?}", other),
        }
    }

    #[test]
    fn parse_primary_32bit_float_image() {
        let dims = [10, 10];
        let bitpix: i64 = -32;
        let cards = primary_header_image(bitpix, &dims);
        let data_bytes = 10 * 10 * 4;
        let data = build_fits_bytes(&cards, data_bytes);
        let fits = parse_fits(&data).unwrap();

        let primary = fits.primary();
        assert_eq!(primary.data_len, 400);
        match &primary.info {
            HduInfo::Primary { bitpix, naxes } => {
                assert_eq!(*bitpix, -32);
                assert_eq!(naxes, &[10, 10]);
            }
            other => panic!("Expected Primary, got {:?}", other),
        }
    }

    #[test]
    fn parse_multi_extension_fits() {
        let primary_cards = primary_header_naxis0();
        let ext_cards = image_extension_header(16, &[64, 64], Some("SCI"));

        let primary_header = serialize_header(&primary_cards).unwrap();
        let ext_header = serialize_header(&ext_cards).unwrap();
        let ext_data_bytes = 64 * 64 * 2;
        let ext_data_padded = padded_byte_len(ext_data_bytes);

        let mut data = Vec::new();
        data.extend_from_slice(&primary_header);
        data.extend_from_slice(&ext_header);
        data.resize(data.len() + ext_data_padded, 0u8);

        let fits = parse_fits(&data).unwrap();
        assert_eq!(fits.len(), 2);

        let primary = fits.primary();
        assert_eq!(primary.data_len, 0);
        match &primary.info {
            HduInfo::Primary { bitpix, naxes } => {
                assert_eq!(*bitpix, 8);
                assert!(naxes.is_empty());
            }
            other => panic!("Expected Primary, got {:?}", other),
        }

        let ext = fits.get(1).unwrap();
        assert_eq!(ext.data_len, ext_data_bytes);
        match &ext.info {
            HduInfo::Image { bitpix, naxes } => {
                assert_eq!(*bitpix, 16);
                assert_eq!(naxes, &[64, 64]);
            }
            other => panic!("Expected Image, got {:?}", other),
        }
    }

    #[test]
    fn find_by_name_lookup() {
        let primary_cards = primary_header_naxis0();
        let ext1_cards = image_extension_header(-32, &[32, 32], Some("SCI"));
        let ext2_cards = image_extension_header(16, &[10, 10], Some("ERR"));

        let primary_header = serialize_header(&primary_cards).unwrap();
        let ext1_header = serialize_header(&ext1_cards).unwrap();
        let ext1_data_bytes = 32 * 32 * 4;
        let ext1_data_padded = padded_byte_len(ext1_data_bytes);
        let ext2_header = serialize_header(&ext2_cards).unwrap();
        let ext2_data_bytes = 10 * 10 * 2;
        let ext2_data_padded = padded_byte_len(ext2_data_bytes);

        let mut data = Vec::new();
        data.extend_from_slice(&primary_header);
        data.extend_from_slice(&ext1_header);
        data.resize(data.len() + ext1_data_padded, 0u8);
        data.extend_from_slice(&ext2_header);
        data.resize(data.len() + ext2_data_padded, 0u8);

        let fits = parse_fits(&data).unwrap();
        assert_eq!(fits.len(), 3);

        let sci = fits.find_by_name("SCI").unwrap();
        match &sci.info {
            HduInfo::Image { bitpix, naxes } => {
                assert_eq!(*bitpix, -32);
                assert_eq!(naxes, &[32, 32]);
            }
            other => panic!("Expected Image, got {:?}", other),
        }

        let err = fits.find_by_name("ERR").unwrap();
        match &err.info {
            HduInfo::Image { bitpix, naxes } => {
                assert_eq!(*bitpix, 16);
                assert_eq!(naxes, &[10, 10]);
            }
            other => panic!("Expected Image, got {:?}", other),
        }

        assert!(fits.find_by_name("MISSING").is_none());
    }

    #[test]
    fn correct_byte_offsets() {
        let primary_cards = primary_header_image(8, &[100]);
        let primary_header = serialize_header(&primary_cards).unwrap();
        let primary_data_bytes = 100;
        let primary_data_padded = padded_byte_len(primary_data_bytes);

        let ext_cards = image_extension_header(-64, &[50], None);
        let ext_header = serialize_header(&ext_cards).unwrap();
        let ext_data_bytes = 50 * 8;
        let ext_data_padded = padded_byte_len(ext_data_bytes);

        let mut data = Vec::new();
        data.extend_from_slice(&primary_header);
        data.resize(data.len() + primary_data_padded, 0u8);
        data.extend_from_slice(&ext_header);
        data.resize(data.len() + ext_data_padded, 0u8);

        let fits = parse_fits(&data).unwrap();
        assert_eq!(fits.len(), 2);

        let p = fits.primary();
        assert_eq!(p.header_start, 0);
        assert_eq!(p.data_start, primary_header.len());
        assert_eq!(p.data_len, primary_data_bytes);

        let ext = fits.get(1).unwrap();
        let expected_ext_header_start = primary_header.len() + primary_data_padded;
        assert_eq!(ext.header_start, expected_ext_header_start);
        assert_eq!(ext.data_start, expected_ext_header_start + ext_header.len());
        assert_eq!(ext.data_len, ext_data_bytes);
    }

    #[test]
    fn data_length_calculation_naxis0() {
        let cards = primary_header_naxis0();
        let len = compute_data_byte_len(&cards, true).unwrap();
        assert_eq!(len, 0);
    }

    #[test]
    fn data_length_calculation_2d_image() {
        let cards = primary_header_image(16, &[100, 200]);
        let len = compute_data_byte_len(&cards, true).unwrap();
        assert_eq!(len, 100 * 200 * 2);
    }

    #[test]
    fn data_length_calculation_float64() {
        let cards = primary_header_image(-64, &[50, 50]);
        let len = compute_data_byte_len(&cards, true).unwrap();
        assert_eq!(len, 50 * 50 * 8);
    }

    #[test]
    fn data_length_bintable_with_pcount() {
        let cards_vec = bintable_extension_header(24, 100, 500, 3, None);
        let len = compute_data_byte_len(&cards_vec, false).unwrap();
        assert_eq!(len, 24 * 100 + 500);
    }

    #[test]
    fn error_on_empty_data() {
        assert!(parse_fits(&[]).is_err());
    }

    #[test]
    fn error_on_too_small() {
        let data = vec![0u8; 100];
        assert!(parse_fits(&data).is_err());
    }

    #[test]
    fn error_on_invalid_first_hdu() {
        let cards = vec![
            card("XTENSION", Value::String(String::from("IMAGE"))),
            card("BITPIX", Value::Integer(8)),
            card("NAXIS", Value::Integer(0)),
            card("PCOUNT", Value::Integer(0)),
            card("GCOUNT", Value::Integer(1)),
        ];
        let data = build_fits_bytes(&cards, 0);
        assert!(parse_fits(&data).is_err());
    }

    #[test]
    fn error_on_truncated_data() {
        let cards = primary_header_image(16, &[100, 200]);
        let header = serialize_header(&cards).unwrap();
        let mut data = Vec::new();
        data.extend_from_slice(&header);
        data.resize(header.len() + BLOCK_SIZE, 0u8);

        assert!(parse_fits(&data).is_err());
    }

    #[test]
    fn parse_fits_headers_reads_only_headers() {
        let primary = serialize_header(&primary_header_image(16, &[100, 200])).unwrap();
        let ext = serialize_header(&image_extension_header(8, &[10], None)).unwrap();
        let mut data = primary.clone();
        data.resize(data.len() + padded_byte_len(100 * 200 * 2), 0u8);
        let ext_start = data.len();
        data.extend_from_slice(&ext);
        data.resize(data.len() + padded_byte_len(10), 0u8);

        let mut reads = Vec::new();
        let fits = parse_fits_headers(data.len(), |offset, buf| {
            reads.push((offset, buf.len()));
            buf.copy_from_slice(&data[offset..offset + buf.len()]);
            Ok(())
        })
        .unwrap();

        assert_eq!(fits.len(), 2);
        assert_eq!(fits.hdus[1].data_start, ext_start + ext.len());
        let header_blocks = |start: usize, len: usize| {
            (start..start + len)
                .step_by(BLOCK_SIZE)
                .map(|offset| (offset, BLOCK_SIZE))
        };
        let expected: Vec<_> = header_blocks(0, primary.len())
            .chain(header_blocks(ext_start, ext.len()))
            .collect();
        assert_eq!(reads, expected);
    }

    #[test]
    fn iter_over_hdus() {
        let primary_cards = primary_header_naxis0();
        let ext_cards = image_extension_header(8, &[10], None);

        let mut data = Vec::new();
        data.extend_from_slice(&serialize_header(&primary_cards).unwrap());
        data.extend_from_slice(&serialize_header(&ext_cards).unwrap());
        data.resize(data.len() + padded_byte_len(10), 0u8);

        let fits = parse_fits(&data).unwrap();
        let count = fits.iter().count();
        assert_eq!(count, 2);
    }

    #[test]
    fn get_out_of_bounds() {
        let cards = primary_header_naxis0();
        let data = build_fits_bytes(&cards, 0);
        let fits = parse_fits(&data).unwrap();
        assert!(fits.get(1).is_none());
    }

    #[test]
    fn parse_bintable_extension() {
        let primary_cards = primary_header_naxis0();
        let ext_cards = bintable_extension_header(24, 100, 0, 3, Some("EVENTS"));

        let primary_header = serialize_header(&primary_cards).unwrap();
        let ext_header = serialize_header(&ext_cards).unwrap();
        let ext_data_bytes = 24 * 100;
        let ext_data_padded = padded_byte_len(ext_data_bytes);

        let mut data = Vec::new();
        data.extend_from_slice(&primary_header);
        data.extend_from_slice(&ext_header);
        data.resize(data.len() + ext_data_padded, 0u8);

        let fits = parse_fits(&data).unwrap();
        assert_eq!(fits.len(), 2);

        let ext = fits.get(1).unwrap();
        assert_eq!(ext.data_len, ext_data_bytes);
        match &ext.info {
            HduInfo::BinaryTable {
                naxis1,
                naxis2,
                pcount,
                tfields,
            } => {
                assert_eq!(*naxis1, 24);
                assert_eq!(*naxis2, 100);
                assert_eq!(*pcount, 0);
                assert_eq!(*tfields, 3);
            }
            other => panic!("Expected BinaryTable, got {:?}", other),
        }

        let found = fits.find_by_name("EVENTS").unwrap();
        assert_eq!(found.header_start, ext.header_start);
    }

    #[test]
    fn three_extensions() {
        let primary_cards = primary_header_naxis0();
        let ext1 = image_extension_header(8, &[10], Some("A"));
        let ext2 = image_extension_header(16, &[20], Some("B"));
        let ext3 = image_extension_header(-32, &[30], Some("C"));

        let mut data = Vec::new();
        data.extend_from_slice(&serialize_header(&primary_cards).unwrap());

        for (ext_cards, dim, bpp) in [(&ext1, 10usize, 1usize), (&ext2, 20, 2), (&ext3, 30, 4)] {
            data.extend_from_slice(&serialize_header(ext_cards).unwrap());
            let db = dim * bpp;
            let padded = padded_byte_len(db);
            data.resize(data.len() + padded, 0u8);
        }

        let fits = parse_fits(&data).unwrap();
        assert_eq!(fits.len(), 4);

        assert!(fits.find_by_name("A").is_some());
        assert!(fits.find_by_name("B").is_some());
        assert!(fits.find_by_name("C").is_some());
    }

    fn random_groups_header(
        bitpix: i64,
        naxes: &[usize],
        pcount: usize,
        gcount: usize,
    ) -> Vec<Card> {
        // naxes should include NAXIS1=0 as the first element
        let naxis = naxes.len();
        let mut cards = vec![
            card("SIMPLE", Value::Logical(true)),
            card("BITPIX", Value::Integer(bitpix)),
            card("NAXIS", Value::Integer(naxis as i64)),
        ];
        for (i, &d) in naxes.iter().enumerate() {
            let kw = alloc::format!("NAXIS{}", i + 1);
            cards.push(card(&kw, Value::Integer(d as i64)));
        }
        cards.push(card("GROUPS", Value::Logical(true)));
        cards.push(card("PCOUNT", Value::Integer(pcount as i64)));
        cards.push(card("GCOUNT", Value::Integer(gcount as i64)));
        cards
    }

    #[test]
    fn parse_random_groups_synthetic() {
        // BITPIX=-32, NAXIS=6, NAXIS1=0, NAXIS2=3, NAXIS3=4, NAXIS4-6=1
        // GROUPS=T, PCOUNT=6, GCOUNT=2
        // data_bytes = 4 * 2 * (6 + 3*4*1*1*1) = 4 * 2 * 18 = 144
        let cards = random_groups_header(-32, &[0, 3, 4, 1, 1, 1], 6, 2);
        let data_bytes = 144; // 4 * 2 * (6 + 3*4*1*1*1)
        let data = build_fits_bytes(&cards, data_bytes);
        let fits = parse_fits(&data).unwrap();

        assert_eq!(fits.len(), 1);
        let primary = fits.primary();
        assert_eq!(primary.data_len, 144);
        match &primary.info {
            HduInfo::RandomGroups {
                bitpix,
                naxes,
                pcount,
                gcount,
            } => {
                assert_eq!(*bitpix, -32);
                assert_eq!(naxes, &[3, 4, 1, 1, 1]);
                assert_eq!(*pcount, 6);
                assert_eq!(*gcount, 2);
            }
            other => panic!("Expected RandomGroups, got {:?}", other),
        }
    }

    #[test]
    fn random_groups_data_length() {
        let cards = random_groups_header(-32, &[0, 3, 4, 1, 1, 1], 6, 2);
        let len = compute_data_byte_len(&cards, true).unwrap();
        assert_eq!(len, 144);
    }

    #[test]
    fn parse_random_groups_real_file() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../reference/fitsrs-samples/samples/fits.gsfc.nasa.gov/Random_Groups.fits");
        if !path.exists() {
            eprintln!("Skipping: {:?} not found", path);
            return;
        }
        let data = std::fs::read(&path).unwrap();
        let fits = parse_fits(&data).unwrap();

        let primary = fits.primary();
        match &primary.info {
            HduInfo::RandomGroups {
                bitpix,
                naxes,
                pcount,
                gcount,
            } => {
                assert_eq!(*bitpix, -32);
                assert_eq!(naxes, &[3, 4, 1, 1, 1]);
                assert_eq!(*pcount, 6);
                assert_eq!(*gcount, 7956);
            }
            other => panic!("Expected RandomGroups, got {:?}", other),
        }

        // data_bytes = 4 * 7956 * (6 + 3*4*1*1*1) = 4 * 7956 * 18 = 572832
        assert_eq!(primary.data_len, 572832);
    }

    #[test]
    fn primary_3d_cube() {
        let dims = [10, 20, 30];
        let bitpix: i64 = -32;
        let cards = primary_header_image(bitpix, &dims);
        let data_bytes = 10 * 20 * 30 * 4;
        let data = build_fits_bytes(&cards, data_bytes);
        let fits = parse_fits(&data).unwrap();

        let primary = fits.primary();
        assert_eq!(primary.data_len, data_bytes);
        match &primary.info {
            HduInfo::Primary { bitpix, naxes } => {
                assert_eq!(*bitpix, -32);
                assert_eq!(naxes, &[10, 20, 30]);
            }
            other => panic!("Expected Primary, got {:?}", other),
        }
    }
}

/// The skim's HDUs, offsets, kinds and errors are the full parse's, over the
/// fits-test-cases corpus and header bytes corrupted in many ways.
#[cfg(all(test, feature = "compat"))]
mod skim_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                files(&path, out);
            } else if path.extension().is_some_and(|e| {
                matches!(
                    e.to_str(),
                    Some("fits" | "fit" | "fz" | "metafits" | "uvfits")
                )
            }) {
                out.push(path);
            }
        }
    }

    fn read(data: &[u8]) -> impl FnMut(usize, &mut [u8]) -> Result<()> + '_ {
        move |offset, buf| {
            buf.copy_from_slice(&data[offset..offset + buf.len()]);
            Ok(())
        }
    }

    /// Asserts the skim of `data` agrees with its full parse.
    fn agree(data: &[u8], what: &str) {
        let full = parse_cut_fits_headers(data.len(), read(data));
        let skim = scan_fits_headers(data.len(), read(data));
        match (full, skim) {
            (Ok(full), Ok(skim)) => {
                assert_eq!(full.hdus.len(), skim.len(), "{what}: HDU count");
                for (i, (f, s)) in full.hdus.iter().zip(&skim).enumerate() {
                    assert_eq!(f.info, s.info, "{what}: HDU {i} info");
                    assert_eq!(
                        (f.header_start, f.data_start, f.data_len),
                        (s.header_start, s.data_start, s.data_len),
                        "{what}: HDU {i} offsets"
                    );
                    assert_eq!(
                        s.header_hash,
                        header_hash(&data[s.header_start..s.data_start]),
                        "{what}: HDU {i} hash"
                    );
                }
            }
            (Err(f), Err(s)) => assert_eq!(format!("{f:?}"), format!("{s:?}"), "{what}: error"),
            (f, s) => panic!(
                "{what}: full parse {:?}, skim {:?}",
                f.map(|d| d.hdus.len()),
                s.map(|s| s.len())
            ),
        }
    }

    /// Bytes that change how a card reads.
    const SPICE: [u8; 14] = [
        0x00, 0x7f, 0x80, 0xc3, 0xff, b'=', b' ', b'&', b'\'', b'/', b'0', b'9', b'-', b'T',
    ];

    #[test]
    fn skim_agrees_with_the_full_parse() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fits-test-cases");
        let mut paths = Vec::new();
        files(&root, &mut paths);
        if paths.is_empty() {
            eprintln!("Skipping: fits-test-cases not checked out");
            return;
        }
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: usize| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 33) % n.max(1) as u64) as usize
        };
        for path in &paths {
            let data = std::fs::read(path).unwrap();
            let what = path.display().to_string();
            agree(&data, &what);
            let Ok(parsed) = parse_fits(&data) else {
                continue;
            };
            let headers: Vec<(usize, usize)> = parsed
                .hdus
                .iter()
                .take(4)
                .map(|h| (h.header_start, h.data_start))
                .collect();
            for _ in 0..40 {
                let (start, end) = headers[next(headers.len())];
                let mut bad = data.clone();
                let at = start + next(end - start);
                bad[at] = SPICE[next(SPICE.len())];
                agree(&bad, &format!("{what} byte {at} = {:#x}", bad[at]));
            }
            // A structural card's value replaced, and the file cut short.
            for (start, end) in &headers {
                for card in (*start..*end).step_by(80).take(12) {
                    let mut bad = data.clone();
                    bad[card + 10..card + 30].copy_from_slice(b"     'X' / & CONTIN ");
                    agree(&bad, &format!("{what} card at {card} replaced"));
                }
                agree(&data[..*end], &format!("{what} cut at {end}"));
                agree(
                    &data[..(*end + 1).min(data.len())],
                    &format!("{what} cut at {end}+1"),
                );
            }
        }
    }

    #[test]
    fn skim_reads_continued_structural_strings_and_continue_after_other_cards() {
        let header = |cards: &[&str]| {
            let mut bytes = Vec::new();
            for card in cards {
                let mut c = card.as_bytes().to_vec();
                c.resize(80, b' ');
                bytes.extend(c);
            }
            let mut end = b"END".to_vec();
            end.resize(80, b' ');
            bytes.extend(end);
            bytes.resize(BLOCK_SIZE, b' ');
            bytes
        };
        let mut file = header(&[
            "SIMPLE  =                    T",
            "BITPIX  =                    8",
            "NAXIS   =                    0",
        ]);
        file.extend(header(&[
            "XTENSION= 'BINT&'",
            "CONTINUE  'ABLE'",
            "BITPIX  =                    8",
            "NAXIS   =                    2",
            "NAXIS1  =                    4",
            "NAXIS2  =                    1",
            "PCOUNT  =                    0",
            "GCOUNT  =                    1",
            "LONG    = 'a&'",
            "CONTINUE  'b'",
            "TFIELDS =                    0",
        ]));
        file.extend([0u8; BLOCK_SIZE]);
        agree(&file, "continued XTENSION");
        let skim = scan_fits_headers(file.len(), read(&file)).unwrap();
        assert!(matches!(
            skim[1].info,
            HduInfo::BinaryTable { naxis1: 4, .. }
        ));
    }
}
