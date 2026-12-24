//! A NaN or infinite header value is refused by every header writer, as
//! cfitsio refuses to write one and astropy refuses a header holding one.

use std::io::Cursor;

use fitsio_pure::edit::{update_card, update_card_growing};
use fitsio_pure::header::{hierarch_cards, serialize_header, Card};
use fitsio_pure::value::Value;
use fitsio_pure::Error;

fn card(name: &str, value: Value) -> Card {
    let mut keyword = [b' '; 8];
    keyword[..name.len()].copy_from_slice(name.as_bytes());
    Card {
        keyword,
        value: Some(value),
        comment: None,
    }
}

fn primary(extra: Card) -> Vec<Card> {
    vec![
        card("SIMPLE", Value::Logical(true)),
        card("BITPIX", Value::Integer(8)),
        card("NAXIS", Value::Integer(0)),
        extra,
    ]
}

fn nonfinite() -> Vec<Value> {
    let mut values = Vec::new();
    for f in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        values.push(Value::Float(f));
        values.push(Value::ComplexFloat(f, 1.0));
        values.push(Value::ComplexFloat(1.0, f));
    }
    for f in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        values.push(Value::Float(f.into()));
    }
    values
}

#[test]
fn card_new_refuses_nonfinite_numbers() {
    for value in nonfinite() {
        assert!(
            matches!(
                Card::new("CCD-TEMP", value.clone()),
                Err(Error::InvalidValue)
            ),
            "{value:?}"
        );
    }
    assert!(Card::new("CCD-TEMP", Value::Float(-12.5)).is_ok());
    assert!(Card::new("CCD-TEMP", Value::Float(f64::MAX)).is_ok());
}

#[test]
fn serialize_header_refuses_nonfinite_numbers() {
    for value in nonfinite() {
        let result = serialize_header(&primary(card("CCD-TEMP", value.clone())));
        assert!(matches!(result, Err(Error::InvalidValue)), "{value:?}");
    }
    assert!(serialize_header(&primary(card("CCD-TEMP", Value::Float(-12.5)))).is_ok());
}

#[test]
fn hierarch_cards_refuse_nonfinite_numbers() {
    for value in nonfinite() {
        let result = hierarch_cards("ESO DET TEMP", &value, Some("degC"));
        assert!(matches!(result, Err(Error::InvalidValue)), "{value:?}");
    }
    assert!(hierarch_cards("ESO DET TEMP", &Value::Float(-12.5), None).is_ok());
}

#[test]
fn update_card_refuses_nonfinite_numbers_and_leaves_the_file() {
    let file = serialize_header(&primary(card("CCD-TEMP", Value::Float(-12.5)))).unwrap();
    for value in nonfinite() {
        for grow in [false, true] {
            let mut cursor = Cursor::new(file.clone());
            let new = card("CCD-TEMP", value.clone());
            let result = match grow {
                false => update_card(&mut cursor, 0, &new),
                true => update_card_growing(&mut cursor, 0, &new),
            };
            assert!(matches!(result, Err(Error::InvalidValue)), "{value:?}");
            assert_eq!(cursor.into_inner(), file, "{value:?}");
        }
    }
}
