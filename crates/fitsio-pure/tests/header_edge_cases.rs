//! Headers that a differential against another FITS walker turned up:
//! negative counts, a trailing `&` with no `CONTINUE` after it, and
//! `HIERARCH` long strings.

use std::path::PathBuf;

use fitsio_pure::hdu::parse_fits;
use fitsio_pure::header::{find_hierarch, parse_header_blocks, serialize_header};
use fitsio_pure::value::Value;

fn header(cards: &[&str]) -> Vec<u8> {
    let mut bytes: Vec<u8> = cards
        .iter()
        .chain(&["END"])
        .flat_map(|c| format!("{c:<80}").into_bytes())
        .collect();
    bytes.resize(bytes.len().div_ceil(2880) * 2880, b' ');
    bytes
}

fn corpus(path: &str) -> Option<Vec<u8>> {
    let path = std::env::var("FITS_TEST_CASES")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fits-test-cases"))
        .join(path);
    std::fs::read(path).ok()
}

/// A negative NAXIS, NAXISn, PCOUNT or GCOUNT is an error, not a panic.
#[test]
fn negative_counts_are_errors() {
    let image = |naxis: &str, naxis1: &str| {
        header(&[
            "SIMPLE  =                    T",
            "BITPIX  =                   16",
            naxis,
            naxis1,
            "NAXIS2  =                    3",
        ])
    };
    for bytes in [
        image(
            "NAXIS   =                   -1",
            "NAXIS1  =                    4",
        ),
        image(
            "NAXIS   =                    2",
            "NAXIS1  =                   -4",
        ),
        image(
            "NAXIS   =                 1000",
            "NAXIS1  =                    4",
        ),
    ] {
        assert!(parse_fits(&bytes).is_err());
    }
    for (pcount, gcount) in [(-1, 1), (0, -1)] {
        let mut bytes = header(&[
            "SIMPLE  =                    T",
            "BITPIX  =                    8",
            "NAXIS   =                    0",
        ]);
        bytes.extend(header(&[
            "XTENSION= 'BINTABLE'",
            "BITPIX  =                    8",
            "NAXIS   =                    2",
            "NAXIS1  =                    4",
            "NAXIS2  =                    1",
            &format!("PCOUNT  = {pcount:>20}"),
            &format!("GCOUNT  = {gcount:>20}"),
            "TFIELDS =                    1",
            "TFORM1  = '1J      '",
        ]));
        bytes.extend([0u8; 2880]);
        // An extension whose header can't be read ends the file there.
        assert_eq!(
            parse_fits(&bytes).unwrap().hdus.len(),
            1,
            "PCOUNT {pcount} GCOUNT {gcount}"
        );
    }
}

/// As cfitsio's `ffgkls`, a trailing `&` marks a continued string only when
/// a `CONTINUE` card follows; otherwise it is part of the value.
#[test]
fn a_trailing_ampersand_without_continue_is_kept() {
    let cards = parse_header_blocks(&header(&[
        "SIMPLE  =                    T",
        "A       = 'ends in &'",
        "B       = 'joined &'",
        "CONTINUE  'and still &'",
        "C       =                    1",
    ]))
    .unwrap();
    let string = |key: &str| {
        cards
            .iter()
            .find(|c| c.keyword_str() == key)
            .and_then(|c| c.value.clone())
    };
    assert_eq!(string("A"), Some(Value::String("ends in &".into())));
    assert_eq!(
        string("B"),
        Some(Value::String("joined and still &".into()))
    );
}

#[test]
fn vizier_request_url_keeps_its_last_ampersand() {
    let Some(bytes) = corpus("vizier/II_278_transit.fits") else {
        eprintln!("fits-test-cases not checked out; skipping");
        return;
    };
    let fits = parse_fits(&bytes).unwrap();
    let info = fits.hdus[0]
        .cards
        .iter()
        .find(|c| {
            c.keyword_str() == "INFO" && c.comment.as_deref() == Some("Full request URL (POST) #")
        })
        .expect("the request URL card");
    let Some(Value::String(url)) = &info.value else {
        panic!("a string value");
    };
    assert!(url.ends_with("-out=Rem&"), "{url}");
}

/// A `HIERARCH` long string is joined into one card when parsed, as a
/// standard keyword's is, and written back as cfitsio wrote it.
#[test]
fn hierarch_long_strings_are_joined_and_written_back() {
    let Some(bytes) = corpus("cfitsio-writer/cfitsio_keys_and_unsigned.fits") else {
        eprintln!("fits-test-cases not checked out; skipping");
        return;
    };
    let fits = parse_fits(&bytes).unwrap();
    let primary = &fits.hdus[0];
    assert!(primary.cards.iter().all(|c| c.keyword_str() != "CONTINUE"));
    let (value, comment) = find_hierarch(&primary.cards, "ESO OBS LONGSTR").unwrap();
    let Value::String(value) = value else {
        panic!("a string value");
    };
    assert_eq!(value.len(), 200);
    assert_eq!(comment.as_deref(), Some("HIERARCH long string"));
    let cards = |bytes: &[u8]| -> Vec<String> {
        bytes
            .chunks(80)
            .map(|c| String::from_utf8_lossy(c).into_owned())
            .skip_while(|c| !c.starts_with("HIERARCH ESO OBS LONGSTR"))
            .take(4)
            .collect()
    };
    let written = serialize_header(&primary.cards).unwrap();
    assert_eq!(
        cards(&written),
        cards(&bytes[primary.header_start..primary.data_start])
    );
}
