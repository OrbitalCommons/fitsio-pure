//! [`Header`]: a header as its 80-byte cards, edited without rewriting the
//! cards an edit doesn't touch.

use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;
use core::str;

use super::{
    check_card, check_finite, decode_card, detect_hdu_type, format_cards, hierarch, hierarch_cards,
    hierarch_entry, is_commentary_keyword, merge_continue_cards, needs_hierarch, padded_blocks,
    strip_hierarch, validate_required_keywords, Card, KW_CONTINUE, KW_HIERARCH, KW_SIMPLE,
    KW_XTENSION,
};
use crate::block::CARD_SIZE;
use crate::error::{Error, Result};
use crate::value::Value;

/// The characters of text that fit on a `COMMENT` or `HISTORY` card.
const COMMENTARY_WIDTH: usize = CARD_SIZE - 8;

/// A header, held as the 80 bytes of each of its cards.
///
/// [`parse_header_blocks`](super::parse_header_blocks) and
/// [`serialize_header`](super::serialize_header) go through [`Card`]s, which
/// write a value back in this crate's layout: `1.50E3` becomes `1500.0`. Here
/// every card stays as it was written until it is changed itself, so this is
/// the type for making a new file's header from an existing one's.
///
/// Neither the `END` card nor the blank cards before it are held;
/// [`to_bytes`](Header::to_bytes) adds them.
///
/// ```
/// use fitsio_pure::header::{Header, KeywordClass};
/// use fitsio_pure::value::Value;
///
/// # let mut old = Header::primary(16, &[100, 100])?;
/// # old.set("BUNIT", Value::String("Jy/beam".into()))?;
/// # old.set("BMAJ", Value::Float(0.004))?;
/// # let file = old.to_bytes()?;
/// // The header of a float image of another shape, with all that `file`'s
/// // header says about the image rather than its storage.
/// let mut kept = Header::from_bytes(&file)?;
/// kept.retain(|name| KeywordClass::of(name) == KeywordClass::Other);
/// let mut header = Header::primary(-32, &[50, 50])?;
/// header.append(&kept);
///
/// header.set("BMAJ", Value::Float(0.01))?;
/// header.push_text("HISTORY", "Smoothed to a 36 arcsec beam")?;
/// assert_eq!(header.get("BUNIT").unwrap().0, Value::String("Jy/beam".into()));
/// assert_eq!(header.to_bytes()?.len(), 2880);
/// # Ok::<(), fitsio_pure::Error>(())
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Header {
    /// Each passes [`check_card`], and none is `END`.
    cards: Vec<[u8; CARD_SIZE]>,
}

impl Header {
    /// The header at the start of `data`, up to its `END` card. `data` may go
    /// on after it: `&file[hdu.header_start..]` gives an HDU's header.
    ///
    /// Fails if there is no `END` card, or a card before it can't be read, as
    /// [`parse_header_blocks`](super::parse_header_blocks) does.
    pub fn from_bytes(data: &[u8]) -> Result<Header> {
        let mut cards: Vec<[u8; CARD_SIZE]> = Vec::new();
        for card in data.chunks_exact(CARD_SIZE) {
            let card: [u8; CARD_SIZE] = card.try_into().expect("a card's bytes");
            if card.starts_with(b"END     ") {
                while cards.last() == Some(&[b' '; CARD_SIZE]) {
                    cards.pop();
                }
                return Ok(Header { cards });
            }
            check_card(&card)?;
            cards.push(card);
        }
        Err(Error::UnexpectedEof)
    }

    /// A header of `cards`, laid out as [`push`](Header::push) lays them out.
    /// An `END` card is left out.
    pub fn from_cards(cards: &[Card]) -> Result<Header> {
        let mut header = Header::default();
        for card in cards.iter().filter(|card| !card.is_end()) {
            header.push(card)?;
        }
        Ok(header)
    }

    /// The header of a primary image, `naxes[0]` being `NAXIS1`, or of an
    /// empty primary HDU if `naxes` is empty: `SIMPLE`, `BITPIX`, the `NAXIS`
    /// keywords and `EXTEND = T`.
    pub fn primary(bitpix: i64, naxes: &[usize]) -> Result<Header> {
        Header::from_cards(&crate::primary::build_primary_header_extend(bitpix, naxes)?)
    }

    /// The cards as they go in a file, without `END`.
    pub fn cards(&self) -> &[[u8; CARD_SIZE]] {
        &self.cards
    }

    /// The cards parsed, with strings continued over `CONTINUE` cards joined,
    /// as [`parse_header_blocks`](super::parse_header_blocks) gives them but
    /// without `END`.
    pub fn to_cards(&self) -> Vec<Card> {
        parse(&self.cards)
    }

    /// The value and comment of keyword `name`, or `None` if no card gives
    /// it a value. As cfitsio finds it: the first such card, ignoring case,
    /// then the first `HIERARCH` card of that name, given with or without
    /// `HIERARCH ` before it.
    pub fn get(&self, name: &str) -> Option<(Value, Option<String>)> {
        let card = parse(&self.cards[self.find(name)?]).swap_remove(0);
        match hierarch(&card) {
            Some((_, value, comment)) => Some((value, comment)),
            None => card.value.map(|value| (value, card.comment)),
        }
    }

    /// Keyword `name` as a number, or `None` if [`get`](Header::get) doesn't
    /// find it. Read as cfitsio's `ffgkyd` reads it: some writers quote
    /// numbers, and `'0.004'` is 0.004. A value that isn't a number is
    /// [`Error::InvalidValue`].
    pub fn get_f64(&self, name: &str) -> Result<Option<f64>> {
        self.get(name)
            .map(|(value, _)| value.to_f64().ok_or(Error::InvalidValue))
            .transpose()
    }

    /// Give keyword `name` the value `value`, on the card that
    /// [`get`](Header::get) reads, which keeps its place and comment, or else
    /// on a new last card.
    ///
    /// `name` is written in upper case. One longer than 8 characters or with
    /// spaces is written as a `HIERARCH` card (see
    /// [`hierarch_cards`](super::hierarch_cards)), and a string too long for
    /// a card is continued over `CONTINUE` cards (see
    /// [`needs_longstrn`](super::needs_longstrn)).
    ///
    /// Fails, changing nothing, if `name` can't be a keyword with a value
    /// ([`Error::InvalidKeyword`]) or `value` can't be written: a NaN or
    /// infinite number, or one that leaves no room for it after a long name
    /// ([`Error::InvalidValue`]).
    pub fn set(&mut self, name: &str, value: Value) -> Result<()> {
        self.write(name, value, None)
    }

    /// [`set`](Header::set), with `comment` as the card's comment.
    pub fn set_with_comment(&mut self, name: &str, value: Value, comment: &str) -> Result<()> {
        self.write(name, value, Some(comment))
    }

    fn write(&mut self, name: &str, value: Value, comment: Option<&str>) -> Result<()> {
        let name = name.trim().to_ascii_uppercase();
        let old = self.find(&name);
        let comment = match comment {
            Some(comment) => Some(String::from(comment)),
            None => self.get(&name).and_then(|(_, comment)| comment),
        };
        let mut new = Header::default();
        if needs_hierarch(&name) {
            if !name
                .bytes()
                .all(|b| (b' '..=b'~').contains(&b) && b != b'=')
            {
                return Err(Error::InvalidKeyword);
            }
            for card in hierarch_cards(&name, &value, comment.as_deref())? {
                new.push(&card)?;
            }
        } else {
            let mut card = Card::new(&name, value)?;
            if is_commentary_keyword(&card.keyword)
                || [KW_CONTINUE, KW_HIERARCH, *b"END     "].contains(&card.keyword)
            {
                return Err(Error::InvalidKeyword);
            }
            card.comment = comment;
            new.push(&card)?;
        }
        let at = old.unwrap_or(self.cards.len()..self.cards.len());
        self.cards.splice(at, new.cards);
        Ok(())
    }

    /// Remove the card that [`get`](Header::get) reads keyword `name` from,
    /// with any `CONTINUE` cards after it. Returns whether there was one.
    ///
    /// To remove every card of a name, or `COMMENT` and `HISTORY` cards, use
    /// [`retain`](Header::retain).
    pub fn remove(&mut self, name: &str) -> bool {
        match self.find(name) {
            Some(cards) => {
                self.cards.drain(cards);
                true
            }
            None => false,
        }
    }

    /// Keep only the cards for whose keyword `keep` returns `true`. The name
    /// of a `HIERARCH` card is given in full, as `HIERARCH ESO DET NDIT`, and
    /// that of a blank card is empty. `CONTINUE` cards go with the card they
    /// continue.
    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        let mut kept = true;
        self.cards.retain(|card| {
            if !is_continue(card) {
                kept = keep(card_name(card));
            }
            kept
        });
    }

    /// Add all of `other`'s cards after this header's, unchanged.
    pub fn append(&mut self, other: &Header) {
        self.cards.extend_from_slice(&other.cards);
    }

    /// Add `card` after the last card, even if there is one of its keyword,
    /// laid out as [`serialize_header`](super::serialize_header) lays it out.
    ///
    /// Fails if it is an `END` card ([`Error::InvalidKeyword`]), its value is
    /// a NaN or infinite number ([`Error::InvalidValue`]), or it wouldn't
    /// read back.
    pub fn push(&mut self, card: &Card) -> Result<()> {
        if card.is_end() {
            return Err(Error::InvalidKeyword);
        }
        if let Some(value) = &card.value {
            check_finite(value)?;
        }
        let new = format_cards(card);
        new.iter().try_for_each(check_card)?;
        self.cards.extend(new);
        Ok(())
    }

    /// Add `text` after the last card, on as many `COMMENT` or `HISTORY`
    /// cards as it takes: 72 characters each, and a new one for each line.
    ///
    /// Any other `keyword` is [`Error::InvalidKeyword`]. Text that isn't
    /// printable ASCII, which is all a header can hold, is
    /// [`Error::InvalidValue`].
    pub fn push_text(&mut self, keyword: &str, text: &str) -> Result<()> {
        let keyword = match keyword {
            "COMMENT" => b"COMMENT ",
            "HISTORY" => b"HISTORY ",
            _ => return Err(Error::InvalidKeyword),
        };
        if !text.bytes().all(|b| matches!(b, b' '..=b'~' | b'\n')) {
            return Err(Error::InvalidValue);
        }
        for line in text.split('\n') {
            let mut rest = line.as_bytes();
            loop {
                let (piece, next) = rest.split_at(rest.len().min(COMMENTARY_WIDTH));
                let mut card = [b' '; CARD_SIZE];
                card[..8].copy_from_slice(keyword);
                card[8..8 + piece.len()].copy_from_slice(piece);
                self.cards.push(card);
                rest = next;
                if rest.is_empty() {
                    break;
                }
            }
        }
        Ok(())
    }

    /// The header as it goes in a file: the cards and `END`, padded with
    /// blanks to a whole number of 2880-byte blocks.
    ///
    /// Fails if it doesn't start an HDU: the first card must be `SIMPLE` or
    /// `XTENSION`, followed by the keywords the standard requires in its order
    /// (see [`validate_required_keywords`](super::validate_required_keywords)).
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        if !matches!(self.cards.first(), Some(c) if c[..8] == KW_SIMPLE || c[..8] == KW_XTENSION) {
            return Err(Error::MissingKeyword("SIMPLE or XTENSION"));
        }
        let cards = self.to_cards();
        if let Some(hdu_type) = detect_hdu_type(&cards) {
            validate_required_keywords(hdu_type, &cards)?;
        }
        Ok(padded_blocks(&self.cards))
    }

    /// Where the card [`get`](Header::get) reads `name` from is, with the
    /// `CONTINUE` cards after it.
    fn find(&self, name: &str) -> Option<Range<usize>> {
        let name = name.trim();
        let standard = |card: &[u8; CARD_SIZE]| {
            card[8] == b'='
                && !is_commentary_keyword(card[..8].try_into().expect("8 bytes"))
                && card_name(card).eq_ignore_ascii_case(name)
        };
        let long_name = strip_hierarch(name);
        let long = |card: &[u8; CARD_SIZE]| {
            card[..8] == KW_HIERARCH
                && decode_card(card, true).is_ok_and(|card| {
                    hierarch_entry(&card)
                        .is_some_and(|(key, _)| key.eq_ignore_ascii_case(long_name))
                })
        };
        let start = self
            .cards
            .iter()
            .position(standard)
            .or_else(|| self.cards.iter().position(long))?;
        let continued = self.cards[start + 1..]
            .iter()
            .take_while(|card| is_continue(card))
            .count();
        Some(start..start + 1 + continued)
    }
}

fn is_continue(card: &[u8; CARD_SIZE]) -> bool {
    card[..8] == KW_CONTINUE
}

/// The keyword of `card`: for a `HIERARCH` card, all before its `=`.
fn card_name(card: &[u8; CARD_SIZE]) -> &str {
    let end = match card.iter().position(|&b| b == b'=') {
        Some(eq) if card[..8] == KW_HIERARCH => eq,
        _ => 8,
    };
    str::from_utf8(&card[..end]).unwrap_or("").trim_end()
}

fn parse(cards: &[[u8; CARD_SIZE]]) -> Vec<Card> {
    let mut cards = cards
        .iter()
        .map(|card| decode_card(card, true).expect("every card was checked when added"))
        .collect();
    merge_continue_cards(&mut cards);
    cards
}

/// What a keyword describes, for choosing the cards to copy from one HDU's
/// header to another's.
///
/// A new HDU has its own [`Structure`](KeywordClass::Structure) keywords, and
/// copying its old [`Checksum`](KeywordClass::Checksum) is always wrong.
/// Whether the others apply depends on how the data is copied: the
/// [`Scaling`](KeywordClass::Scaling) of an integer image doesn't apply to
/// pixels already scaled, say.
///
/// The classes are cfitsio's (`fits_get_keyclass`), some of them taken
/// together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum KeywordClass {
    /// The kind, shape and layout of the HDU: `SIMPLE`, `XTENSION`, `BITPIX`,
    /// `NAXISn`, `EXTEND`, `PCOUNT`, `GCOUNT`, `TFIELDS`, `TFORMn` and so on.
    Structure,
    /// How a tile-compressed image is stored, and the structure keywords of
    /// the image it holds: `ZIMAGE`, `ZCMPTYPE`, `ZTILEn`, `ZNAXISn` and so on.
    Compression,
    /// How stored integers give values: `BSCALE`, `BZERO`, `BLANK`, and
    /// `TSCALn`, `TZEROn` and `TNULLn` for a table's columns.
    Scaling,
    /// What else describes a table's column by number: `TUNITn`, `TDIMn`,
    /// `TDISPn`, and the ranges `TLMINn`, `TLMAXn`, `TDMINn` and `TDMAXn`.
    Column,
    /// `CHECKSUM` and `DATASUM`, which any change makes wrong.
    Checksum,
    /// Any other keyword.
    Other,
}

impl KeywordClass {
    /// The class of keyword `name`, ignoring case.
    pub fn of(name: &str) -> KeywordClass {
        let name = name.trim().to_ascii_uppercase();
        let stem = name.trim_end_matches(|c: char| c.is_ascii_digit());
        match (stem, stem.len() < name.len()) {
            (
                "SIMPLE" | "XTENSION" | "BITPIX" | "NAXIS" | "EXTEND" | "BLOCKED" | "GROUPS"
                | "PCOUNT" | "GCOUNT" | "TFIELDS" | "THEAP" | "END",
                false,
            )
            | ("NAXIS" | "TTYPE" | "TFORM" | "TBCOL", true) => KeywordClass::Structure,
            (
                "ZIMAGE" | "ZCMPTYPE" | "ZQUANTIZ" | "ZSCALE" | "ZZERO" | "ZBLANK" | "ZSIMPLE"
                | "ZTENSION" | "ZEXTEND" | "ZBLOCKED" | "ZBITPIX" | "ZNAXIS" | "ZPCOUNT"
                | "ZGCOUNT" | "ZTHEAP" | "ZHECKSUM" | "ZDATASUM",
                false,
            )
            | ("ZNAXIS" | "ZTILE" | "ZNAME" | "ZVAL" | "ZDITHER" | "ZFORM" | "ZCTYP", true) => {
                KeywordClass::Compression
            }
            ("BSCALE" | "BZERO" | "BLANK", false) | ("TSCAL" | "TZERO" | "TNULL", true) => {
                KeywordClass::Scaling
            }
            ("TUNIT" | "TDIM" | "TDISP" | "TLMIN" | "TLMAX" | "TDMIN" | "TDMAX", true) => {
                KeywordClass::Column
            }
            ("CHECKSUM" | "DATASUM", false) => KeywordClass::Checksum,
            _ => KeywordClass::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{parse_header_blocks, serialize_header};
    use super::*;
    use alloc::format;
    use alloc::string::ToString;
    use alloc::vec;

    fn raw(text: &str) -> [u8; CARD_SIZE] {
        let mut card = [b' '; CARD_SIZE];
        card[..text.len()].copy_from_slice(text.as_bytes());
        card
    }

    /// The header of a file whose cards after `EXTEND` are `texts`.
    fn header(texts: &[&str]) -> Header {
        let mut cards = Header::primary(-32, &[3, 2]).unwrap().cards;
        cards.extend(texts.iter().map(|text| raw(text)));
        Header::from_bytes(&padded_blocks(&cards)).unwrap()
    }

    /// The cards after `EXTEND`, without trailing blanks.
    fn texts(header: &Header) -> Vec<&str> {
        header.cards[6..]
            .iter()
            .map(|card| str::from_utf8(card).unwrap().trim_end())
            .collect()
    }

    const ODD: [&str; 6] = [
        "OBJECT  ='x'   / no space after the equals sign",
        "EXPTIME = 1.50E3 / free format",
        "lower   =                    1",
        "",
        "HISTORY  spaced   out",
        "NOVALUE   just text",
    ];

    #[test]
    fn bytes_round_trip() {
        let old = header(&ODD);
        assert_eq!(texts(&old), ODD);
        let mut bytes = old.to_bytes().unwrap();
        assert_eq!(bytes.len(), 2880);
        bytes.extend([0xff; 100]);
        assert_eq!(Header::from_bytes(&bytes).unwrap(), old);
    }

    #[test]
    fn to_cards_is_what_parsing_the_bytes_gives() {
        let mut header = header(&ODD);
        header
            .set("LONG", Value::String("it's ".repeat(40)))
            .unwrap();
        header
            .set("ESO DET LONG", Value::String("y".repeat(200)))
            .unwrap();
        let mut parsed = parse_header_blocks(&header.to_bytes().unwrap()).unwrap();
        parsed.pop();
        assert_eq!(header.to_cards(), parsed);
    }

    #[test]
    fn agrees_with_serialize_header() {
        let mut cards = crate::primary::build_primary_header_extend(16, &[4, 5]).unwrap();
        cards.push(Card::new("LONG", Value::String("z".repeat(100))).unwrap());
        let bytes = serialize_header(&cards).unwrap();
        assert_eq!(
            Header::from_cards(&cards).unwrap().to_bytes().unwrap(),
            bytes
        );
        let with_end = parse_header_blocks(&bytes).unwrap();
        assert_eq!(
            Header::from_cards(&with_end).unwrap().to_bytes().unwrap(),
            bytes
        );
    }

    #[test]
    fn trailing_blank_cards_are_padding() {
        assert_eq!(texts(&header(&["A       = 1", "", ""])), ["A       = 1"]);
    }

    #[test]
    fn reading_fails_without_end_or_on_a_bad_card() {
        let bytes = header(&[]).to_bytes().unwrap();
        for short in [&bytes[..6 * CARD_SIZE], &[]] {
            let read = Header::from_bytes(short);
            assert!(matches!(read, Err(Error::UnexpectedEof)));
        }
        let mut bad = bytes;
        bad[81] = 0;
        let read = Header::from_bytes(&bad);
        assert!(matches!(read, Err(Error::InvalidKeyword)));
    }

    #[test]
    fn set_changes_only_its_card() {
        let mut header = header(&ODD);
        header.set("exptime", Value::Float(2.5)).unwrap();
        header.set("LOWER", Value::Integer(2)).unwrap();
        header.set("NEW", Value::Logical(true)).unwrap();
        let after = texts(&header);
        assert_eq!(after[1], "EXPTIME =                  2.5 / free format");
        assert_eq!(after[2], "LOWER   =                    2");
        assert_eq!(after[6], "NEW     =                    T");
        assert_eq!(
            [after[0], after[3], after[4], after[5]],
            [ODD[0], ODD[3], ODD[4], ODD[5]]
        );
        assert_eq!(after.len(), 7);
    }

    #[test]
    fn set_with_comment_replaces_the_comment() {
        let mut header = header(&["A       = 1 / old"]);
        header
            .set_with_comment("A", Value::Integer(2), "new")
            .unwrap();
        header
            .set_with_comment("B", Value::Integer(3), "added")
            .unwrap();
        let comment = |name: &str| header.get(name).unwrap().1;
        assert_eq!(comment("A").as_deref(), Some("new"));
        assert_eq!(comment("B").as_deref(), Some("added"));
    }

    #[test]
    fn long_strings_are_set_and_removed_whole() {
        let long = "abc'def ".repeat(30).trim_end().to_string();
        for name in ["LONG", "ESO DET LONG"] {
            let mut header = header(&["A       = 1", "Z       = 2"]);
            header
                .set_with_comment(name, Value::String(long.clone()), "why")
                .unwrap();
            header.set("AFTER", Value::Integer(3)).unwrap();
            assert!(header.cards.len() > 11);
            let expect = |value: Value| Some((value, Some("why".to_string())));
            assert_eq!(header.get(name), expect(Value::String(long.clone())));

            header.set(name, Value::Integer(5)).unwrap();
            assert_eq!(header.get(name), expect(Value::Integer(5)));
            assert_eq!(header.cards.len(), 10);

            header.set(name, Value::String(long.clone())).unwrap();
            assert_eq!(header.get("AFTER").unwrap().0, Value::Integer(3));
            assert!(header.remove(name));
            assert!(!header.remove(name));
            assert_eq!(
                texts(&header)[2],
                "AFTER   =                    3",
                "no CONTINUE card is left"
            );
        }
    }

    #[test]
    fn hierarch_names_match_with_and_without_the_prefix() {
        let mut header = header(&["HIERARCH ESO TEL TEMP = 1.5 / degC"]);
        let old = Some((Value::Float(1.5), Some("degC".to_string())));
        assert_eq!(header.get("ESO TEL TEMP"), old);
        assert_eq!(header.get("hierarch eso tel temp"), old);
        header.set("ESO TEL TEMP", Value::Float(2.5)).unwrap();
        assert_eq!(header.cards.len(), 7);
        assert_eq!(header.get_f64("ESO TEL TEMP").unwrap(), Some(2.5));
        header.retain(|name| name != "HIERARCH ESO TEL TEMP");
        assert_eq!(header.cards.len(), 6);
    }

    #[test]
    fn numbers_may_be_quoted() {
        let header = header(&[
            "A       = '0.004   '",
            "B       = ' 1.5D3 Hz'",
            "C       = 7",
            "D       = 'seven'",
            "E       =",
            "F       = ''",
            "G       = 'nan'",
        ]);
        assert_eq!(header.get_f64("A").unwrap(), Some(0.004));
        assert_eq!(header.get_f64("B").unwrap(), Some(1500.0));
        assert_eq!(header.get_f64("C").unwrap(), Some(7.0));
        for name in ["D", "E", "F", "G"] {
            let read = header.get_f64(name);
            assert!(matches!(read, Err(Error::InvalidValue)), "{name}");
        }
        assert_eq!(header.get_f64("H").unwrap(), None);
    }

    #[test]
    fn refused_edits_change_nothing() {
        let mut header = header(&["A       = 1"]);
        let before = header.clone();
        for name in [
            "COMMENT", "HISTORY", "", "END", "CONTINUE", "HIERARCH", "A+B", "ESO A=B",
        ] {
            let set = header.set(name, Value::Integer(1));
            assert!(matches!(set, Err(Error::InvalidKeyword)), "{name}");
        }
        let end = Card {
            keyword: *b"END     ",
            value: None,
            comment: None,
        };
        for refused in [header.push(&end), header.push_text("OBJECT", "x")] {
            assert!(matches!(refused, Err(Error::InvalidKeyword)));
        }
        let too_long = format!("ESO {}", "X".repeat(70));
        for refused in [
            header.set("A", Value::Float(f64::NAN)),
            header.set(&too_long, Value::Integer(1)),
            header.push_text("HISTORY", "µ"),
        ] {
            assert!(matches!(refused, Err(Error::InvalidValue)));
        }
        assert_eq!(header, before);
    }

    #[test]
    fn push_text_wraps_and_splits_lines() {
        let mut header = header(&[]);
        let long = "x".repeat(73);
        header.push_text("HISTORY", &long).unwrap();
        header.push_text("COMMENT", "one\n\ntwo").unwrap();
        let first = format!("HISTORY {}", "x".repeat(72));
        assert_eq!(
            texts(&header),
            [&first, "HISTORY x", "COMMENT one", "COMMENT", "COMMENT two"]
        );
        assert!(header.push_text("HISTORY", &"y".repeat(72)).is_ok());
        assert_eq!(header.cards.len(), 12);
    }

    #[test]
    fn retain_drops_continue_cards_with_their_card() {
        let mut header = header(&["A       = 1", "HISTORY h", "COMMENT c"]);
        header.set("LONG", Value::String("z".repeat(200))).unwrap();
        header.set("B", Value::Integer(2)).unwrap();
        let mut names = vec![];
        header.retain(|name| {
            names.push(name.to_string());
            !matches!(name, "LONG" | "HISTORY")
        });
        assert_eq!(names[6..], ["A", "HISTORY", "COMMENT", "LONG", "B"]);
        assert_eq!(
            texts(&header),
            ["A       = 1", "COMMENT c", "B       =                    2"]
        );
    }

    #[test]
    fn to_bytes_refuses_a_header_that_starts_no_hdu() {
        let empty = Header::default();
        let mut no_kind = Header::default();
        no_kind.set("A", Value::Integer(1)).unwrap();
        let mut no_naxis = Header::primary(-32, &[3, 2]).unwrap();
        assert!(no_naxis.remove("NAXIS"));
        for header in [empty, no_kind, no_naxis] {
            let bytes = header.to_bytes();
            assert!(matches!(bytes, Err(Error::MissingKeyword(_))));
        }
    }

    #[test]
    fn a_full_block_leaves_room_for_end() {
        let mut header = header(&[]);
        for i in 6..36 {
            header.set(&format!("K{i}"), Value::Integer(i)).unwrap();
        }
        assert_eq!(header.cards.len(), 36);
        let bytes = header.to_bytes().unwrap();
        assert_eq!(bytes.len(), 5760);
        assert!(bytes[2880..].starts_with(b"END  "));
    }

    #[test]
    fn keyword_classes() {
        use KeywordClass::*;
        for (class, names) in [
            (
                Structure,
                "SIMPLE XTENSION BITPIX NAXIS NAXIS12 EXTEND TFIELDS TFORM3 TTYPE1",
            ),
            (
                Compression,
                "ZIMAGE ZNAXIS ZNAXIS2 ZTILE1 ZDITHER0 ZQUANTIZ ZHECKSUM",
            ),
            (Scaling, "BSCALE bzero BLANK TSCAL1 TZERO10 TNULL2"),
            (Column, "TUNIT1 TDIM2 TDISP3 TLMIN4"),
            (Checksum, "CHECKSUM DATASUM"),
            (
                Other,
                "OBJECT NAXISX NAXIS1A BITPIX1 TFORM ZOOM ZOOM1 EXTNAME CRPIX1 COMMENT 1",
            ),
        ] {
            for name in names.split(' ') {
                assert_eq!(KeywordClass::of(name), class, "{name}");
            }
        }
        assert_eq!(KeywordClass::of(""), Other);
    }
}
