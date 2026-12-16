//! Physical reads (`image::read_physical`) against cfitsio's `fits_read_subset`
//! (`ffgsv`) on the fits-test-cases corpus and on scaled, BLANK-bearing and
//! tile-compressed images: `Blank::Nan` against a NaN null value, and
//! `Blank::Keep` against no null checking.
//!
//! With `Blank::Keep` the values must match bit for bit. With `Blank::Nan` they
//! must be equal as numbers: cfitsio copies an unscaled float image's `-0.0`,
//! which `Blank::Nan` reads as `+0.0` by design.

use std::ops::Range;
use std::path::{Path, PathBuf};

use fitsio::FitsFile as CFits;
use fitsio_pure::compress::{compress_image_hdu, CompressPixel, TileCompression};
use fitsio_pure::hdu::{parse_fits, HduInfo};
use fitsio_pure::header::{serialize_header, Card};
use fitsio_pure::image::{
    image_dimensions, physical_range, read_physical, Blank, Physical, Region,
};
use fitsio_pure::primary::build_primary_header;
use fitsio_pure::value::Value;

/// cfitsio fills its dither table on first use without a lock.
static CFITSIO: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// cfitsio's `TFLOAT` and `TDOUBLE` datatype codes.
const TFLOAT: i32 = 42;
const TDOUBLE: i32 = 82;

trait Sample: Physical + PartialEq + std::fmt::Debug {
    const DATATYPE: i32;
    const NAN: Self;
    const ZERO: Self;
    fn bits(self) -> u64;
    fn is_nan(self) -> bool;
    fn wide(self) -> f64;
    fn from_wide(v: f64) -> Self;

    /// The values to expect: cfitsio's read, except that an `f64` read of
    /// a `BITPIX = -32` image is cfitsio's `f32` read widened. cfitsio
    /// dequantizes a quantized float image straight to `f64`, while
    /// `read_physical` gives the image's `f32` values, as
    /// `read_image_physical` does.
    fn reference(
        path: &Path,
        index: usize,
        bounds: &[Range<usize>],
        null: Self,
        single: bool,
    ) -> Option<Vec<Self>>;
}

impl Sample for f32 {
    const DATATYPE: i32 = TFLOAT;
    const NAN: Self = f32::NAN;
    const ZERO: Self = 0.0;
    fn reference(
        path: &Path,
        index: usize,
        bounds: &[Range<usize>],
        null: Self,
        _single: bool,
    ) -> Option<Vec<Self>> {
        cfitsio_read(path, index, bounds, null)
    }
    fn bits(self) -> u64 {
        self.to_bits() as u64
    }
    fn is_nan(self) -> bool {
        f32::is_nan(self)
    }
    fn wide(self) -> f64 {
        self as f64
    }
    fn from_wide(v: f64) -> Self {
        v as f32
    }
}

impl Sample for f64 {
    const DATATYPE: i32 = TDOUBLE;
    const NAN: Self = f64::NAN;
    const ZERO: Self = 0.0;
    fn reference(
        path: &Path,
        index: usize,
        bounds: &[Range<usize>],
        null: Self,
        single: bool,
    ) -> Option<Vec<Self>> {
        if single {
            let narrow: Vec<f32> = cfitsio_read(path, index, bounds, null as f32)?;
            Some(narrow.into_iter().map(f64::from).collect())
        } else {
            cfitsio_read(path, index, bounds, null)
        }
    }
    fn bits(self) -> u64 {
        self.to_bits()
    }
    fn is_nan(self) -> bool {
        f64::is_nan(self)
    }
    fn wide(self) -> f64 {
        self
    }
    fn from_wide(v: f64) -> Self {
        v
    }
}

/// cfitsio's read of box `bounds` of HDU `index` (0-based), with null
/// pixels set to `null` (no null checking when it is zero).
fn cfitsio_read<T: Sample>(
    path: &Path,
    index: usize,
    bounds: &[Range<usize>],
    null: T,
) -> Option<Vec<T>> {
    let _lock = CFITSIO.lock().unwrap_or_else(|e| e.into_inner());
    let mut file = CFits::open(path).ok()?;
    let n: usize = bounds.iter().map(|r| r.len()).product();
    let mut out = vec![T::ZERO; n];
    let mut blc: Vec<std::os::raw::c_long> = bounds.iter().map(|r| r.start as _).collect();
    let mut trc: Vec<std::os::raw::c_long> = bounds.iter().map(|r| r.end as _).collect();
    blc.iter_mut().for_each(|v| *v += 1);
    let mut inc: Vec<std::os::raw::c_long> = vec![1; bounds.len()];
    let mut null = null;
    let (mut status, mut anynul, mut hdutype) = (0, 0, 0);
    unsafe {
        let fptr = file.as_raw();
        fitsio::sys::ffmahd(fptr, index as i32 + 1, &mut hdutype, &mut status);
        fitsio::sys::ffgsv(
            fptr,
            T::DATATYPE,
            blc.as_mut_ptr(),
            trc.as_mut_ptr(),
            inc.as_mut_ptr(),
            &mut null as *mut T as *mut _,
            out.as_mut_ptr() as *mut _,
            &mut anynul,
            &mut status,
        );
    }
    (status == 0).then_some(out)
}

fn check<T: Sample>(path: &Path, file: &[u8], index: usize, region: &Region, what: &str) -> bool {
    let parsed = parse_fits(file).unwrap();
    let hdu = &parsed.hdus[index];
    let bounds = region.bounds(&image_dimensions(hdu).unwrap()).unwrap();
    let single = matches!(
        hdu.info,
        HduInfo::Primary { bitpix: -32, .. }
            | HduInfo::Image { bitpix: -32, .. }
            | HduInfo::CompressedImage { zbitpix: -32, .. }
    );
    // Lossy HCOMPRESS can decode just outside an 8- or 16-bit range. Like
    // cfitsio's integer reads, fitsio-pure clips such values to the stored
    // type's range; cfitsio's float reads don't.
    let clipped = matches!(
        &hdu.info,
        HduInfo::CompressedImage { zcmptype, zbitpix: 8 | 16, .. } if zcmptype == "HCOMPRESS_1"
    );
    let (lo, hi) = physical_range(hdu).unwrap();
    let reference = |null: T| {
        T::reference(path, index, &bounds, null, single).map(|mut values| {
            if clipped {
                for v in values.iter_mut().filter(|v| !v.is_nan()) {
                    *v = T::from_wide(v.wide().clamp(lo, hi));
                }
            }
            values
        })
    };
    let Some(keep) = reference(T::ZERO) else {
        return false;
    };
    let nan = reference(<T as Sample>::NAN).unwrap();
    // A quantized float image's null pixels were NaN before compression.
    // `Blank::Keep` reads them as NaN; cfitsio without null checking
    // dequantizes the `ZBLANK` integer marking them.
    let quantized_null = |i: usize, g: T| {
        matches!(
            hdu.info,
            HduInfo::CompressedImage {
                zbitpix: -32 | -64,
                ..
            }
        ) && g.is_nan()
            && nan[i].is_nan()
    };
    let got: Vec<T> = read_physical(file, hdu, region, Blank::Keep).unwrap();
    let differ = got
        .iter()
        .zip(&keep)
        .enumerate()
        .position(|(i, (g, w))| g.bits() != w.bits() && !quantized_null(i, *g));
    if let Some(i) = differ {
        panic!(
            "{what} {region:?}: Blank::Keep pixel {i}: {:?} vs cfitsio {:?}",
            got[i], keep[i]
        );
    }
    let got: Vec<T> = read_physical(file, hdu, region, Blank::Nan).unwrap();
    for (i, (g, w)) in got.iter().zip(&nan).enumerate() {
        assert!(
            g == w || (g.is_nan() && w.is_nan()),
            "{what} {region:?}: Blank::Nan pixel {i}: {g:?} vs cfitsio {w:?}"
        );
    }
    true
}

fn check_file(path: &Path, what: &str) -> usize {
    let file = std::fs::read(path).unwrap();
    let Ok(parsed) = parse_fits(&file) else {
        return 0;
    };
    let mut checked = 0;
    for (index, hdu) in parsed.iter().enumerate() {
        let dims = match &hdu.info {
            HduInfo::Primary { naxes, .. } | HduInfo::Image { naxes, .. } => naxes.clone(),
            HduInfo::CompressedImage { znaxes, .. } => znaxes.clone(),
            _ => continue,
        };
        if dims.is_empty() || dims.contains(&0) {
            continue;
        }
        let what = format!("{what} HDU {index}");
        // The middle third of every axis.
        let middle = Region::Box(dims.iter().map(|&n| n / 3..n - n / 3).collect());
        if read_physical::<f32>(&file, hdu, &Region::Whole, Blank::Nan).is_err() {
            continue;
        }
        for region in [Region::Whole, middle] {
            if check::<f32>(path, &file, index, &region, &what) {
                check::<f64>(path, &file, index, &region, &what);
                checked += 1;
            }
        }
    }
    checked
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != ".git") {
                collect(&path, out);
            }
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e, "fits" | "fit" | "fz"))
        {
            out.push(path);
        }
    }
}

#[test]
fn corpus_physical_reads_match_cfitsio() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fits-test-cases");
    if !dir.is_dir() {
        eprintln!("Skipping: fits-test-cases not checked out");
        return;
    }
    let mut files = Vec::new();
    collect(&dir, &mut files);
    files.sort();
    let checked: usize = files
        .iter()
        .map(|path| check_file(path, &path.display().to_string()))
        .sum();
    assert!(checked > 100, "only {checked} reads checked");
}

fn card(keyword: &str, value: Value) -> Card {
    Card::new(keyword, value).unwrap()
}

const DIMS: [usize; 3] = [29, 17, 2];

fn field(i: usize) -> f64 {
    200.0 + 90.0 * ((i % 29) as f64 / 4.0).sin() + ((i * 7919) % 13) as f64
}

fn plain(dir: &Path, name: &str, bitpix: i64, be: Vec<u8>, extra: &[Card]) -> PathBuf {
    let mut cards = build_primary_header(bitpix, &DIMS).unwrap();
    cards.extend_from_slice(extra);
    let mut file = serialize_header(&cards).unwrap();
    file.extend(be);
    file.resize(fitsio_pure::block::padded_byte_len(file.len()), 0);
    let path = dir.join(name);
    std::fs::write(&path, file).unwrap();
    path
}

fn compressed<T: CompressPixel>(
    dir: &Path,
    name: &str,
    pixels: &[T],
    opts: &TileCompression,
    extra: &[Card],
) -> PathBuf {
    let mut file = serialize_header(&build_primary_header(8, &[]).unwrap()).unwrap();
    file.extend(compress_image_hdu(&DIMS, pixels, opts, extra).unwrap());
    let path = dir.join(name);
    std::fs::write(&path, file).unwrap();
    path
}

#[test]
fn scaled_blank_and_compressed_images_match_cfitsio() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let n: usize = DIMS.iter().product();
    let ints: Vec<i64> = (0..n)
        .map(|i| if i % 7 == 0 { 9 } else { field(i) as i64 })
        .collect();
    let mut floats: Vec<f64> = (0..n).map(field).collect();
    floats[3] = f64::NAN;
    floats[4] = -0.0;
    let blank = card("BLANK", Value::Integer(9));
    let bscale = card("BSCALE", Value::Float(0.25));
    let bzero = card("BZERO", Value::Float(-17.5));
    let mut paths = Vec::new();
    for (tag, extra) in [
        ("plain", vec![]),
        ("blank", vec![blank.clone()]),
        ("scaled", vec![bscale.clone(), bzero.clone()]),
        (
            "scaled-blank",
            vec![blank.clone(), bscale.clone(), bzero.clone()],
        ),
    ] {
        let be8 = ints.iter().map(|&v| v as u8).collect();
        let be16 = ints
            .iter()
            .flat_map(|&v| (v as i16).to_be_bytes())
            .collect();
        let be32 = ints
            .iter()
            .flat_map(|&v| (v as i32).to_be_bytes())
            .collect();
        let be64 = ints.iter().flat_map(|&v| v.to_be_bytes()).collect();
        let f32s = floats
            .iter()
            .flat_map(|&v| (v as f32).to_be_bytes())
            .collect();
        let f64s = floats.iter().flat_map(|&v| v.to_be_bytes()).collect();
        for (bitpix, be) in [
            (8, be8),
            (16, be16),
            (32, be32),
            (64, be64),
            (-32, f32s),
            (-64, f64s),
        ] {
            paths.push(plain(
                dir,
                &format!("{tag}{bitpix}.fits"),
                bitpix,
                be,
                &extra,
            ));
        }
    }
    let i16s: Vec<i16> = ints.iter().map(|&v| v as i16).collect();
    let u16s: Vec<u16> = ints.iter().map(|&v| v as u16 * 50).collect();
    let i32s: Vec<i32> = ints.iter().map(|&v| v as i32).collect();
    let f32s: Vec<f32> = (0..n).map(|i| field(i) as f32).collect();
    for (name, opts) in [
        ("rice", TileCompression::rice().tile_dims(&[8, 5, 1])),
        ("gzip", TileCompression::gzip()),
        ("gzip2", TileCompression::gzip2().tile_dims(&[29, 4, 1])),
        (
            "hcompress",
            TileCompression::hcompress().tile_dims(&[29, 17, 1]),
        ),
    ] {
        paths.push(compressed(
            dir,
            &format!("{name}-i16.fits"),
            &i16s,
            &opts,
            &[blank.clone()],
        ));
        paths.push(compressed(
            dir,
            &format!("{name}-u16.fits"),
            &u16s,
            &opts,
            &[],
        ));
        paths.push(compressed(
            dir,
            &format!("{name}-i32.fits"),
            &i32s,
            &opts,
            &[],
        ));
        paths.push(compressed(
            dir,
            &format!("{name}-f32.fits"),
            &f32s,
            &opts,
            &[],
        ));
    }
    for path in paths {
        let what = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            check_file(&path, &what) > 0,
            "{what}: cfitsio could not read it"
        );
    }
}
