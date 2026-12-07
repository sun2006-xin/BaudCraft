use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HexParseError {
    InvalidChar { index: usize, ch: char },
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
}
