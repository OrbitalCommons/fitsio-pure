//! FITS header card parsing, writing, and validation.

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::str;

use crate::block::{BLOCK_SIZE, CARDS_PER_BLOCK, CARD_SIZE, HEADER_PAD_BYTE};
use crate::error::{Error, Result};
use crate::value::{format_value, parse_value, Value};

// ── Types ──

/// A parsed FITS header card (one 80-byte keyword record).
#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    /// The 8-byte keyword name, ASCII, left-justified, space-padded.
    pub keyword: [u8; 8],
    /// The parsed value, if this card has a value indicator (`= ` in bytes 8..10).
    pub value: Option<Value>,
    /// An optional comment string.
    pub comment: Option<String>,
}

impl Card {
    /// Return the keyword as a trimmed UTF-8 string.
    pub fn keyword_str(&self) -> &str {
        let end = self
            .keyword
            .iter()
            .rposition(|&b| b != b' ')
            .map(|i| i + 1)
            .unwrap_or(0);
        str::from_utf8(&self.keyword[..end]).unwrap_or("")
    }

    /// A card setting `keyword` to `value`, without a comment.
    ///
    /// The keyword must be 1 to 8 characters of upper-case letters, digits,
    /// `-` and `_`, and a number must not be NaN or infinite, which FITS
    /// can't write ([`Error::InvalidValue`]).
    pub fn new(keyword: &str, value: Value) -> Result<Card> {
        let valid = (1..=8).contains(&keyword.len())
            && keyword
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
        if !valid {
            return Err(Error::InvalidKeyword);
        }
        check_finite(&value)?;
        let mut name = [b' '; 8];
        name[..keyword.len()].copy_from_slice(keyword.as_bytes());
        Ok(Card {
            keyword: name,
            value: Some(value),
            comment: None,
        })
    }

    /// Returns `true` if this card is the END keyword.
    pub fn is_end(&self) -> bool {
        &self.keyword == b"END     "
    }

    /// Returns `true` if this is a blank card (keyword is all spaces).
    pub fn is_blank(&self) -> bool {
        self.keyword.iter().all(|&b| b == b' ')
    }

    /// Returns `true` if this card carries a commentary keyword
    /// (COMMENT, HISTORY, or blank).
    pub fn is_commentary(&self) -> bool {
        let kw = self.keyword_str();
        kw == "COMMENT" || kw == "HISTORY" || self.is_blank()
    }
}

/// The type of HDU, which determines required keywords per the FITS standard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HduType {
    /// Primary HDU (starts with SIMPLE=T).
    Primary,
    /// Image extension.
    Image,
    /// ASCII table extension.
    AsciiTable,
    /// Binary table extension.
    BinaryTable,
}

// ── Parsing ──

/// Keywords that never carry a value indicator. Their bytes 8..80 are free-form text.
const COMMENTARY_KEYWORDS: [&[u8; 8]; 3] = [b"COMMENT ", b"HISTORY ", b"        "];

/// Returns `true` if `keyword` is a commentary keyword (COMMENT, HISTORY, or blank).
fn is_commentary_keyword(keyword: &[u8; 8]) -> bool {
    COMMENTARY_KEYWORDS.contains(&keyword)
}

/// Parse a single 80-byte FITS header card.
pub fn parse_card(card_bytes: &[u8; CARD_SIZE]) -> Result<Card> {
    decode_card(card_bytes, true)
}

/// [`parse_card`], keeping the comment only if `comments`: a card's value
/// without the allocation its comment takes. Fails exactly when
/// [`parse_card`] does.
pub(crate) fn decode_card(card_bytes: &[u8; CARD_SIZE], comments: bool) -> Result<Card> {
    let text = |text: &str| (comments && !text.is_empty()).then(|| String::from(text));
    let mut keyword = [b' '; 8];
    keyword.copy_from_slice(&card_bytes[..8]);

    // The standard allows only `A-Z 0-9 - _` in a keyword, but files from
    // capture software sometimes use lowercase or other printable ASCII.
    // Read those as written, as cfitsio and astropy do, rather than reject
    // the whole header; only non-printable bytes are an error.
    if !keyword.iter().all(|b| (b' '..=b'~').contains(b)) {
        return Err(Error::InvalidKeyword);
    }

    if &keyword == b"END     " {
        return Ok(Card {
            keyword,
            value: None,
            comment: None,
        });
    }

    if is_commentary_keyword(&keyword) {
        let comment = text(
            str::from_utf8(&card_bytes[8..CARD_SIZE])
                .map_err(|_| Error::InvalidHeader("non-UTF8 card data"))?
                .trim_end(),
        );
        return Ok(Card {
            keyword,
            value: None,
            comment,
        });
    }

    // The value indicator is `= `, but some writers omit the space
    // (`CTYPE1  ='RA---TAN'`); cfitsio reads those values, and so do we.
    if card_bytes[8] == b'=' {
        let value_start = if card_bytes[9] == b' ' { 10 } else { 9 };
        let value_field = &card_bytes[value_start..CARD_SIZE];
        match parse_value(value_field) {
            Some((val, comment)) => Ok(Card {
                keyword,
                value: Some(val),
                comment: comment.and_then(|c| comments.then(|| String::from(c))),
            }),
            None => {
                let field_str = str::from_utf8(value_field)
                    .map_err(|_| Error::InvalidHeader("non-UTF8 card data"))?;
                let comment = if comments {
                    extract_comment_from_empty_value(field_str)
                } else {
                    None
                };
                // A blank value field (nothing but a comment) is FITS's
                // undefined value; anything else is a value we can't parse.
                let blank = field_str.split(" /").next().unwrap_or("").trim().is_empty();
                Ok(Card {
                    keyword,
                    value: blank.then_some(Value::Undefined),
                    comment,
                })
            }
        }
    } else {
        let comment = text(
            str::from_utf8(&card_bytes[8..CARD_SIZE])
                .map_err(|_| Error::InvalidHeader("non-UTF8 card data"))?
                .trim_end(),
        );
        Ok(Card {
            keyword,
            value: None,
            comment,
        })
    }
}

/// Whether [`parse_card`] would read `card_bytes`, and its error if not,
/// without decoding it.
#[cfg(feature = "compat")]
pub(crate) fn check_card(card_bytes: &[u8; CARD_SIZE]) -> Result<()> {
    let keyword = &card_bytes[..8];
    if !keyword.iter().all(|b| (b' '..=b'~').contains(b)) {
        return Err(Error::InvalidKeyword);
    }
    if keyword == b"END     " {
        return Ok(());
    }
    let is_value = card_bytes[8] == b'='
        && !is_commentary_keyword(&card_bytes[..8].try_into().expect("8 bytes"));
    let field = if is_value {
        &card_bytes[if card_bytes[9] == b' ' { 10 } else { 9 }..]
    } else {
        &card_bytes[8..]
    };
    if str::from_utf8(field).is_ok() {
        return Ok(());
    }
    // A value field that isn't UTF-8 may still parse as a value.
    decode_card(card_bytes, false).map(|_| ())
}

fn extract_comment_from_empty_value(field: &str) -> Option<String> {
    if let Some(idx) = field.find(" /") {
        // Skip the slash; also skip one optional space after it.
        let after_slash = idx + 2;
        let comment_start = if field.as_bytes().get(after_slash) == Some(&b' ') {
            after_slash + 1
        } else {
            after_slash
        };
        let comment = field[comment_start..].trim_end();
        if !comment.is_empty() {
            return Some(String::from(comment));
        }
    }
    None
}

const KW_CONTINUE: [u8; 8] = *b"CONTINUE";

/// Whether `keyword` is one an HDU's kind, shape and data length are read
/// from (`crate::hdu`'s `parse_hdu_info` and `compute_data_byte_len`).
#[cfg(feature = "compat")]
fn is_structural(keyword: &[u8]) -> bool {
    let end = keyword
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(0, |i| i + 1);
    let keyword = &keyword[..end];
    let numbered = |prefix: &[u8]| {
        keyword
            .strip_prefix(prefix)
            .is_some_and(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit))
    };
    matches!(
        keyword,
        b"BITPIX"
            | b"NAXIS"
            | b"GROUPS"
            | b"PCOUNT"
            | b"GCOUNT"
            | b"XTENSION"
            | b"TFIELDS"
            | b"ZIMAGE"
            | b"ZBITPIX"
            | b"ZNAXIS"
            | b"ZCMPTYPE"
            | b"ZVAL1"
            | b"ZVAL2"
    ) || numbered(b"NAXIS")
        || numbered(b"ZNAXIS")
        || numbered(b"ZTILE")
}

/// The cards of a header that its HDU's kind, shape and data length are read
/// from, as [`parse_header_blocks`] reads them: the first card, the
/// structural keywords (without their comments) and the `CONTINUE` cards
/// after them. Every card up to `END` is checked, so this fails exactly when
/// [`parse_header_blocks`] does, with the same error, but the other cards
/// are not decoded.
#[cfg(feature = "compat")]
pub(crate) fn skim_header_blocks(data: &[u8]) -> Result<Vec<Card>> {
    if data.len() < BLOCK_SIZE {
        return Err(Error::UnexpectedEof);
    }
    let mut cards = Vec::new();
    let mut kept_last = false;
    let whole = data.len() / BLOCK_SIZE * BLOCK_SIZE;
    for (i, bytes) in data[..whole].chunks_exact(CARD_SIZE).enumerate() {
        let bytes: &[u8; CARD_SIZE] = bytes.try_into().expect("a card's bytes");
        check_card(bytes)?;
        let keyword = &bytes[..8];
        if keyword == b"END     " {
            merge_continue_cards(&mut cards);
            return Ok(cards);
        }
        // A CONTINUE card belongs to the card before it, and holds its text
        // where a comment would be.
        let keep = i == 0
            || if keyword == KW_CONTINUE {
                kept_last
            } else {
                is_structural(keyword)
            };
        if keep {
            cards.push(decode_card(bytes, keyword == KW_CONTINUE)?);
        }
        kept_last = keep;
    }
    Err(Error::UnexpectedEof)
}

/// Parse consecutive 2880-byte header blocks until the END card is found.
///
/// The input data does not need to be an exact multiple of [`BLOCK_SIZE`].
/// Only complete 2880-byte blocks are scanned; any trailing bytes shorter
/// than a full block are ignored.  This allows parsing headers from files
/// whose total size is not block-aligned (e.g. HiPS tiles that omit
/// trailing padding).
///
/// String values that use the CONTINUE long-string convention (HEASARC)
/// are automatically concatenated: when a string value ends with `&` and
/// is followed by one or more `CONTINUE` keyword cards, the values are
/// merged into a single `Value::String`.
pub fn parse_header_blocks(data: &[u8]) -> Result<Vec<Card>> {
    if data.len() < BLOCK_SIZE {
        return Err(Error::UnexpectedEof);
    }

    let mut cards = Vec::new();
    let num_blocks = data.len() / BLOCK_SIZE;

    for block_idx in 0..num_blocks {
        let block_start = block_idx * BLOCK_SIZE;
        for card_idx in 0..CARDS_PER_BLOCK {
            let card_start = block_start + card_idx * CARD_SIZE;
            let card_bytes: &[u8; CARD_SIZE] = data[card_start..card_start + CARD_SIZE]
                .try_into()
                .map_err(|_| Error::InvalidHeader("non-UTF8 card data"))?;

            let card = parse_card(card_bytes)?;
            let is_end = card.is_end();
            cards.push(card);

            if is_end {
                merge_continue_cards(&mut cards);
                return Ok(cards);
            }
        }
    }

    Err(Error::UnexpectedEof)
}

/// Merge CONTINUE cards into the preceding card's string value.
///
/// A string ending with `&` followed by one or more CONTINUE cards forms
/// a single long string. The `&` markers and CONTINUE cards are removed;
/// the preceding card's value receives the concatenated string. As in
/// cfitsio's `ffgkls`, a trailing `&` is only a continuation marker when a
/// CONTINUE card follows; otherwise it is part of the value.
fn merge_continue_cards(cards: &mut Vec<Card>) {
    let is_continue =
        |cards: &[Card], k: usize| cards.get(k).is_some_and(|c| c.keyword == KW_CONTINUE);
    let mut i = 0;
    while i < cards.len() {
        if let Some((value, comment, continued)) = hierarch_value(cards, i) {
            if let (Value::String(s), true) = (&value, continued > 0) {
                // The joined value outgrows the card; `format_cards` splits it
                // over CONTINUE cards again when written.
                let (name, _) = hierarch_entry(&cards[i]).expect("a HIERARCH card");
                let mut text = alloc::format!("{name} = {}", quoted(s, false));
                if let Some(comment) = comment {
                    text.push_str(" / ");
                    text.push_str(&comment);
                }
                cards[i].comment = Some(text);
                cards.drain(i + 1..=i + continued);
            }
            i += 1;
            continue;
        }
        let mut combined = match &cards[i].value {
            Some(Value::String(s)) if s.ends_with('&') && is_continue(cards, i + 1) => {
                s[..s.len() - 1].to_string()
            }
            _ => {
                i += 1;
                continue;
            }
        };

        // Absorb subsequent CONTINUE cards.
        let mut j = i + 1;
        while is_continue(cards, j) {
            // CONTINUE cards store their string in the comment field
            // (no `= ` indicator), or sometimes use a value field.
            let cont_str = extract_continue_string(&cards[j]);
            let continued = cont_str.ends_with('&') && is_continue(cards, j + 1);
            if continued {
                combined.push_str(&cont_str[..cont_str.len() - 1]);
            } else {
                combined.push_str(&cont_str);
            }
            if let Some(comment) = continue_comment(&cards[j]) {
                cards[i].comment = Some(comment);
            }
            j += 1;
            if !continued {
                break;
            }
        }

        // Update the base card with the merged string.
        cards[i].value = Some(Value::String(combined));
        // Remove the consumed CONTINUE cards.
        cards.drain(i + 1..j);
        i += 1;
    }
}

/// Extract the string payload from a CONTINUE card.
///
/// CONTINUE cards may carry their value in two forms:
/// 1. As a quoted string in bytes 8..80 (no `= ` indicator but starts with
///    optional spaces then `'`).
/// 2. As a regular value field if the card was parsed with a value.
fn extract_continue_string(card: &Card) -> String {
    // If the parser found a value (some files use `= ` on CONTINUE), use it.
    if let Some(Value::String(s)) = &card.value {
        return s.clone();
    }
    // Otherwise the string lives in the comment field (raw text after keyword).
    // Try to parse it as a quoted string.
    if let Some(text) = &card.comment {
        let trimmed = text.trim_start();
        if trimmed.starts_with('\'') {
            if let Some(s) = parse_continue_quoted(trimmed) {
                return s;
            }
        }
        return trimmed.to_string();
    }
    String::new()
}

/// Parse a quoted string from CONTINUE card text (bytes 8..80 as a &str).
fn parse_continue_quoted(text: &str) -> Option<String> {
    split_continue_quoted(text).map(|(value, _)| value)
}

/// Split CONTINUE card text into its quoted string and the text after the
/// closing quote.
fn split_continue_quoted(text: &str) -> Option<(String, &str)> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || bytes[0] != b'\'' {
        return None;
    }
    let mut value = String::new();
    let mut i = 1;
    let len = bytes.len();
    loop {
        if i >= len {
            break;
        }
        if bytes[i] == b'\'' {
            if i + 1 < len && bytes[i + 1] == b'\'' {
                value.push('\'');
                i += 2;
            } else {
                i += 1;
                break;
            }
        } else {
            value.push(bytes[i] as char);
            i += 1;
        }
    }
    Some((value.trim_end().to_string(), &text[i.min(len)..]))
}

/// The ` / comment` on a CONTINUE card, which is where the comment of a long
/// string goes.
fn continue_comment(card: &Card) -> Option<String> {
    if let Some(Value::String(_)) = &card.value {
        return card.comment.clone();
    }
    let (_, rest) = split_continue_quoted(card.comment.as_deref()?.trim_start())?;
    let comment = rest.trim_start().strip_prefix('/')?.trim();
    (!comment.is_empty()).then(|| comment.to_string())
}

/// Return the number of bytes consumed by the header (always a multiple of BLOCK_SIZE).
///
/// The input data does not need to be block-aligned.  Only complete
/// 2880-byte blocks are scanned for the END card.
pub fn header_byte_len(data: &[u8]) -> Result<usize> {
    if data.len() < BLOCK_SIZE {
        return Err(Error::UnexpectedEof);
    }

    let num_blocks = data.len() / BLOCK_SIZE;

    for block_idx in 0..num_blocks {
        let block_start = block_idx * BLOCK_SIZE;
        for card_idx in 0..CARDS_PER_BLOCK {
            let card_start = block_start + card_idx * CARD_SIZE;
            let keyword = &data[card_start..card_start + 8];
            if keyword == b"END     " {
                return Ok((block_idx + 1) * BLOCK_SIZE);
            }
        }
    }

    Err(Error::UnexpectedEof)
}

// ── Writing ──

/// Refuses a NaN or infinite number, which FITS has no way to write in a
/// header: cfitsio refuses to write one, and astropy refuses a header that
/// holds one.
pub(crate) fn check_finite(value: &Value) -> Result<()> {
    match value {
        Value::Float(f) if !f.is_finite() => Err(Error::InvalidValue),
        Value::ComplexFloat(re, im) if !(re.is_finite() && im.is_finite()) => {
            Err(Error::InvalidValue)
        }
        _ => Ok(()),
    }
}

/// Serialize a [`Card`] into an 80-byte FITS card image.
pub fn format_card(card: &Card) -> [u8; CARD_SIZE] {
    let mut buf = [b' '; CARD_SIZE];

    for (i, &b) in card.keyword.iter().enumerate() {
        buf[i] = b;
    }

    let is_blank = card.keyword == [b' '; 8];

    if let Some(ref value) = card.value {
        buf[8] = b'=';
        buf[9] = b' ';

        let value_field = format_value(value);

        if let Some(ref comment) = card.comment {
            let mut merged = value_field;
            insert_comment(&mut merged, comment);
            buf[10..80].copy_from_slice(&merged);
        } else {
            buf[10..80].copy_from_slice(&value_field);
        }
    } else if !is_blank {
        if let Some(ref comment) = card.comment {
            let bytes = comment.as_bytes();
            let len = bytes.len().min(72);
            buf[8..8 + len].copy_from_slice(&bytes[..len]);
        }
    }

    buf
}

const KW_HIERARCH: [u8; 8] = *b"HIERARCH";

/// Whether `name` needs the `HIERARCH` convention: longer than 8 characters
/// or containing a space, neither of which a standard keyword can hold.
#[cfg(feature = "compat")]
pub(crate) fn needs_hierarch(name: &str) -> bool {
    name.len() > 8 || name.contains(' ')
}

/// `name` without a leading `HIERARCH ` prefix, if it has one.
pub(crate) fn strip_hierarch(name: &str) -> &str {
    match name.get(..9) {
        Some(prefix) if prefix.eq_ignore_ascii_case("HIERARCH ") => name[9..].trim_start(),
        _ => name,
    }
}

/// The `COMMENT` cards cfitsio's `ffplsw` writes after `LONGSTRN`.
pub(crate) const LONGSTRN_COMMENTS: [&str; 4] = [
    "  This FITS file may contain long string keyword values that are",
    "  continued over multiple keywords.  The HEASARC convention uses the &",
    "  character at the end of each substring which is then continued",
    "  on the next keyword which has the name CONTINUE.",
];

/// `LONGSTRN = 'OGIP 1.0'` and the four `COMMENT` cards explaining the
/// long-string convention, as cfitsio's `fits_write_key_longwarn` (`ffplsw`)
/// writes them, to add to a header that [`needs_longstrn`].
///
/// ```
/// use fitsio_pure::header::{longstrn_cards, needs_longstrn, Card};
/// use fitsio_pure::value::Value;
///
/// let mut cards = vec![Card {
///     keyword: *b"HISTORY2",
///     value: Some(Value::String("x".repeat(100))),
///     comment: None,
/// }];
/// assert!(needs_longstrn(&cards));
/// cards.extend(longstrn_cards());
/// assert!(!needs_longstrn(&cards));
/// ```
pub fn longstrn_cards() -> Vec<Card> {
    let mut cards = vec![Card {
        keyword: *b"LONGSTRN",
        value: Some(Value::String(String::from("OGIP 1.0"))),
        comment: Some(String::from(
            "The HEASARC Long String Convention may be used.",
        )),
    }];
    cards.extend(LONGSTRN_COMMENTS.iter().map(|text| Card {
        keyword: *b"COMMENT ",
        value: None,
        comment: Some(String::from(*text)),
    }));
    cards
}

/// Whether `cards` has a string value [`serialize_header`] continues over
/// `CONTINUE` cards (one longer than 68 characters once its quotes are
/// doubled, or a `HIERARCH` value too long for its card) or a `CONTINUE`
/// card, and no `LONGSTRN` card announcing the convention.
pub fn needs_longstrn(cards: &[Card]) -> bool {
    let continued = |card: &Card| match &card.value {
        Some(Value::String(s)) => escaped_len(s) > MAX_CARD_STRING,
        _ => card.keyword == KW_CONTINUE || hierarch_long_string(card).is_some(),
    };
    cards.iter().any(continued) && !cards.iter().any(|c| c.keyword_str() == "LONGSTRN")
}

/// The cards for `HIERARCH name = value` (ESO's convention for keyword names
/// longer than 8 characters or containing spaces), laid out as cfitsio
/// writes them, ready to add to a header.
///
/// `name` may carry a `HIERARCH ` prefix or not: `"ESO DET NDIT"` and
/// `"HIERARCH ESO DET NDIT"` give the same cards. Any [`Value`] can be
/// written:
///
/// - A value that fits one card is laid out as `ffpkys`/`ffpkyj` lay it out:
///   strings follow `= ` directly, other values end at column 30 when they
///   fit, and the `=` loses its leading blank when that is what makes the
///   value fit.
/// - A string too long for one card is continued over `CONTINUE` cards in
///   the long-string convention, as `ffpkls` lays it out. A header holding
///   one should also have the `LONGSTRN` cards that announce the convention.
/// - A comment goes after ` / `, from column 32 when the value ends by
///   column 30, and is cut to fit the card.
///
/// Each card keeps its keyword (`HIERARCH` or `CONTINUE`), with the rest of
/// its text in `comment`, the shape [`parse_card`] gives the cards it reads,
/// so [`hierarch`] and [`find_hierarch`] read them back. A name too long to
/// leave room for the value is [`Error::InvalidValue`].
///
/// ```
/// use fitsio_pure::header::{find_hierarch, hierarch_cards};
/// use fitsio_pure::value::Value;
///
/// let cards = hierarch_cards("ESO DET NDIT", &Value::Integer(42), Some("frames")).unwrap();
/// assert_eq!(
///     find_hierarch(&cards, "HIERARCH ESO DET NDIT"),
///     Some((Value::Integer(42), Some("frames".to_string())))
/// );
/// ```
pub fn hierarch_cards(name: &str, value: &Value, comment: Option<&str>) -> Result<Vec<Card>> {
    check_finite(value)?;
    let name = strip_hierarch(name);
    let lead = Lead::Hierarch(name);
    let room = first_card_room(&lead).ok_or(Error::InvalidValue)?;
    let texts = match value {
        Value::String(s) if escaped_len(s) > room => long_string_texts(&lead, s, comment)?,
        _ => {
            let field = format_value(value);
            let token = str::from_utf8(&field)
                .map_err(|_| Error::InvalidHeader("non-UTF8 card data"))?
                .trim();
            let mut text = String::from(token);
            if !matches!(value, Value::String(_)) {
                let head = alloc::format!("HIERARCH {name} = ");
                while head.len() + text.len() < 30 {
                    text.insert(0, ' ');
                }
            }
            let text = card_text(&lead, &text, comment);
            if text.len() > CARD_SIZE {
                return Err(Error::InvalidValue);
            }
            vec![text]
        }
    };
    Ok(texts
        .into_iter()
        .map(|text| {
            let mut keyword = [b' '; 8];
            keyword.copy_from_slice(&text.as_bytes()[..8]);
            Card {
                keyword,
                value: None,
                comment: Some(String::from(&text[8..])),
            }
        })
        .collect())
}

/// What a card's value follows: a standard keyword, written `KEYWORD = `,
/// or a `HIERARCH` name, written `HIERARCH name = ` or `HIERARCH name= `.
pub(crate) enum Lead<'a> {
    Keyword(&'a [u8; 8]),
    /// The name without its `HIERARCH ` prefix.
    Hierarch(&'a str),
}

/// The most string bytes, quotes doubled, that fit on the first card after
/// `lead`, or `None` when not even one does.
fn first_card_room(lead: &Lead) -> Option<usize> {
    match lead {
        Lead::Keyword(_) => Some(MAX_CARD_STRING),
        // `HIERARCH name= '…'`: the name, `= `, and two quotes.
        Lead::Hierarch(name) => CARD_SIZE
            .checked_sub("HIERARCH ".len() + name.len() + 4)
            .filter(|&room| room >= 2),
    }
}

/// A card's text: `lead`, then `value`, then any ` / comment`, as cfitsio's
/// `ffmkky` lays it out. A comment starts at column 32 when the value ends by
/// column 30, and is cut to fit the card. Not padded to 80 bytes.
fn card_text(lead: &Lead, value: &str, comment: Option<&str>) -> String {
    let mut text = match lead {
        Lead::Keyword(keyword) => {
            let mut text = String::from(str::from_utf8(&keyword[..]).unwrap_or(""));
            text.push_str("= ");
            text
        }
        Lead::Hierarch(name) => {
            let head = alloc::format!("HIERARCH {name}");
            // cfitsio drops the blank before `=` when that makes the value fit.
            let eq = if head.len() + 3 + value.len() > CARD_SIZE {
                "= "
            } else {
                " = "
            };
            head + eq
        }
    };
    text.push_str(value);
    with_comment(text, comment)
}

/// `text` with ` / comment` after it, from column 32 when `text` ends by
/// column 30, cut to the card. As in cfitsio, no comment is written unless
/// at least one of its characters fits.
fn with_comment(mut text: String, comment: Option<&str>) -> String {
    if let Some(comment) = comment.filter(|c| !c.is_empty() && text.len() + 3 < CARD_SIZE) {
        while text.len() < 30 {
            text.push(' ');
        }
        text.push_str(" / ");
        text.push_str(comment);
    }
    if text.len() > CARD_SIZE {
        let mut end = CARD_SIZE;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// `'s'`, quotes doubled, with an `&` before the closing quote if `continued`.
fn quoted(s: &str, continued: bool) -> String {
    let mut out = String::from("'");
    for ch in s.chars() {
        if ch == '\'' {
            out.push('\'');
        }
        out.push(ch);
    }
    if continued {
        out.push('&');
    }
    out.push('\'');
    out
}

/// The card texts of a string value too long for one card after `lead`,
/// laid out as cfitsio 4.3's `ffpkls` lays them out:
///
/// - the first card holds as much as fits, ending in `&`;
/// - `CONTINUE` cards then hold 67 characters and an `&` each;
/// - without a comment, the rest goes on a last card once it fits one;
/// - with a comment, the rest goes on a last card with the comment once it
///   is 18 characters or fewer, so the comment can start at column 32;
///   otherwise the last of the value ends in `&`, and an empty
///   `CONTINUE ''` card carries the comment.
///
/// A doubled quote is never split between cards.
pub(crate) fn long_string_texts(
    lead: &Lead,
    value: &str,
    comment: Option<&str>,
) -> Result<Vec<String>> {
    let comment = comment.filter(|c| !c.is_empty());
    let room = first_card_room(lead).ok_or(Error::InvalidValue)?;
    let continue_text =
        |value: &str, comment| with_comment(alloc::format!("CONTINUE  {value}"), comment);
    let split = split_at_escaped(value, room - 1);
    let mut texts = vec![card_text(lead, &quoted(&value[..split], true), None)];
    let mut rest = &value[split..];
    loop {
        let rest_len = escaped_len(rest);
        match comment {
            None if rest_len <= MAX_CARD_STRING => {
                texts.push(continue_text(&quoted(rest, false), None));
                break;
            }
            Some(comment) if rest_len <= 18 => {
                texts.push(continue_text(&quoted(rest, false), Some(comment)));
                break;
            }
            _ => {
                let split = split_at_escaped(rest, CONTINUED_STRING);
                texts.push(continue_text(&quoted(&rest[..split], true), None));
                rest = &rest[split..];
            }
        }
    }
    Ok(texts)
}

/// The name and value of a `HIERARCH` card, if `card` is one.
pub(crate) fn hierarch_entry(card: &Card) -> Option<(&str, Value)> {
    if card.keyword != KW_HIERARCH || card.value.is_some() {
        return None;
    }
    let text = card.comment.as_deref()?;
    let eq = text.find('=')?;
    let (value, _) = parse_value(text[eq + 1..].trim_start().as_bytes())?;
    Some((text[..eq].trim(), value))
}

/// The name, value and comment of a `HIERARCH` card (ESO's convention for
/// keyword names longer than 8 characters or with spaces), if `card` is one.
///
/// [`parse_card`] reads such a card as a commentary card: keyword
/// `HIERARCH`, no value, and the rest of its text, `ESO TEL TEMP = 1.5 /
/// degC` say, in `comment`. This reads that text as cfitsio does: the name
/// before the `=` (`ESO TEL TEMP`), then the value and comment after it.
/// A long string continued on `CONTINUE` cards is read by [`find_hierarch`].
pub fn hierarch(card: &Card) -> Option<(&str, Value, Option<String>)> {
    let (name, value) = hierarch_entry(card)?;
    Some((name, value, hierarch_comment(card)))
}

/// The value and comment of `HIERARCH` keyword `name` in `cards`, found as
/// cfitsio finds it: ignoring case, with or without a `HIERARCH ` prefix on
/// `name`, the first such card. A string ending in `&` continues on the
/// `CONTINUE` cards that follow it, as cfitsio's `ffgkls` reads it, and the
/// comment is the last one among them.
pub fn find_hierarch(cards: &[Card], name: &str) -> Option<(Value, Option<String>)> {
    let name = strip_hierarch(name);
    let i = cards.iter().position(|card| {
        hierarch_entry(card).is_some_and(|(key, _)| key.eq_ignore_ascii_case(name))
    })?;
    hierarch_value(cards, i).map(|(value, comment, _)| (value, comment))
}

/// The value and comment of the `HIERARCH` card `cards[i]`, and how many
/// `CONTINUE` cards after it hold the rest of its value (see
/// [`find_hierarch`]).
pub(crate) fn hierarch_value(cards: &[Card], i: usize) -> Option<(Value, Option<String>, usize)> {
    let (_, value) = hierarch_entry(&cards[i])?;
    let mut comment = hierarch_comment(&cards[i]);
    let Value::String(mut text) = value else {
        return Some((value, comment, 0));
    };
    let mut continued = 0;
    while text.ends_with('&') {
        let next = cards
            .get(i + 1 + continued)
            .filter(|c| c.keyword_str() == "CONTINUE")
            .and_then(|c| parse_value(c.comment.as_deref()?.as_bytes()));
        let Some((Value::String(part), part_comment)) = next else {
            break;
        };
        text.pop();
        text.push_str(&part);
        if let Some(part_comment) = part_comment {
            comment = Some(String::from(part_comment));
        }
        continued += 1;
    }
    Some((Value::String(text), comment, continued))
}

/// The comment after the value of a `HIERARCH` card, if it has one.
fn hierarch_comment(card: &Card) -> Option<String> {
    let text = card.comment.as_deref()?;
    let eq = text.find('=')?;
    let (_, comment) = parse_value(text[eq + 1..].trim_start().as_bytes())?;
    comment.map(String::from)
}

/// The longest string, counting each `'` twice as it is written, that fits in
/// one card's value field.
const MAX_CARD_STRING: usize = 68;

/// The same less one byte, for the `&` that marks a continued string.
const CONTINUED_STRING: usize = MAX_CARD_STRING - 1;

/// Format `card` as one or more 80-byte cards.
///
/// A string value too long for one card is split over `CONTINUE` cards in the
/// long-string convention, laid out as cfitsio's `fits_write_key_longstr`
/// (`ffpkls`) lays it out; see [`long_string_texts`].
fn format_cards(card: &Card) -> Vec<[u8; CARD_SIZE]> {
    let texts = match &card.value {
        Some(Value::String(s)) if escaped_len(s) > MAX_CARD_STRING => {
            long_string_texts(&Lead::Keyword(&card.keyword), s, card.comment.as_deref())
                .expect("a standard keyword leaves room for a value")
        }
        _ => match hierarch_long_string(card) {
            Some(texts) => texts,
            None => return vec![format_card(card)],
        },
    };
    texts
        .iter()
        .map(|text| {
            let mut buf = [b' '; CARD_SIZE];
            buf[..text.len()].copy_from_slice(text.as_bytes());
            buf
        })
        .collect()
}

/// The card texts of a `HIERARCH` card whose string value doesn't fit one
/// card, as parsing joins it from its `CONTINUE` cards, or `None`.
fn hierarch_long_string(card: &Card) -> Option<Vec<String>> {
    let text = card.comment.as_deref()?;
    if text.len() + 8 <= CARD_SIZE {
        return None;
    }
    let (name, Value::String(s)) = hierarch_entry(card)? else {
        return None;
    };
    long_string_texts(&Lead::Hierarch(name), &s, hierarch_comment(card).as_deref()).ok()
}

/// The length of `s` as written in a FITS string, where `'` is doubled.
fn escaped_len(s: &str) -> usize {
    s.len() + s.bytes().filter(|&b| b == b'\'').count()
}

/// The largest char boundary of `s` whose prefix is at most `max` bytes once
/// written, never splitting a doubled quote.
fn split_at_escaped(s: &str, max: usize) -> usize {
    let mut written = 0;
    for (i, ch) in s.char_indices() {
        let width = if ch == '\'' { 2 } else { ch.len_utf8() };
        if written + width > max {
            return i;
        }
        written += width;
    }
    s.len()
}

/// Insert a ` / comment` string into a 70-byte value field.
///
/// As cfitsio lays it out, the `/` is at column 32 after any value that ends
/// by column 30, a short string included, and one blank after a longer one.
fn insert_comment(field: &mut [u8; 70], comment: &str) {
    let content_end = if field[0] == b'\'' {
        let mut i = 1;
        loop {
            if i >= 70 {
                break i;
            }
            if field[i] == b'\'' {
                if i + 1 < 70 && field[i + 1] == b'\'' {
                    i += 2;
                } else {
                    break i + 1;
                }
            } else {
                i += 1;
            }
        }
        .max(20)
    } else {
        // A number longer than its 20 columns runs on past column 30.
        field
            .iter()
            .rposition(|&b| b != b' ')
            .map_or(20, |last| (last + 1).max(20))
    };

    let sep_start = content_end + 1;
    if sep_start + 3 >= 70 {
        return;
    }

    field[sep_start] = b'/';
    field[sep_start + 1] = b' ';

    let comment_start = sep_start + 2;
    let comment_bytes = comment.as_bytes();
    let max_len = 70 - comment_start;
    let len = comment_bytes.len().min(max_len);
    field[comment_start..comment_start + len].copy_from_slice(&comment_bytes[..len]);
}

/// Create the standard FITS END card.
pub fn format_end_card() -> [u8; CARD_SIZE] {
    let mut buf = [b' '; CARD_SIZE];
    buf[0] = b'E';
    buf[1] = b'N';
    buf[2] = b'D';
    buf
}

/// Detect the HDU type from the cards in a header.
///
/// Looks for `SIMPLE` or `XTENSION` anywhere in the card list (not just
/// position 0) so that misordered headers are still detected and rejected
/// by the subsequent validation step.
///
/// Returns `None` if neither keyword is present.
fn detect_hdu_type(cards: &[Card]) -> Option<HduType> {
    if find_keyword(cards, &KW_SIMPLE).is_some() {
        return Some(HduType::Primary);
    }
    if let Some(xt) = find_keyword(cards, &KW_XTENSION) {
        match &xt.value {
            Some(Value::String(s)) => match s.trim() {
                "IMAGE" => Some(HduType::Image),
                "TABLE" => Some(HduType::AsciiTable),
                "BINTABLE" => Some(HduType::BinaryTable),
                _ => None,
            },
            _ => None,
        }
    } else {
        None
    }
}

/// Serialize a sequence of header cards into complete FITS header blocks.
///
/// Validates that mandatory keywords are present and correctly ordered
/// per the FITS standard before serializing. Returns an error if the
/// header does not conform, or [`Error::InvalidValue`] if a value is a NaN
/// or infinite number, which FITS can't write.
///
/// Appends the END card and pads the final block with blank cards.
/// The returned length is always a multiple of [`BLOCK_SIZE`].
pub fn serialize_header(cards: &[Card]) -> Result<Vec<u8>> {
    for value in cards.iter().filter_map(|card| card.value.as_ref()) {
        check_finite(value)?;
    }
    serialize_file_header(cards)
}

/// [`serialize_header`] for a header read from a file, which may hold a NaN
/// or infinite value already. Such a card is written back, so that it doesn't
/// stop the file's other cards from being edited.
pub(crate) fn serialize_file_header(cards: &[Card]) -> Result<Vec<u8>> {
    if let Some(hdu_type) = detect_hdu_type(cards) {
        validate_required_keywords(hdu_type, cards)?;
    }

    let formatted: Vec<[u8; CARD_SIZE]> = cards.iter().flat_map(format_cards).collect();

    let total_cards = formatted.len() + 1; // +1 for END
    let total_blocks = total_cards.div_ceil(CARDS_PER_BLOCK);
    let total_bytes = total_blocks * BLOCK_SIZE;

    let mut buf = vec![HEADER_PAD_BYTE; total_bytes];

    for (i, card) in formatted.iter().enumerate() {
        let offset = i * CARD_SIZE;
        buf[offset..offset + CARD_SIZE].copy_from_slice(card);
    }

    let end_offset = formatted.len() * CARD_SIZE;
    let end_card = format_end_card();
    buf[end_offset..end_offset + CARD_SIZE].copy_from_slice(&end_card);

    Ok(buf)
}

// ── Validation ──

/// Pad a short keyword name to 8 bytes with trailing ASCII spaces.
const fn kw(name: &[u8]) -> [u8; 8] {
    let mut buf = [b' '; 8];
    let mut i = 0;
    while i < name.len() && i < 8 {
        buf[i] = name[i];
        i += 1;
    }
    buf
}

const KW_SIMPLE: [u8; 8] = kw(b"SIMPLE");
const KW_BITPIX: [u8; 8] = kw(b"BITPIX");
const KW_NAXIS: [u8; 8] = kw(b"NAXIS");
const KW_NAXIS1: [u8; 8] = kw(b"NAXIS1");
const KW_NAXIS2: [u8; 8] = kw(b"NAXIS2");
const KW_XTENSION: [u8; 8] = kw(b"XTENSION");
const KW_PCOUNT: [u8; 8] = kw(b"PCOUNT");
const KW_GCOUNT: [u8; 8] = kw(b"GCOUNT");
const KW_TFIELDS: [u8; 8] = kw(b"TFIELDS");

fn find_keyword<'a>(cards: &'a [Card], name: &[u8; 8]) -> Option<&'a Card> {
    cards.iter().find(|c| &c.keyword == name)
}

fn require_keyword_at<'a>(
    cards: &'a [Card],
    index: usize,
    expected: &[u8; 8],
    name: &'static str,
) -> Result<&'a Card> {
    let card = cards.get(index).ok_or(Error::MissingKeyword(name))?;
    if &card.keyword != expected {
        return Err(Error::MissingKeyword(name));
    }
    Ok(card)
}

fn require_keyword_present<'a>(
    cards: &'a [Card],
    expected: &[u8; 8],
    name: &'static str,
) -> Result<&'a Card> {
    find_keyword(cards, expected).ok_or(Error::MissingKeyword(name))
}

fn require_logical(card: &Card, expected: bool) -> Result<()> {
    match &card.value {
        Some(Value::Logical(b)) if *b == expected => Ok(()),
        _ => Err(Error::InvalidHeader("unexpected logical value")),
    }
}

fn require_integer(card: &Card, expected: i64) -> Result<()> {
    match &card.value {
        Some(Value::Integer(n)) if *n == expected => Ok(()),
        _ => Err(Error::InvalidHeader("unexpected integer value")),
    }
}

fn require_string(card: &Card, expected: &str) -> Result<()> {
    match &card.value {
        Some(Value::String(s)) if s.trim() == expected => Ok(()),
        _ => Err(Error::InvalidHeader("unexpected string value")),
    }
}

/// Validate that all mandatory keywords are present and correctly ordered
/// for the given HDU type, per the FITS standard.
pub fn validate_required_keywords(hdu_type: HduType, cards: &[Card]) -> Result<()> {
    match hdu_type {
        HduType::Primary => validate_primary(cards),
        HduType::Image => validate_image_extension(cards),
        HduType::AsciiTable => validate_ascii_table(cards),
        HduType::BinaryTable => validate_binary_table(cards),
    }
}

fn validate_primary(cards: &[Card]) -> Result<()> {
    let simple = require_keyword_at(cards, 0, &KW_SIMPLE, "SIMPLE")?;
    require_logical(simple, true)?;
    require_keyword_at(cards, 1, &KW_BITPIX, "BITPIX")?;
    require_keyword_at(cards, 2, &KW_NAXIS, "NAXIS")?;
    Ok(())
}

fn validate_image_extension(cards: &[Card]) -> Result<()> {
    let xtension = require_keyword_at(cards, 0, &KW_XTENSION, "XTENSION")?;
    require_string(xtension, "IMAGE")?;
    require_keyword_at(cards, 1, &KW_BITPIX, "BITPIX")?;
    require_keyword_at(cards, 2, &KW_NAXIS, "NAXIS")?;
    require_keyword_present(cards, &KW_PCOUNT, "PCOUNT")?;
    require_keyword_present(cards, &KW_GCOUNT, "GCOUNT")?;
    Ok(())
}

fn validate_ascii_table(cards: &[Card]) -> Result<()> {
    let xtension = require_keyword_at(cards, 0, &KW_XTENSION, "XTENSION")?;
    require_string(xtension, "TABLE")?;
    let bitpix = require_keyword_at(cards, 1, &KW_BITPIX, "BITPIX")?;
    require_integer(bitpix, 8)?;
    let naxis = require_keyword_at(cards, 2, &KW_NAXIS, "NAXIS")?;
    require_integer(naxis, 2)?;
    require_keyword_present(cards, &KW_NAXIS1, "NAXIS1")?;
    require_keyword_present(cards, &KW_NAXIS2, "NAXIS2")?;
    require_keyword_present(cards, &KW_PCOUNT, "PCOUNT")?;
    require_keyword_present(cards, &KW_GCOUNT, "GCOUNT")?;
    require_keyword_present(cards, &KW_TFIELDS, "TFIELDS")?;
    Ok(())
}

fn validate_binary_table(cards: &[Card]) -> Result<()> {
    let xtension = require_keyword_at(cards, 0, &KW_XTENSION, "XTENSION")?;
    require_string(xtension, "BINTABLE")?;
    let bitpix = require_keyword_at(cards, 1, &KW_BITPIX, "BITPIX")?;
    require_integer(bitpix, 8)?;
    let naxis = require_keyword_at(cards, 2, &KW_NAXIS, "NAXIS")?;
    require_integer(naxis, 2)?;
    require_keyword_present(cards, &KW_NAXIS1, "NAXIS1")?;
    require_keyword_present(cards, &KW_NAXIS2, "NAXIS2")?;
    require_keyword_present(cards, &KW_PCOUNT, "PCOUNT")?;
    require_keyword_present(cards, &KW_GCOUNT, "GCOUNT")?;
    require_keyword_present(cards, &KW_TFIELDS, "TFIELDS")?;
    Ok(())
}

// ── Tests ──

#[cfg(test)]
mod parse_tests {
    use super::*;
    use alloc::string::String;

    fn make_card(s: &str) -> [u8; CARD_SIZE] {
        let mut buf = [b' '; CARD_SIZE];
        let bytes = s.as_bytes();
        let len = bytes.len().min(CARD_SIZE);
        buf[..len].copy_from_slice(&bytes[..len]);
        buf
    }

    fn make_header_block(cards: &[[u8; CARD_SIZE]]) -> Vec<u8> {
        assert!(cards.len() <= CARDS_PER_BLOCK);
        let mut block = vec![b' '; BLOCK_SIZE];
        for (i, card) in cards.iter().enumerate() {
            let start = i * CARD_SIZE;
            block[start..start + CARD_SIZE].copy_from_slice(card);
        }
        block
    }

    #[test]
    fn parse_card_string_value() {
        let card = make_card("TELESCOP= 'Hubble  '           / telescope name");
        let c = parse_card(&card).unwrap();
        assert_eq!(c.keyword_str(), "TELESCOP");
        assert_eq!(c.value, Some(Value::String(String::from("Hubble"))));
        assert_eq!(c.comment, Some(String::from("telescope name")));
    }

    #[test]
    fn parse_card_value_indicator_without_space() {
        let card = parse_card(&make_card("CTYPE1  ='RA---TAN'")).unwrap();
        assert_eq!(card.value, Some(Value::String(String::from("RA---TAN"))));
        let card = parse_card(&make_card("EQUINOX =2000.0 / epoch")).unwrap();
        assert_eq!(card.value, Some(Value::Float(2000.0)));
        assert_eq!(card.comment.as_deref(), Some("epoch"));
    }

    #[test]
    fn parse_card_string_no_comment() {
        let card = make_card("OBJECT  = 'NGC 1234'");
        let c = parse_card(&card).unwrap();
        assert_eq!(c.keyword_str(), "OBJECT");
        assert_eq!(c.value, Some(Value::String(String::from("NGC 1234"))));
        assert!(c.comment.is_none());
    }

    #[test]
    fn parse_card_integer_value() {
        let card = make_card("BITPIX  =                    16 / bits per pixel");
        let c = parse_card(&card).unwrap();
        assert_eq!(c.keyword_str(), "BITPIX");
        assert_eq!(c.value, Some(Value::Integer(16)));
        assert_eq!(c.comment, Some(String::from("bits per pixel")));
    }

    #[test]
    fn parse_card_integer_negative() {
        let card = make_card("BITPIX  =                   -32 / IEEE float");
        let c = parse_card(&card).unwrap();
        assert_eq!(c.value, Some(Value::Integer(-32)));
    }

    #[test]
    fn parse_card_float_value() {
        let card = make_card("CRVAL1  =            2.7315E+02 / temperature");
        let c = parse_card(&card).unwrap();
        match c.value {
            Some(Value::Float(f)) => assert!((f - 273.15).abs() < 1e-5),
            other => panic!("Expected Float, got {:?}", other),
        }
    }

    #[test]
    fn parse_card_logical_true() {
        let card = make_card("SIMPLE  =                    T / standard FITS");
        let c = parse_card(&card).unwrap();
        assert_eq!(c.value, Some(Value::Logical(true)));
    }

    #[test]
    fn parse_card_logical_false() {
        let card = make_card("EXTEND  =                    F");
        let c = parse_card(&card).unwrap();
        assert_eq!(c.value, Some(Value::Logical(false)));
    }

    #[test]
    fn parse_card_comment_keyword() {
        let card = make_card("COMMENT This is a comment about the FITS file.");
        let c = parse_card(&card).unwrap();
        assert_eq!(c.keyword_str(), "COMMENT");
        assert!(c.value.is_none());
        assert_eq!(
            c.comment,
            Some(String::from("This is a comment about the FITS file."))
        );
        assert!(c.is_commentary());
    }

    #[test]
    fn parse_card_history_keyword() {
        let card = make_card("HISTORY Created by fitsio-pure v0.1");
        let c = parse_card(&card).unwrap();
        assert_eq!(c.keyword_str(), "HISTORY");
        assert!(c.is_commentary());
    }

    #[test]
    fn parse_card_blank_keyword() {
        let card = make_card("        some free-form text here");
        let c = parse_card(&card).unwrap();
        assert!(c.is_blank());
        assert!(c.is_commentary());
    }

    #[test]
    fn parse_card_blank_keyword_empty() {
        let card = [b' '; CARD_SIZE];
        let c = parse_card(&card).unwrap();
        assert!(c.is_blank());
        assert!(c.comment.is_none());
    }

    #[test]
    fn parse_card_end() {
        let card = make_card("END");
        let c = parse_card(&card).unwrap();
        assert!(c.is_end());
    }

    #[test]
    fn parse_card_lowercase_keyword_is_read_as_written() {
        let card = make_card("date-obs= '2026-10-06'");
        let c = parse_card(&card).unwrap();
        assert_eq!(c.keyword_str(), "date-obs");
        assert_eq!(c.value, Some(Value::String(String::from("2026-10-06"))));
    }

    #[test]
    fn parse_card_printable_special_chars_are_read() {
        let card = make_card("FOO@BAR =                    16");
        assert_eq!(parse_card(&card).unwrap().keyword_str(), "FOO@BAR");
    }

    #[test]
    fn parse_card_non_printable_keyword_is_rejected() {
        let mut card = make_card("FOO     =                    16");
        card[1] = 0x07;
        assert!(matches!(parse_card(&card), Err(Error::InvalidKeyword)));
    }

    #[test]
    fn parse_card_empty_value_with_comment() {
        let card = make_card("BLANK   =                      / undefined value");
        let c = parse_card(&card).unwrap();
        assert_eq!(c.value, Some(Value::Undefined));
        assert_eq!(c.comment, Some(String::from("undefined value")));
    }

    #[test]
    fn undefined_value_round_trips_and_differs_from_empty_string() {
        for text in ["FILTER  =                      / no filter", "FILTER  ="] {
            let card = make_card(text);
            assert_eq!(format_card(&parse_card(&card).unwrap()), card, "{text}");
        }
        // An empty string is written padded to 8 characters, so compare values.
        let empty = parse_card(&make_card("FILTER  = ''")).unwrap();
        assert_eq!(parse_card(&format_card(&empty)).unwrap(), empty);
        let undefined = parse_card(&make_card("FILTER  =")).unwrap();
        assert_ne!(undefined.value, empty.value);
    }

    #[test]
    fn unparseable_value_still_has_no_value() {
        let c = parse_card(&make_card("BAD     = not a value")).unwrap();
        assert_eq!(c.value, None);
    }

    #[test]
    fn a_lowercase_keyword_no_longer_blocks_the_header() {
        let cards: Vec<[u8; CARD_SIZE]> = [
            "SIMPLE  =                    T",
            "BITPIX  =                   16",
            "NAXIS   =                    0",
            "date-obs= '2026-10-06'",
            "END",
        ]
        .iter()
        .map(|t| make_card(t))
        .collect();
        let mut block: Vec<u8> = cards.concat();
        block.resize(BLOCK_SIZE, b' ');
        let parsed = parse_header_blocks(&block).unwrap();
        assert!(parsed.iter().any(|c| c.keyword_str() == "date-obs"));
    }

    /// `hierarch_cards` writes cards that read back, through serialized
    /// bytes, as the values they were given: every value type, long strings
    /// over `CONTINUE` cards, quotes, and a name given with its prefix.
    #[test]
    fn hierarch_cards_round_trip() {
        // Trailing blanks aren't significant in FITS strings, so none here.
        let long = "a 'quoted' value ".repeat(14).trim_end().to_string();
        let cases = [
            ("ESO DET NDIT", Value::Integer(-42), Some("frames")),
            ("HIERARCH ESO TEL TEMP", Value::Float(1.5), Some("degC")),
            ("ESO OBS DONE", Value::Logical(true), None),
            (
                "CAMERA SERIAL NUMBER",
                Value::String("SN-0042".into()),
                Some("serial"),
            ),
            (
                "ESO OBS LONGSTR",
                Value::String(long.clone()),
                Some("a long string"),
            ),
            ("ESO OBS LONGNC", Value::String(long.clone()), None),
            (
                "A.VERY.LONG.KEYWORD.NAME.FROM.A.CAMERA.DRIVER",
                Value::Integer(7),
                None,
            ),
        ];
        let mut cards = Vec::new();
        for (name, value, comment) in &cases {
            cards.extend(hierarch_cards(name, value, *comment).unwrap());
        }
        cards.push(Card {
            keyword: *b"END     ",
            value: None,
            comment: None,
        });
        let bytes = serialize_header(&cards).unwrap();
        let read = parse_header_blocks(&bytes).unwrap();
        for (name, value, comment) in cases {
            let (got, got_comment) = find_hierarch(&read, name).unwrap();
            assert_eq!(got, value, "{name}");
            assert_eq!(got_comment.as_deref(), comment, "{name}");
        }
        // Long strings are joined into their HIERARCH card, and split again
        // when written.
        assert!(!read.iter().any(|c| c.keyword_str() == "CONTINUE"));
        assert_eq!(serialize_header(&read).unwrap(), bytes);
        // No room for a value after a 74-character name.
        assert!(hierarch_cards(&"N".repeat(74), &Value::Integer(1), None).is_err());
    }

    /// `hierarch` reads a `HIERARCH` card's name, value and comment, which
    /// `parse_card` leaves in the comment (#200).
    #[test]
    fn hierarch_reads_name_value_and_comment() {
        let card = parse_card(&make_card("HIERARCH ESO TEL TEMP = 1.5 / degC")).unwrap();
        assert_eq!(card.keyword_str(), "HIERARCH");
        assert_eq!(card.value, None);
        assert_eq!(
            hierarch(&card),
            Some((
                "ESO TEL TEMP",
                Value::Float(1.5),
                Some(String::from("degC"))
            ))
        );
        let card = parse_card(&make_card("HIERARCH ESO DET CHIP NAME= 'CCD-44'")).unwrap();
        assert_eq!(
            hierarch(&card),
            Some(("ESO DET CHIP NAME", Value::String("CCD-44".into()), None))
        );
        let plain = parse_card(&make_card("EXPTIME =                 30.0")).unwrap();
        assert_eq!(hierarch(&plain), None);
        let comment = parse_card(&make_card("COMMENT a = b")).unwrap();
        assert_eq!(hierarch(&comment), None);
    }

    /// `find_hierarch` finds a name as cfitsio does and joins a long string
    /// continued on `CONTINUE` cards.
    #[test]
    fn find_hierarch_ignores_case_and_prefix_and_joins_long_strings() {
        let cards: Vec<Card> = [
            "HIERARCH ESO TEL TEMP = 1.5 / degC",
            "HIERARCH ESO OBS NAME = 'first part &' / ignored",
            "CONTINUE  'second part&'",
            "CONTINUE  'end' / the comment",
            "OBJECT  = 'M13     '",
        ]
        .iter()
        .map(|text| parse_card(&make_card(text)).unwrap())
        .collect();
        for name in ["ESO TEL TEMP", "eso tel temp", "HIERARCH ESO TEL TEMP"] {
            assert_eq!(
                find_hierarch(&cards, name),
                Some((Value::Float(1.5), Some(String::from("degC")))),
                "{name}"
            );
        }
        assert_eq!(
            find_hierarch(&cards, "ESO OBS NAME"),
            Some((
                Value::String("first part second partend".into()),
                Some(String::from("the comment"))
            ))
        );
        assert_eq!(find_hierarch(&cards, "OBJECT"), None);
        assert_eq!(find_hierarch(&cards, "ESO TEL"), None);
    }

    #[test]
    fn parse_card_hyphen_keyword() {
        let card = make_card("DATE-OBS= '2024-01-15'");
        let c = parse_card(&card).unwrap();
        assert_eq!(c.keyword_str(), "DATE-OBS");
    }

    #[test]
    fn parse_card_string_with_embedded_quotes() {
        let card = make_card("COMMENT1= 'it''s ok '");
        let c = parse_card(&card).unwrap();
        assert_eq!(c.value, Some(Value::String(String::from("it's ok"))));
    }

    #[test]
    fn parse_header_simple() {
        let cards = [
            make_card("SIMPLE  =                    T / conforms to FITS standard"),
            make_card("BITPIX  =                   16 / 16-bit integers"),
            make_card("NAXIS   =                    2 / number of axes"),
            make_card("NAXIS1  =                  100 / width"),
            make_card("NAXIS2  =                  200 / height"),
            make_card("END"),
        ];
        let block = make_header_block(&cards);
        let parsed = parse_header_blocks(&block).unwrap();

        assert_eq!(parsed.len(), 6);
        assert_eq!(parsed[0].keyword_str(), "SIMPLE");
        assert_eq!(parsed[0].value, Some(Value::Logical(true)));
        assert!(parsed[5].is_end());
    }

    #[test]
    fn parse_header_no_end_card() {
        let cards = [
            make_card("SIMPLE  =                    T"),
            make_card("BITPIX  =                    8"),
        ];
        let block = make_header_block(&cards);
        assert!(matches!(
            parse_header_blocks(&block),
            Err(Error::UnexpectedEof)
        ));
    }

    #[test]
    fn parse_header_empty_data() {
        assert!(matches!(
            parse_header_blocks(&[]),
            Err(Error::UnexpectedEof)
        ));
    }

    #[test]
    fn parse_header_too_small() {
        let data = vec![b' '; 100];
        assert!(matches!(
            parse_header_blocks(&data),
            Err(Error::UnexpectedEof)
        ));
    }

    #[test]
    fn parse_header_spanning_two_blocks() {
        let mut data = vec![b' '; 2 * BLOCK_SIZE];
        for i in 0..CARDS_PER_BLOCK {
            let kw = alloc::format!("KEY{:<5}", i);
            let card_str = alloc::format!("{}=                     {}", kw, i);
            let card = make_card(&card_str);
            let start = i * CARD_SIZE;
            data[start..start + CARD_SIZE].copy_from_slice(&card);
        }
        let end_card = make_card("END");
        data[BLOCK_SIZE..BLOCK_SIZE + CARD_SIZE].copy_from_slice(&end_card);

        let parsed = parse_header_blocks(&data).unwrap();
        assert_eq!(parsed.len(), CARDS_PER_BLOCK + 1);
        assert!(parsed.last().unwrap().is_end());
    }

    #[test]
    fn header_byte_len_single_block() {
        let cards = [
            make_card("SIMPLE  =                    T"),
            make_card("END"),
        ];
        let block = make_header_block(&cards);
        assert_eq!(header_byte_len(&block).unwrap(), BLOCK_SIZE);
    }

    #[test]
    fn header_byte_len_no_end() {
        let cards = [make_card("SIMPLE  =                    T")];
        let block = make_header_block(&cards);
        assert!(header_byte_len(&block).is_err());
    }

    // ---- CONTINUE long-string convention ----

    #[test]
    fn continue_single_continuation() {
        let cards = [
            make_card("SIMPLE  =                    T"),
            make_card("BITPIX  =                    8"),
            make_card("NAXIS   =                    0"),
            make_card("LONGSTR = 'Hello &'"),
            make_card("CONTINUE  'World'"),
            make_card("END"),
        ];
        let block = make_header_block(&cards);
        let parsed = parse_header_blocks(&block).unwrap();
        let long = parsed
            .iter()
            .find(|c| c.keyword_str() == "LONGSTR")
            .unwrap();
        assert_eq!(long.value, Some(Value::String(String::from("Hello World"))));
        assert!(parsed.iter().all(|c| c.keyword != KW_CONTINUE));
    }

    #[test]
    fn continue_multi_chain() {
        let cards = [
            make_card("SIMPLE  =                    T"),
            make_card("BITPIX  =                    8"),
            make_card("NAXIS   =                    0"),
            make_card("LONGSTR = 'part1&'"),
            make_card("CONTINUE  'part2&'"),
            make_card("CONTINUE  'part3'"),
            make_card("END"),
        ];
        let block = make_header_block(&cards);
        let parsed = parse_header_blocks(&block).unwrap();
        let long = parsed
            .iter()
            .find(|c| c.keyword_str() == "LONGSTR")
            .unwrap();
        assert_eq!(
            long.value,
            Some(Value::String(String::from("part1part2part3")))
        );
        assert!(parsed.iter().all(|c| c.keyword != KW_CONTINUE));
    }

    #[test]
    fn continue_no_ampersand_no_merge() {
        let cards = [
            make_card("SIMPLE  =                    T"),
            make_card("BITPIX  =                    8"),
            make_card("NAXIS   =                    0"),
            make_card("MYKEY   = 'no ampersand'"),
            make_card("CONTINUE  'should stay'"),
            make_card("END"),
        ];
        let block = make_header_block(&cards);
        let parsed = parse_header_blocks(&block).unwrap();
        let mykey = parsed.iter().find(|c| c.keyword_str() == "MYKEY").unwrap();
        assert_eq!(
            mykey.value,
            Some(Value::String(String::from("no ampersand")))
        );
        // CONTINUE card remains because preceding string lacked '&'
        assert!(parsed.iter().any(|c| c.keyword == KW_CONTINUE));
    }

    #[test]
    fn continue_integer_value_not_merged() {
        let cards = [
            make_card("SIMPLE  =                    T"),
            make_card("BITPIX  =                    8"),
            make_card("NAXIS   =                    0"),
            make_card("INTKEY  =                   42"),
            make_card("CONTINUE  'ignored'"),
            make_card("END"),
        ];
        let block = make_header_block(&cards);
        let parsed = parse_header_blocks(&block).unwrap();
        let intkey = parsed.iter().find(|c| c.keyword_str() == "INTKEY").unwrap();
        assert_eq!(intkey.value, Some(Value::Integer(42)));
        assert!(parsed.iter().any(|c| c.keyword == KW_CONTINUE));
    }
}

#[cfg(test)]
mod write_tests {
    use super::*;
    use alloc::string::String;

    fn make_keyword(name: &str) -> [u8; 8] {
        let mut k = [b' '; 8];
        let bytes = name.as_bytes();
        let len = bytes.len().min(8);
        k[..len].copy_from_slice(&bytes[..len]);
        k
    }

    #[test]
    fn format_card_string_value_is_80_bytes() {
        let card = Card {
            keyword: make_keyword("TELESCOP"),
            value: Some(Value::String(String::from("Hubble"))),
            comment: None,
        };
        assert_eq!(format_card(&card).len(), 80);
    }

    #[test]
    fn format_card_value_indicator() {
        let card = Card {
            keyword: make_keyword("TELESCOP"),
            value: Some(Value::String(String::from("Hubble"))),
            comment: None,
        };
        let buf = format_card(&card);
        assert_eq!(&buf[8..10], b"= ");
    }

    #[test]
    fn format_card_integer_value() {
        let card = Card {
            keyword: make_keyword("NAXIS"),
            value: Some(Value::Integer(2)),
            comment: None,
        };
        let buf = format_card(&card);
        assert_eq!(&buf[0..8], b"NAXIS   ");
        assert_eq!(buf[29], b'2');
    }

    #[test]
    fn format_card_logical_value() {
        let card = Card {
            keyword: make_keyword("SIMPLE"),
            value: Some(Value::Logical(true)),
            comment: None,
        };
        let buf = format_card(&card);
        assert_eq!(buf[29], b'T');
    }

    #[test]
    fn format_card_with_comment() {
        let card = Card {
            keyword: make_keyword("NAXIS"),
            value: Some(Value::Integer(2)),
            comment: Some(String::from("number of axes")),
        };
        let buf = format_card(&card);
        let s = core::str::from_utf8(&buf).unwrap();
        assert!(s.contains("/ number of axes"));
    }

    #[test]
    fn a_comment_follows_a_float_longer_than_its_field() {
        let card = Card {
            keyword: make_keyword("TINY"),
            value: Some(Value::Float(-1.2345678901234567e-100)),
            comment: Some(String::from("c")),
        };
        let text = String::from(
            core::str::from_utf8(&format_card(&card))
                .unwrap()
                .trim_end(),
        );
        assert_eq!(text, "TINY    = -1.2345678901234567E-100 / c");
    }

    #[test]
    fn string_comments_start_at_column_32_as_cfitsio_writes_them() {
        let card = |value: &str| {
            let card = Card {
                keyword: make_keyword("KEY"),
                value: Some(Value::String(String::from(value))),
                comment: Some(String::from("c")),
            };
            String::from(
                core::str::from_utf8(&format_card(&card))
                    .unwrap()
                    .trim_end(),
            )
        };
        assert_eq!(card("OGIP 1.0"), "KEY     = 'OGIP 1.0'           / c");
        assert_eq!(
            card("eighteen chars ok!"),
            "KEY     = 'eighteen chars ok!' / c"
        );
        assert_eq!(
            card("a value too long for column 30"),
            "KEY     = 'a value too long for column 30' / c"
        );
    }

    #[test]
    fn end_card_format() {
        let buf = format_end_card();
        assert_eq!(buf.len(), 80);
        assert_eq!(&buf[0..3], b"END");
        for &b in &buf[3..] {
            assert_eq!(b, b' ');
        }
    }

    fn minimal_primary_cards() -> Vec<Card> {
        vec![
            Card {
                keyword: make_keyword("SIMPLE"),
                value: Some(Value::Logical(true)),
                comment: None,
            },
            Card {
                keyword: make_keyword("BITPIX"),
                value: Some(Value::Integer(8)),
                comment: None,
            },
            Card {
                keyword: make_keyword("NAXIS"),
                value: Some(Value::Integer(0)),
                comment: None,
            },
        ]
    }

    #[test]
    fn serialize_header_block_aligned() {
        let cards = minimal_primary_cards();
        let header = serialize_header(&cards).unwrap();
        assert_eq!(header.len() % BLOCK_SIZE, 0);
        assert_eq!(header.len(), BLOCK_SIZE);
    }

    #[test]
    fn serialize_header_contains_end() {
        let cards = minimal_primary_cards();
        let header = serialize_header(&cards).unwrap();
        let end_offset = cards.len() * CARD_SIZE;
        assert_eq!(&header[end_offset..end_offset + 3], b"END");
    }

    #[test]
    fn serialize_header_padding_is_spaces() {
        let cards = minimal_primary_cards();
        let header = serialize_header(&cards).unwrap();
        let after_end = (cards.len() + 1) * CARD_SIZE;
        for &b in &header[after_end..] {
            assert_eq!(b, b' ');
        }
    }

    #[test]
    fn serialize_header_empty_cards() {
        let header = serialize_header(&[]).unwrap();
        assert_eq!(header.len(), BLOCK_SIZE);
        assert_eq!(&header[0..3], b"END");
    }

    #[test]
    fn serialize_header_exactly_one_block() {
        let cards: Vec<Card> = (0..35)
            .map(|i| Card {
                keyword: make_keyword(&alloc::format!("KEY{:05}", i)),
                value: Some(Value::Integer(i as i64)),
                comment: None,
            })
            .collect();
        assert_eq!(serialize_header(&cards).unwrap().len(), BLOCK_SIZE);
    }

    #[test]
    fn serialize_header_spills_to_two_blocks() {
        let cards: Vec<Card> = (0..36)
            .map(|i| Card {
                keyword: make_keyword(&alloc::format!("KEY{:05}", i)),
                value: Some(Value::Integer(i as i64)),
                comment: None,
            })
            .collect();
        assert_eq!(serialize_header(&cards).unwrap().len(), 2 * BLOCK_SIZE);
    }

    #[test]
    fn format_commentary_card() {
        let card = Card {
            keyword: make_keyword("COMMENT"),
            value: None,
            comment: Some(String::from("This is a comment.")),
        };
        let buf = format_card(&card);
        let text = core::str::from_utf8(&buf[8..]).unwrap();
        assert!(text.starts_with("This is a comment."));
    }

    #[test]
    fn format_blank_card() {
        let card = Card {
            keyword: [b' '; 8],
            value: None,
            comment: None,
        };
        let buf = format_card(&card);
        for &b in &buf[..] {
            assert_eq!(b, b' ');
        }
    }

    #[test]
    fn roundtrip_card_logical() {
        let card = Card {
            keyword: make_keyword("SIMPLE"),
            value: Some(Value::Logical(true)),
            comment: None,
        };
        let buf = format_card(&card);
        let (val, _) = parse_value(&buf[10..80]).unwrap();
        assert_eq!(val, Value::Logical(true));
    }

    #[test]
    fn roundtrip_card_integer() {
        let card = Card {
            keyword: make_keyword("BITPIX"),
            value: Some(Value::Integer(-32)),
            comment: None,
        };
        let buf = format_card(&card);
        let (val, _) = parse_value(&buf[10..80]).unwrap();
        assert_eq!(val, Value::Integer(-32));
    }

    #[test]
    fn roundtrip_card_string() {
        let card = Card {
            keyword: make_keyword("OBJECT"),
            value: Some(Value::String(String::from("NGC 1234"))),
            comment: None,
        };
        let buf = format_card(&card);
        let (val, _) = parse_value(&buf[10..80]).unwrap();
        assert_eq!(val, Value::String(String::from("NGC 1234")));
    }

    #[test]
    fn roundtrip_card_string_with_comment() {
        let card = Card {
            keyword: make_keyword("OBJECT"),
            value: Some(Value::String(String::from("M31"))),
            comment: Some(String::from("Andromeda Galaxy")),
        };
        let buf = format_card(&card);
        let (val, comment) = parse_value(&buf[10..80]).unwrap();
        assert_eq!(val, Value::String(String::from("M31")));
        assert_eq!(comment.unwrap(), "Andromeda Galaxy");
    }

    #[test]
    fn roundtrip_serialize_then_parse() {
        let cards = vec![
            Card {
                keyword: make_keyword("SIMPLE"),
                value: Some(Value::Logical(true)),
                comment: Some(String::from("conforms to FITS")),
            },
            Card {
                keyword: make_keyword("BITPIX"),
                value: Some(Value::Integer(16)),
                comment: None,
            },
            Card {
                keyword: make_keyword("NAXIS"),
                value: Some(Value::Integer(0)),
                comment: None,
            },
        ];
        let header = serialize_header(&cards).unwrap();
        let parsed = parse_header_blocks(&header).unwrap();

        assert_eq!(parsed.len(), 4); // 3 cards + END
        assert_eq!(parsed[0].keyword_str(), "SIMPLE");
        assert_eq!(parsed[0].value, Some(Value::Logical(true)));
        assert_eq!(parsed[1].value, Some(Value::Integer(16)));
        assert_eq!(parsed[2].value, Some(Value::Integer(0)));
        assert!(parsed[3].is_end());
    }
}

#[cfg(test)]
mod validate_tests {
    use super::*;
    use alloc::string::String;

    fn card(keyword: &[u8], value: Option<Value>) -> Card {
        Card {
            keyword: kw(keyword),
            value,
            comment: None,
        }
    }

    #[test]
    fn valid_primary_header() {
        let cards = [
            card(b"SIMPLE", Some(Value::Logical(true))),
            card(b"BITPIX", Some(Value::Integer(16))),
            card(b"NAXIS", Some(Value::Integer(2))),
        ];
        assert!(validate_required_keywords(HduType::Primary, &cards).is_ok());
    }

    #[test]
    fn primary_missing_simple() {
        let cards = [
            card(b"BITPIX", Some(Value::Integer(16))),
            card(b"NAXIS", Some(Value::Integer(2))),
        ];
        assert!(matches!(
            validate_required_keywords(HduType::Primary, &cards),
            Err(Error::MissingKeyword("SIMPLE"))
        ));
    }

    #[test]
    fn primary_missing_bitpix() {
        let cards = [
            card(b"SIMPLE", Some(Value::Logical(true))),
            card(b"NAXIS", Some(Value::Integer(2))),
        ];
        assert!(matches!(
            validate_required_keywords(HduType::Primary, &cards),
            Err(Error::MissingKeyword("BITPIX"))
        ));
    }

    #[test]
    fn primary_missing_naxis() {
        let cards = [
            card(b"SIMPLE", Some(Value::Logical(true))),
            card(b"BITPIX", Some(Value::Integer(16))),
        ];
        assert!(matches!(
            validate_required_keywords(HduType::Primary, &cards),
            Err(Error::MissingKeyword("NAXIS"))
        ));
    }

    #[test]
    fn primary_simple_not_true() {
        let cards = [
            card(b"SIMPLE", Some(Value::Logical(false))),
            card(b"BITPIX", Some(Value::Integer(16))),
            card(b"NAXIS", Some(Value::Integer(0))),
        ];
        assert!(matches!(
            validate_required_keywords(HduType::Primary, &cards),
            Err(Error::InvalidHeader(_))
        ));
    }

    #[test]
    fn primary_wrong_order() {
        let cards = [
            card(b"BITPIX", Some(Value::Integer(16))),
            card(b"SIMPLE", Some(Value::Logical(true))),
            card(b"NAXIS", Some(Value::Integer(0))),
        ];
        assert!(matches!(
            validate_required_keywords(HduType::Primary, &cards),
            Err(Error::MissingKeyword("SIMPLE"))
        ));
    }

    #[test]
    fn primary_empty_cards() {
        let cards: &[Card] = &[];
        assert!(matches!(
            validate_required_keywords(HduType::Primary, cards),
            Err(Error::MissingKeyword("SIMPLE"))
        ));
    }

    #[test]
    fn valid_image_extension() {
        let cards = [
            card(b"XTENSION", Some(Value::String(String::from("IMAGE")))),
            card(b"BITPIX", Some(Value::Integer(-32))),
            card(b"NAXIS", Some(Value::Integer(2))),
            card(b"NAXIS1", Some(Value::Integer(512))),
            card(b"NAXIS2", Some(Value::Integer(512))),
            card(b"PCOUNT", Some(Value::Integer(0))),
            card(b"GCOUNT", Some(Value::Integer(1))),
        ];
        assert!(validate_required_keywords(HduType::Image, &cards).is_ok());
    }

    #[test]
    fn image_wrong_xtension() {
        let cards = [
            card(b"XTENSION", Some(Value::String(String::from("TABLE")))),
            card(b"BITPIX", Some(Value::Integer(-32))),
            card(b"NAXIS", Some(Value::Integer(2))),
            card(b"PCOUNT", Some(Value::Integer(0))),
            card(b"GCOUNT", Some(Value::Integer(1))),
        ];
        assert!(matches!(
            validate_required_keywords(HduType::Image, &cards),
            Err(Error::InvalidHeader(_))
        ));
    }

    #[test]
    fn image_missing_pcount() {
        let cards = [
            card(b"XTENSION", Some(Value::String(String::from("IMAGE")))),
            card(b"BITPIX", Some(Value::Integer(-32))),
            card(b"NAXIS", Some(Value::Integer(2))),
            card(b"GCOUNT", Some(Value::Integer(1))),
        ];
        assert!(matches!(
            validate_required_keywords(HduType::Image, &cards),
            Err(Error::MissingKeyword("PCOUNT"))
        ));
    }

    #[test]
    fn valid_ascii_table() {
        let cards = [
            card(b"XTENSION", Some(Value::String(String::from("TABLE")))),
            card(b"BITPIX", Some(Value::Integer(8))),
            card(b"NAXIS", Some(Value::Integer(2))),
            card(b"NAXIS1", Some(Value::Integer(100))),
            card(b"NAXIS2", Some(Value::Integer(50))),
            card(b"PCOUNT", Some(Value::Integer(0))),
            card(b"GCOUNT", Some(Value::Integer(1))),
            card(b"TFIELDS", Some(Value::Integer(5))),
        ];
        assert!(validate_required_keywords(HduType::AsciiTable, &cards).is_ok());
    }

    #[test]
    fn ascii_table_wrong_bitpix() {
        let cards = [
            card(b"XTENSION", Some(Value::String(String::from("TABLE")))),
            card(b"BITPIX", Some(Value::Integer(16))),
            card(b"NAXIS", Some(Value::Integer(2))),
            card(b"NAXIS1", Some(Value::Integer(100))),
            card(b"NAXIS2", Some(Value::Integer(50))),
            card(b"PCOUNT", Some(Value::Integer(0))),
            card(b"GCOUNT", Some(Value::Integer(1))),
            card(b"TFIELDS", Some(Value::Integer(5))),
        ];
        assert!(matches!(
            validate_required_keywords(HduType::AsciiTable, &cards),
            Err(Error::InvalidHeader(_))
        ));
    }

    #[test]
    fn ascii_table_missing_tfields() {
        let cards = [
            card(b"XTENSION", Some(Value::String(String::from("TABLE")))),
            card(b"BITPIX", Some(Value::Integer(8))),
            card(b"NAXIS", Some(Value::Integer(2))),
            card(b"NAXIS1", Some(Value::Integer(100))),
            card(b"NAXIS2", Some(Value::Integer(50))),
            card(b"PCOUNT", Some(Value::Integer(0))),
            card(b"GCOUNT", Some(Value::Integer(1))),
        ];
        assert!(matches!(
            validate_required_keywords(HduType::AsciiTable, &cards),
            Err(Error::MissingKeyword("TFIELDS"))
        ));
    }

    #[test]
    fn valid_binary_table() {
        let cards = [
            card(b"XTENSION", Some(Value::String(String::from("BINTABLE")))),
            card(b"BITPIX", Some(Value::Integer(8))),
            card(b"NAXIS", Some(Value::Integer(2))),
            card(b"NAXIS1", Some(Value::Integer(32))),
            card(b"NAXIS2", Some(Value::Integer(1000))),
            card(b"PCOUNT", Some(Value::Integer(0))),
            card(b"GCOUNT", Some(Value::Integer(1))),
            card(b"TFIELDS", Some(Value::Integer(3))),
        ];
        assert!(validate_required_keywords(HduType::BinaryTable, &cards).is_ok());
    }

    #[test]
    fn binary_table_wrong_xtension() {
        let cards = [
            card(b"XTENSION", Some(Value::String(String::from("IMAGE")))),
            card(b"BITPIX", Some(Value::Integer(8))),
            card(b"NAXIS", Some(Value::Integer(2))),
            card(b"NAXIS1", Some(Value::Integer(32))),
            card(b"NAXIS2", Some(Value::Integer(1000))),
            card(b"PCOUNT", Some(Value::Integer(0))),
            card(b"GCOUNT", Some(Value::Integer(1))),
            card(b"TFIELDS", Some(Value::Integer(3))),
        ];
        assert!(matches!(
            validate_required_keywords(HduType::BinaryTable, &cards),
            Err(Error::InvalidHeader(_))
        ));
    }

    #[test]
    fn binary_table_wrong_bitpix() {
        let cards = [
            card(b"XTENSION", Some(Value::String(String::from("BINTABLE")))),
            card(b"BITPIX", Some(Value::Integer(-32))),
            card(b"NAXIS", Some(Value::Integer(2))),
            card(b"NAXIS1", Some(Value::Integer(32))),
            card(b"NAXIS2", Some(Value::Integer(1000))),
            card(b"PCOUNT", Some(Value::Integer(0))),
            card(b"GCOUNT", Some(Value::Integer(1))),
            card(b"TFIELDS", Some(Value::Integer(3))),
        ];
        assert!(matches!(
            validate_required_keywords(HduType::BinaryTable, &cards),
            Err(Error::InvalidHeader(_))
        ));
    }

    #[test]
    fn binary_table_missing_naxis2() {
        let cards = [
            card(b"XTENSION", Some(Value::String(String::from("BINTABLE")))),
            card(b"BITPIX", Some(Value::Integer(8))),
            card(b"NAXIS", Some(Value::Integer(2))),
            card(b"NAXIS1", Some(Value::Integer(32))),
            card(b"PCOUNT", Some(Value::Integer(0))),
            card(b"GCOUNT", Some(Value::Integer(1))),
            card(b"TFIELDS", Some(Value::Integer(3))),
        ];
        assert!(matches!(
            validate_required_keywords(HduType::BinaryTable, &cards),
            Err(Error::MissingKeyword("NAXIS2"))
        ));
    }

    #[test]
    fn image_xtension_with_trailing_spaces() {
        let cards = [
            card(b"XTENSION", Some(Value::String(String::from("IMAGE   ")))),
            card(b"BITPIX", Some(Value::Integer(-64))),
            card(b"NAXIS", Some(Value::Integer(0))),
            card(b"PCOUNT", Some(Value::Integer(0))),
            card(b"GCOUNT", Some(Value::Integer(1))),
        ];
        assert!(validate_required_keywords(HduType::Image, &cards).is_ok());
    }

    #[test]
    fn hdu_type_clone_copy_eq() {
        let a = HduType::Primary;
        let b = a;
        assert_eq!(a, b);
    }

    // ── serialize_header validation tests ──

    #[test]
    fn serialize_rejects_misordered_primary() {
        let cards = vec![
            card(b"BITPIX", Some(Value::Integer(8))),
            card(b"SIMPLE", Some(Value::Logical(true))),
            card(b"NAXIS", Some(Value::Integer(0))),
        ];
        assert!(serialize_header(&cards).is_err());
    }

    #[test]
    fn serialize_rejects_missing_bitpix() {
        let cards = vec![
            card(b"SIMPLE", Some(Value::Logical(true))),
            card(b"NAXIS", Some(Value::Integer(0))),
        ];
        assert!(serialize_header(&cards).is_err());
    }

    #[test]
    fn serialize_accepts_valid_primary() {
        let cards = vec![
            card(b"SIMPLE", Some(Value::Logical(true))),
            card(b"BITPIX", Some(Value::Integer(8))),
            card(b"NAXIS", Some(Value::Integer(0))),
        ];
        assert!(serialize_header(&cards).is_ok());
    }

    #[test]
    fn serialize_rejects_misordered_extension() {
        let cards = vec![
            card(b"BITPIX", Some(Value::Integer(8))),
            card(b"XTENSION", Some(Value::String(String::from("IMAGE")))),
            card(b"NAXIS", Some(Value::Integer(0))),
            card(b"PCOUNT", Some(Value::Integer(0))),
            card(b"GCOUNT", Some(Value::Integer(1))),
        ];
        assert!(serialize_header(&cards).is_err());
    }

    #[test]
    fn serialize_rejects_bintable_missing_tfields() {
        let cards = vec![
            card(b"XTENSION", Some(Value::String(String::from("BINTABLE")))),
            card(b"BITPIX", Some(Value::Integer(8))),
            card(b"NAXIS", Some(Value::Integer(2))),
            card(b"NAXIS1", Some(Value::Integer(16))),
            card(b"NAXIS2", Some(Value::Integer(10))),
            card(b"PCOUNT", Some(Value::Integer(0))),
            card(b"GCOUNT", Some(Value::Integer(1))),
        ];
        assert!(serialize_header(&cards).is_err());
    }

    #[test]
    fn serialize_accepts_valid_bintable() {
        let cards = vec![
            card(b"XTENSION", Some(Value::String(String::from("BINTABLE")))),
            card(b"BITPIX", Some(Value::Integer(8))),
            card(b"NAXIS", Some(Value::Integer(2))),
            card(b"NAXIS1", Some(Value::Integer(16))),
            card(b"NAXIS2", Some(Value::Integer(10))),
            card(b"PCOUNT", Some(Value::Integer(0))),
            card(b"GCOUNT", Some(Value::Integer(1))),
            card(b"TFIELDS", Some(Value::Integer(2))),
        ];
        assert!(serialize_header(&cards).is_ok());
    }

    #[test]
    fn serialize_skips_validation_for_unknown_first_keyword() {
        let cards = vec![card(b"FOOBAR", Some(Value::Integer(42)))];
        assert!(serialize_header(&cards).is_ok());
    }
}

#[cfg(test)]
mod long_string_tests {
    use super::*;
    use alloc::string::String;

    fn string_card(keyword: &[u8], value: &str, comment: Option<&str>) -> Card {
        Card {
            keyword: kw(keyword),
            value: Some(Value::String(String::from(value))),
            comment: comment.map(String::from),
        }
    }

    fn long_value() -> String {
        (0..150)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect()
    }

    fn written_cards(card: Card) -> Vec<String> {
        let header = serialize_header(&[card]).unwrap();
        header
            .chunks(CARD_SIZE)
            .map(|c| String::from(str::from_utf8(c).unwrap().trim_end()))
            .take_while(|c| c != "END")
            .collect()
    }

    // Expected cards are what cfitsio 4.3.1's fits_write_key_longstr writes
    // for the same keywords.
    #[test]
    fn long_string_is_continued_like_cfitsio() {
        assert_eq!(
            written_cards(string_card(b"LONGVAL", &long_value(), None)),
            [
                "LONGVAL = 'abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmno&'",
                "CONTINUE  'pqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcd&'",
                "CONTINUE  'efghijklmnopqrst'",
            ]
        );
    }

    #[test]
    fn quotes_are_doubled_without_splitting_a_pair() {
        let value =
            "it's a 'quoted' value that keeps going and going past sixty-eight characters for sure";
        assert_eq!(
            written_cards(string_card(b"QUOTES", value, None)),
            [
                "QUOTES  = 'it''s a ''quoted'' value that keeps going and going past sixty-eigh&'",
                "CONTINUE  't characters for sure'",
            ]
        );
    }

    #[test]
    fn comment_goes_on_a_final_empty_continuation() {
        assert_eq!(
            written_cards(string_card(b"WITHCMT", &"x".repeat(90), Some("a comment"))),
            [
                "WITHCMT = 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx&'",
                "CONTINUE  'xxxxxxxxxxxxxxxxxxxxxxx&'",
                "CONTINUE  ''                   / a comment",
            ]
        );
    }

    #[test]
    fn long_strings_round_trip_with_their_comments() {
        let quoted =
            "it's a 'quoted' value that keeps going and going past sixty-eight characters for sure";
        let cards = [
            Card {
                keyword: kw(b"SIMPLE"),
                value: Some(Value::Logical(true)),
                comment: None,
            },
            Card {
                keyword: kw(b"BITPIX"),
                value: Some(Value::Integer(8)),
                comment: None,
            },
            Card {
                keyword: kw(b"NAXIS"),
                value: Some(Value::Integer(0)),
                comment: None,
            },
            string_card(b"LONGVAL", &long_value(), None),
            string_card(b"QUOTES", quoted, None),
            string_card(b"WITHCMT", &"x".repeat(90), Some("a comment")),
            string_card(b"SHORT", "fits on one card", Some("kept")),
        ];
        let parsed = parse_header_blocks(&serialize_header(&cards).unwrap()).unwrap();
        let find = |name: &str| parsed.iter().find(|c| c.keyword_str() == name).unwrap();
        assert_eq!(find("LONGVAL").value, Some(Value::String(long_value())));
        assert_eq!(
            find("QUOTES").value,
            Some(Value::String(String::from(quoted)))
        );
        assert_eq!(find("WITHCMT").value, Some(Value::String("x".repeat(90))));
        assert_eq!(find("WITHCMT").comment.as_deref(), Some("a comment"));
        assert_eq!(find("SHORT").comment.as_deref(), Some("kept"));
        assert!(parsed.iter().all(|c| c.keyword != KW_CONTINUE));
    }

    #[test]
    fn a_68_character_string_still_fits_one_card() {
        let value = "y".repeat(68);
        let cards = written_cards(string_card(b"EXACT", &value, None));
        assert_eq!(cards.len(), 1);
    }
}
