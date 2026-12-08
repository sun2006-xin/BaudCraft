use std::fmt;

/// Lexical validation error returned by [`validate_and_parse_hex`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HexParseError {
    /// Encountered a character that is neither an ASCII hex digit (`0-9`, `a-f`, `A-F`)
    /// nor an allowed ASCII whitespace separator (`' '`, `'\t'`, `'\r'`, `'\n'`).
    ///
    /// # Indexing Contract (`char` index vs. UTF-8 byte offset)
    /// - `index` is a **0-based Unicode scalar (`char`) index** produced by
    ///   `input.chars().enumerate()`, **not** a generic UTF-8 byte offset (`char_indices()`).
    /// - Because every valid character preceding the *first* invalid character is guaranteed
    ///   to be single-byte ASCII, `index` numerically coincides with the starting UTF-8 byte
    ///   offset of `ch`. However, callers **must not** treat `index` (or `index + 1`) as an
    ///   arbitrary UTF-8 byte slice boundary (e.g. `&input[index..index + 1]` will panic when
    ///   `ch` is a multi-byte character such as CJK text or fullwidth space `\u{3000}`).
    ///   Always index via `char`-aware iteration (e.g. `input.chars().nth(index)`).
    InvalidChar {
        /// 0-based Unicode scalar (`char`) position of the first invalid character.
        index: usize,
        /// The offending Unicode scalar value.
        ch: char,
    },
    /// Input contains only valid ASCII hex digits and separators, but the total number of hex
    /// nibbles is odd and cannot form complete octets.
    OddNibbleCount { count: usize },
}

impl fmt::Display for HexParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidChar { index, ch } => write!(
                f,
                "invalid character '{}' (U+{:04X}) at index {}; only ASCII hex digits (0-9, A-F) and ASCII whitespace are allowed",
                ch, *ch as u32, index
            ),
            Self::OddNibbleCount { count } => write!(
                f,
                "odd number of hex digits ({count} nibbles); pad each byte to 2 hex characters before sending"
            ),
        }
    }
}

impl std::error::Error for HexParseError {}

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

const fn decode_hex_nibble(ch: char) -> Option<u8> {
    match ch {
        '0'..='9' => Some((ch as u8) - b'0'),
        'a'..='f' => Some((ch as u8) - b'a' + 10),
        'A'..='F' => Some((ch as u8) - b'A' + 10),
        _ => None,
    }
}

const fn is_allowed_ascii_whitespace(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n')
}

/// Validates and parses an ASCII hex string into raw bytes without mutating the caller's input.
///
/// Only ASCII hex digits (`0-9`, `a-f`, `A-F`) and ASCII whitespace (`' '`, `'\t'`, `'\r'`, `'\n'`)
/// are accepted. On the first disallowed character, returns [`HexParseError::InvalidChar`] where
/// `index` is the 0-based Unicode `char` index from `input.chars().enumerate()`.
pub fn validate_and_parse_hex(input: &str) -> Result<Vec<u8>, HexParseError> {
    let mut bytes = Vec::with_capacity(input.len() / 2);
    let mut nibble_count: usize = 0;
    let mut high_nibble: Option<u8> = None;

    for (index, ch) in input.chars().enumerate() {
        if is_allowed_ascii_whitespace(ch) {
            continue;
        }
        let Some(nibble) = decode_hex_nibble(ch) else {
            return Err(HexParseError::InvalidChar { index, ch });
        };
        nibble_count += 1;
        if let Some(hi) = high_nibble.take() {
            bytes.push((hi << 4) | nibble);
        } else {
            high_nibble = Some(nibble);
        }
    }

    if high_nibble.is_some() {
        return Err(HexParseError::OddNibbleCount {
            count: nibble_count,
        });
    }

    Ok(bytes)
}

#[must_use]
pub fn format_hex_upper(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(bytes.len() * 3 - 1);
    for (i, &byte) in bytes.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push(HEX_UPPER[(byte >> 4) as usize] as char);
        out.push(HEX_UPPER[(byte & 0x0F) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hex_parser_valid_bytes_and_separators() {
        assert_eq!(
            validate_and_parse_hex("AA 55\t0d\n0A").unwrap(),
            vec![0xAA, 0x55, 0x0D, 0x0A]
        );
        assert_eq!(validate_and_parse_hex("aa55").unwrap(), vec![0xAA, 0x55]);
    }

    #[test]
    fn test_hex_parser_rejects_odd_nibbles_and_fullwidth_spaces() {
        assert_eq!(
            validate_and_parse_hex("AA 5"),
            Err(HexParseError::OddNibbleCount { count: 3 })
        );
        assert_eq!(
            validate_and_parse_hex("0xAA"),
            Err(HexParseError::InvalidChar { index: 1, ch: 'x' })
        );
        assert_eq!(
            validate_and_parse_hex("AA\u{3000}55"),
            Err(HexParseError::InvalidChar {
                index: 2,
                ch: '\u{3000}'
            })
        );
    }

    #[test]
    fn test_hex_parser_empty_and_whitespace_only() {
        assert_eq!(validate_and_parse_hex(""), Ok(Vec::new()));
        assert_eq!(validate_and_parse_hex("   \t\r\n  "), Ok(Vec::new()));
    }

    #[test]
    fn test_hex_parser_rejects_non_standard_whitespace_and_ime_preedit() {
        // NBSP (U+00A0) and vertical tab (U+000B) are not permitted separators
        assert_eq!(
            validate_and_parse_hex("AA\u{00A0}55"),
            Err(HexParseError::InvalidChar {
                index: 2,
                ch: '\u{00A0}'
            })
        );
        assert_eq!(
            validate_and_parse_hex("AA\x0B55"),
            Err(HexParseError::InvalidChar {
                index: 2,
                ch: '\x0B'
            })
        );
        // IME preedit / CJK characters rejected with exact index without mutating caller string
        let raw_ime = "AA 55 你好";
        assert_eq!(
            validate_and_parse_hex(raw_ime),
            Err(HexParseError::InvalidChar {
                index: 6, ch: '你'
            })
        );
        assert_eq!(raw_ime, "AA 55 你好");

        // Single hex digit yields count = 1
        assert_eq!(
            validate_and_parse_hex("  F "),
            Err(HexParseError::OddNibbleCount { count: 1 })
        );
    }

    #[test]
    fn test_format_hex_upper_and_full_byte_roundtrip() {
        assert_eq!(format_hex_upper(&[]), "");
        assert_eq!(format_hex_upper(&[0x0A]), "0A");
        assert_eq!(format_hex_upper(&[0xaa, 0x55, 0x0d, 0x0a]), "AA 55 0D 0A");

        let all_bytes: Vec<u8> = (0u8..=255u8).collect();
        let formatted = format_hex_upper(&all_bytes);
        assert_eq!(formatted.len(), 256 * 3 - 1);
        assert_eq!(validate_and_parse_hex(&formatted).unwrap(), all_bytes);

        let err = HexParseError::OddNibbleCount { count: 3 };
        assert!(err.to_string().contains('3'));
    }

    #[test]
    fn test_hex_invalid_char_index_is_zero_based_char_index_contract() {
        // Case 1: Leading multi-byte invalid character (3-byte CJK followed by multi-byte + ASCII)
        let leading_multibyte = "你好AA";
        let err1 = validate_and_parse_hex(leading_multibyte).unwrap_err();
        assert_eq!(
            err1,
            HexParseError::InvalidChar {
                index: 0, ch: '你'
            }
        );
        if let HexParseError::InvalidChar { index, ch } = err1 {
            assert_eq!(leading_multibyte.chars().nth(index), Some(ch));
            assert_eq!(ch.len_utf8(), 3);
            // Byte slicing `[index..index + 1]` would violate UTF-8 char boundaries (`!is_char_boundary(1)`)
            assert!(!leading_multibyte.is_char_boundary(index + 1));
        }

        // Case 2: Valid ASCII hex + ASCII whitespace prefix followed by 3-byte CJK and 4-byte emoji
        let ascii_prefix_then_multibyte = "0A\t1B 测🚀55";
        let err2 = validate_and_parse_hex(ascii_prefix_then_multibyte).unwrap_err();
        assert_eq!(
            err2,
            HexParseError::InvalidChar {
                index: 6, ch: '测'
            }
        );
        if let HexParseError::InvalidChar { index, ch } = err2 {
            assert_eq!(ascii_prefix_then_multibyte.chars().nth(index), Some(ch));
            assert!(!ascii_prefix_then_multibyte.is_char_boundary(index + 1));
        }

        let ascii_prefix_then_emoji = "AA 🚀 55";
        let err3 = validate_and_parse_hex(ascii_prefix_then_emoji).unwrap_err();
        assert_eq!(
            err3,
            HexParseError::InvalidChar {
                index: 3, ch: '🚀'
            }
        );
        if let HexParseError::InvalidChar { index, ch } = err3 {
            assert_eq!(ascii_prefix_then_emoji.chars().nth(index), Some(ch));
            assert_eq!(ch.len_utf8(), 4);
            assert!(!ascii_prefix_then_emoji.is_char_boundary(index + 1));
        }
    }
}
