use serde::{Deserialize, Serialize};

use crate::types::DataSource;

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
            FrameLengthMode::LengthField {
                offset,
                width,
                extra_bytes,
                ..
            } => {
                let checksum_len = self.checksum.byte_len();
                let header_min = self.header.len().saturating_add(checksum_len);
                let len_field_min = offset
                    .saturating_add(width.byte_len())
                    .saturating_add(checksum_len);
                let structural_min = if header_min > len_field_min {
                    header_min
                } else {
                    len_field_min
                };
                if extra_bytes > structural_min {
                    extra_bytes
                } else {
                    structural_min
                }
            }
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
                let Some(len_field_min) = len_end.checked_add(checksum_len) else {
                    return Err("length field end + checksum length overflows usize".to_string());
                };
                let Some(header_min) = self.header.len().checked_add(checksum_len) else {
                    return Err("header length + checksum length overflows usize".to_string());
                };
                let min_valid_frame = extra_bytes.max(len_field_min).max(header_min);
                if max_total == 0
                    || max_total > MAX_TEMPLATE_FRAME_BYTES
                    || min_valid_frame > MAX_TEMPLATE_FRAME_BYTES
                {
                    return Err(format!(
                        "variable frame length bounds ({min_valid_frame}..={max_total}) exceed allowed range (1..={MAX_TEMPLATE_FRAME_BYTES} bytes)"
                    ));
                }
                if max_total < min_valid_frame {
                    return Err(format!(
                        "maximum frame length ({max_total} = extra_bytes {extra_bytes} + max_payload {max_payload}) is smaller than minimum structural frame length ({min_valid_frame} bytes)"
                    ));
                }
                (min_valid_frame, max_total)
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

    /// Clean, domain-agnostic example binary telemetry template:
    /// `[AA 55][ADDR:1][SEQ:1][LEN:1][TS_MS:4 BE][CH1:2 BE ×0.01][CH2:2 BE ×0.01][CRC16-Modbus:2 LE]`.
    #[must_use]
    pub fn generic_binary_example() -> Self {
        Self {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "通用二进制帧 (示例)".to_string(),
            description: "通用工业二进制遥测帧示例：[AA 55][ADDR:1][SEQ:1][LEN:1][TS_MS:4 BE][CH1:2 BE ×0.01][CH2:2 BE ×0.01][CRC16-Modbus:2 LE]".to_string(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::LengthField {
                offset: 4,
                width: LengthFieldWidth::U8,
                endian: ByteEndian::Big,
                extra_bytes: 7,
                max_payload: 240,
            },
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: Some(256),
            fields: vec![
                TemplateField {
                    name: "节点地址".to_string(),
                    offset: 2,
                    data_type: FieldDataType::U8,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::NodeId,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "帧序号".to_string(),
                    offset: 3,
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
                    name: "设备时间".to_string(),
                    offset: 5,
                    data_type: FieldDataType::U32,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: "ms".to_string(),
                    role: FieldRole::DeviceTimestampMs,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "通道 1".to_string(),
                    offset: 9,
                    data_type: FieldDataType::I16,
                    endian: ByteEndian::Big,
                    scale: 0.01,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "通道 2".to_string(),
                    offset: 11,
                    data_type: FieldDataType::I16,
                    endian: ByteEndian::Big,
                    scale: 0.01,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
            ],
        }
    }
}

impl Default for ProtocolTemplate {
    fn default() -> Self {
        Self::generic_binary_example()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayRecord {
    pub offset_ns: u64,
    pub data: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<DataSource>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generic_binary_example_template_spec_default_and_json_roundtrip() {
        let tpl = ProtocolTemplate::generic_binary_example();
        assert_eq!(ProtocolTemplate::default(), tpl);
        assert_eq!(tpl.validate(), Ok(()));
        assert_eq!(tpl.version, PROTOCOL_TEMPLATE_SCHEMA_VERSION);
        assert_eq!(tpl.name, "通用二进制帧 (示例)");
        assert_eq!(
            tpl.description,
            "通用工业二进制遥测帧示例：[AA 55][ADDR:1][SEQ:1][LEN:1][TS_MS:4 BE][CH1:2 BE ×0.01][CH2:2 BE ×0.01][CRC16-Modbus:2 LE]"
        );
        assert_eq!(tpl.header, vec![0xAA, 0x55]);
        assert_eq!(
            tpl.length_mode,
            FrameLengthMode::LengthField {
                offset: 4,
                width: LengthFieldWidth::U8,
                endian: ByteEndian::Big,
                extra_bytes: 7,
                max_payload: 240,
            }
        );
        assert_eq!(tpl.checksum, ChecksumKind::Crc16ModbusLe);
        assert_eq!(tpl.seq_modulus, Some(256));
        assert_eq!(tpl.fields.len(), 5);

        let node = &tpl.fields[0];
        assert_eq!(node.name, "节点地址");
        assert_eq!(node.offset, 2);
        assert_eq!(node.data_type, FieldDataType::U8);
        assert_eq!(node.endian, ByteEndian::Big);
        assert_eq!(node.role, FieldRole::NodeId);
        assert!((node.scale - 1.0).abs() < 1e-12);

        let seq = &tpl.fields[1];
        assert_eq!(seq.name, "帧序号");
        assert_eq!(seq.offset, 3);
        assert_eq!(seq.data_type, FieldDataType::U8);
        assert_eq!(seq.endian, ByteEndian::Big);
        assert_eq!(seq.role, FieldRole::Sequence);
        assert!((seq.scale - 1.0).abs() < 1e-12);

        let ts = &tpl.fields[2];
        assert_eq!(ts.name, "设备时间");
        assert_eq!(ts.offset, 5);
        assert_eq!(ts.data_type, FieldDataType::U32);
        assert_eq!(ts.endian, ByteEndian::Big);
        assert_eq!(ts.role, FieldRole::DeviceTimestampMs);
        assert!((ts.scale - 1.0).abs() < 1e-12);
        assert_eq!(ts.unit, "ms");

        let ch1 = &tpl.fields[3];
        assert_eq!(ch1.name, "通道 1");
        assert_eq!(ch1.offset, 9);
        assert_eq!(ch1.data_type, FieldDataType::I16);
        assert_eq!(ch1.endian, ByteEndian::Big);
        assert_eq!(ch1.role, FieldRole::PlotChannel);
        assert!((ch1.scale - 0.01).abs() < 1e-12);
        assert_eq!(ch1.unit, "");

        let ch2 = &tpl.fields[4];
        assert_eq!(ch2.name, "通道 2");
        assert_eq!(ch2.offset, 11);
        assert_eq!(ch2.data_type, FieldDataType::I16);
        assert_eq!(ch2.endian, ByteEndian::Big);
        assert_eq!(ch2.role, FieldRole::PlotChannel);
        assert!((ch2.scale - 0.01).abs() < 1e-12);
        assert_eq!(ch2.unit, "");

        let json = tpl.to_json_pretty().expect("serialize template");
        let parsed = ProtocolTemplate::from_json_str(&json).expect("deserialize template");
        assert_eq!(parsed, tpl);
    }

    #[test]
    fn test_external_autolink_example_json_loads_and_validates() {
        let json = include_str!("../../../examples/autolink-v2.2-grainsilo.template.json");
        let tpl = ProtocolTemplate::from_json_str(json)
            .expect("external AutoLink v2.2.0 example JSON must parse and validate");
        assert_eq!(tpl.version, PROTOCOL_TEMPLATE_SCHEMA_VERSION);
        assert_eq!(tpl.header, vec![0x01]);
        assert_eq!(tpl.checksum, ChecksumKind::Crc16ModbusLe);
        assert_eq!(tpl.seq_modulus, Some(256));
        assert_eq!(tpl.fields.len(), 7);
    }

    #[test]
    fn test_template_validation_and_json_size_guard() {
        let valid = ProtocolTemplate::generic_binary_example();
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
        out_of_bounds_field.fields[0].offset = 247;
        assert!(out_of_bounds_field.validate().is_err());

        // Variable-length frame: max_frame_len = 247, checksum = 2 bytes -> max_payload_end = 245
        let mut field_at_payload_limit = valid.clone();
        field_at_payload_limit.fields[0].offset = 244;
        field_at_payload_limit.fields[0].data_type = FieldDataType::U8;
        assert_eq!(field_at_payload_limit.validate(), Ok(()));

        let mut field_in_checksum = valid.clone();
        field_in_checksum.fields[0].offset = 245;
        field_in_checksum.fields[0].data_type = FieldDataType::U8;
        assert!(field_in_checksum.validate().is_err());

        let mut field_straddling_checksum = valid.clone();
        field_straddling_checksum.fields[0].offset = 244;
        field_straddling_checksum.fields[0].data_type = FieldDataType::U16;
        assert!(field_straddling_checksum.validate().is_err());

        let mut cond_at_payload_limit = valid.clone();
        cond_at_payload_limit.fields[0].when_byte_eq = Some((244, 0x03));
        assert_eq!(cond_at_payload_limit.validate(), Ok(()));

        let mut cond_in_checksum = valid.clone();
        cond_in_checksum.fields[0].when_byte_eq = Some((245, 0x03));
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

        // Flexible LengthField: extra_bytes = 0 (LEN = total frame length) and extra_bytes = 3 (LEN = payload + CRC)
        let total_len_tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "TotalLen Extra0".to_string(),
            description: String::new(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::LengthField {
                offset: 2,
                width: LengthFieldWidth::U8,
                endian: ByteEndian::Big,
                extra_bytes: 0,
                max_payload: 64,
            },
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: None,
            fields: vec![],
        };
        assert_eq!(total_len_tpl.validate(), Ok(()));
        assert_eq!(total_len_tpl.min_frame_len(), 5);
        assert_eq!(total_len_tpl.max_frame_len(), 64);

        let payload_plus_crc_tpl = ProtocolTemplate {
            length_mode: FrameLengthMode::LengthField {
                offset: 2,
                width: LengthFieldWidth::U8,
                endian: ByteEndian::Big,
                extra_bytes: 3,
                max_payload: 64,
            },
            ..total_len_tpl.clone()
        };
        assert_eq!(payload_plus_crc_tpl.validate(), Ok(()));
        assert_eq!(payload_plus_crc_tpl.min_frame_len(), 5);
        assert_eq!(payload_plus_crc_tpl.max_frame_len(), 67);

        // Must still reject when max_total < structural minimum (e.g., extra_bytes=0, max_payload=4 < 5)
        let impossible_len_tpl = ProtocolTemplate {
            length_mode: FrameLengthMode::LengthField {
                offset: 2,
                width: LengthFieldWidth::U8,
                endian: ByteEndian::Big,
                extra_bytes: 0,
                max_payload: 4,
            },
            ..total_len_tpl
        };
        assert!(impossible_len_tpl.validate().is_err());
    }
}
