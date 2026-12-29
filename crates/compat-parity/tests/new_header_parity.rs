//! `Header`, `KeywordClass` and reading quoted numbers, against cfitsio.

use std::ffi::CString;

use fitsio::FitsFile as CFits;
use fitsio_pure::compat::errors::Error as PureError;
use fitsio_pure::compat::fitsfile::FitsFile as PureFits;
use fitsio_pure::header::{Header, KeywordClass};
use fitsio_pure::value::Value;

/// cfitsio's `TYP_*_KEY` classes, as `KeywordClass` groups them.
fn cfitsio_class(name: &str) -> KeywordClass {
    let card = CString::new(format!("{name:<8}= 1")).unwrap().into_raw();
    // SAFETY: `card` is a NUL-terminated string, which `ffgkcl` only reads.
    let class = unsafe {
        let class = fitsio::sys::ffgkcl(card);
        drop(CString::from_raw(card));
        class
    };
    match class {
        10 => KeywordClass::Structure,
        20 => KeywordClass::Compression,
        30 | 40 => KeywordClass::Scaling,
        50 | 60 if name.starts_with("DATA") => KeywordClass::Other,
        50 | 60 => KeywordClass::Column,
        70 | 80 if name.starts_with('T') => KeywordClass::Column,
        100 => KeywordClass::Checksum,
        _ => KeywordClass::Other,
    }
}

#[test]
fn keyword_classes_are_cfitsios() {
    let names = "SIMPLE XTENSION BITPIX NAXIS NAXIS1 NAXIS999 EXTEND BLOCKED GROUPS PCOUNT GCOUNT \
         TFIELDS THEAP END TTYPE1 TFORM12 TBCOL3 \
         ZIMAGE ZCMPTYPE ZQUANTIZ ZDITHER0 ZSCALE ZZERO ZBLANK ZSIMPLE ZTENSION ZEXTEND ZBLOCKED \
         ZBITPIX ZNAXIS ZNAXIS2 ZPCOUNT ZGCOUNT ZTILE1 ZNAME1 ZVAL2 \
         BSCALE BZERO BLANK TSCAL1 TZERO2 TNULL3 \
         TUNIT1 TDIM1 TDISP1 TLMIN1 TLMAX1 TDMIN1 TDMAX1 CHECKSUM DATASUM \
         OBJECT EXTNAME EXTVER BUNIT DATAMIN DATAMAX CTYPE1 CRPIX2 CD1_1 WCSAXES EQUINOX \
         HISTORY COMMENT CONTINUE TELESCOP TIMESYS TTYPE TFORM NAXISX ZOOM ZTILE Z";
    for name in names.split_whitespace() {
        assert_eq!(KeywordClass::of(name), cfitsio_class(name), "{name}");
    }
}

#[test]
fn quoted_numbers_and_logicals_read_as_cfitsio_reads_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("quoted.fits");
    let mut header = Header::primary(8, &[]).unwrap();
    let texts = [
        "0.004", " 12", "-1.5E3", "1.5D3", "2.5 Hz", "+7", ".5", "5.", "seven", "1.5Hz", "1,5",
        "nan", "T",
    ];
    for (i, text) in texts.iter().enumerate() {
        header
            .set(&format!("K{i}"), Value::String(text.to_string()))
            .unwrap();
    }
    header.set("YES", Value::Logical(true)).unwrap();
    header.set("NO", Value::Logical(false)).unwrap();
    PureFits::create(&path).with_header(&header).open().unwrap();

    let mut c = CFits::open(&path).unwrap();
    let c_hdu = c.primary_hdu().unwrap();
    let pure = PureFits::open(&path).unwrap();
    let pure_hdu = pure.primary_hdu().unwrap();
    let names = (0..texts.len()).map(|i| format!("K{i}"));
    let mut read = 0;
    for name in names.chain(["YES".into(), "NO".into()]) {
        let c64 = c_hdu.read_key::<f64>(&mut c, &name).ok();
        assert_eq!(pure_hdu.read_key::<f64>(&pure, &name).ok(), c64, "{name}");
        assert_eq!(header.get_f64(&name).ok().flatten(), c64, "{name}");
        let c32 = c_hdu.read_key::<f32>(&mut c, &name).ok();
        assert_eq!(pure_hdu.read_key::<f32>(&pure, &name).ok(), c32, "{name}");
        read += usize::from(c64.is_some());
    }
    assert_eq!(read, 10);
    let error = pure_hdu.read_key::<f64>(&pure, "K8").unwrap_err();
    assert!(matches!(error, PureError::Fits(e) if e.status == 409));
}

#[test]
fn cfitsio_reads_what_header_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.fits");
    let mut header = Header::primary(-32, &[3, 2]).unwrap();
    let long = "it's a long one ".repeat(12).trim_end().to_string();
    header
        .set_with_comment("LONG", Value::String(long.clone()), "why")
        .unwrap();
    header.set("ESO DET DIT", Value::Float(1.25)).unwrap();
    header.set("GONE", Value::String(long.clone())).unwrap();
    header.set("AFTER", Value::Integer(-3)).unwrap();
    assert!(header.remove("GONE"));
    header.push_text("HISTORY", &"h".repeat(100)).unwrap();
    let mut new = PureFits::create(&path).with_header(&header).open().unwrap();
    let hdu = new.primary_hdu().unwrap();
    hdu.write_image(&mut new, &[0f32, 1., 2., 3., 4., 5.])
        .unwrap();
    drop(new);

    let mut c = CFits::open(&path).unwrap();
    let hdu = c.primary_hdu().unwrap();
    let pixels: Vec<f32> = hdu.read_image(&mut c).unwrap();
    assert_eq!(pixels, [0., 1., 2., 3., 4., 5.]);
    assert_eq!(hdu.read_key::<f64>(&mut c, "ESO DET DIT").unwrap(), 1.25);
    assert_eq!(hdu.read_key::<i64>(&mut c, "AFTER").unwrap(), -3);
    assert!(hdu.read_key::<String>(&mut c, "GONE").is_err());

    let name = CString::new("LONG").unwrap();
    let mut value = std::ptr::null_mut();
    let mut status = 0;
    // SAFETY: the file is open, `ffgkls` allocates `value`, and `fffree`
    // frees it.
    let read = unsafe {
        let file = c.as_raw();
        fitsio::sys::ffgkls(
            file,
            name.as_ptr(),
            &mut value,
            std::ptr::null_mut(),
            &mut status,
        );
        assert_eq!(status, 0);
        let read = std::ffi::CStr::from_ptr(value).to_str().unwrap().to_owned();
        fitsio::sys::fffree(value.cast(), &mut status);
        read
    };
    assert_eq!(read, long);
}
