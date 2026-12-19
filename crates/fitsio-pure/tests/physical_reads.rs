//! `read_physical`, in memory and streamed, against the existing physical
//! reads: the whole image bit for bit, and every region as a slice of it.

use std::cell::Cell;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use fitsio_pure::compress::{compress_image_hdu, CompressPixel, TileCompression};
use fitsio_pure::hdu::{parse_fits, Hdu, HduInfo};
use fitsio_pure::header::{serialize_header, Card};
use fitsio_pure::image::{
    equivalent_bitpix, image_dimensions, physical_range, read_image_data, read_image_physical,
    read_image_physical_f32, read_physical, read_physical_into, Blank, Region,
};
use fitsio_pure::primary::build_primary_header;
use fitsio_pure::stream::FitsReader;
use fitsio_pure::value::Value;
use fitsio_pure::Error;

fn corpus_files() -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fits-test-cases");
    let mut out = Vec::new();
    if dir.is_dir() {
        collect(&dir, &mut out);
    }
    out.sort();
    out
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
            .is_some_and(|e| matches!(e, "fits" | "fit" | "fz" | "metafits" | "uvfits"))
        {
            out.push(path);
        }
    }
}

/// A `Read` that only implements `Read`, so the reader reads and discards.
struct ReadOnly<R>(R);

impl<R: Read> Read for ReadOnly<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

/// Counts the bytes read through a seekable reader.
struct Counting<R> {
    inner: R,
    read: Rc<Cell<u64>>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.set(self.read.get() + n as u64);
        Ok(n)
    }
}

impl<R: Seek> Seek for Counting<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

fn bits32(v: &[f32]) -> Vec<u32> {
    v.iter().map(|x| x.to_bits()).collect()
}

fn bits64(v: &[f64]) -> Vec<u64> {
    v.iter().map(|x| x.to_bits()).collect()
}

/// The pixels of box `bounds` of a flat image of dimensions `dims`.
fn slice<T: Copy>(whole: &[T], dims: &[usize], bounds: &[Range<usize>]) -> Vec<T> {
    let mut out = Vec::new();
    if bounds.iter().any(|r| r.is_empty()) {
        return out;
    }
    let mut coord: Vec<usize> = bounds.iter().map(|r| r.start).collect();
    loop {
        let mut index = 0;
        for ax in (0..dims.len()).rev() {
            index = index * dims[ax] + coord[ax];
        }
        out.push(whole[index]);
        let mut ax = 0;
        loop {
            if ax == dims.len() {
                return out;
            }
            coord[ax] += 1;
            if coord[ax] < bounds[ax].end {
                break;
            }
            coord[ax] = bounds[ax].start;
            ax += 1;
        }
    }
}

/// A small deterministic generator for region boxes.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) % n.max(1) as u64) as usize
    }
}

/// Regions of an image of dimensions `dims`: planes, row ranges and boxes.
fn regions(dims: &[usize], count: usize) -> Vec<Region> {
    let mut out = vec![Region::Plane(0)];
    let planes: usize = dims.iter().skip(2).product();
    if planes > 1 {
        out.push(Region::Plane(planes - 1));
    }
    if dims.len() >= 2 {
        out.push(Region::Rows {
            plane: planes - 1,
            rows: dims[1] / 3..dims[1] - dims[1] / 4,
        });
    }
    let mut rng = Lcg(dims.iter().sum::<usize>() as u64);
    for _ in 0..count {
        out.push(Region::Box(
            dims.iter()
                .map(|&n| {
                    let a = rng.below(n + 1);
                    let b = rng.below(n + 1);
                    a.min(b)..a.max(b).max(a.min(b) + usize::from(n > 0 && a.min(b) < n))
                })
                .collect(),
        ));
    }
    out
}

/// Positions a fresh reader of each kind at HDU `index`.
fn reader_at<R: Read>(mut reader: FitsReader<R>, index: usize) -> FitsReader<R> {
    for _ in 0..=index {
        reader.next_hdu().unwrap().unwrap();
    }
    reader
}

/// Every way of reading `region` of HDU `index` of `file` as `f32` and
/// `f64`, against slicing the existing whole-image physical reads.
fn check_hdu(file: &[u8], hdu: &Hdu, index: usize, what: &str, boxes: usize) {
    let Ok(want32) = read_image_physical_f32(file, hdu) else {
        assert!(
            read_physical::<f32>(file, hdu, &Region::Whole, Blank::Nan).is_err(),
            "{what}: existing read fails, new one doesn't"
        );
        return;
    };
    let want64 = read_image_physical(file, hdu).unwrap();
    let dims = image_dimensions(hdu).unwrap();
    let mut all = vec![Region::Whole];
    if !want32.is_empty() {
        let regions = regions(&dims, boxes);
        // Large images get one box, to keep debug-build runs short.
        if want32.len() > 1 << 18 {
            all.extend(regions.into_iter().last());
        } else {
            all.extend(regions);
        }
    }
    for region in &all {
        let what = format!("{what} {region:?}");
        let bounds = region.bounds(&dims).unwrap();
        let (w32, w64) = if bounds.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            (
                slice(&want32, &dims, &bounds),
                slice(&want64, &dims, &bounds),
            )
        };
        let got: Vec<f32> = read_physical(file, hdu, region, Blank::Nan).unwrap();
        assert_eq!(bits32(&got), bits32(&w32), "{what}: f32 in memory");
        let got: Vec<f64> = read_physical(file, hdu, region, Blank::Nan).unwrap();
        assert_eq!(bits64(&got), bits64(&w64), "{what}: f64 in memory");

        let mut reader = reader_at(FitsReader::from_slice(file), index);
        let got: Vec<f32> = reader.read_physical(region, Blank::Nan).unwrap();
        assert_eq!(bits32(&got), bits32(&w32), "{what}: f32 seekable stream");
        // The next HDU is still found after a partial read.
        reader.next_hdu().unwrap();

        let mut reader = reader_at(FitsReader::new(ReadOnly(file)), index);
        let got: Vec<f64> = reader.read_physical(region, Blank::Nan).unwrap();
        assert_eq!(bits64(&got), bits64(&w64), "{what}: f64 read-only stream");
    }
}

#[test]
fn corpus_physical_reads_match_the_existing_ones() {
    let files = corpus_files();
    if files.is_empty() {
        eprintln!("Skipping: fits-test-cases not checked out");
        return;
    }
    let mut images = 0;
    for path in files {
        let file = std::fs::read(&path).unwrap();
        let Ok(parsed) = parse_fits(&file) else {
            continue;
        };
        for (index, hdu) in parsed.iter().enumerate() {
            if !matches!(
                hdu.info,
                HduInfo::Primary { .. } | HduInfo::Image { .. } | HduInfo::CompressedImage { .. }
            ) {
                continue;
            }
            let what = format!("{} HDU {index}", path.display());
            check_hdu(&file, hdu, index, &what, 4);
            images += 1;
        }
    }
    assert!(images > 100, "only {images} images");
}

fn card(keyword: &str, value: Value) -> Card {
    Card::new(keyword, value).unwrap()
}

const DIMS: [usize; 3] = [37, 23, 3];

fn npix() -> usize {
    DIMS.iter().product()
}

fn plain_file(bitpix: i64, be: &[u8], extra: &[Card]) -> Vec<u8> {
    let mut cards = build_primary_header(bitpix, &DIMS).unwrap();
    cards.extend_from_slice(extra);
    let mut file = serialize_header(&cards).unwrap();
    file.extend_from_slice(be);
    file.resize(fitsio_pure::block::padded_byte_len(file.len()), 0);
    // A second HDU, so reads must leave the stream where it can be found.
    file.extend(serialize_header(&build_primary_header(8, &[]).unwrap()).unwrap());
    file
}

fn compressed_file<T: CompressPixel>(
    pixels: &[T],
    opts: &TileCompression,
    extra: &[Card],
) -> Vec<u8> {
    let mut file = serialize_header(&build_primary_header(8, &[]).unwrap()).unwrap();
    file.extend(compress_image_hdu(&DIMS, pixels, opts, extra).unwrap());
    file
}

fn check_file(file: &[u8], what: &str) {
    let parsed = parse_fits(file).unwrap();
    let index = parsed.first_image().map(|h| h.header_start).unwrap();
    let index = parsed.iter().position(|h| h.header_start == index).unwrap();
    check_hdu(file, &parsed.hdus[index], index, what, 40);
}

fn field(i: usize) -> f64 {
    300.0 + 120.0 * ((i % 37) as f64 / 5.0).sin() + ((i * 7919) % 17) as f64
}

#[test]
fn plain_images_of_every_bitpix_read_by_region() {
    let blank = [card("BLANK", Value::Integer(7))];
    let scaled = [
        card("BSCALE", Value::Float(0.5)),
        card("BZERO", Value::Float(-3.25)),
    ];
    let n = npix();
    let ints: Vec<i64> = (0..n)
        .map(|i| if i % 11 == 0 { 7 } else { field(i) as i64 })
        .collect();
    let mut floats: Vec<f64> = (0..n).map(field).collect();
    floats[5] = f64::NAN;
    floats[6] = -0.0;
    for extra in [&[][..], &blank[..], &scaled[..]] {
        let be8: Vec<u8> = ints.iter().map(|&v| v as u8).collect();
        let be16: Vec<u8> = ints
            .iter()
            .flat_map(|&v| (v as i16).to_be_bytes())
            .collect();
        let be32: Vec<u8> = ints
            .iter()
            .flat_map(|&v| (v as i32 * 1000).to_be_bytes())
            .collect();
        let be64: Vec<u8> = ints.iter().flat_map(|&v| (v << 40).to_be_bytes()).collect();
        let bef32: Vec<u8> = floats
            .iter()
            .flat_map(|&v| (v as f32).to_be_bytes())
            .collect();
        let bef64: Vec<u8> = floats.iter().flat_map(|&v| v.to_be_bytes()).collect();
        for (bitpix, be) in [
            (8, be8),
            (16, be16),
            (32, be32),
            (64, be64),
            (-32, bef32),
            (-64, bef64),
        ] {
            check_file(
                &plain_file(bitpix, &be, extra),
                &format!("BITPIX {bitpix} {extra:?}"),
            );
        }
    }
}

#[test]
fn compressed_images_of_every_codec_read_by_region() {
    let n = npix();
    let ints: Vec<i32> = (0..n).map(|i| field(i) as i32).collect();
    let floats: Vec<f32> = (0..n).map(|i| field(i) as f32).collect();
    let doubles: Vec<f64> = (0..n).map(field).collect();
    let codecs = [
        ("rice", TileCompression::rice()),
        ("gzip", TileCompression::gzip()),
        ("gzip2", TileCompression::gzip2()),
        ("hcompress", TileCompression::hcompress()),
    ];
    let blank = [card("BLANK", Value::Integer(300))];
    for (name, codec) in codecs {
        for tiling in [
            None,
            Some(vec![8, 6, 1]),
            Some(vec![37, 6, 1]),
            Some(vec![37, 23, 1]),
        ] {
            let opts = match &tiling {
                Some(dims) => codec.clone().tile_dims(dims),
                None if name == "hcompress" => codec.clone(),
                None => codec.clone().tile_rows(3),
            };
            let what = format!("{name} {tiling:?}");
            let u8s: Vec<u8> = ints.iter().map(|&v| v as u8).collect();
            let i16s: Vec<i16> = ints.iter().map(|&v| v as i16).collect();
            let u16s: Vec<u16> = ints.iter().map(|&v| v as u16 * 100).collect();
            check_file(&compressed_file(&u8s, &opts, &[]), &format!("{what} u8"));
            check_file(
                &compressed_file(&i16s, &opts, &blank),
                &format!("{what} i16 BLANK"),
            );
            check_file(&compressed_file(&u16s, &opts, &[]), &format!("{what} u16"));
            check_file(&compressed_file(&ints, &opts, &[]), &format!("{what} i32"));
            check_file(
                &compressed_file(&floats, &opts, &[]),
                &format!("{what} f32"),
            );
            check_file(
                &compressed_file(&doubles, &opts, &[]),
                &format!("{what} f64"),
            );
            if name.starts_with("gzip") {
                let lossless = opts.clone().lossless();
                check_file(
                    &compressed_file(&floats, &lossless, &[]),
                    &format!("{what} f32 lossless"),
                );
            }
        }
    }
}

/// Reverses the order of a compressed HDU's tiles in its heap, rewriting the
/// descriptors, so the heap is no longer in table order.
fn reverse_heap(file: &mut [u8]) {
    let parsed = parse_fits(file).unwrap();
    let hdu = parsed.hdus[1].clone();
    let HduInfo::CompressedImage { naxis1, naxis2, .. } = hdu.info else {
        panic!("not compressed");
    };
    assert!(hdu
        .cards
        .iter()
        .any(|c| c.keyword_str() == "TTYPE1"
            && c.value == Some(Value::String("COMPRESSED_DATA".into()))));
    let start = hdu.data_start;
    let heap = start + naxis1 * naxis2;
    let desc = |file: &[u8], row: usize| {
        let at = start + row * naxis1;
        let word =
            |i: usize| u32::from_be_bytes(file[at + i..at + i + 4].try_into().unwrap()) as usize;
        (word(0), word(4))
    };
    let tiles: Vec<Vec<u8>> = (0..naxis2)
        .map(|row| {
            let (len, off) = desc(file, row);
            file[heap + off..heap + off + len].to_vec()
        })
        .collect();
    let mut off = 0;
    for row in (0..naxis2).rev() {
        let at = start + row * naxis1;
        file[at + 4..at + 8].copy_from_slice(&(off as u32).to_be_bytes());
        file[heap + off..heap + off + tiles[row].len()].copy_from_slice(&tiles[row]);
        off += tiles[row].len();
    }
}

#[test]
fn a_heap_out_of_table_order_streams_the_same() {
    let ints: Vec<i32> = (0..npix()).map(|i| field(i) as i32).collect();
    let mut file = compressed_file(&ints, &TileCompression::rice().tile_dims(&[8, 5, 1]), &[]);
    let before: Vec<f32> = read_physical(
        &file,
        &parse_fits(&file).unwrap().hdus[1],
        &Region::Whole,
        Blank::Nan,
    )
    .unwrap();
    reverse_heap(&mut file);
    let after: Vec<f32> = read_physical(
        &file,
        &parse_fits(&file).unwrap().hdus[1],
        &Region::Whole,
        Blank::Nan,
    )
    .unwrap();
    assert_eq!(bits32(&before), bits32(&after));
    check_file(&file, "reversed heap");
}

/// An image whose tiles fill several of a stream read's batches, so batches
/// are read while earlier ones decode.
#[test]
fn compressed_reads_spanning_many_batches() {
    let dims = [1500, 2000];
    let mut rng = Lcg(5);
    // Noise barely compresses: about 2 bytes a pixel, 6 MB in all.
    let pixels: Vec<i16> = (0..dims[0] * dims[1])
        .map(|_| rng.below(1 << 16) as i16)
        .collect();
    let mut file = serialize_header(&build_primary_header(8, &[]).unwrap()).unwrap();
    file.extend(compress_image_hdu(&dims, &pixels, &TileCompression::rice(), &[]).unwrap());
    let parsed = parse_fits(&file).unwrap();
    assert!(parsed.hdus[1].data_len > 5 << 20);
    check_hdu(&file, &parsed.hdus[1], 1, "many batches", 1);
    // A narrow box reads each of its tiles on its own, still in batches.
    let region = Region::Box(vec![700..710, 100..1900]);
    let want: Vec<f32> = read_physical(&file, &parsed.hdus[1], &region, Blank::Nan).unwrap();
    let mut reader = reader_at(FitsReader::new(ReadOnly(&file[..])), 1);
    let got: Vec<f32> = reader.read_physical(&region, Blank::Nan).unwrap();
    assert_eq!(bits32(&got), bits32(&want));
}

#[test]
fn blank_policies() {
    let pixels: [i16; 4] = [7, -0, 3, 7];
    let be: Vec<u8> = pixels.iter().flat_map(|v| v.to_be_bytes()).collect();
    let dims = [4usize];
    let file_with = |extra: &[Card]| {
        let mut cards = build_primary_header(16, &dims).unwrap();
        cards.extend_from_slice(extra);
        let mut file = serialize_header(&cards).unwrap();
        file.extend_from_slice(&be);
        file.resize(fitsio_pure::block::padded_byte_len(file.len()), 0);
        file
    };
    let read = |file: &[u8], blank: Blank| -> Vec<f32> {
        let hdu = &parse_fits(file).unwrap().hdus[0];
        read_physical(file, hdu, &Region::Whole, blank).unwrap()
    };
    let unscaled = file_with(&[card("BLANK", Value::Integer(7))]);
    let nan = read(&unscaled, Blank::Nan);
    assert!(nan[0].is_nan() && nan[3].is_nan());
    assert_eq!(&nan[1..3], &[0.0, 3.0]);
    assert_eq!(read(&unscaled, Blank::Keep), vec![7.0, 0.0, 3.0, 7.0]);
    assert_eq!(
        read(&unscaled, Blank::NanIfScaled),
        vec![7.0, 0.0, 3.0, 7.0]
    );

    let scaled = file_with(&[
        card("BLANK", Value::Integer(7)),
        card("BZERO", Value::Float(10.0)),
    ]);
    assert_eq!(read(&scaled, Blank::Keep), vec![17.0, 10.0, 13.0, 17.0]);
    let if_scaled = read(&scaled, Blank::NanIfScaled);
    assert!(if_scaled[0].is_nan() && if_scaled[3].is_nan());

    // Unscaled floats: Nan canonicalises -0.0 and NaN payloads, Keep copies.
    let payload = f32::from_bits(0x7fc0_1234);
    let floats = [-0.0f32, payload, 1.5];
    let mut file = serialize_header(&build_primary_header(-32, &[3]).unwrap()).unwrap();
    file.extend(floats.iter().flat_map(|v| v.to_be_bytes()));
    file.resize(fitsio_pure::block::padded_byte_len(file.len()), 0);
    let hdu = &parse_fits(&file).unwrap().hdus[0];
    let nan: Vec<f32> = read_physical(&file, hdu, &Region::Whole, Blank::Nan).unwrap();
    assert_eq!(bits32(&nan), vec![0, f32::NAN.to_bits(), 1.5f32.to_bits()]);
    let keep: Vec<f32> = read_physical(&file, hdu, &Region::Whole, Blank::Keep).unwrap();
    assert_eq!(bits32(&keep), bits32(&floats));
    let keep: Vec<f64> = read_physical(&file, hdu, &Region::Whole, Blank::NanIfScaled).unwrap();
    assert_eq!(
        bits64(&keep),
        bits64(&floats.iter().map(|&v| v as f64).collect::<Vec<_>>())
    );
    let mut reader = FitsReader::from_slice(&file);
    reader.next_hdu().unwrap();
    let streamed: Vec<f32> = reader.read_physical(&Region::Whole, Blank::Keep).unwrap();
    assert_eq!(bits32(&streamed), bits32(&floats));
}

#[test]
fn region_reads_only_read_the_region() {
    let n = npix();
    let be: Vec<u8> = (0..n)
        .flat_map(|i| (field(i) as f32).to_be_bytes())
        .collect();
    let file = plain_file(-32, &be, &[]);
    let read_bytes = |region: &Region| {
        let count = Rc::new(Cell::new(0));
        let inner = Counting {
            inner: Cursor::new(&file[..]),
            read: count.clone(),
        };
        let mut reader = FitsReader::seekable(inner).unwrap();
        reader.next_hdu().unwrap();
        let header = count.get();
        let _: Vec<f32> = reader.read_physical(region, Blank::Nan).unwrap();
        count.get() - header
    };
    let plane = (DIMS[0] * DIMS[1] * 4) as u64;
    assert_eq!(read_bytes(&Region::Whole), 3 * plane);
    assert_eq!(read_bytes(&Region::Plane(2)), plane);
    assert_eq!(
        read_bytes(&Region::Rows {
            plane: 1,
            rows: 4..9
        }),
        (DIMS[0] * 5 * 4) as u64
    );

    let ints: Vec<i32> = (0..n).map(|i| field(i) as i32).collect();
    let file = compressed_file(&ints, &TileCompression::rice(), &[]);
    let read_bytes = |region: &Region| {
        let count = Rc::new(Cell::new(0));
        let inner = Counting {
            inner: Cursor::new(&file[..]),
            read: count.clone(),
        };
        let mut reader = FitsReader::seekable(inner).unwrap();
        reader.next_hdu().unwrap();
        reader.next_hdu().unwrap();
        let header = count.get();
        let _: Vec<f32> = reader.read_physical(region, Blank::Nan).unwrap();
        count.get() - header
    };
    let whole = read_bytes(&Region::Whole);
    let plane = read_bytes(&Region::Plane(1));
    assert!(plane * 2 < whole, "plane {plane} of {whole}");
}

#[test]
fn first_image_skips_an_empty_primary() {
    let ints: Vec<i32> = (0..npix()).map(|i| field(i) as i32).collect();
    let file = compressed_file(&ints, &TileCompression::rice(), &[]);
    let parsed = parse_fits(&file).unwrap();
    assert_eq!(
        parsed.first_image().unwrap().header_start,
        parsed.hdus[1].header_start
    );
    let mut reader = FitsReader::from_slice(&file);
    let hdu = reader.next_image_hdu().unwrap().unwrap();
    assert!(matches!(hdu.info, HduInfo::CompressedImage { .. }));
    assert!(reader.next_image_hdu().unwrap().is_none());

    let tables = serialize_header(&build_primary_header(8, &[]).unwrap()).unwrap();
    assert!(parse_fits(&tables).unwrap().first_image().is_none());
}

#[test]
fn equivalent_types_and_ranges() {
    let hdu_with = |bitpix: i64, extra: &[Card]| {
        let mut cards = build_primary_header(bitpix, &[1]).unwrap();
        cards.extend_from_slice(extra);
        Hdu::from_cards(cards, 0, 2880).unwrap()
    };
    let u16_zero = [card("BZERO", Value::Integer(32768))];
    assert_eq!(equivalent_bitpix(&hdu_with(16, &[])).unwrap(), 16);
    assert_eq!(equivalent_bitpix(&hdu_with(16, &u16_zero)).unwrap(), 20);
    assert_eq!(
        physical_range(&hdu_with(16, &u16_zero)).unwrap(),
        (0.0, 65535.0)
    );
    assert_eq!(
        equivalent_bitpix(&hdu_with(8, &[card("BZERO", Value::Integer(-128))])).unwrap(),
        10
    );
    let half = [card("BSCALE", Value::Float(-0.5))];
    assert_eq!(equivalent_bitpix(&hdu_with(16, &half)).unwrap(), -32);
    assert_eq!(physical_range(&hdu_with(8, &half)).unwrap(), (-127.5, 0.0));
}

#[test]
fn bad_regions_and_buffers_are_errors() {
    let be: Vec<u8> = (0..npix()).flat_map(|i| (i as i16).to_be_bytes()).collect();
    let file = plain_file(16, &be, &[]);
    let hdu = &parse_fits(&file).unwrap().hdus[0];
    for region in [
        Region::Plane(3),
        Region::Rows {
            plane: 0,
            rows: 20..24,
        },
        Region::Box(vec![0..1, 0..1]),
        Region::Box(vec![0..38, 0..1, 0..1]),
    ] {
        assert!(matches!(
            read_physical::<f32>(&file, hdu, &region, Blank::Nan),
            Err(Error::InvalidValue)
        ));
    }
    let mut short = vec![0f32; npix() - 1];
    assert!(matches!(
        read_physical_into(&file, hdu, &Region::Whole, Blank::Nan, &mut short),
        Err(Error::InvalidValue)
    ));
    let mut reader = FitsReader::from_slice(&file);
    reader.next_hdu().unwrap();
    assert!(reader
        .read_physical_into(&Region::Whole, Blank::Nan, &mut short)
        .is_err());
    let _: Vec<f32> = reader.read_physical(&Region::Plane(0), Blank::Nan).unwrap();
    assert!(reader
        .read_physical::<f32>(&Region::Plane(1), Blank::Nan)
        .is_err());
}

/// Every way of reading HDU 1 of `file` as `region`, as `(path, sum)`: the
/// physical reads in memory and streamed, and the whole-image reads.
fn every_read(file: &[u8], region: &Region) -> Vec<(&'static str, Result<f64, Error>)> {
    let sum32 = |v: Vec<f32>| v.iter().map(|&x| x as f64).sum::<f64>();
    let sum64 = |v: Vec<f64>| v.iter().sum::<f64>();
    let parsed = parse_fits(file).unwrap();
    let hdu = &parsed.hdus[1];
    let stream = || {
        let mut reader = FitsReader::from_slice(file);
        reader.next_hdu().unwrap();
        reader.next_hdu().unwrap();
        reader
    };
    let read_only = || {
        let mut reader = FitsReader::new(ReadOnly(file));
        reader.next_hdu().unwrap();
        reader.next_hdu().unwrap();
        reader
    };
    let mut reads = vec![
        (
            "memory f32",
            read_physical(file, hdu, region, Blank::Nan).map(sum32),
        ),
        (
            "memory f64",
            read_physical(file, hdu, region, Blank::Keep).map(sum64),
        ),
        (
            "stream f32",
            stream().read_physical(region, Blank::Nan).map(sum32),
        ),
        (
            "read-only stream f64",
            read_only().read_physical(region, Blank::Nan).map(sum64),
        ),
    ];
    if let Region::Box(ranges) = region {
        let n = ranges.iter().map(|r| r.len()).product();
        let mut out = vec![0f32; n];
        reads.push((
            "memory into",
            read_physical_into(file, hdu, region, Blank::Nan, &mut out).map(|()| sum32(out)),
        ));
    } else {
        reads.push((
            "read_image_physical_f32",
            read_image_physical_f32(file, hdu).map(sum32),
        ));
        reads.push((
            "read_image_physical",
            read_image_physical(file, hdu).map(sum64),
        ));
        reads.push(("read_image_data", read_image_data(file, hdu).map(|_| 0.0)));
        reads.push(("stream read_image", stream().read_image().map(|_| 0.0)));
    }
    reads
}

#[test]
fn lying_headers_are_errors_on_every_path() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fits-test-cases/malformed");
    if !dir.is_dir() {
        eprintln!("Skipping: fits-test-cases not checked out");
        return;
    }
    let corner = Region::Box(vec![0..10, 0..10]);
    for control in ["lying_ctrl_rows.fits", "lying_ctrl_one_tile.fits"] {
        let file = std::fs::read(dir.join(control)).unwrap();
        for (region, want) in [(&Region::Whole, 737_667.0), (&corner, 16_832.0)] {
            for (path, got) in every_read(&file, region) {
                if path.starts_with("read_image_data") || path == "stream read_image" {
                    assert!(got.is_ok(), "{control} {path}: {got:?}");
                } else {
                    assert_eq!(got.unwrap(), want, "{control} {region:?} {path}");
                }
            }
        }
    }
    for lying in [
        "lying_A_znaxis_1e6.fits",
        "lying_B_znaxis2_1e6.fits",
        "lying_C_one_tile_1e6.fits",
        "lying_C2_one_tile_4e4.fits",
    ] {
        let file = std::fs::read(dir.join(lying)).unwrap();
        for region in [&Region::Whole, &corner] {
            for (path, got) in every_read(&file, region) {
                assert!(got.is_err(), "{lying} {region:?} {path}: Ok({got:?})");
            }
        }
    }
}
