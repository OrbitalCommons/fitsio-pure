//! Making a new file from an existing one's header, through compat:
//! `FitsHdu::read_header` and `NewFitsFile::with_header`.
#![cfg(feature = "compat")]

use std::path::Path;

use fitsio_pure::compat::fitsfile::FitsFile;
use fitsio_pure::compat::images::{ImageDescription, ImageType};
use fitsio_pure::header::{Header, KeywordClass};
use fitsio_pure::value::Value;

const ODD_CARD: &[u8] = b"OBJECT  ='M 31'   / no space after the equals sign";

/// An integer image with a card this crate wouldn't write, and an extension.
fn write_input(path: &Path) {
    let mut header = Header::primary(16, &[4, 3]).unwrap();
    header.set("BZERO", Value::Integer(32768)).unwrap();
    let mut bytes = header.to_bytes().unwrap();
    let end = header.cards().len() * 80;
    bytes.copy_within(end..end + 80, end + 80);
    bytes[end..end + 80].fill(b' ');
    bytes[end..end + ODD_CARD.len()].copy_from_slice(ODD_CARD);
    bytes.resize(5760, 0);
    std::fs::write(path, bytes).unwrap();

    let mut f = FitsFile::edit(path).unwrap();
    let description = ImageDescription {
        data_type: ImageType::Float,
        dimensions: &[2, 5],
    };
    let hdu = f.create_image("EXT", &description).unwrap();
    hdu.write_key(&mut f, "FILTER", "g'").unwrap();
    f.flush().unwrap();
}

#[test]
fn a_new_file_keeps_the_cards_it_is_given() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.fits");
    write_input(&input);

    let old = FitsFile::open(&input).unwrap();
    let mut kept = old.primary_hdu().unwrap().read_header(&old).unwrap();
    assert_eq!(kept.get("BZERO").unwrap().0, Value::Integer(32768));
    kept.retain(|name| KeywordClass::of(name) == KeywordClass::Other);
    let ext = old.hdu("EXT").unwrap().read_header(&old).unwrap();
    assert_eq!(ext.get("FILTER").unwrap().0, Value::String("g'".into()));

    let mut header = Header::primary(-32, &[3, 2, 2]).unwrap();
    header.append(&kept);
    let pixels: Vec<f32> = (0..12).map(|i| i as f32 / 4.0).collect();
    let mut saved = vec![];
    for in_place in [false, true] {
        let path = dir.path().join(format!("out-{in_place}.fits"));
        let mut new = FitsFile::create(&path).with_header(&header);
        if in_place {
            new = new.in_place();
        }
        let mut new = new.open().unwrap();
        let hdu = new.primary_hdu().unwrap();
        assert_eq!(hdu.read_header(&new).unwrap(), header);
        assert_eq!(hdu.read_image::<Vec<f32>>(&new).unwrap(), vec![0.0; 12]);
        hdu.write_image(&mut new, &pixels).unwrap();
        new.flush().unwrap();

        let new = FitsFile::open(&path).unwrap();
        let hdu = new.primary_hdu().unwrap();
        assert_eq!(hdu.read_image::<Vec<f32>>(&new).unwrap(), pixels);
        let read = hdu.read_header(&new).unwrap();
        assert_eq!(read, header);
        assert!(read.cards().iter().any(|card| card.starts_with(ODD_CARD)));
        saved.push(std::fs::read(&path).unwrap());
    }
    assert_eq!(saved[0].len(), 5760);
    assert_eq!(saved[0], saved[1]);
}

#[test]
fn a_header_that_is_not_a_primary_hdus_touches_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.fits");
    write_input(&input);
    let before = std::fs::read(&input).unwrap();
    let file = FitsFile::open(&input).unwrap();
    let ext = file.hdu("EXT").unwrap().read_header(&file).unwrap();
    let mut no_naxis2 = Header::primary(-32, &[3, 2]).unwrap();
    assert!(no_naxis2.remove("NAXIS2"));
    for header in [&ext, &no_naxis2, &Header::default()] {
        let new = FitsFile::create(&input).with_header(header);
        assert!(new.overwrite().in_place().open().is_err());
        let missing = dir.path().join("new.fits");
        assert!(FitsFile::create(&missing)
            .with_header(header)
            .open()
            .is_err());
        assert!(!missing.exists());
    }
    assert_eq!(std::fs::read(&input).unwrap(), before);
}

#[test]
fn the_last_primary_given_holds() {
    let dir = tempfile::tempdir().unwrap();
    let header = Header::primary(8, &[7]).unwrap();
    let description = ImageDescription {
        data_type: ImageType::Float,
        dimensions: &[2, 5],
    };
    let naxis = |file: fitsio_pure::compat::fitsfile::NewFitsFile| -> i64 {
        let file = file.overwrite().open().unwrap();
        let hdu = file.primary_hdu().unwrap();
        hdu.read_key(&file, "NAXIS").unwrap()
    };
    let path = dir.path().join("new.fits");
    let both = || FitsFile::create(&path).with_custom_primary(&description);
    assert_eq!(naxis(both().with_header(&header)), 1);
    let both = FitsFile::create(&path).with_header(&header);
    assert_eq!(naxis(both.with_custom_primary(&description)), 2);
}

#[test]
fn a_gzipped_files_header_reads_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.fits");
    write_input(&input);
    let bytes = std::fs::read(&input).unwrap();
    let zipped = dir.path().join("in.fits.gz");
    std::fs::write(&zipped, fitsio_pure::gzip::compress(&bytes, 6)).unwrap();
    let read = |path: &Path| {
        let file = FitsFile::open(path).unwrap();
        file.primary_hdu().unwrap().read_header(&file).unwrap()
    };
    assert_eq!(read(&zipped), read(&input));
}
