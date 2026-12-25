//! `FitsFile::edit_in_place` and `create().in_place()` against cfitsio, which
//! edits files where they are too: the same calls leave the same bytes, and a
//! file that can't be written to is refused with the same status.

use std::path::Path;

/// The same calls on either crate's `FitsFile`: `fitsio`'s reads take `&mut`,
/// and compat's accept it.
macro_rules! edits {
    ($name:ident, $create:ident, $fitsio:ident) => {
        /// A file of an image, a table and another image.
        fn $create(f: &mut $fitsio::FitsFile) {
            use $fitsio::images::{ImageDescription, ImageType};
            use $fitsio::tables::{ColumnDataType, ColumnDescription};
            let desc = ImageDescription {
                data_type: ImageType::Float,
                dimensions: &[20, 30],
            };
            let hdu = f.create_image("SCI", &desc).unwrap();
            hdu.write_image(f, &(0..600).map(|i| i as f32).collect::<Vec<_>>())
                .unwrap();
            hdu.write_key(f, "OBJECT", "M31").unwrap();
            let columns = [
                ("ID", ColumnDataType::Int),
                ("FLUX", ColumnDataType::Double),
            ]
            .map(|(name, data_type)| {
                ColumnDescription::new(name)
                    .with_type(data_type)
                    .create()
                    .unwrap()
            });
            let hdu = f.create_table("ROWS".to_string(), &columns).unwrap();
            hdu.write_col(f, "ID", &[1i32, 2, 3]).unwrap();
            let desc = ImageDescription {
                data_type: ImageType::UnsignedShort,
                dimensions: &[8, 9],
            };
            let hdu = f.create_image("LAST", &desc).unwrap();
            hdu.write_image(f, &[40_000u16; 72]).unwrap();
        }

        fn $name(f: &mut $fitsio::FitsFile) {
            use $fitsio::images::{ImageDescription, ImageType};
            let sci = f.hdu("SCI").unwrap();
            // Keys, enough of them to fill the header past its block. `fitsio`
            // adds a second card for a key that is there, and compat updates
            // it, so they are all new.
            sci.write_key(f, "TARGET", ("M33", "target")).unwrap();
            for i in 0..60i64 {
                sci.write_key(f, &format!("KEY{i}"), i * 7).unwrap();
            }
            sci.write_section(f, 100, 103, &[-1f32, -2.0, -3.0])
                .unwrap();
            sci.write_region(f, &[&(2..5), &(3..5)], &[9f32; 6])
                .unwrap();
            // Rows past the table's last block, with an image after it.
            let rows = f.hdu("ROWS").unwrap();
            rows.write_col(f, "ID", &(0..700).collect::<Vec<i32>>())
                .unwrap();
            rows.write_col_range(f, "FLUX", &[0.5f64; 20], &(690..710))
                .unwrap();
            let last = f.hdu("LAST").unwrap();
            last.write_image(f, &[7u16; 30]).unwrap();
            let desc = ImageDescription {
                data_type: ImageType::Long,
                dimensions: &[2, 1000],
            };
            let new = f.create_image("NEW", &desc).unwrap();
            new.write_section(f, 1000, 1002, &[5i32, 6]).unwrap();
        }
    };
}

use fitsio_pure::compat;
edits!(edit_cfitsio, create_cfitsio, fitsio);
edits!(edit_pure, create_pure, compat);

fn assert_same(cfitsio: &Path, pure: &Path) {
    let [c, p] = [cfitsio, pure].map(|path| std::fs::read(path).unwrap());
    let differing = c.chunks(80).zip(p.chunks(80)).find(|(c, p)| c != p);
    if let Some((c, p)) = differing {
        let [c, p] = [c, p].map(String::from_utf8_lossy);
        panic!("cfitsio wrote\n{c:?}, in place\n{p:?}");
    }
    assert_eq!(c.len(), p.len());
}

#[test]
fn edits_in_place_leave_the_bytes_cfitsio_does() {
    let dir = tempfile::tempdir().unwrap();
    let [c, p] = ["cfitsio.fits", "pure.fits"].map(|name| dir.path().join(name));
    create_cfitsio(&mut fitsio::FitsFile::create(&c).open().unwrap());
    std::fs::copy(&c, &p).unwrap();
    edit_cfitsio(&mut fitsio::FitsFile::edit(&c).unwrap());
    edit_pure(&mut compat::FitsFile::edit_in_place(&p).unwrap());
    assert_same(&c, &p);
}

#[test]
fn files_created_in_place_have_the_bytes_cfitsio_writes() {
    let dir = tempfile::tempdir().unwrap();
    let [c, p] = ["cfitsio.fits", "pure.fits"].map(|name| dir.path().join(name));
    let mut f = fitsio::FitsFile::create(&c).open().unwrap();
    create_cfitsio(&mut f);
    edit_cfitsio(&mut f);
    drop(f);
    let mut f = compat::FitsFile::create(&p).in_place().open().unwrap();
    create_pure(&mut f);
    edit_pure(&mut f);
    drop(f);
    assert_same(&c, &p);
}

/// Adding an HDU to either crate's `FitsFile`: an image, or a table.
macro_rules! add_hdu {
    ($name:ident, $fitsio:ident) => {
        fn $name(f: &mut $fitsio::FitsFile, table: bool) {
            use $fitsio::images::{ImageDescription, ImageType};
            use $fitsio::tables::{ColumnDataType, ColumnDescription};
            if table {
                let column = ColumnDescription::new("A")
                    .with_type(ColumnDataType::Short)
                    .create()
                    .unwrap();
                let hdu = f.create_table("NEW".to_string(), &[column]).unwrap();
                hdu.write_col(f, "A", &[7i16; 5]).unwrap();
            } else {
                let desc = ImageDescription {
                    data_type: ImageType::Short,
                    dimensions: &[3, 4],
                };
                let hdu = f.create_image("NEW", &desc).unwrap();
                hdu.write_image(f, &[7i16; 12]).unwrap();
            }
        }
    };
}
add_hdu!(add_cfitsio, fitsio);
add_hdu!(add_pure, compat);

/// A file ending in an ASCII table.
fn ascii_table_file() -> Vec<u8> {
    use fitsio_pure::table::{
        serialize_ascii_table_hdu, AsciiColumnData, AsciiColumnDescriptor, AsciiColumnFormat,
    };
    let column = AsciiColumnDescriptor {
        name: Some("ID".to_string()),
        format: AsciiColumnFormat::Integer(6),
        tbcol: 0,
    };
    let ids = AsciiColumnData::Integer(vec![12; 5]);
    let mut bytes = compat::FitsFile::create_in_memory()
        .and_then(|f| f.into_bytes())
        .unwrap();
    bytes.extend(serialize_ascii_table_hdu(&[column], &[ids]).unwrap());
    let data_end = data_end(&bytes);
    bytes[data_end..].fill(b' ');
    bytes
}

/// Where the data of the last HDU ends, short of its padding.
fn data_end(bytes: &[u8]) -> usize {
    let last = fitsio_pure::hdu::parse_fits(bytes).unwrap().hdus.pop();
    last.map(|last| last.data_start + last.data_len).unwrap()
}

/// An HDU added after an image, a binary table or an ASCII table without its
/// block padding, or with zeros or blanks after it, leaves the bytes cfitsio
/// does if the file ends with that padding, and cfitsio finds it.
///
/// cfitsio itself does the same with a block of filler, which the new header
/// covers. Without the padding it writes the HDU where nothing finds it, and
/// filler longer than the HDU it leaves after it.
#[test]
fn an_hdu_is_added_where_cfitsio_adds_it_to_a_file_with_just_its_padding() {
    let dir = tempfile::tempdir().unwrap();
    let [c, p] = ["cfitsio.fits", "pure.fits"].map(|name| dir.path().join(name));
    let files = [false, true].map(|table| {
        let mut f = fitsio::FitsFile::create(&c).overwrite().open().unwrap();
        add_cfitsio(&mut f, table);
        drop(f);
        std::fs::read(&c).unwrap()
    });
    for padded in files.into_iter().chain([ascii_table_file()]) {
        let filled = |byte, len| [&padded[..], &vec![byte; len]].concat();
        let covered = [0, b' '].map(|byte| filled(byte, 2880));
        let uncovered = [100, 5000, 20_000].map(|len| [filled(0, len), filled(b' ', len)]);
        let unpadded = padded[..data_end(&padded)].to_vec();
        for table in [false, true] {
            let by_cfitsio = |bytes: &[u8]| {
                std::fs::write(&c, bytes).unwrap();
                add_cfitsio(&mut fitsio::FitsFile::edit(&c).unwrap(), table);
                std::fs::read(&c).unwrap()
            };
            for bytes in &covered {
                assert!(by_cfitsio(bytes) == by_cfitsio(&padded));
            }
            by_cfitsio(&padded);
            for bytes in uncovered
                .iter()
                .flatten()
                .chain(&covered)
                .chain([&unpadded])
            {
                for edit in [compat::FitsFile::edit, compat::FitsFile::edit_in_place] {
                    std::fs::write(&p, bytes).unwrap();
                    add_pure(&mut edit(&p).unwrap(), table);
                    assert_same(&c, &p);
                }
                let mut f = fitsio::FitsFile::open(&p).unwrap();
                assert_eq!(f.iter().count(), 3);
                let hdu = f.hdu(2).unwrap();
                assert_eq!(hdu.name(&mut f).unwrap(), "NEW");
            }
        }
    }
}

#[test]
fn a_file_that_cannot_be_written_is_refused_with_cfitsios_status() {
    let refused_alike = |path: &Path| {
        let cfitsio = match fitsio::FitsFile::edit(path) {
            Err(fitsio::errors::Error::Fits(e)) => e.status,
            other => panic!("{path:?}: {:?}", other.err()),
        };
        for edit in [compat::FitsFile::edit, compat::FitsFile::edit_in_place] {
            match edit(path) {
                Err(compat::errors::Error::Fits(e)) => assert_eq!(e.status, cfitsio, "{path:?}"),
                other => panic!("{path:?}: {:?}", other.err()),
            }
        }
    };
    let dir = tempfile::tempdir().unwrap();
    refused_alike(dir.path());
    refused_alike(&dir.path().join("missing.fits"));

    let path = dir.path().join("protected.fits");
    drop(fitsio::FitsFile::create(&path).open().unwrap());
    let bytes = std::fs::read(&path).unwrap();
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&path, permissions).unwrap();
    // Root can write to it all the same.
    if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
        return;
    }
    refused_alike(&path);
    // It still opens to be read.
    assert_eq!(
        compat::FitsFile::open(&path).unwrap().data().unwrap(),
        bytes
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}
