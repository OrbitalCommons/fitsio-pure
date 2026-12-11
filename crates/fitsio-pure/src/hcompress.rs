//! `HCOMPRESS_1` tile encoding: a port of cfitsio's `fits_hcompress.c`
//! (R. White, STScI), the inverse of [`crate::hdecompress`].
//!
//! A tile is H-transformed (a 2-D Haar-like transform in integers),
//! divided by the scale factor when it is above 1 (lossy), and the
//! coefficients' magnitudes are written as quadtree-coded bit planes, one
//! set per quadrant, followed by their signs.
//!
//! cfitsio encodes 8- and 16-bit images with 32-bit integers and the rest
//! with 64-bit ones. Both give the same bytes whenever the 32-bit arithmetic
//! doesn't overflow, so this transforms a tile in place in 32-bit integers
//! when [`fits_i32`] shows it can't, and in 64-bit ones otherwise.

use alloc::vec;
use alloc::vec::Vec;
use core::ops::{Add, BitAnd, Shl, Shr, Sub};

use crate::compress::BitWriter;

/// The integers a tile is transformed in: `i32` or `i64`.
pub(crate) trait Coef:
    Copy
    + Ord
    + Add<Output = Self>
    + Sub<Output = Self>
    + Shl<u32, Output = Self>
    + Shr<u32, Output = Self>
    + BitAnd<Output = Self>
{
    const ZERO: Self;
    const BITS: u32;
    fn from_i64(v: i64) -> Self;
    fn to_i64(self) -> i64;
    fn abs(self) -> Self;
    fn leading_zeros(self) -> u32;
}

macro_rules! coef {
    ($t:ty) => {
        impl Coef for $t {
            const ZERO: Self = 0;
            const BITS: u32 = <$t>::BITS;
            fn from_i64(v: i64) -> Self {
                v as $t
            }
            fn to_i64(self) -> i64 {
                self as i64
            }
            fn abs(self) -> Self {
                <$t>::abs(self)
            }
            fn leading_zeros(self) -> u32 {
                <$t>::leading_zeros(self)
            }
        }
    };
}
coef!(i32);
coef!(i64);

/// Whether a `cols` by `rows` tile of `pixels` transforms in 32-bit integers
/// without overflow.
///
/// With every `|pixel| <= M`, the top-left coefficients entering level `k` of
/// the transform are at most `B(k) = 2^(k+1) M + k 2^k` (each level sums four,
/// halves after the first, and rounds by at most `2^(k+1)`), and the largest
/// value formed at level `k` is `4 B(k)`. Over `L` levels that is below
/// `2^(L+2) M + (L+1) 2^(L+1)`.
pub(crate) fn fits_i32(pixels: &[i32], cols: usize, rows: usize) -> bool {
    let m = pixels
        .iter()
        .map(|&v| i64::from(v).abs())
        .max()
        .unwrap_or(0);
    let levels = ceil_log2(cols.max(rows)) as u32;
    if levels > 28 {
        return false;
    }
    let bound = (i128::from(m) << (levels + 2)) + (i128::from(levels + 1) << (levels + 1));
    bound <= i128::from(i32::MAX)
}

const MAGIC: [u8; 2] = [0xDD, 0x99];

/// Huffman codes for the 16 quadtree nybble values, and their lengths.
const CODE: [u32; 16] = [
    0x3e, 0x00, 0x01, 0x08, 0x02, 0x09, 0x1a, 0x1b, 0x03, 0x1c, 0x0a, 0x1d, 0x0b, 0x1e, 0x3f, 0x0c,
];
const NCODE: [i32; 16] = [6, 3, 3, 4, 3, 4, 5, 5, 3, 5, 4, 5, 4, 5, 6, 4];

/// `fits_hcompress`/`fits_hcompress64`: compress one tile of `rows` rows of
/// `cols` pixels (raster order, `cols` fastest) with integer `scale` (0 or
/// 1 for lossless), transforming the pixels in place. In `i32`, the tile
/// must pass [`fits_i32`].
///
/// cfitsio's `nx` is the row count and its `ny` the row length.
pub(crate) fn compress<T: Coef>(a: &mut [T], cols: usize, rows: usize, scale: i32) -> Vec<u8> {
    debug_assert_eq!(a.len(), cols * rows);
    htrans(a, rows, cols);
    digitize(a, scale);
    encode(a, rows, cols, scale)
}

/// The number of times `n` must be halved, rounding up, to reach 1:
/// `log2(n)` rounded up, as cfitsio computes it with `log`.
fn ceil_log2(n: usize) -> usize {
    let mut log2n = 0;
    while (1usize << log2n) < n {
        log2n += 1;
    }
    log2n
}

/// cfitsio's `htrans`: the H-transform of `a`, `nx` rows of `ny`, in place.
fn htrans<T: Coef>(a: &mut [T], nx: usize, ny: usize) {
    let nmax = nx.max(ny);
    let log2n = ceil_log2(nmax);
    let mut tmp = vec![T::ZERO; nmax.div_ceil(2)];
    let mut shift = 0u32;
    let mut mask = T::from_i64(-2);
    let mut mask2 = mask << 1;
    let mut prnd = T::from_i64(1);
    let mut prnd2 = prnd << 1;
    let mut nrnd2 = prnd2 - T::from_i64(1);
    // Round half up for h0, by prnd for the others, then drop bottom bits.
    let round = |h: T, prnd: T, mask: T| (if h >= T::ZERO { h + prnd } else { h }) & mask;
    let round0 = |h: T, prnd2: T, nrnd2: T, mask2: T| {
        (if h >= T::ZERO { h + prnd2 } else { h + nrnd2 }) & mask2
    };

    let (mut nxtop, mut nytop) = (nx, ny);
    for _ in 0..log2n {
        let oddx = nxtop % 2;
        let oddy = nytop % 2;
        let mut i = 0;
        while i < nxtop - oddx {
            let mut s00 = i * ny;
            let mut s10 = s00 + ny;
            let mut j = 0;
            while j < nytop - oddy {
                let (p00, p01, p10, p11) = (a[s00], a[s00 + 1], a[s10], a[s10 + 1]);
                let h0 = (p11 + p10 + p01 + p00) >> shift;
                let hx = (p11 + p10 - p01 - p00) >> shift;
                let hy = (p11 - p10 + p01 - p00) >> shift;
                let hc = (p11 - p10 - p01 + p00) >> shift;
                a[s10 + 1] = hc;
                a[s10] = round(hx, prnd, mask);
                a[s00 + 1] = round(hy, prnd, mask);
                a[s00] = round0(h0, prnd2, nrnd2, mask2);
                s00 += 2;
                s10 += 2;
                j += 2;
            }
            if oddy == 1 {
                // The last element of an odd-length row.
                let h0 = (a[s10] + a[s00]) << (1 - shift);
                let hx = (a[s10] - a[s00]) << (1 - shift);
                a[s10] = round(hx, prnd, mask);
                a[s00] = round0(h0, prnd2, nrnd2, mask2);
            }
            i += 2;
        }
        if oddx == 1 {
            // The last row of an odd-length column.
            let mut s00 = i * ny;
            let mut j = 0;
            while j < nytop - oddy {
                let h0 = (a[s00 + 1] + a[s00]) << (1 - shift);
                let hy = (a[s00 + 1] - a[s00]) << (1 - shift);
                a[s00 + 1] = round(hy, prnd, mask);
                a[s00] = round0(h0, prnd2, nrnd2, mask2);
                s00 += 2;
                j += 2;
            }
            if oddy == 1 {
                // The corner, when both lengths are odd.
                let h0 = a[s00] << (2 - shift);
                a[s00] = round0(h0, prnd2, nrnd2, mask2);
            }
        }
        // Group the coefficients by order along each dimension.
        for i in 0..nxtop {
            shuffle(a, ny * i, nytop, 1, &mut tmp);
        }
        for j in 0..nytop {
            shuffle(a, j, nxtop, ny, &mut tmp);
        }
        nxtop = nxtop.div_ceil(2);
        nytop = nytop.div_ceil(2);
        shift = 1;
        mask = mask2;
        prnd = prnd2;
        mask2 = mask2 << 1;
        prnd2 = prnd2 << 1;
        nrnd2 = prnd2 - T::from_i64(1);
    }
}

/// cfitsio's `shuffle`: of the `n` elements of `a` from `start`, `stride`
/// apart, move the even-numbered ones to the front and the odd-numbered
/// ones after them.
fn shuffle<T: Coef>(a: &mut [T], start: usize, n: usize, stride: usize, tmp: &mut [T]) {
    let at = |k: usize| start + k * stride;
    let odd = n / 2;
    for (k, t) in tmp.iter_mut().take(odd).enumerate() {
        *t = a[at(2 * k + 1)];
    }
    for k in 1..n.div_ceil(2) {
        a[at(k)] = a[at(2 * k)];
    }
    let evens = n.div_ceil(2);
    for (k, &t) in tmp.iter().take(odd).enumerate() {
        a[at(evens + k)] = t;
    }
}

/// cfitsio's `digitize`: divide by `scale`, rounding to the nearest, when
/// it is above 1.
fn digitize<T: Coef>(a: &mut [T], scale: i32) {
    if scale <= 1 {
        return;
    }
    let scale = i64::from(scale);
    let d = (scale + 1) / 2 - 1;
    for v in a.iter_mut() {
        // In 64 bits, as `v + d` can pass `i32::MAX`; the quotient can't.
        let w = v.to_i64();
        *v = T::from_i64(if w > 0 { w + d } else { w - d } / scale);
    }
}

/// cfitsio's `encode`: the header, the quadtree-coded magnitudes and the
/// signs.
fn encode<T: Coef>(a: &mut [T], nx: usize, ny: usize, scale: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(a.len() / 2 + 32);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&(nx as i32).to_be_bytes());
    out.extend_from_slice(&(ny as i32).to_be_bytes());
    out.extend_from_slice(&scale.to_be_bytes());
    // The sum of all pixels, which doesn't compress well, is written as it is.
    out.extend_from_slice(&a[0].to_i64().to_be_bytes());
    a[0] = T::ZERO;

    // One sign bit per non-zero coefficient, 1 for negative, packed from the
    // top of each byte.
    let mut signs = Vec::with_capacity(a.len().div_ceil(8));
    let mut byte = 0u8;
    let mut bits = 0;
    for v in a.iter_mut() {
        if *v == T::ZERO {
            continue;
        }
        byte = (byte << 1) | u8::from(*v < T::ZERO);
        *v = v.abs();
        bits += 1;
        if bits == 8 {
            signs.push(byte);
            byte = 0;
            bits = 0;
        }
    }
    if bits > 0 {
        signs.push(byte << (8 - bits));
    }

    // The bit planes each quadrant needs: 0 is the top left, 1 the top right
    // and bottom left, 2 the bottom right.
    let nx2 = nx.div_ceil(2);
    let ny2 = ny.div_ceil(2);
    let mut vmax = [T::ZERO; 3];
    for (i, &v) in a.iter().enumerate() {
        let q = usize::from(i % ny >= ny2) + usize::from(i / ny >= nx2);
        vmax[q] = vmax[q].max(v);
    }
    let nbitplanes = vmax.map(|v| (T::BITS - v.leading_zeros()) as u8);
    out.extend_from_slice(&nbitplanes);

    let mut w = BitWriter::new(a.len() / 2);
    let quadrants = [
        (0, nx2, ny2, nbitplanes[0]),
        (ny2, nx2, ny / 2, nbitplanes[1]),
        (ny * nx2, nx / 2, ny2, nbitplanes[1]),
        (ny * nx2 + ny2, nx / 2, ny / 2, nbitplanes[2]),
    ];
    for (start, nqx, nqy, planes) in quadrants {
        qtree_encode(&mut w, &a[start..], ny, nqx, nqy, planes);
    }
    // A zero nybble ends the stream.
    w.put(0, 4);
    out.extend(w.finish());
    out.extend(signs);
    out
}

/// The Huffman-coded quadtree nybbles of one bit plane, built up as cfitsio's
/// `bufcopy` does: bytes in a buffer that is written out in reverse.
struct Codes {
    buffer: Vec<u8>,
    max: usize,
    bits: u32,
    nbits: i32,
}

impl Codes {
    /// Add the codes of the non-zero nybbles in `a`; false when the buffer
    /// is full, meaning the quadtree would expand the plane.
    fn copy(&mut self, a: &[u8]) -> bool {
        for &v in a.iter().filter(|&&v| v != 0) {
            let v = usize::from(v);
            self.bits |= CODE[v] << self.nbits;
            self.nbits += NCODE[v];
            if self.nbits >= 8 {
                self.buffer.push(self.bits as u8);
                if self.buffer.len() >= self.max {
                    return false;
                }
                self.bits >>= 8;
                self.nbits -= 8;
            }
        }
        true
    }
}

/// cfitsio's `qtree_encode`: the `nbitplanes` bit planes of the `nqx` by
/// `nqy` quadrant at the start of `a`, whose rows are `n` apart.
fn qtree_encode<T: Coef>(
    w: &mut BitWriter,
    a: &[T],
    n: usize,
    nqx: usize,
    nqy: usize,
    nbitplanes: u8,
) {
    let log2n = ceil_log2(nqx.max(nqy));
    let nqx2 = nqx.div_ceil(2);
    let nqy2 = nqy.div_ceil(2);
    let bmax = (nqx2 * nqy2).div_ceil(2);
    let mut scratch = vec![0u8; 2 * bmax.max(1)];
    for bit in (0..u32::from(nbitplanes)).rev() {
        let mut codes = Codes {
            buffer: Vec::with_capacity(bmax),
            max: bmax,
            bits: 0,
            nbits: 0,
        };
        qtree_onebit(a, n, nqx, nqy, &mut scratch, bit);
        let mut nx = nqx.div_ceil(2);
        let mut ny = nqy.div_ceil(2);
        let mut fits = codes.copy(&scratch[..nx * ny]);
        let mut k = 1;
        while fits && k < log2n {
            qtree_reduce(&mut scratch, ny, nx, ny);
            nx = nx.div_ceil(2);
            ny = ny.div_ceil(2);
            fits = codes.copy(&scratch[..nx * ny]);
            k += 1;
        }
        if !fits {
            // The quadtree would be longer than the plane: write the plane
            // directly, a nybble per 2x2 block.
            w.put(0, 4);
            qtree_onebit(a, n, nqx, nqy, &mut scratch, bit);
            for &v in &scratch[..nqx2 * nqy2] {
                w.put(u32::from(v), 4);
            }
            continue;
        }
        w.put(0xF, 4);
        if codes.buffer.is_empty() && codes.nbits == 0 {
            // No set bits at all: a lone zero nybble.
            w.put(CODE[0], NCODE[0]);
        } else {
            if codes.nbits > 0 {
                w.put(codes.bits & ((1 << codes.nbits) - 1), codes.nbits);
            }
            for &b in codes.buffer.iter().rev() {
                w.put(u32::from(b), 8);
            }
        }
    }
}

/// cfitsio's `qtree_onebit`: bit `bit` of each 2x2 block of the `nx` by `ny`
/// array `a` (rows `n` apart) as a nybble, the block's top left in the high
/// bit, into `b`.
fn qtree_onebit<T: Coef>(a: &[T], n: usize, nx: usize, ny: usize, b: &mut [u8], bit: u32) {
    let at = |i: usize, j: usize| u8::from((a[n * i + j].to_i64() >> bit) & 1 == 1);
    let mut k = 0;
    for i in (0..nx).step_by(2) {
        for j in (0..ny).step_by(2) {
            let below = i + 1 < nx;
            let right = j + 1 < ny;
            let mut v = at(i, j) << 3;
            if right {
                v |= at(i, j + 1) << 2;
            }
            if below {
                v |= at(i + 1, j) << 1;
                if right {
                    v |= at(i + 1, j + 1);
                }
            }
            b[k] = v;
            k += 1;
        }
    }
}

/// cfitsio's `qtree_reduce`: one more quadtree level of the `nx` by `ny`
/// nybbles in `a` (rows `n` apart), each block's non-zero flags as a
/// nybble, in place.
fn qtree_reduce(a: &mut [u8], n: usize, nx: usize, ny: usize) {
    let mut k = 0;
    for i in (0..nx).step_by(2) {
        for j in (0..ny).step_by(2) {
            let at = |i: usize, j: usize| u8::from(a[n * i + j] != 0);
            let below = i + 1 < nx;
            let right = j + 1 < ny;
            let mut v = at(i, j) << 3;
            if right {
                v |= at(i, j + 1) << 2;
            }
            if below {
                v |= at(i + 1, j) << 1;
                if right {
                    v |= at(i + 1, j + 1);
                }
            }
            // Block k starts at or after index k, so this is safe in place.
            a[k] = v;
            k += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every tile shape, lossless, decodes to the pixels again.
    #[test]
    fn lossless_round_trips() {
        for (cols, rows) in [(4, 4), (5, 4), (4, 7), (13, 9), (64, 16), (37, 23), (4, 5)] {
            let pixels: Vec<i64> = (0..cols * rows)
                .map(|i| ((i as i64 * 7919) % 2001) - 1000 + if i % 11 == 0 { 30_000 } else { 0 })
                .collect();
            let bytes = compress(&mut pixels.clone(), cols, rows, 0);
            for wide in [false, true] {
                let back =
                    crate::hdecompress::decompress(&bytes, pixels.len(), false, wide).unwrap();
                let back: Vec<i64> = back.into_iter().map(i64::from).collect();
                assert_eq!(back, pixels, "{cols}x{rows} wide {wide}");
            }
        }
    }

    /// Wide values need 64-bit arithmetic, and get it.
    #[test]
    fn wide_values_round_trip() {
        let pixels: Vec<i64> = (0..48 * 20)
            .map(|i| i64::from(i32::MIN + 7) + (i as i64 * 104_729_123) % 4_000_000_000)
            .collect();
        let bytes = compress(&mut pixels.clone(), 48, 20, 0);
        let back = crate::hdecompress::decompress(&bytes, pixels.len(), false, true).unwrap();
        let back: Vec<i64> = back.into_iter().map(i64::from).collect();
        assert_eq!(back, pixels);
    }

    /// A constant tile and an all-zero tile.
    #[test]
    fn flat_tiles_round_trip() {
        for value in [0i64, 17, -3] {
            let pixels = vec![value; 6 * 5];
            let bytes = compress(&mut pixels.clone(), 6, 5, 0);
            let back = crate::hdecompress::decompress(&bytes, pixels.len(), false, false).unwrap();
            assert!(back.iter().all(|&v| i64::from(v) == value), "{value}");
        }
    }

    /// Lossy tiles decode close to the pixels: within the scale.
    #[test]
    fn lossy_stays_within_scale() {
        let pixels: Vec<i64> = (0..40 * 24).map(|i| 1000 + (i as i64 * 37) % 97).collect();
        for scale in [2, 5, 16] {
            let bytes = compress(&mut pixels.clone(), 40, 24, scale);
            let back = crate::hdecompress::decompress(&bytes, pixels.len(), false, false).unwrap();
            let worst = back
                .iter()
                .zip(&pixels)
                .map(|(&b, &p)| (i64::from(b) - p).abs())
                .max()
                .unwrap();
            assert!(worst <= i64::from(scale) * 4, "scale {scale}: {worst}");
        }
    }

    /// Wherever `fits_i32` allows 32-bit arithmetic, it gives the 64-bit
    /// bytes: at the largest magnitude it allows, for the patterns that grow
    /// the transform most (constant, alternating, a ramp and noise), lossless
    /// and lossy, on square, wide, tall and odd tiles.
    #[test]
    fn i32_matches_i64_up_to_the_bound() {
        for (cols, rows) in [
            (4, 4),
            (37, 23),
            (128, 3),
            (5, 300),
            (513, 257),
            (1024, 1024),
        ] {
            let n = cols * rows;
            // The largest magnitude fits_i32 allows for this shape.
            let (mut lo, mut hi) = (0i64, i64::from(i32::MAX));
            while lo < hi {
                let mid = (lo + hi + 1) / 2;
                match fits_i32(&[mid as i32], cols, rows) {
                    true => lo = mid,
                    false => hi = mid - 1,
                }
            }
            let m = lo as i32;
            assert!(!fits_i32(&[m + 1], cols, rows));
            let mut seed = 0x2545_f491_4f6c_dd1du64;
            let mut noise = || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed % (2 * m as u64 + 1)) as i64 - i64::from(m)
            };
            let patterns: [Vec<i32>; 6] = [
                vec![m; n],
                vec![-m; n],
                (0..n)
                    .map(|i| {
                        if (i % cols + i / cols) % 2 == 0 {
                            m
                        } else {
                            -m
                        }
                    })
                    .collect(),
                (0..n).map(|i| if i % 2 == 0 { m } else { -m }).collect(),
                (0..n)
                    .map(|i| (i64::from(m) - (2 * i64::from(m) * i as i64) / n as i64) as i32)
                    .collect(),
                (0..n).map(|_| noise() as i32).collect(),
            ];
            for (p, pixels) in patterns.iter().enumerate() {
                assert!(fits_i32(pixels, cols, rows));
                for scale in [0, 7, 1000] {
                    let wide: Vec<i64> = pixels.iter().map(|&v| i64::from(v)).collect();
                    assert_eq!(
                        compress(&mut pixels.clone(), cols, rows, scale),
                        compress(&mut wide.clone(), cols, rows, scale),
                        "{cols}x{rows} pattern {p} scale {scale} m {m}"
                    );
                }
            }
        }
    }

    /// Full-range 16-bit tiles take the 32-bit path up to 8192 pixels on a
    /// side, and 8-bit ones up to 2^20.
    #[test]
    fn short_pixels_fit_i32() {
        let short = [i32::from(i16::MIN), i32::from(i16::MAX)];
        assert!(fits_i32(&short, 6000, 4000));
        assert!(fits_i32(&short, 8192, 8192));
        assert!(!fits_i32(&short, 8193, 8192));
        assert!(fits_i32(&[255, -128], 1 << 20, 4));
        assert!(!fits_i32(&[i32::MAX], 4, 4));
    }

    #[test]
    fn ceil_log2_matches_cfitsio() {
        for (n, want) in [(1, 0), (2, 1), (3, 2), (4, 2), (5, 3), (16, 4), (17, 5)] {
            assert_eq!(ceil_log2(n), want, "{n}");
        }
    }
}
