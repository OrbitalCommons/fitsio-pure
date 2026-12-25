//! Files that end partway through their last HDU's data, against cfitsio: both
//! open them, read the headers and the data that is there, and fail with the
//! same status where it is missing.

use std::ops::Range;
use std::path::Path;

use fitsio_pure::compat;

/// A read of a file's last HDU.
#[derive(Clone, Debug)]
enum Read {
    Image,
    Section(Range<usize>),
    Row(usize),
    Region(Range<usize>, Range<usize>),
    Column(&'static str),
    Rows(&'static str, Range<usize>),
}

/// Writing the files and reading them, with either crate.
macro_rules! crate_fns {
    ($create_image:ident, $create_table:ident, $read:ident, $fitsio:ident) => {
        fn $create_image(path: &Path, pixels: &[i16]) {
            use $fitsio::images::{ImageDescription, ImageType};
            let mut f = $fitsio::FitsFile::create(path).overwrite().open().unwrap();
            let desc = ImageDescription {
                data_type: ImageType::Short,
                dimensions: &[60, 100],
            };
            let hdu = f.create_image("LAST", &desc).unwrap();
            hdu.write_image(&mut f, pixels).unwrap();
        }

        fn $create_table(path: &Path, values: &[i16]) {
            use $fitsio::tables::{ColumnDataType, ColumnDescription};
            let mut f = $fitsio::FitsFile::create(path).overwrite().open().unwrap();
            let columns = [("A", ColumnDataType::Short), ("B", ColumnDataType::Double)].map(
                |(name, data_type)| {
                    ColumnDescription::new(name)
                        .with_type(data_type)
                        .create()
                        .unwrap()
                },
            );
            let hdu = f.create_table("LAST", &columns).unwrap();
            hdu.write_col(&mut f, "A", &values[..1000]).unwrap();
            hdu.write_col(&mut f, "B", &values[1000..2000]).unwrap();
        }

        /// The values `read` gives, or its cfitsio status.
        fn $read(mut f: $fitsio::FitsFile, read: &Read) -> Result<Vec<f64>, i32> {
            let f = &mut f;
            assert_eq!(f.iter().count(), 2);
            let primary = f.primary_hdu().unwrap();
            assert_eq!(primary.read_key::<i64>(f, "NAXIS").unwrap(), 0);
            let hdu = f.hdu("LAST").unwrap();
            assert_eq!(hdu.read_key::<i64>(f, "NAXIS").unwrap(), 2);
            let values = match read.clone() {
                Read::Image => hdu.read_image(f),
                Read::Section(range) => hdu.read_section(f, range.start, range.end),
                Read::Row(row) => hdu.read_row(f, row),
                Read::Region(x, y) => hdu.read_region(f, &[&x, &y]),
                Read::Column(name) => hdu.read_col(f, name),
                Read::Rows(name, rows) => hdu.read_col_range(f, name, &rows),
            };
            values.map_err(|e| match e {
                $fitsio::errors::Error::Fits(e) => e.status,
                e => panic!("{read:?}: {e:?}"),
            })
        }
    };
}

crate_fns!(create_image_c, create_table_c, read_c, fitsio);
crate_fns!(create_image_pure, create_table_pure, read_pure, compat);

fn values() -> Vec<i16> {
    (0..6000).map(|i| i * 5 - 9000).collect()
}

/// The reads agree, but for data that is there in a 2880-byte record that
/// isn't all there: cfitsio, which reads by the record, fails with
/// `READ_ERROR`, and here it reads.
///
/// Each read is of a newly opened file, as cfitsio keeps the record it failed
/// to read, and gives later reads whatever that holds.
fn compare(create: [fn(&Path, &[i16]); 2], reads: &[Read]) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.fits");
    let [whole, wrote] = create.map(|create| {
        create(&path, &values());
        std::fs::read(&path).unwrap()
    });
    let last = fitsio_pure::hdu::parse_fits(&whole).unwrap().hdus.pop();
    let (start, len) = last.map(|hdu| (hdu.data_start, hdu.data_len)).unwrap();
    assert!(whole[start..] == wrote[start..]);

    let mut missing = 0;
    for read in reads {
        std::fs::write(&path, &whole).unwrap();
        let expected = read_c(fitsio::FitsFile::open(&path).unwrap(), read);
        assert!(expected.is_ok());
        for kept in [0, 100, 101, 2880, 2887, 5760, 8000, len - 1, len] {
            let cut = &whole[..start + kept];
            std::fs::write(&path, cut).unwrap();
            let cfitsio = read_c(fitsio::FitsFile::open(&path).unwrap(), read);
            let what = format!("{read:?} with {kept} of {len} bytes");
            for open in [
                compat::FitsFile::open,
                compat::FitsFile::edit,
                compat::FitsFile::edit_in_place,
            ] {
                let pure = read_pure(open(&path).unwrap(), read);
                if pure.is_ok() {
                    assert_eq!(pure, expected, "{what}");
                    assert!(cfitsio == pure || cfitsio == Err(108), "{what}");
                } else {
                    missing += 1;
                    assert_eq!(pure, cfitsio, "{what}");
                }
                assert!(std::fs::read(&path).unwrap() == cut);
            }
        }
    }
    assert!(missing > 50, "{missing}");
}

#[test]
fn images_cut_short_read_as_cfitsio_reads_them() {
    let mut reads = vec![Read::Image, Read::Region(20..23, 10..60)];
    reads.extend([0..9, 1435..1445, 0..1500, 1500..6000, 5990..6000].map(Read::Section));
    for row in [0, 14, 29, 59] {
        reads.extend([Read::Row(row), Read::Region(20..23, row..row + 1)]);
    }
    compare([create_image_c, create_image_pure], &reads);
}

#[test]
fn tables_cut_short_read_as_cfitsio_reads_them() {
    let mut reads = Vec::new();
    for name in ["A", "B"] {
        reads.push(Read::Column(name));
        reads.extend([0..3, 285..290, 700..1000].map(|rows| Read::Rows(name, rows)));
    }
    compare([create_table_c, create_table_pure], &reads);
}

/// What cfitsio makes of adding an HDU to a file cut short: it fills in the
/// missing data with zeros, or, if the file ends partway through a block,
/// writes an HDU that can't be found. Here it is refused.
#[test]
fn an_hdu_is_not_added_to_a_file_cut_short() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.fits");
    create_image_c(&path, &values());
    let bytes = std::fs::read(&path).unwrap();
    for (kept, found) in [(2880, true), (2887, false)] {
        let cut = &bytes[..5760 + kept];
        std::fs::write(&path, cut).unwrap();
        let mut f = fitsio::FitsFile::edit(&path).unwrap();
        let desc = fitsio::images::ImageDescription {
            data_type: fitsio::images::ImageType::Short,
            dimensions: &[2, 2],
        };
        f.create_image("NEW", &desc).unwrap();
        drop(f);
        let mut f = fitsio::FitsFile::open(&path).unwrap();
        assert_eq!(f.hdu("NEW").is_ok(), found);
        if found {
            let hdu = f.hdu("LAST").unwrap();
            assert_eq!(hdu.read_row::<Vec<i16>>(&mut f, 59).unwrap(), [0; 100]);
        }

        for edit in [compat::FitsFile::edit, compat::FitsFile::edit_in_place] {
            std::fs::write(&path, cut).unwrap();
            let mut f = edit(&path).unwrap();
            let desc = compat::images::ImageDescription {
                data_type: compat::images::ImageType::Short,
                dimensions: &[2, 2],
            };
            assert!(f.create_image("NEW", &desc).is_err());
            drop(f);
            assert!(std::fs::read(&path).unwrap() == cut);
        }
    }
}
