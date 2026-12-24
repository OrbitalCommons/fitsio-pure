//! Files to edit, and random edits to make to them with every compat write
//! operation, applied to whichever file they are given.

use super::fp;

use fp::bintable::{BinaryColumnData, BinaryColumnDescriptor, BinaryColumnType};
use fp::compat::errors::Error;
use fp::compat::images::{ImageDescription, ImageType};
use fp::compat::tables::{ColumnDataType, ColumnDescription};
use fp::compat::FitsFile;
use fp::header::{serialize_header, Card};
use fp::value::Value;

pub const BLOCK: usize = 2880;

/// A small deterministic generator (SplitMix64).
pub struct Rng(pub u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number below `n`.
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

fn card(keyword: &str, value: Value) -> Card {
    Card::new(keyword, value).unwrap()
}

/// A binary table with a gap after its rows and then a heap, and `THEAP`
/// saying where, its descriptors pointing into the heap.
fn heap_table() -> Vec<u8> {
    let rows = 5;
    let theap = rows * 12 + 40;
    let heap: Vec<u8> = (0..4000).map(|i| (i % 253 + 1) as u8).collect();
    let cards = [
        card("XTENSION", Value::String("BINTABLE".into())),
        card("BITPIX", Value::Integer(8)),
        card("NAXIS", Value::Integer(2)),
        card("NAXIS1", Value::Integer(12)),
        card("NAXIS2", Value::Integer(rows as i64)),
        card("PCOUNT", Value::Integer((40 + heap.len()) as i64)),
        card("GCOUNT", Value::Integer(1)),
        card("TFIELDS", Value::Integer(2)),
        card("TTYPE1", Value::String("ID".into())),
        card("TFORM1", Value::String("J".into())),
        card("TTYPE2", Value::String("VAR".into())),
        card("TFORM2", Value::String("PB(800)".into())),
        card("THEAP", Value::Integer(theap as i64)),
        card("EXTNAME", Value::String("HEAP".into())),
    ];
    let mut bytes = serialize_header(&cards).unwrap();
    for row in 0..rows {
        for value in [row, 800, row * 800i32] {
            bytes.extend(value.to_be_bytes());
        }
    }
    bytes.extend([0xee; 40]);
    bytes.extend(heap);
    bytes.resize(bytes.len().next_multiple_of(BLOCK), 0);
    bytes
}

/// A binary table with rows longer than a megabyte is written in, less one.
fn wide_table() -> Vec<u8> {
    let column = |name: &str, repeat, col_type, byte_width| BinaryColumnDescriptor {
        name: Some(name.into()),
        repeat,
        col_type,
        byte_width,
        tdim: None,
    };
    fp::bintable::serialize_binary_table_hdu(
        &[
            column("ID", 1, BinaryColumnType::Int, 4),
            column("PAD", 6000, BinaryColumnType::Byte, 6000),
            column("X", 2, BinaryColumnType::Double, 16),
        ],
        &[
            BinaryColumnData::Int(vec![1, 2, 3]),
            BinaryColumnData::Byte((0..18000).map(|i| (i % 251) as u8).collect()),
            BinaryColumnData::Double(vec![0.5; 6]),
        ],
        3,
    )
    .unwrap()
}

/// A file of every kind of HDU, with room to grow in some and not in others.
pub fn many_hdus() -> Vec<u8> {
    let mut f = FitsFile::create_in_memory_with_custom_primary(&ImageDescription {
        data_type: ImageType::Short,
        dimensions: &[7, 10],
    })
    .unwrap();
    let hdu = f.primary_hdu().unwrap();
    hdu.write_image(&mut f, &(0..70).collect::<Vec<i16>>())
        .unwrap();
    for (name, data_type, dimensions) in [
        ("SCI", ImageType::Float, &[30, 40][..]),
        ("COUNTS", ImageType::UnsignedShort, &[3, 4, 5]),
        ("EMPTY", ImageType::Long, &[]),
    ] {
        let desc = ImageDescription {
            data_type,
            dimensions,
        };
        let hdu = f.create_image(name, &desc).unwrap();
        let pixels: usize = match dimensions {
            [] => 0,
            dims => dims.iter().product(),
        };
        hdu.write_image(&mut f, &(0..pixels as i32).collect::<Vec<i32>>())
            .unwrap();
    }
    // Leave SCI's header one free card.
    let sci = f.hdu("SCI").unwrap();
    while f.parsed().unwrap().hdus[1].cards.len() < 34 {
        let n = f.parsed().unwrap().hdus[1].cards.len();
        sci.write_key(&mut f, &format!("FILL{n}"), n as i64)
            .unwrap();
    }
    let hdu = f.create_table("ROWS", &row_columns()).unwrap();
    hdu.write_col(&mut f, "I", &(0..40).collect::<Vec<i32>>())
        .unwrap();
    f.create_ascii_table("TEXT", &ascii_columns()).unwrap();
    let mut bytes = f.into_bytes().unwrap();
    bytes.extend(heap_table());
    bytes.extend(wide_table());
    bytes
}

fn row_columns() -> Vec<fp::compat::tables::ConcreteColumnDescription> {
    [
        ("I", ColumnDataType::Int, 1),
        ("V", ColumnDataType::Float, 3),
        ("NAME", ColumnDataType::String, 9),
        ("BITS", ColumnDataType::Bit, 13),
        ("U", ColumnDataType::UnsignedShort, 1),
        ("BYTES", ColumnDataType::Byte, 2),
    ]
    .map(|(name, typ, repeat)| {
        ColumnDescription::new(name)
            .with_type(typ)
            .that_repeats(repeat)
            .create()
            .unwrap()
    })
    .to_vec()
}

fn ascii_columns() -> Vec<fp::table::AsciiColumnDescriptor> {
    vec![fp::table::AsciiColumnDescriptor {
        name: Some("LINE".into()),
        format: fp::table::AsciiColumnFormat::Character(12),
        tbcol: 0,
    }]
}

/// A result as text, to compare.
fn said<T: std::fmt::Debug>(result: Result<T, Error>) -> String {
    format!("{result:?}")
}

/// Make the edit `rng` gives to `f`, and say what it was and what came back.
/// The same `rng` gives the same edit to files holding the same bytes.
pub fn random_edit(f: &mut FitsFile, rng: &mut Rng) -> String {
    let count = f.num_hdus().unwrap_or(1);
    // Now and then, an HDU that isn't there.
    let missing = rng.one_in(20) as usize;
    let number = rng.below(count + missing);
    let hdu = match f.hdu(number) {
        Ok(hdu) => hdu,
        Err(e) => return format!("hdu {number}: {e:?}"),
    };
    let n = rng.below(1000) as i64;
    let (what, result) = match rng.below(24) {
        0 => {
            let key = format!("KEY{}", n % 12);
            let result = hdu.write_key(f, &key, n);
            (format!("key {key}"), said(result))
        }
        1 => {
            let result = hdu.write_key(f, "OBJECT", (format!("target {n}"), "what it is"));
            ("commented key".into(), said(result))
        }
        2 => {
            let text = "long string ".repeat(rng.below(60));
            ("long string".into(), said(hdu.write_key(f, "LONG", text)))
        }
        3 => {
            let result = hdu.write_key(f, "ESO DET CHIP NAME", n as f64 / 7.0);
            ("hierarch key".into(), said(result))
        }
        4 => ("bad key".into(), said(hdu.write_key(f, "BAD KEY=", n))),
        5 => {
            let text = "a comment, ".repeat(rng.below(400));
            ("comment".into(), said(hdu.write_comment(f, &text)))
        }
        6 => ("history".into(), said(hdu.write_history(f, "done"))),
        7 => ("longwarn".into(), said(hdu.write_key_longwarn(f))),
        8 => {
            // Structural keywords, which change where the HDUs lie, or make
            // the file one that can't be read.
            let key = ["NAXIS1", "NAXIS2", "BZERO", "BITPIX", "EXTNAME", "THEAP"][rng.below(6)];
            match rng.one_in(6) {
                true => (format!("key {key}"), said(hdu.write_key(f, key, n % 40))),
                false => ("read key".into(), said(hdu.read_key::<String>(f, key))),
            }
        }
        9 => {
            let types = [
                ImageType::Byte,
                ImageType::UnsignedShort,
                ImageType::Float,
                ImageType::LongLong,
            ];
            let dimensions = [rng.below(60), rng.below(40), rng.below(3)];
            let desc = ImageDescription {
                data_type: types[rng.below(4)],
                dimensions: &dimensions[..rng.below(4)],
            };
            let result = f.create_image(format!("IMG{n}"), &desc);
            (format!("create {desc:?}"), said(result))
        }
        10 => {
            let result = f.create_table(format!("TAB{n}"), &row_columns()[..rng.below(6) + 1]);
            ("create table".into(), said(result))
        }
        11 => {
            let result = f.create_ascii_table("ASCII", &ascii_columns());
            ("create ascii table".into(), said(result))
        }
        12 => {
            let pixels: Vec<f32> = (0..rng.below(1300)).map(|i| i as f32 * 0.5).collect();
            let what = format!("write {} f32", pixels.len());
            (what, said(hdu.write_image(f, &pixels)))
        }
        13 => {
            // Fails partway, or at once, in images these don't fit.
            let mut pixels: Vec<i64> = (0..60).collect();
            pixels[rng.below(60)] = i64::MAX;
            (
                "write overflowing".into(),
                said(hdu.write_image(f, &pixels)),
            )
        }
        14 => {
            let start = rng.below(80);
            let end = start + rng.below(80);
            let mut data = vec![n as u16; end - start];
            if let Some(last) = data.last_mut() {
                *last = u16::MAX;
            }
            let result = hdu.write_section(f, start, end, &data);
            (format!("write section {start}..{end}"), said(result))
        }
        15 => {
            let mut range = |len: usize| {
                let start = rng.below(len);
                start..start + rng.below(len - start + 2)
            };
            let ranges = [range(7), range(5), range(3)];
            let ranges = &ranges[..2 + (n % 2) as usize];
            let count = ranges.iter().map(|r| r.len()).product();
            let data = vec![n as i32 - 500; count];
            let result = hdu.write_region(f, &ranges.iter().collect::<Vec<_>>(), &data);
            (format!("write region {ranges:?}"), said(result))
        }
        16 | 17 => {
            let first = rng.below(100);
            let rows = first..first + rng.below(if n % 9 == 0 { 3000 } else { 30 });
            let column = ["I", "ID", "U", "BYTES", "NAME", "V", "none"][rng.below(7)];
            let data: Vec<i32> = rows.clone().map(|r| r as i32 - (n % 3) as i32).collect();
            let result = hdu.write_col_range(f, column, &data, &rows);
            (format!("write {column} {rows:?}"), said(result))
        }
        18 => {
            let column = ["V", "X"][rng.below(2)];
            let data = vec![n as f64 / 3.0; 6 * rng.below(20)];
            (
                format!("write {column}"),
                said(hdu.write_col(f, column, &data)),
            )
        }
        19 => {
            let column = ["NAME", "I"][rng.below(2)];
            let data: Vec<String> = (0..rng.below(90)).map(|i| format!("row {i}")).collect();
            (
                format!("write {column}"),
                said(hdu.write_col(f, column, &data)),
            )
        }
        20 => {
            let (row, bit) = (rng.below(60), rng.below(18));
            let bits: Vec<bool> = (0..rng.below(200)).map(|i| i % 3 == 0).collect();
            let result = hdu.write_col_bit(f, "BITS", row, bit, &bits);
            (format!("write bits {row}, {bit}"), said(result))
        }
        21 => ("flush".into(), said(f.flush())),
        22 => {
            let what = match hdu.info {
                fp::compat::hdu::HduInfo::ImageInfo { .. } => said(hdu.read_image::<Vec<f64>>(f)),
                _ => said(hdu.read_col::<i64>(f, "I")) + &said(hdu.read_col::<i64>(f, "ID")),
            };
            ("read".into(), what)
        }
        _ => {
            if rng.one_in(8) {
                f.set_data(match rng.one_in(3) {
                    true => b"not a FITS file".to_vec(),
                    false => many_hdus(),
                });
            }
            ("maybe set_data".into(), String::new())
        }
    };
    format!("HDU {number}, {what}: {result}")
}
