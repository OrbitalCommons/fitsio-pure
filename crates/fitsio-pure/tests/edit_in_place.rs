//! Editing in place: every edit does to the file on disk just what it does to
//! the copy in memory that `edit` and `create` save, and nothing in the
//! process reads what was there before.
#![cfg(feature = "compat")]

use std::path::{Path, PathBuf};

use fitsio_pure as fp;

use fp::compat::errors::Error;
use fp::compat::images::{ImageDescription, ImageType};
use fp::compat::tables::{ColumnDataType, ColumnDescription};
use fp::compat::FitsFile;

mod in_place_ops;
use in_place_ops::{many_hdus, random_edit, Rng, BLOCK};

/// The same path in two directories, one to edit in memory and one in place.
struct Pair {
    dirs: [tempfile::TempDir; 2],
}

impl Pair {
    fn new() -> Pair {
        Pair {
            dirs: [(); 2].map(|()| tempfile::tempdir().unwrap()),
        }
    }

    fn of(bytes: &[u8]) -> Pair {
        let pair = Pair::new();
        for path in pair.paths() {
            std::fs::write(path, bytes).unwrap();
        }
        pair
    }

    fn paths(&self) -> [PathBuf; 2] {
        [0, 1].map(|i| self.dirs[i].path().join("file.fits"))
    }

    fn edit(&self) -> [FitsFile; 2] {
        let [memory, disk] = self.paths();
        [
            FitsFile::edit(memory).unwrap(),
            FitsFile::edit_in_place(disk).unwrap(),
        ]
    }

    /// The two files' bytes, asserted equal.
    fn assert_same(&self, what: &str) -> Vec<u8> {
        let [memory, disk] = self.paths().map(|path| std::fs::read(path).unwrap());
        assert_same_bytes(&memory, &disk, what);
        disk
    }
}

fn assert_same_bytes(memory: &[u8], disk: &[u8], what: &str) {
    if memory != disk {
        let at = memory.iter().zip(disk).position(|(a, b)| a != b);
        let (memory, disk) = (memory.len(), disk.len());
        panic!("{what}: {memory} bytes in memory, {disk} on disk, first differing at {at:?}");
    }
}

/// Make the same edits to a file in memory and in place, checking after each
/// that they say and hold the same, and that what each keeps parsed is what
/// its bytes parse to.
fn compare_random_edits(pair: &Pair, [mut memory, mut disk]: [FitsFile; 2], seed: u64) {
    let [_, path] = pair.paths();
    assert!(disk.is_in_place() && !memory.is_in_place());
    let mut rngs = [Rng(seed), Rng(seed)];
    for step in 0..40 {
        let a = random_edit(&mut memory, &mut rngs[0]);
        let b = random_edit(&mut disk, &mut rngs[1]);
        let what = format!("seed {seed}, step {step}, {a}");
        assert_eq!(a, b, "{what}");
        let bytes = memory.data().unwrap();
        assert_same_bytes(bytes, &std::fs::read(&path).unwrap(), &what);
        if step % 3 == 0 {
            assert_same_bytes(bytes, disk.data().unwrap(), &what);
        }
        let parsed = format!("{:?}", fp::hdu::parse_fits(bytes));
        for file in [&memory, &disk] {
            match file.parsed() {
                Ok(hdus) => assert_eq!(format!("Ok({hdus:?})"), parsed, "{what}"),
                Err(_) => assert!(parsed.starts_with("Err"), "{what}"),
            }
        }
    }
    drop([memory, disk]);
    pair.assert_same(&format!("seed {seed}, dropped"));
}

#[test]
fn random_edits_leave_the_bytes_edit_does() {
    let whole = many_hdus();
    let mut unpadded = whole.clone();
    let last = fp::hdu::parse_fits(&whole).unwrap().hdus.pop().unwrap();
    unpadded.truncate(last.data_start + last.data_len);
    let mut trailing = whole.clone();
    trailing.extend([b'x'; 5000]);
    for seed in 0..160 {
        let bytes = match seed % 8 {
            0 => &unpadded,
            1 => &trailing,
            2 => &b"not a FITS file".to_vec(),
            _ => &whole,
        };
        let pair = Pair::of(bytes);
        let files = pair.edit();
        compare_random_edits(&pair, files, seed);
    }
}

#[test]
fn random_edits_leave_the_bytes_create_does() {
    let primary = ImageDescription {
        data_type: ImageType::UnsignedShort,
        dimensions: &[9, 11],
    };
    for seed in 1000..1060 {
        let pair = Pair::new();
        let [memory, disk] = pair.paths().map(|path| {
            let new = FitsFile::create(path);
            match seed % 2 {
                0 => new,
                _ => new.with_custom_primary(&primary),
            }
        });
        let files = [memory.open().unwrap(), disk.in_place().open().unwrap()];
        compare_random_edits(&pair, files, seed);
    }
}

/// Growing and shrinking the header and table of HDUs with others after
/// them, and of the last one, moves what follows by whole blocks.
#[test]
fn growing_and_shrinking_move_what_follows() {
    let bytes = many_hdus();
    let count = fp::hdu::parse_fits(&bytes).unwrap().len();
    let mut empty_block = bytes.clone();
    // A blank block in SCI's header, before the one with its last cards.
    let sci = fp::hdu::parse_fits(&bytes).unwrap().hdus[1].header_start;
    empty_block.splice(
        sci + 10 * 80..sci + 10 * 80,
        std::iter::repeat_n(b' ', BLOCK),
    );

    for number in 0..count {
        let pair = Pair::of(&bytes);
        let mut lens = vec![bytes.len()];
        let mut files = pair.edit();
        for text in [100, 5000] {
            for f in &mut files {
                let hdu = f.hdu(number).unwrap();
                hdu.write_key(f, "LONG", "y".repeat(text)).unwrap();
            }
            lens.push(files[1].data().unwrap().len());
        }
        for f in &mut files {
            let hdu = f.hdu(number).unwrap();
            hdu.write_key(f, "LONG", "short").unwrap();
        }
        lens.push(files[1].data().unwrap().len());
        drop(files);
        pair.assert_same(&format!("HDU {number}"));
        assert!(lens[2] > lens[1] && lens[3] < lens[2], "{number}: {lens:?}");
    }

    let pair = Pair::of(&empty_block);
    for mut f in pair.edit() {
        let hdu = f.hdu("SCI").unwrap();
        hdu.write_key(&mut f, "FILL20", -1).unwrap();
    }
    pair.assert_same("a header with a blank block");

    for (name, column) in [("ROWS", "I"), ("HEAP", "ID"), (&*wide_name(&bytes), "ID")] {
        let pair = Pair::of(&bytes);
        for mut f in pair.edit() {
            let hdu = match name.parse::<usize>() {
                Ok(number) => f.hdu(number).unwrap(),
                Err(_) => f.hdu(name).unwrap(),
            };
            // Within the padding, then past it by less and more than a block.
            for rows in [7, 60, 900] {
                let data: Vec<i32> = (0..rows).collect();
                hdu.write_col(&mut f, column, &data).unwrap();
            }
        }
        assert!(pair.assert_same(name).len() > bytes.len() + BLOCK);
    }
}

/// A last table without its block padding, as some writers leave it, grows:
/// the padding is written too.
#[test]
fn a_table_without_its_padding_grows() {
    let bytes = many_hdus();
    let table = fp::hdu::parse_fits(&bytes).unwrap().hdus.pop().unwrap();
    let unpadded = &bytes[..table.data_start + table.data_len];
    let pair = Pair::of(unpadded);
    for mut f in pair.edit() {
        let hdu = f.hdu(f.num_hdus().unwrap() - 1).unwrap();
        hdu.write_col(&mut f, "ID", &[4i32, 5, 6, 7]).unwrap();
        assert_eq!(hdu.read_col::<i32>(&f, "ID").unwrap(), [4, 5, 6, 7]);
        assert_eq!(
            hdu.read_col::<f64>(&f, "X").unwrap(),
            [0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.0, 0.0]
        );
    }
    assert_eq!(pair.assert_same("unpadded").len() % BLOCK, 0);
}

/// Bits are written where the header says, even if its rows overlap.
#[test]
fn bits_of_rows_shorter_than_their_columns_are_written() {
    let pair = Pair::of(&many_hdus());
    for mut f in pair.edit() {
        let hdu = f.hdu("ROWS").unwrap();
        hdu.write_key(&mut f, "NAXIS1", 1).unwrap();
        let bits = [true; 100];
        hdu.write_col_bit(&mut f, "BITS", 2, 3, &bits).unwrap();
    }
    pair.assert_same("overlapping rows");
}

/// The number of the last HDU, which has no name.
fn wide_name(bytes: &[u8]) -> String {
    (fp::hdu::parse_fits(bytes).unwrap().len() - 1).to_string()
}

/// Rows and pixels of more than one chunk, one failing in the second.
#[test]
fn writes_longer_than_a_chunk() {
    let pixels = 700_000;
    let pair = Pair::new();
    let [memory, disk] = pair.paths().map(FitsFile::create);
    let files = [memory.open().unwrap(), disk.in_place().open().unwrap()];
    let results = files.map(|mut f| {
        let mut said = Vec::new();
        let desc = ImageDescription {
            data_type: ImageType::Long,
            dimensions: &[pixels],
        };
        let image = f.create_image("BIG", &desc).unwrap();
        let mut data: Vec<i64> = (0..pixels as i64).collect();
        said.push(format!("{:?}", image.write_image(&mut f, &data)));
        data.iter_mut().for_each(|v| *v = -*v);
        data[600_000] = i64::MAX;
        said.push(format!("{:?}", image.write_image(&mut f, &data)));

        let columns = [
            ("A", ColumnDataType::Int, 1),
            ("B", ColumnDataType::Double, 2),
            ("BITS", ColumnDataType::Bit, 20),
        ]
        .map(|(name, typ, repeat)| {
            ColumnDescription::new(name)
                .with_type(typ)
                .that_repeats(repeat)
                .create()
                .unwrap()
        });
        let table = f.create_table("ROWS", &columns).unwrap();
        let rows: Vec<i32> = (0..150_000).collect();
        table.write_col(&mut f, "A", &rows).unwrap();
        table.write_col(&mut f, "B", &vec![0.25; 300_000]).unwrap();
        let bits: Vec<bool> = (0..2_400_000).map(|i| i % 5 == 0).collect();
        table.write_col_bit(&mut f, "BITS", 3, 7, &bits).unwrap();
        // Grow the image's header, moving the table, in more than one chunk.
        let text = "a long comment ".repeat(300);
        image.write_comment(&mut f, &text).unwrap();
        said
    });
    assert_eq!(results[0], results[1]);
    assert!(results[0][1].contains("overflow"), "{results:?}");
    pair.assert_same("long writes");
}

/// What `open` says a file holds, in a new handle.
fn read_anew(path: &Path) -> (usize, i64, Vec<i32>) {
    let f = FitsFile::open(path).unwrap();
    let count = f.num_hdus().unwrap();
    let f = FitsFile::open(path).unwrap();
    let hdu = f.hdu("SCI").unwrap();
    let seq = hdu.read_key(&f, "SEQ").unwrap();
    (count, seq, hdu.read_image(&f).unwrap())
}

fn sci_file(path: &Path) {
    let mut f = FitsFile::create(path).open().unwrap();
    let desc = ImageDescription {
        data_type: ImageType::Long,
        dimensions: &[4],
    };
    for name in ["SCI", "AFTER"] {
        let hdu = f.create_image(name, &desc).unwrap();
        hdu.write_key(&mut f, "SEQ", 0).unwrap();
        hdu.write_image(&mut f, &[0; 4]).unwrap();
    }
}

fn set_modified_an_hour_ago(path: &Path) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let then = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now.as_secs() / 60 * 60);
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(then - std::time::Duration::from_secs(3600))
        .unwrap();
}

/// New opens see each edit as soon as it is made, however little it changes of
/// what identifies the file: here not its length, inode or modification time.
#[test]
fn new_opens_read_what_was_just_written_in_place() {
    for keep_modified in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.fits");
        sci_file(&path);
        let mut f = FitsFile::edit_in_place(&path).unwrap();
        let hdu = f.hdu("SCI").unwrap();
        let mut hdus = 3;
        for seq in 1..=30 {
            if keep_modified {
                set_modified_an_hour_ago(&path);
                // Has its index cached.
                read_anew(&path);
            }
            hdu.write_key(&mut f, "SEQ", seq).unwrap();
            hdu.write_image(&mut f, &[seq as i32; 4]).unwrap();
            if seq % 10 == 0 {
                let desc = ImageDescription {
                    data_type: ImageType::Long,
                    dimensions: &[2],
                };
                f.create_image("NEW", &desc).unwrap();
                hdu.write_comment(&mut f, &"grow ".repeat(600)).unwrap();
                hdus += 1;
            }
            if keep_modified {
                set_modified_an_hour_ago(&path);
            }
            assert_eq!(
                read_anew(&path),
                (hdus, seq, vec![seq as i32; 4]),
                "{seq}, modification time kept: {keep_modified}"
            );
        }
    }
}

/// Handles already open read the pixels and rows now in the file, never a
/// block they kept, and fail rather than misread an HDU that has moved.
#[cfg(unix)]
#[test]
fn open_handles_read_what_was_written_or_fail() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file.fits");
    sci_file(&path);
    let reader = FitsFile::open(&path).unwrap();
    let other = FitsFile::edit_in_place(&path).unwrap();
    let snapshot = FitsFile::open(&path).unwrap();
    snapshot.data().unwrap();
    let handles = [&reader, &other];
    let pixels = |f: &FitsFile, name: &str| {
        let hdu = f.hdu(name)?;
        hdu.read_image::<Vec<i32>>(f)
    };
    for f in handles {
        assert_eq!(pixels(f, "SCI").unwrap(), [0; 4]);
        assert_eq!(pixels(f, "AFTER").unwrap(), [0; 4]);
    }

    let mut writer = FitsFile::edit_in_place(&path).unwrap();
    let after = writer.hdu("AFTER").unwrap();
    after.write_image(&mut writer, &[5; 4]).unwrap();
    for f in handles {
        assert_eq!(pixels(f, "AFTER").unwrap(), [5; 4]);
    }

    // The header is rewritten where it is.
    after.write_key(&mut writer, "SEQ", 7).unwrap();
    assert_eq!(pixels(&reader, "SCI").unwrap(), [0; 4]);
    for f in handles {
        assert!(pixels(f, "AFTER").is_err());
    }

    // Everything after the first header moves.
    let primary = writer.primary_hdu().unwrap();
    primary
        .write_comment(&mut writer, &"grow ".repeat(600))
        .unwrap();
    for f in handles {
        for name in ["SCI", "AFTER"] {
            let error = pixels(f, name).unwrap_err().to_string();
            assert!(error.contains("changed"), "{error}");
        }
        assert!(f.num_hdus().is_err());
    }
    assert_eq!(pixels(&writer, "AFTER").unwrap(), [5; 4]);

    // An outdated handle's writes would land in the wrong place.
    let mut other = other;
    let desc = ImageDescription {
        data_type: ImageType::Long,
        dimensions: &[2],
    };
    let bytes = std::fs::read(&path).unwrap();
    assert!(other.create_image("LOST", &desc).is_err());
    drop(other);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);

    // Nor does a handle that has read the file whole read that copy.
    for error in [
        snapshot.data().map(|_| ()).unwrap_err(),
        pixels(&snapshot, "AFTER").map(|_| ()).unwrap_err(),
        snapshot.into_bytes().map(|_| ()).unwrap_err(),
    ] {
        assert!(error.to_string().contains("changed"), "{error}");
    }
    drop(writer);
    assert_eq!(read_anew(&path).0, 3);
}

/// A handle whose `data` was read before another wrote pixels reads the new
/// ones, and doesn't pass off its copy as the file's bytes.
#[cfg(unix)]
#[test]
fn bytes_read_before_another_handle_wrote_are_not_used() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file.fits");
    sci_file(&path);
    let mut writer = FitsFile::edit_in_place(&path).unwrap();
    let handles = [
        FitsFile::open(&path).unwrap(),
        FitsFile::edit_in_place(&path).unwrap(),
    ];
    let before = std::fs::read(&path).unwrap();
    for f in &handles {
        assert_eq!(f.data().unwrap(), before);
    }

    let sci = writer.hdu("SCI").unwrap();
    sci.write_image(&mut writer, &[5; 4]).unwrap();
    let after = std::fs::read(&path).unwrap();
    assert_ne!(after, before);
    for mut f in handles {
        let hdu = f.hdu("SCI").unwrap();
        assert_eq!(hdu.read_image::<Vec<i32>>(&f).unwrap(), [5; 4]);
        assert_eq!(hdu.read_section::<Vec<i32>>(&f, 1, 2).unwrap(), [5]);
        let error = f.data().unwrap_err().to_string();
        assert!(error.contains("open it again"), "{error}");
        if f.is_in_place() {
            // Its own write drops the copy.
            hdu.write_section(&mut f, 0, 1, &[6]).unwrap();
            assert_eq!(f.data().unwrap(), std::fs::read(&path).unwrap());
            sci.write_image(&mut writer, &[5; 4]).unwrap();
        }
        assert_eq!(f.into_bytes().unwrap(), after);
    }
}

/// Files ending in an image, a binary table and an ASCII table, each with
/// where its data ends, short of its padding.
fn files_ending_in_each_kind() -> [(&'static str, Vec<u8>, usize); 3] {
    use fp::table::{serialize_ascii_table_hdu, AsciiColumnData, AsciiColumnDescriptor};
    let mut image = FitsFile::create_in_memory().unwrap();
    let desc = ImageDescription {
        data_type: ImageType::Long,
        dimensions: &[4],
    };
    let hdu = image.create_image("LAST", &desc).unwrap();
    hdu.write_image(&mut image, &[-1; 4]).unwrap();

    let mut table = FitsFile::create_in_memory().unwrap();
    let column = ColumnDescription::new("ID")
        .with_type(ColumnDataType::Int)
        .create()
        .unwrap();
    let hdu = table.create_table("LAST", &[column]).unwrap();
    hdu.write_col(&mut table, "ID", &[-1; 5]).unwrap();

    let column = AsciiColumnDescriptor {
        name: Some("ID".to_string()),
        format: fp::table::AsciiColumnFormat::Integer(6),
        tbcol: 0,
    };
    let ids = AsciiColumnData::Integer(vec![12; 5]);
    let mut ascii = FitsFile::create_in_memory().unwrap().into_bytes().unwrap();
    ascii.extend(serialize_ascii_table_hdu(&[column], &[ids]).unwrap());

    [
        ("image", image.into_bytes().unwrap()),
        ("table", table.into_bytes().unwrap()),
        ("ascii", ascii),
    ]
    .map(|(kind, mut bytes)| {
        let last = fp::hdu::parse_fits(&bytes).unwrap().hdus.pop().unwrap();
        let data_end = last.data_start + last.data_len;
        // As the standard has it, which the ASCII table's isn't.
        bytes[data_end..].fill(if kind == "ascii" { b' ' } else { 0 });
        (kind, bytes, data_end)
    })
}

type AddHdu = fn(&mut FitsFile) -> Result<fp::compat::hdu::FitsHdu, Error>;

/// Each way to add an HDU, called `NEW`.
const ADD_HDU: [(&str, AddHdu); 3] = [
    ("image", |f| {
        let desc = ImageDescription {
            data_type: ImageType::Short,
            dimensions: &[3],
        };
        let hdu = f.create_image("NEW", &desc)?;
        hdu.write_image(f, &[7i16; 3])?;
        Ok(hdu)
    }),
    ("table", |f| {
        let column = ColumnDescription::new("A")
            .with_type(ColumnDataType::Short)
            .create()?;
        let hdu = f.create_table("NEW", &[column])?;
        hdu.write_col(f, "A", &[7i16; 3])?;
        Ok(hdu)
    }),
    ("ascii", |f| {
        let column = fp::table::AsciiColumnDescriptor {
            name: Some("A".to_string()),
            format: fp::table::AsciiColumnFormat::Integer(6),
            tbcol: 0,
        };
        f.create_ascii_table("NEW", &[column])
    }),
];

/// An HDU added to a file whose last lacks some of its padding, or has zeros
/// or blanks after it, goes where it would if the file ended with that
/// padding, and so does the end of the file.
#[test]
fn hdus_are_added_at_the_padded_end_of_the_last() {
    for (last, padded, data_end) in files_ending_in_each_kind() {
        for (new, add) in ADD_HDU {
            let mut whole = FitsFile::create_in_memory().unwrap();
            whole.set_data(padded.clone());
            add(&mut whole).unwrap();
            let expected = whole.into_bytes().unwrap();
            let cut = [data_end, data_end + 100, padded.len()]
                .map(|len| (format!("cut to {len}"), padded[..len].to_vec()));
            // Less than a header, whole blocks, part of one, more than the
            // HDU takes, and more than is read at once.
            let filled = [100, BLOCK, 5000, 20_000, (1 << 20) + 5000]
                .into_iter()
                .flat_map(|len| [(0, len), (b' ', len)])
                .map(|(byte, len)| {
                    let what = format!("and {len} bytes of {byte}");
                    (what, [&padded[..], &vec![byte; len]].concat())
                });
            for (end, bytes) in cut.into_iter().chain(filled) {
                let what = format!("{new} after {last} {end}");
                let pair = Pair::of(&bytes);
                for mut f in pair.edit() {
                    assert_eq!(add(&mut f).unwrap().number, 2, "{what}");
                    assert_eq!(f.num_hdus().unwrap(), 3, "{what}");
                }
                assert_same_bytes(&expected, &pair.assert_same(&what), &what);
                for path in pair.paths() {
                    let f = FitsFile::open(path).unwrap();
                    assert_eq!(f.hdu("NEW").unwrap().number, 2, "{what}");
                }
            }
        }
    }
}

/// Bytes after the last HDU aren't overwritten, and don't hide a new HDU.
#[test]
fn hdus_are_not_added_after_bytes_that_are_not_one() {
    let tails = [
        vec![b'x'; 100],
        vec![b'x'; BLOCK],
        vec![b'x'; 5000],
        // Neither only zeros nor only blanks.
        [vec![0; BLOCK], vec![b' '; BLOCK]].concat(),
        [vec![0; (1 << 20) + 5000], vec![1]].concat(),
    ];
    for (last, padded, _) in files_ending_in_each_kind() {
        for tail in &tails {
            let bytes = [&padded[..], tail].concat();
            for (new, add) in ADD_HDU {
                let what = format!("{new} after {last} and {} bytes", tail.len());
                let pair = Pair::of(&bytes);
                for mut f in pair.edit() {
                    let error = add(&mut f).map(|_| ()).unwrap_err().to_string();
                    assert!(error.contains("after the last HDU"), "{what}: {error}");
                    assert_eq!(f.num_hdus().unwrap(), 2, "{what}");
                }
                assert_same_bytes(&bytes, &pair.assert_same(&what), &what);
            }
        }
    }
}

#[test]
fn set_data_data_and_into_bytes_work_on_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file.fits");
    sci_file(&path);
    let small = std::fs::read(&path).unwrap();
    let large = many_hdus();

    let mut f = FitsFile::edit_in_place(&path).unwrap();
    assert_eq!(f.data().unwrap(), small);
    for bytes in [&large, &small] {
        f.set_data(bytes.clone());
        assert_eq!(&std::fs::read(&path).unwrap(), bytes);
        assert_eq!(f.data().unwrap(), bytes);
        f.flush().unwrap();
    }
    let hdu = f.hdu("SCI").unwrap();
    hdu.write_image(&mut f, &[9; 4]).unwrap();
    let written = std::fs::read(&path).unwrap();
    assert_ne!(written, small);
    assert_eq!(f.data().unwrap(), written);
    assert_eq!(f.into_bytes().unwrap(), written);
    assert_eq!(std::fs::read(&path).unwrap(), written);
}

fn message(result: Result<FitsFile, Error>) -> String {
    match result {
        Ok(_) => panic!("opened"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn compressed_files_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file.fits.gz");
    // Enough of a gzip file for its first bytes to say so.
    let gz = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
    std::fs::write(&path, gz).unwrap();
    let error = message(FitsFile::edit_in_place(&path));
    assert!(error.contains("gzip") && error.contains("edit"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), gz);

    let path = dir.path().join("file.fits");
    std::fs::write(&path, "kept").unwrap();
    let spec = format!("{}[compress G]", path.display());
    let new = FitsFile::create(&spec).overwrite().in_place();
    let error = message(new.open());
    assert!(
        error.contains("compress") && error.contains("create"),
        "{error}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"kept");
}

#[test]
fn files_that_cannot_be_opened_for_writing_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let status = |result: Result<FitsFile, Error>| match result {
        Err(Error::Fits(e)) => e.status,
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("opened"),
    };
    let missing = dir.path().join("missing.fits");
    assert_eq!(status(FitsFile::edit_in_place(missing)), 104);
    assert_eq!(status(FitsFile::edit_in_place(dir.path())), 104);

    let path = dir.path().join("protected.fits");
    sci_file(&path);
    let bytes = std::fs::read(&path).unwrap();
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&path, permissions).unwrap();
    // Root can write to it all the same.
    if std::fs::OpenOptions::new().write(true).open(&path).is_err() {
        assert_eq!(status(FitsFile::edit_in_place(&path)), 104);
        let new = FitsFile::create(&path).overwrite().in_place();
        assert_eq!(status(new.open()), 105);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
    let new = FitsFile::create(&path).in_place();
    assert!(matches!(new.open(), Err(Error::ExistingFile(_))));

    // As for any handle to a file opened to read.
    let mut f = FitsFile::open(&path).unwrap();
    assert!(!f.is_in_place());
    let hdu = f.primary_hdu().unwrap();
    assert!(hdu.write_key(&mut f, "A", 1).is_err());
}

#[test]
fn overwriting_in_place_empties_the_old_file_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file.fits");
    std::fs::write(&path, many_hdus()).unwrap();
    let f = FitsFile::create(&path)
        .overwrite()
        .in_place()
        .durable(true)
        .open()
        .unwrap();
    assert!(f.durable());
    assert_eq!(std::fs::read(&path).unwrap().len(), BLOCK);
    f.flush().unwrap();
    drop(f);
    let expected = FitsFile::create_in_memory().unwrap().into_bytes().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), expected);
}

/// The file edited is the one the path leads to, and stays that file.
#[cfg(unix)]
#[test]
fn links_inode_and_permissions_are_kept() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let [path, hard, soft] = ["file.fits", "hard.fits", "soft.fits"].map(|n| dir.path().join(n));
    sci_file(&path);
    std::fs::hard_link(&path, &hard).unwrap();
    std::os::unix::fs::symlink("file.fits", &soft).unwrap();
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o604)).unwrap();
    let before = std::fs::metadata(&path).unwrap();

    for overwrite in [false, true] {
        let mut f = match overwrite {
            false => FitsFile::edit_in_place(&soft).unwrap(),
            true => {
                let new = FitsFile::create(&soft).overwrite().in_place();
                new.open().unwrap()
            }
        };
        let hdu = f.primary_hdu().unwrap();
        let text = "grow ".repeat(600);
        hdu.write_comment(&mut f, &text).unwrap();
        hdu.write_key(&mut f, "WHICH", overwrite).unwrap();
        drop(f);
        assert!(std::fs::symlink_metadata(&soft).unwrap().is_symlink());
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(
            (after.ino(), after.mode(), after.nlink()),
            (before.ino(), before.mode(), 2)
        );
        for path in [&path, &hard, &soft] {
            let f = FitsFile::open(path).unwrap();
            let hdu = f.primary_hdu().unwrap();
            assert_eq!(hdu.read_key::<bool>(&f, "WHICH").unwrap(), overwrite);
        }
    }
    // Nothing else was left behind.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
}
