//! `header::hierarch_cards` against the `HIERARCH` cards cfitsio wrote in
//! fits-test-cases `cfitsio-writer/cfitsio_keys_and_unsigned.fits` (see its
//! `make_cfitsio_fixture.c`): the same bytes, card for card.

use std::path::PathBuf;

use fitsio_pure::header::{format_card, hierarch_cards};
use fitsio_pure::value::Value;

fn fixture() -> Option<Vec<u8>> {
    let path = std::env::var("FITS_TEST_CASES")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fits-test-cases"))
        .join("cfitsio-writer/cfitsio_keys_and_unsigned.fits");
    std::fs::read(path).ok()
}

/// `<n>:` then `abc…xyz0…9 ` repeated, `n` characters in all, as the
/// fixture's program builds its text.
fn text(n: usize) -> String {
    let pattern = "abcdefghijklmnopqrstuvwxyz0123456789 ";
    let mut s = format!("{n}:");
    s.extend(pattern.chars().cycle().take(n - s.len()));
    s
}

#[test]
fn hierarch_cards_match_cfitsio() {
    let Some(bytes) = fixture() else { return };
    let header: Vec<&[u8]> = bytes[..2880 * 4].chunks(80).collect();
    for (name, value, comment) in [
        (
            "STARTTIME",
            Value::Integer(1458492896),
            "9-character name, written as HIERARCH",
        ),
        (
            "HIERARCH ESO DET NDIT",
            Value::Integer(42),
            "explicit HIERARCH",
        ),
        (
            "HIERARCH ESO OBS NAME",
            Value::String("short hierarch string".into()),
            "HIERARCH string",
        ),
        (
            "HIERARCH ESO OBS LONGSTR",
            Value::String(text(200)),
            "HIERARCH long string",
        ),
    ] {
        let ours: Vec<[u8; 80]> = hierarch_cards(name, &value, Some(comment))
            .unwrap()
            .iter()
            .map(format_card)
            .collect();
        let bare = name.strip_prefix("HIERARCH ").unwrap_or(name);
        let at = header
            .iter()
            .position(|card| card.starts_with(format!("HIERARCH {bare}").as_bytes()))
            .unwrap_or_else(|| panic!("{name} not in the fixture"));
        for (i, card) in ours.iter().enumerate() {
            assert_eq!(
                String::from_utf8_lossy(card),
                String::from_utf8_lossy(header[at + i]),
                "{name} card {i}"
            );
        }
        if ours.len() > 1 {
            assert!(!header[at + ours.len()].starts_with(b"CONTINUE"), "{name}");
        }
    }
}
