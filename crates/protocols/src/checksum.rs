//! Pure-Rust frame checksum algorithms (Sum8, Xor8, CRC-16/Modbus, CRC-16/CCITT-FALSE).

use baudcraft_core::ChecksumKind;

/// Precomputed 256-entry lookup table for reflected CRC-16/MODBUS (polynomial `0xA001`).
const CRC16_MODBUS_TABLE: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u16;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xA001;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Precomputed 256-entry lookup table for CRC-16/CCITT-FALSE (polynomial `0x1021`).
const CRC16_CCITT_TABLE: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = (i as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            if crc & 0x8000 != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Computes the 8-bit wrapping additive checksum (`sum8`) over `data`.
#[must_use]
pub fn sum8(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

/// Computes the 8-bit bitwise XOR checksum (`xor8`) over `data`.
#[must_use]
pub fn xor8(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |acc, &b| acc ^ b)
}

/// Computes reflected CRC-16/MODBUS (polynomial `0xA001`, initial value `0xFFFF`) using a
/// compile-time 256-entry lookup table.
#[must_use]
pub fn crc16_modbus(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &byte in data {
        let idx = usize::from((crc as u8) ^ byte);
        crc = (crc >> 8) ^ CRC16_MODBUS_TABLE[idx];
    }
    crc
}

/// Computes CRC-16/CCITT-FALSE (polynomial `0x1021`, initial value `0xFFFF`, no final XOR) using a
/// compile-time 256-entry lookup table.
#[must_use]
pub fn crc16_ccitt(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &byte in data {
        let idx = usize::from(((crc >> 8) as u8) ^ byte);
        crc = (crc << 8) ^ CRC16_CCITT_TABLE[idx];
    }
    crc
}

/// Computes the wire checksum bytes for `data` according to `kind`.
///
/// - [`ChecksumKind::None`] returns an empty `Vec`
/// - [`ChecksumKind::Sum8`] and [`ChecksumKind::Xor8`] return 1 byte
/// - [`ChecksumKind::Crc16ModbusLe`], [`ChecksumKind::Crc16ModbusBe`], and
///   [`ChecksumKind::Crc16CcittBe`] return 2 bytes in the configured endianness
#[must_use]
pub fn compute_checksum(kind: ChecksumKind, data: &[u8]) -> Vec<u8> {
    match kind {
        ChecksumKind::None => Vec::new(),
        ChecksumKind::Sum8 => vec![sum8(data)],
        ChecksumKind::Xor8 => vec![xor8(data)],
        ChecksumKind::Crc16ModbusLe => crc16_modbus(data).to_le_bytes().to_vec(),
        ChecksumKind::Crc16ModbusBe => crc16_modbus(data).to_be_bytes().to_vec(),
        ChecksumKind::Crc16CcittBe => crc16_ccitt(data).to_be_bytes().to_vec(),
    }
}

/// Zero-allocation fast checksum predicate for streaming hot paths and lookahead scanning.
///
/// Returns:
/// - `None` when `kind == ChecksumKind::None`
/// - `Some(true)` when `frame` is long enough and the trailing checksum matches
/// - `Some(false)` when `frame` is too short or the checksum does not match
#[must_use]
pub fn checksum_matches(kind: ChecksumKind, frame: &[u8]) -> Option<bool> {
    if kind == ChecksumKind::None {
        return None;
    }

    let chk_len = kind.byte_len();
    if frame.len() <= chk_len {
        return Some(false);
    }

    let (body, tail) = frame.split_at(frame.len() - chk_len);

    match kind {
        ChecksumKind::None => None,
        ChecksumKind::Sum8 => {
            let [received] = *tail else {
                return Some(false);
            };
            Some(sum8(body) == received)
        }
        ChecksumKind::Xor8 => {
            let [received] = *tail else {
                return Some(false);
            };
            Some(xor8(body) == received)
        }
        ChecksumKind::Crc16ModbusLe => {
            let [lo, hi] = *tail else {
                return Some(false);
            };
            Some(crc16_modbus(body) == u16::from_le_bytes([lo, hi]))
        }
        ChecksumKind::Crc16ModbusBe => {
            let [hi, lo] = *tail else {
                return Some(false);
            };
            Some(crc16_modbus(body) == u16::from_be_bytes([hi, lo]))
        }
        ChecksumKind::Crc16CcittBe => {
            let [hi, lo] = *tail else {
                return Some(false);
            };
            Some(crc16_ccitt(body) == u16::from_be_bytes([hi, lo]))
        }
    }
}

/// Verifies the trailing checksum bytes of `frame` according to `kind`.
///
/// Returns `(status, diagnostic_detail)`:
/// - `ChecksumKind::None` => `(None, "无校验")`
/// - Frame too short to contain data + checksum => `(Some(false), "帧长不足以包含校验字节")`
/// - Otherwise => `(Some(expected == received), human-readable hex diagnostic string)`
#[must_use]
pub fn verify_checksum(kind: ChecksumKind, frame: &[u8]) -> (Option<bool>, String) {
    if kind == ChecksumKind::None {
        return (None, "无校验".to_string());
    }

    let chk_len = kind.byte_len();
    if frame.len() <= chk_len {
        return (Some(false), "帧长不足以包含校验字节".to_string());
    }

    let (body, tail) = frame.split_at(frame.len() - chk_len);

    match kind {
        ChecksumKind::None => (None, "无校验".to_string()),
        ChecksumKind::Sum8 => {
            let [received] = *tail else {
                return (Some(false), "帧长不足以包含校验字节".to_string());
            };
            let expected = sum8(body);
            format_u8_result("Sum8", expected, received)
        }
        ChecksumKind::Xor8 => {
            let [received] = *tail else {
                return (Some(false), "帧长不足以包含校验字节".to_string());
            };
            let expected = xor8(body);
            format_u8_result("Xor8", expected, received)
        }
        ChecksumKind::Crc16ModbusLe => {
            let [lo, hi] = *tail else {
                return (Some(false), "帧长不足以包含校验字节".to_string());
            };
            let expected = crc16_modbus(body);
            let received = u16::from_le_bytes([lo, hi]);
            format_u16_result("CRC16-Modbus(LE)", expected, received)
        }
        ChecksumKind::Crc16ModbusBe => {
            let [hi, lo] = *tail else {
                return (Some(false), "帧长不足以包含校验字节".to_string());
            };
            let expected = crc16_modbus(body);
            let received = u16::from_be_bytes([hi, lo]);
            format_u16_result("CRC16-Modbus(BE)", expected, received)
        }
        ChecksumKind::Crc16CcittBe => {
            let [hi, lo] = *tail else {
                return (Some(false), "帧长不足以包含校验字节".to_string());
            };
            let expected = crc16_ccitt(body);
            let received = u16::from_be_bytes([hi, lo]);
            format_u16_result("CRC16-CCITT(BE)", expected, received)
        }
    }
}

fn format_u8_result(name: &str, expected: u8, received: u8) -> (Option<bool>, String) {
    if expected == received {
        (
            Some(true),
            format!("{name} 校验通过 (计算 0x{expected:02X} == 帧内 0x{received:02X})"),
        )
    } else {
        (
            Some(false),
            format!("{name} 校验失败 (计算 0x{expected:02X} != 帧内 0x{received:02X})"),
        )
    }
}

fn format_u16_result(name: &str, expected: u16, received: u16) -> (Option<bool>, String) {
    if expected == received {
        (
            Some(true),
            format!("{name} 校验通过 (计算 0x{expected:04X} == 帧内 0x{received:04X})"),
        )
    } else {
        (
            Some(false),
            format!("{name} 校验失败 (计算 0x{expected:04X} != 帧内 0x{received:04X})"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bit_by_bit_crc16_modbus(data: &[u8]) -> u16 {
        let mut crc: u16 = 0xFFFF;
        for &byte in data {
            crc ^= u16::from(byte);
            for _ in 0..8 {
                if crc & 1 != 0 {
                    crc = (crc >> 1) ^ 0xA001;
                } else {
                    crc >>= 1;
                }
            }
        }
        crc
    }

    fn bit_by_bit_crc16_ccitt(data: &[u8]) -> u16 {
        let mut crc: u16 = 0xFFFF;
        for &byte in data {
            crc ^= u16::from(byte) << 8;
            for _ in 0..8 {
                if crc & 0x8000 != 0 {
                    crc = (crc << 1) ^ 0x1021;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    #[test]
    fn test_checksum_standard_vectors_sum8_xor8_crc16_modbus_and_ccitt() {
        assert_eq!(sum8(&[]), 0x00);
        assert_eq!(sum8(&[0xFF, 0x02]), 0x01);
        assert_eq!(sum8(b"123456789"), 0xDD);

        assert_eq!(xor8(&[]), 0x00);
        assert_eq!(xor8(&[0xAA, 0x55]), 0xFF);
        assert_eq!(xor8(b"123456789"), 0x31);

        assert_eq!(crc16_modbus(b"123456789"), 0x4B37);
        assert_eq!(crc16_ccitt(b"123456789"), 0x29B1);

        // Verify const lookup tables match bit-by-bit reference across all byte values and lengths
        let all_bytes: Vec<u8> = (0..=255u8).collect();
        for len in [0usize, 1, 2, 7, 18, 63, 256] {
            let slice = &all_bytes[..len];
            assert_eq!(crc16_modbus(slice), bit_by_bit_crc16_modbus(slice));
            assert_eq!(crc16_ccitt(slice), bit_by_bit_crc16_ccitt(slice));
        }

        // Verify compute_checksum wire bytes for all variants (including Modbus RTU 01 03 00 00 00 02)
        let modbus_req = [0x01u8, 0x03, 0x00, 0x00, 0x00, 0x02];
        assert!(compute_checksum(ChecksumKind::None, &modbus_req).is_empty());
        assert_eq!(
            compute_checksum(ChecksumKind::Sum8, &modbus_req),
            vec![0x06]
        );
        assert_eq!(
            compute_checksum(ChecksumKind::Xor8, &modbus_req),
            vec![0x00]
        );
        assert_eq!(
            compute_checksum(ChecksumKind::Crc16ModbusLe, &modbus_req),
            vec![0xC4, 0x0B]
        );
        assert_eq!(
            compute_checksum(ChecksumKind::Crc16ModbusBe, &modbus_req),
            vec![0x0B, 0xC4]
        );
        assert_eq!(
            compute_checksum(ChecksumKind::Crc16CcittBe, b"123456789"),
            vec![0x29, 0xB1]
        );
    }

    #[test]
    fn test_verify_checksum_all_kinds_pass_fail_and_short_frame() {
        let (status, detail) = verify_checksum(ChecksumKind::None, b"abc");
        assert_eq!(status, None);
        assert_eq!(checksum_matches(ChecksumKind::None, b"abc"), None);
        assert_eq!(detail, "无校验");

        // Short frames for 1-byte and 2-byte checksums
        for kind in [ChecksumKind::Sum8, ChecksumKind::Xor8] {
            for short in [&[][..], &[0x01][..]] {
                let (st, msg) = verify_checksum(kind, short);
                assert_eq!(st, Some(false));
                assert_eq!(checksum_matches(kind, short), Some(false));
                assert_eq!(msg, "帧长不足以包含校验字节");
            }
        }
        for kind in [
            ChecksumKind::Crc16ModbusLe,
            ChecksumKind::Crc16ModbusBe,
            ChecksumKind::Crc16CcittBe,
        ] {
            for short in [&[][..], &[0x01][..], &[0x01, 0x02][..]] {
                let (st, msg) = verify_checksum(kind, short);
                assert_eq!(st, Some(false));
                assert_eq!(checksum_matches(kind, short), Some(false));
                assert_eq!(msg, "帧长不足以包含校验字节");
            }
        }

        // Sum8
        let mut f_sum = b"123456789".to_vec();
        f_sum.push(0xDD);
        let (st, msg) = verify_checksum(ChecksumKind::Sum8, &f_sum);
        assert_eq!(st, Some(true));
        assert_eq!(checksum_matches(ChecksumKind::Sum8, &f_sum), Some(true));
        assert!(msg.contains("0xDD"), "detail: {msg}");
        *f_sum.last_mut().expect("tail") ^= 0x01;
        let (st, msg) = verify_checksum(ChecksumKind::Sum8, &f_sum);
        assert_eq!(st, Some(false));
        assert_eq!(checksum_matches(ChecksumKind::Sum8, &f_sum), Some(false));
        assert!(
            msg.contains("0xDD") && msg.contains("0xDC"),
            "detail: {msg}"
        );

        // Xor8
        let mut f_xor = b"123456789".to_vec();
        f_xor.push(0x31);
        let (st, msg) = verify_checksum(ChecksumKind::Xor8, &f_xor);
        assert_eq!(st, Some(true));
        assert_eq!(checksum_matches(ChecksumKind::Xor8, &f_xor), Some(true));
        assert!(msg.contains("0x31"), "detail: {msg}");
        *f_xor.last_mut().expect("tail") ^= 0xFF;
        let (st, msg) = verify_checksum(ChecksumKind::Xor8, &f_xor);
        assert_eq!(st, Some(false));
        assert_eq!(checksum_matches(ChecksumKind::Xor8, &f_xor), Some(false));
        assert!(
            msg.contains("0x31") && msg.contains("0xCE"),
            "detail: {msg}"
        );

        // CRC16-Modbus LE (low byte first: 0x37, 0x4B)
        let mut f_mod_le = b"123456789".to_vec();
        f_mod_le.extend_from_slice(&[0x37, 0x4B]);
        let (st, msg) = verify_checksum(ChecksumKind::Crc16ModbusLe, &f_mod_le);
        assert_eq!(st, Some(true));
        assert_eq!(
            checksum_matches(ChecksumKind::Crc16ModbusLe, &f_mod_le),
            Some(true)
        );
        assert!(msg.contains("0x4B37"), "detail: {msg}");
        // Same bytes must fail BE check
        let (st_be, msg_be) = verify_checksum(ChecksumKind::Crc16ModbusBe, &f_mod_le);
        assert_eq!(st_be, Some(false));
        assert_eq!(
            checksum_matches(ChecksumKind::Crc16ModbusBe, &f_mod_le),
            Some(false)
        );
        assert!(
            msg_be.contains("0x4B37") && msg_be.contains("0x374B"),
            "detail: {msg_be}"
        );

        // CRC16-Modbus BE (high byte first: 0x4B, 0x37)
        let mut f_mod_be = b"123456789".to_vec();
        f_mod_be.extend_from_slice(&[0x4B, 0x37]);
        let (st, msg) = verify_checksum(ChecksumKind::Crc16ModbusBe, &f_mod_be);
        assert_eq!(st, Some(true));
        assert_eq!(
            checksum_matches(ChecksumKind::Crc16ModbusBe, &f_mod_be),
            Some(true)
        );
        assert!(msg.contains("0x4B37"), "detail: {msg}");

        // CRC16-CCITT BE (0x29, 0xB1)
        let mut f_ccitt = b"123456789".to_vec();
        f_ccitt.extend_from_slice(&[0x29, 0xB1]);
        let (st, msg) = verify_checksum(ChecksumKind::Crc16CcittBe, &f_ccitt);
        assert_eq!(st, Some(true));
        assert_eq!(
            checksum_matches(ChecksumKind::Crc16CcittBe, &f_ccitt),
            Some(true)
        );
        assert!(msg.contains("0x29B1"), "detail: {msg}");
        *f_ccitt.last_mut().expect("tail") ^= 0x0F;
        let (st, msg) = verify_checksum(ChecksumKind::Crc16CcittBe, &f_ccitt);
        assert_eq!(st, Some(false));
        assert_eq!(
            checksum_matches(ChecksumKind::Crc16CcittBe, &f_ccitt),
            Some(false)
        );
        assert!(
            msg.contains("0x29B1") && msg.contains("0x29BE"),
            "detail: {msg}"
        );
    }
}
