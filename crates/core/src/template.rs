use serde::{Deserialize, Serialize};

pub const PROTOCOL_TEMPLATE_SCHEMA_VERSION: u32 = 1;
pub const MAX_TEMPLATE_JSON_BYTES: usize = 1024 * 1024;
pub const MAX_TEMPLATE_FRAME_BYTES: usize = 4096;
pub const MAX_TEMPLATE_HEADER_BYTES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ByteEndian {
    Big,
    Little,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FieldDataType {
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
    F32,
    F64,
}

impl FieldDataType {
    #[must_use]
    pub const fn byte_len(self) -> usize {
        match self {
            Self::U8 | Self::I8 => 1,
            Self::U16 | Self::I16 => 2,
            Self::U32 | Self::I32 | Self::F32 => 4,
            Self::F64 => 8,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LengthFieldWidth {
    U8,
    U16,
}

impl LengthFieldWidth {
    #[must_use]
    pub const fn byte_len(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::U16 => 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameLengthMode {
    Fixed {
        total_bytes: usize,
    },
    LengthField {
        offset: usize,
        width: LengthFieldWidth,
        endian: ByteEndian,
        extra_bytes: usize,
        max_payload: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChecksumKind {
    None,
    Sum8,
    Xor8,
    Crc16ModbusLe,
    Crc16ModbusBe,
    Crc16CcittBe,
}

impl ChecksumKind {
    #[must_use]
    pub const fn byte_len(self) -> usize {
        match self {
            Self::None => 0,
            Self::Sum8 | Self::Xor8 => 1,
            Self::Crc16ModbusLe | Self::Crc16ModbusBe | Self::Crc16CcittBe => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FieldRole {
    NodeId,
    MsgType,
    Sequence,
    DeviceTimestampMs,
    PlotChannel,
    Field,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TemplateField {
    pub name: String,
    pub offset: usize,
    pub data_type: FieldDataType,
    pub endian: ByteEndian,
    pub scale: f64,
    pub bias: f64,
    pub unit: String,
    pub role: FieldRole,
    pub when_byte_eq: Option<(usize, u8)>,
    pub value_labels: Vec<(i64, String)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProtocolTemplate {
    pub version: u32,
    pub name: String,
    pub description: String,
    pub header: Vec<u8>,
    pub length_mode: FrameLengthMode,
    pub checksum: ChecksumKind,
    pub seq_modulus: Option<u64>,
    pub fields: Vec<TemplateField>,
}

impl ProtocolTemplate {
    #[must_use]
    pub const fn min_frame_len(&self) -> usize {
        match self.length_mode {
            FrameLengthMode::Fixed { total_bytes } => total_bytes,
            FrameLengthMode::LengthField { extra_bytes, .. } => extra_bytes,
        }
    }

    #[must_use]
    pub const fn max_frame_len(&self) -> usize {
        match self.length_mode {
            FrameLengthMode::Fixed { total_bytes } => total_bytes,
            FrameLengthMode::LengthField {
                extra_bytes,
                max_payload,
                ..
            } => extra_bytes.saturating_add(max_payload),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.version == 0 || self.version > PROTOCOL_TEMPLATE_SCHEMA_VERSION {
            return Err(format!(
                "unsupported protocol template schema version {} (supported: 1..={PROTOCOL_TEMPLATE_SCHEMA_VERSION})",
                self.version
            ));
        }
        if self.name.trim().is_empty() {
            return Err("protocol template name cannot be empty".to_string());
        }
        if self.header.is_empty() || self.header.len() > MAX_TEMPLATE_HEADER_BYTES {
            return Err(format!(
                "protocol template header length {} is out of range (1..={MAX_TEMPLATE_HEADER_BYTES} bytes)",
                self.header.len()
            ));
        }

        let checksum_len = self.checksum.byte_len();
        let (min_frame_len, max_frame_len) = match self.length_mode {
            FrameLengthMode::Fixed { total_bytes } => {
                if total_bytes == 0 || total_bytes > MAX_TEMPLATE_FRAME_BYTES {
                    return Err(format!(
                        "fixed frame length {total_bytes} is out of range (1..={MAX_TEMPLATE_FRAME_BYTES} bytes)"
                    ));
                }
                (total_bytes, total_bytes)
            }
            FrameLengthMode::LengthField {
                offset,
                width,
                extra_bytes,
                max_payload,
                ..
            } => {
                if offset < self.header.len() {
                    return Err(format!(
                        "length field offset {offset} overlaps header length {}",
                        self.header.len()
                    ));
                }
                let max_width_val = match width {
                    LengthFieldWidth::U8 => usize::from(u8::MAX),
                    LengthFieldWidth::U16 => usize::from(u16::MAX),
                };
                if max_payload > max_width_val {
                    return Err(format!(
                        "max_payload {max_payload} exceeds capacity of length field width ({max_width_val})"
                    ));
                }
                let Some(len_end) = offset.checked_add(width.byte_len()) else {
                    return Err("length field offset overflows usize".to_string());
                };
                let Some(max_total) = extra_bytes.checked_add(max_payload) else {
                    return Err("length mode extra_bytes + max_payload overflows usize".to_string());
                };
                if extra_bytes == 0 || max_total > MAX_TEMPLATE_FRAME_BYTES {
                    return Err(format!(
                        "variable frame length bounds ({extra_bytes}..={max_total}) exceed allowed range (1..={MAX_TEMPLATE_FRAME_BYTES} bytes)"
                    ));
                }
                if len_end > extra_bytes.saturating_sub(checksum_len) {
                    return Err(format!(
                        "length field range {offset}..{len_end} does not fit before checksum in minimum frame length {extra_bytes}"
                    ));
                }
                (extra_bytes, max_total)
            }
        };

        if checksum_len >= min_frame_len {
            return Err(format!(
                "checksum length ({checksum_len} bytes) must be strictly smaller than minimum frame length ({min_frame_len} bytes)"
            ));
        }
        if self.header.len().saturating_add(checksum_len) > min_frame_len {
            return Err(format!(
                "header ({} bytes) + checksum ({checksum_len} bytes) exceeds minimum frame length ({min_frame_len} bytes)",
                self.header.len()
            ));
        }

        if let Some(m) = self.seq_modulus
            && m < 2
        {
            return Err(format!(
                "sequence modulus {m} is invalid; specify at least 2 or None"
            ));
        }

        let max_payload_end = max_frame_len.saturating_sub(checksum_len);
        for (idx, field) in self.fields.iter().enumerate() {
            if field.name.trim().is_empty() {
                return Err(format!("field #{idx} name cannot be empty"));
            }
            if !field.scale.is_finite() || field.scale == 0.0 {
                return Err(format!(
                    "field '{}' scale {} must be finite and non-zero",
                    field.name, field.scale
                ));
            }
            if !field.bias.is_finite() {
                return Err(format!(
                    "field '{}' bias {} must be finite",
                    field.name, field.bias
                ));
            }
            let Some(field_end) = field.offset.checked_add(field.data_type.byte_len()) else {
                return Err(format!(
                    "field '{}' offset {} overflows usize",
                    field.name, field.offset
                ));
            };
            if field_end > max_payload_end {
                return Err(format!(
                    "field '{}' range {}..{} overlaps checksum or exceeds maximum non-checksum frame end {max_payload_end} (max frame length {max_frame_len}, checksum {checksum_len} bytes)",
                    field.name, field.offset, field_end
                ));
            }
            if let Some((cond_offset, _)) = field.when_byte_eq
                && cond_offset >= max_payload_end
            {
                return Err(format!(
                    "field '{}' condition byte offset {cond_offset} overlaps checksum or exceeds maximum non-checksum frame end {max_payload_end} (max frame length {max_frame_len}, checksum {checksum_len} bytes)",
                    field.name
                ));
            }
        }

        Ok(())
    }

    pub fn to_json_pretty(&self) -> Result<String, String> {
        self.validate()?;
        serde_json::to_string_pretty(self)
            .map_err(|err| format!("failed to serialize protocol template to JSON: {err}"))
    }

    pub fn from_json_str(s: &str) -> Result<Self, String> {
        if s.len() > MAX_TEMPLATE_JSON_BYTES {
            return Err(format!(
                "protocol template JSON size {} bytes exceeds maximum allowed limit ({MAX_TEMPLATE_JSON_BYTES} bytes)",
                s.len()
            ));
        }
        let template: Self = serde_json::from_str(s)
            .map_err(|err| format!("failed to parse protocol template JSON: {err}"))?;
        template.validate()?;
        Ok(template)
    }

    /// Built-in protocol template matching the real open-source `sun2006-xin/autoLink` v2.2.0
    /// wire format and `Grainsilo-SmartProbe` SHT31 `0x03 READ_SAMPLE` payload specification.
    #[must_use]
    pub fn autolink_v22_grainsilo_probe() -> Self {
        Self {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "AutoLink v2.2.0 粮仓探杆 (SHT31)".to_string(),
            description: "适配 sun2006-xin/autoLink v2.2.0 RS-485 帧格式与 GrainSilo-SmartProbe SHT31 粮情温湿度探杆（CRC16-Modbus 低字节在前）。".to_string(),
            header: vec![0x01],
            length_mode: FrameLengthMode::LengthField {
                offset: 4,
                width: LengthFieldWidth::U8,
                endian: ByteEndian::Big,
                extra_bytes: 7,
                max_payload: 247,
            },
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: Some(256),
            fields: vec![
                TemplateField {
                    name: "节点地址".to_string(),
                    offset: 1,
                    data_type: FieldDataType::U8,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::NodeId,
                    when_byte_eq: None,
                    value_labels: vec![
                        (0x00, "广播".to_string()),
                        (0xF0, "系统".to_string()),
                        (0xF8, "未分配".to_string()),
                    ],
                },
                TemplateField {
                    name: "帧序号".to_string(),
                    offset: 2,
                    data_type: FieldDataType::U8,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::Sequence,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "功能码".to_string(),
                    offset: 3,
                    data_type: FieldDataType::U8,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::MsgType,
                    when_byte_eq: None,
                    value_labels: vec![
                        (0x03, "READ_SAMPLE".to_string()),
                        (0x04, "READ_INFO".to_string()),
                        (0x05, "DISCOVER".to_string()),
                        (0x06, "WRITE_CFG".to_string()),
                        (0x07, "RECONCILE".to_string()),
                        (0x08, "DIAG_LOOP".to_string()),
                        (0x10, "REG_REQ".to_string()),
                        (0x11, "ASSIGN_ADDR".to_string()),
                        (0x12, "REG_CONFIRM".to_string()),
                        (0x13, "READ_ADDR".to_string()),
                        (0x17, "SLEEP".to_string()),
                        (0x1A, "EVENT_PULL".to_string()),
                        (0x1C, "NET_MGMT".to_string()),
                        (0x1D, "READDRESS".to_string()),
                        (0x1E, "RECOVER".to_string()),
                        (0x83, "ERR_READ_SAMPLE".to_string()),
                        (0x84, "ERR_READ_INFO".to_string()),
                    ],
                },
                TemplateField {
                    name: "传感器类型".to_string(),
                    offset: 5,
                    data_type: FieldDataType::U8,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::Field,
                    when_byte_eq: Some((3, 0x03)),
                    value_labels: vec![(0, "Generic".to_string()), (1, "SHT31".to_string())],
                },
                TemplateField {
                    name: "粮温 (SHT31)".to_string(),
                    offset: 11,
                    data_type: FieldDataType::I16,
                    endian: ByteEndian::Big,
                    scale: 0.01,
                    bias: 0.0,
                    unit: "°C".to_string(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: Some((3, 0x03)),
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "粮湿 (SHT31)".to_string(),
                    offset: 15,
                    data_type: FieldDataType::I16,
                    endian: ByteEndian::Big,
                    scale: 0.01,
                    bias: 0.0,
                    unit: "%RH".to_string(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: Some((3, 0x03)),
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "状态标志".to_string(),
                    offset: 17,
                    data_type: FieldDataType::U8,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::Field,
                    when_byte_eq: Some((3, 0x03)),
                    value_labels: vec![
                        (0, "正常".to_string()),
                        (1, "SENSOR_ERR".to_string()),
                        (2, "LOW_BAT".to_string()),
                        (3, "SENSOR_ERR|LOW_BAT".to_string()),
                        (4, "CFG_ERR".to_string()),
                    ],
                },
            ],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayRecord {
    pub offset_ns: u64,
    pub data: Vec<u8>,
}

fn crc16_modbus(data: &[u8]) -> u16 {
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

fn build_autolink_frame(addr: u8, seq: u8, func: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 7);
    frame.push(0x01); // GS_WIRE_VER = 0x01
    frame.push(addr);
    frame.push(seq);
    frame.push(func);
    frame.push(payload.len() as u8);
    frame.extend_from_slice(payload);
    let crc = crc16_modbus(&frame);
    frame.extend_from_slice(&crc.to_le_bytes());
    frame
}

fn build_sht31_sample_payload(temp_centi_c: i16, rh_centi_pct: i16, status: u8) -> [u8; 13] {
    let temp_be = temp_centi_c.to_be_bytes();
    let rh_be = rh_centi_pct.to_be_bytes();
    [
        0x01, // sensor_type = SHT31
        0x02, // ch_count = 2
        0x00, 0x01, // schema_rev = 1 (BE)
        0x01, 0x02, temp_be[0], temp_be[1], // ch1: temp i16 BE * 0.01 °C
        0x02, 0x02, rh_be[0], rh_be[1], // ch2: rh i16 BE * 0.01 %RH
        status,   // status flags
    ]
}

/// Generates a realistic ~40-frame AutoLink v2.2.0 GrainSilo SHT31 diagnostic recording (150ms slot
/// cadence) showcasing:
/// - Frames `#1..=#12`: nominal probe `#0x01` SHT31 readings (~24.5°C, 58–60%RH).
/// - Missing frame `#13` (`#12 -> #14`): triggers sequence-gap break marker.
/// - Frames `#14..=#22`: nominal recovery.
/// - Frame `#23`: valid CRC, humidity jumps to `99.00%RH` (`9900`) with `SENSOR_ERR (0x01)`.
/// - Frame `#24`: intentionally flipped byte causing CRC-16 failure (recorded in frame history
///   without polluting the waveform).
/// - Frames `#25..=#38`: nominal recovery, followed by a `0x04 READ_INFO` frame (`#39`).
#[must_use]
pub fn build_grainsilo_demo_records() -> Vec<ReplayRecord> {
    const INTERVAL_NS: u64 = 150_000_000;
    const PROBE_ADDR: u8 = 0x01;
    const FUNC_READ_SAMPLE: u8 = 0x03;
    const FUNC_READ_INFO: u8 = 0x04;

    let mut records = Vec::with_capacity(38);

    // Deterministic gentle micro-fluctuation tables for realistic grain-silo probe readings
    let temp_offsets: [i16; 12] = [0, 3, 6, 8, 9, 7, 4, 0, -4, -7, -6, -3];
    let rh_offsets: [i16; 12] = [0, 18, 35, 52, 70, 88, 95, 82, 64, 45, 28, 12];

    for seq in 1u8..=38u8 {
        if seq == 13 {
            // Intentionally drop seq #13 so #12 -> #14 triggers a 1-frame loss gap
            continue;
        }
        let offset_ns = u64::from(seq - 1) * INTERVAL_NS;
        let idx = usize::from(seq - 1) % temp_offsets.len();
        let base_temp = 2450i16 + temp_offsets[idx];
        let base_rh = 5840i16 + rh_offsets[idx];

        let mut frame = if seq == 23 {
            // Fault Case 1: valid CRC, sensor genuinely reports 99.00 %RH + SENSOR_ERR (0x01)
            let payload = build_sht31_sample_payload(2460, 9900, 0x01);
            build_autolink_frame(PROBE_ADDR, seq, FUNC_READ_SAMPLE, &payload)
        } else {
            let payload = build_sht31_sample_payload(base_temp, base_rh, 0x00);
            build_autolink_frame(PROBE_ADDR, seq, FUNC_READ_SAMPLE, &payload)
        };

        if seq == 24 {
            // Fault Case 2: RS-485 bus bit corruption (flip 1 payload byte after CRC calculation)
            frame[15] ^= 0xFF;
        }

        records.push(ReplayRecord {
            offset_ns,
            data: frame,
        });
    }

    // Trailing 0x04 READ_INFO frame demonstrating multi-message-type inspection
    let info_payload = b"GS-SHT31-v2.2.0";
    let info_frame = build_autolink_frame(PROBE_ADDR, 39, FUNC_READ_INFO, info_payload);
    records.push(ReplayRecord {
        offset_ns: 38 * INTERVAL_NS,
        data: info_frame,
    });

    records
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_crc16_modbus(data: &[u8]) -> u16 {
        let mut crc: u16 = 0xFFFF;
        for &b in data {
            crc ^= u16::from(b);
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

    #[test]
    fn test_autolink_v22_grainsilo_template_spec_and_json_roundtrip() {
        let tpl = ProtocolTemplate::autolink_v22_grainsilo_probe();
        assert_eq!(tpl.validate(), Ok(()));
        assert_eq!(tpl.version, PROTOCOL_TEMPLATE_SCHEMA_VERSION);
        assert_eq!(tpl.header, vec![0x01]);
        assert_eq!(
            tpl.length_mode,
            FrameLengthMode::LengthField {
                offset: 4,
                width: LengthFieldWidth::U8,
                endian: ByteEndian::Big,
                extra_bytes: 7,
                max_payload: 247,
            }
        );
        assert_eq!(tpl.checksum, ChecksumKind::Crc16ModbusLe);
        assert_eq!(tpl.seq_modulus, Some(256));
        assert_eq!(tpl.fields.len(), 7);

        let temp = tpl
            .fields
            .iter()
            .find(|f| f.name.contains("粮温"))
            .expect("temperature field");
        assert_eq!(temp.offset, 11);
        assert_eq!(temp.data_type, FieldDataType::I16);
        assert_eq!(temp.endian, ByteEndian::Big);
        assert!((temp.scale - 0.01).abs() < 1e-12);
        assert_eq!(temp.unit, "°C");
        assert_eq!(temp.role, FieldRole::PlotChannel);
        assert_eq!(temp.when_byte_eq, Some((3, 0x03)));

        let rh = tpl
            .fields
            .iter()
            .find(|f| f.name.contains("粮湿"))
            .expect("humidity field");
        assert_eq!(rh.offset, 15);
        assert_eq!(rh.data_type, FieldDataType::I16);
        assert_eq!(rh.endian, ByteEndian::Big);
        assert!((rh.scale - 0.01).abs() < 1e-12);
        assert_eq!(rh.unit, "%RH");
        assert_eq!(rh.role, FieldRole::PlotChannel);
        assert_eq!(rh.when_byte_eq, Some((3, 0x03)));

        let status = tpl
            .fields
            .iter()
            .find(|f| f.name.contains("状态"))
            .expect("status field");
        assert_eq!(status.offset, 17);
        assert_eq!(status.data_type, FieldDataType::U8);
        assert_eq!(status.when_byte_eq, Some((3, 0x03)));

        let json = tpl.to_json_pretty().expect("serialize template");
        let parsed = ProtocolTemplate::from_json_str(&json).expect("deserialize template");
        assert_eq!(parsed, tpl);
    }

    #[test]
    fn test_template_validation_and_json_size_guard() {
        let valid = ProtocolTemplate::autolink_v22_grainsilo_probe();
        assert_eq!(valid.validate(), Ok(()));

        let mut empty_name = valid.clone();
        empty_name.name = "   ".to_string();
        assert!(empty_name.validate().is_err());

        let mut empty_header = valid.clone();
        empty_header.header.clear();
        assert!(empty_header.validate().is_err());

        let mut huge_header = valid.clone();
        huge_header.header = vec![0xAA; 9];
        assert!(huge_header.validate().is_err());

        let mut oversized_frame = valid.clone();
        oversized_frame.length_mode = FrameLengthMode::Fixed { total_bytes: 4097 };
        assert!(oversized_frame.validate().is_err());

        let mut checksum_ge_min = valid.clone();
        checksum_ge_min.length_mode = FrameLengthMode::Fixed { total_bytes: 2 };
        checksum_ge_min.checksum = ChecksumKind::Crc16ModbusLe;
        assert!(checksum_ge_min.validate().is_err());

        let mut zero_scale = valid.clone();
        zero_scale.fields[0].scale = 0.0;
        assert!(zero_scale.validate().is_err());

        let mut nan_bias = valid.clone();
        nan_bias.fields[0].bias = f64::NAN;
        assert!(nan_bias.validate().is_err());

        let mut out_of_bounds_field = valid.clone();
        out_of_bounds_field.fields[0].offset = 254;
        assert!(out_of_bounds_field.validate().is_err());

        // Variable-length frame: max_frame_len = 254, checksum = 2 bytes -> max_payload_end = 252
        let mut field_at_payload_limit = valid.clone();
        field_at_payload_limit.fields[0].offset = 251;
        field_at_payload_limit.fields[0].data_type = FieldDataType::U8;
        assert_eq!(field_at_payload_limit.validate(), Ok(()));

        let mut field_in_checksum = valid.clone();
        field_in_checksum.fields[0].offset = 252;
        field_in_checksum.fields[0].data_type = FieldDataType::U8;
        assert!(field_in_checksum.validate().is_err());

        let mut field_straddling_checksum = valid.clone();
        field_straddling_checksum.fields[0].offset = 251;
        field_straddling_checksum.fields[0].data_type = FieldDataType::U16;
        assert!(field_straddling_checksum.validate().is_err());

        let mut cond_at_payload_limit = valid.clone();
        cond_at_payload_limit.fields[0].when_byte_eq = Some((251, 0x03));
        assert_eq!(cond_at_payload_limit.validate(), Ok(()));

        let mut cond_in_checksum = valid.clone();
        cond_in_checksum.fields[0].when_byte_eq = Some((252, 0x03));
        assert!(cond_in_checksum.validate().is_err());

        // Fixed-length frame: total_bytes = 10, checksum = 2 bytes -> max_payload_end = 8
        let mut fixed_tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "Fixed Checksum Guard".to_string(),
            description: String::new(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::Fixed { total_bytes: 10 },
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: None,
            fields: vec![TemplateField {
                name: "tail_u8".to_string(),
                offset: 7,
                data_type: FieldDataType::U8,
                endian: ByteEndian::Big,
                scale: 1.0,
                bias: 0.0,
                unit: String::new(),
                role: FieldRole::Field,
                when_byte_eq: Some((7, 0x01)),
                value_labels: Vec::new(),
            }],
        };
        assert_eq!(fixed_tpl.validate(), Ok(()));

        fixed_tpl.fields[0].data_type = FieldDataType::U16; // 7..9 overlaps checksum 8..10
        assert!(fixed_tpl.validate().is_err());

        fixed_tpl.fields[0].data_type = FieldDataType::U8;
        fixed_tpl.fields[0].when_byte_eq = Some((8, 0x01)); // offset 8 is inside checksum
        assert!(fixed_tpl.validate().is_err());

        let oversized_json = " ".repeat(MAX_TEMPLATE_JSON_BYTES + 1);
        assert!(ProtocolTemplate::from_json_str(&oversized_json).is_err());
    }

    #[test]
    fn test_grainsilo_demo_records_wire_format_and_fault_scenarios() {
        assert_eq!(test_crc16_modbus(b"123456789"), 0x4B37);

        let records = build_grainsilo_demo_records();
        assert!(
            records.len() >= 35 && records.len() <= 45,
            "got {} records",
            records.len()
        );

        // Strictly increasing timestamps
        assert!(records.windows(2).all(|w| w[0].offset_ns < w[1].offset_ns));

        // Verify seq #13 is missing (jump #12 -> #14)
        let seqs: Vec<u8> = records.iter().map(|r| r.data[2]).collect();
        assert!(seqs.contains(&12));
        assert!(!seqs.contains(&13), "seq 13 must be intentionally dropped");
        assert!(seqs.contains(&14));

        // Frame #23: valid CRC, humidity = 9900 (99.00%RH), status = 0x01 (SENSOR_ERR)
        let f23 = records
            .iter()
            .find(|r| r.data[2] == 23)
            .expect("frame #23 must exist");
        assert_eq!(f23.data[0], 0x01);
        assert_eq!(f23.data[1], 0x01);
        assert_eq!(f23.data[3], 0x03);
        assert_eq!(f23.data[4], 13);
        assert_eq!(f23.data.len(), 20);
        let crc23 = test_crc16_modbus(&f23.data[..18]);
        assert_eq!(u16::from_le_bytes([f23.data[18], f23.data[19]]), crc23);
        let rh23 = i16::from_be_bytes([f23.data[15], f23.data[16]]);
        assert_eq!(rh23, 9900);
        assert_eq!(f23.data[17], 0x01);

        // Frame #24: intentionally bad CRC
        let f24 = records
            .iter()
            .find(|r| r.data[2] == 24)
            .expect("frame #24 must exist");
        assert_eq!(f24.data.len(), 20);
        let crc24_calc = test_crc16_modbus(&f24.data[..18]);
        let crc24_wire = u16::from_le_bytes([f24.data[18], f24.data[19]]);
        assert_ne!(crc24_calc, crc24_wire, "frame #24 must have invalid CRC");

        // All other frames must have valid CRC and proper AutoLink length
        for rec in &records {
            assert_eq!(rec.data[0], 0x01);
            let payload_len = usize::from(rec.data[4]);
            assert_eq!(rec.data.len(), payload_len + 7);
            if rec.data[2] != 24 {
                let n = rec.data.len();
                let calc = test_crc16_modbus(&rec.data[..n - 2]);
                let wire = u16::from_le_bytes([rec.data[n - 2], rec.data[n - 1]]);
                assert_eq!(calc, wire, "invalid CRC on seq {}", rec.data[2]);
            }
        }

        // Must contain a 0x04 READ_INFO frame
        assert!(
            records.iter().any(|r| r.data[3] == 0x04),
            "demo recording must include a 0x04 READ_INFO frame"
        );
    }
}
