use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::hex::validate_and_parse_hex;

pub const MACRO_LIBRARY_SCHEMA_VERSION: u32 = 1;
pub const MAX_MACRO_GROUPS: usize = 64;
pub const MAX_MACRO_COMMANDS_TOTAL: usize = 1_000;
pub const MAX_MACRO_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_MACRO_IMPORT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum MacroSendMode {
    #[default]
    Ascii,
    Hex,
}

impl MacroSendMode {
    #[must_use]
    pub const fn as_yaml_str(self) -> &'static str {
        match self {
            Self::Ascii => "Ascii",
            Self::Hex => "Hex",
        }
    }

    fn from_yaml_str(raw: &str, line_no: usize) -> Result<Self, String> {
        if raw.eq_ignore_ascii_case("ascii") {
            Ok(Self::Ascii)
        } else if raw.eq_ignore_ascii_case("hex") {
            Ok(Self::Hex)
        } else {
            Err(format!(
                "line {line_no}: invalid macro mode '{raw}'; expected 'Ascii' or 'Hex'"
            ))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum MacroLineEnding {
    None,
    #[default]
    CrLf,
    Lf,
    Cr,
}

impl MacroLineEnding {
    #[must_use]
    pub const fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::None => b"",
            Self::CrLf => b"\r\n",
            Self::Lf => b"\n",
            Self::Cr => b"\r",
        }
    }

    #[must_use]
    pub const fn as_yaml_str(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::CrLf => "CrLf",
            Self::Lf => "Lf",
            Self::Cr => "Cr",
        }
    }

    fn from_yaml_str(raw: &str, line_no: usize) -> Result<Self, String> {
        if raw.eq_ignore_ascii_case("none") {
            Ok(Self::None)
        } else if raw.eq_ignore_ascii_case("crlf") {
            Ok(Self::CrLf)
        } else if raw.eq_ignore_ascii_case("lf") {
            Ok(Self::Lf)
        } else if raw.eq_ignore_ascii_case("cr") {
            Ok(Self::Cr)
        } else {
            Err(format!(
                "line {line_no}: invalid line_ending '{raw}'; expected 'None', 'CrLf', 'Lf', or 'Cr'"
            ))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacroCommand {
    pub id: String,
    pub name: String,
    pub payload: String,
    #[serde(default)]
    pub mode: MacroSendMode,
    #[serde(default)]
    pub line_ending: MacroLineEnding,
    #[serde(default)]
    pub shortcut: Option<String>,
    #[serde(default)]
    pub note: String,
}

impl MacroCommand {
    pub fn build_payload(&self) -> Result<Vec<u8>, String> {
        let suffix = self.line_ending.as_bytes();
        let mut bytes = match self.mode {
            MacroSendMode::Ascii => {
                let total_len = self.payload.len().saturating_add(suffix.len());
                if total_len > MAX_MACRO_PAYLOAD_BYTES {
                    return Err(format!(
                        "macro '{}' payload size ({total_len} bytes) exceeds maximum limit of {MAX_MACRO_PAYLOAD_BYTES} bytes",
                        self.name
                    ));
                }
                let mut out = Vec::with_capacity(total_len);
                out.extend_from_slice(self.payload.as_bytes());
                out
            }
            MacroSendMode::Hex => {
                let parsed = validate_and_parse_hex(&self.payload).map_err(|err| {
                    format!("macro '{}' has invalid hex payload: {err}", self.name)
                })?;
                let total_len = parsed.len().saturating_add(suffix.len());
                if total_len > MAX_MACRO_PAYLOAD_BYTES {
                    return Err(format!(
                        "macro '{}' payload size ({total_len} bytes) exceeds maximum limit of {MAX_MACRO_PAYLOAD_BYTES} bytes",
                        self.name
                    ));
                }
                let mut out = Vec::with_capacity(total_len);
                out.extend_from_slice(&parsed);
                out
            }
        };
        bytes.extend_from_slice(suffix);
        Ok(bytes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacroGroup {
    pub name: String,
    #[serde(default)]
    pub commands: Vec<MacroCommand>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacroLibrary {
    pub version: u32,
    #[serde(default)]
    pub groups: Vec<MacroGroup>,
}

impl Default for MacroLibrary {
    fn default() -> Self {
        Self::default_starter()
    }
}

#[must_use]
pub fn is_valid_macro_shortcut(shortcut: &str) -> bool {
    matches!(
        shortcut,
        "Alt+1" | "Alt+2" | "Alt+3" | "Alt+4" | "Alt+5" | "Alt+6" | "Alt+7" | "Alt+8" | "Alt+9"
    )
}

impl MacroLibrary {
    #[must_use]
    pub fn default_starter() -> Self {
        Self {
            version: MACRO_LIBRARY_SCHEMA_VERSION,
            groups: vec![MacroGroup {
                name: "常用调试".to_string(),
                commands: vec![
                    MacroCommand {
                        id: "starter-at-ping".to_string(),
                        name: "AT 测试".to_string(),
                        payload: "AT".to_string(),
                        mode: MacroSendMode::Ascii,
                        line_ending: MacroLineEnding::CrLf,
                        shortcut: Some("Alt+1".to_string()),
                        note: "基础通信链路握手测试".to_string(),
                    },
                    MacroCommand {
                        id: "starter-at-gmr".to_string(),
                        name: "查询版本".to_string(),
                        payload: "AT+GMR".to_string(),
                        mode: MacroSendMode::Ascii,
                        line_ending: MacroLineEnding::CrLf,
                        shortcut: Some("Alt+2".to_string()),
                        note: "查询模组固件版本信息".to_string(),
                    },
                    MacroCommand {
                        id: "starter-firewater-demo".to_string(),
                        name: "FireWater 示例帧".to_string(),
                        payload: "1.25,-2.50,3.75".to_string(),
                        mode: MacroSendMode::Ascii,
                        line_ending: MacroLineEnding::Lf,
                        shortcut: Some("Alt+3".to_string()),
                        note: "三通道 FireWater 波形调试帧".to_string(),
                    },
                    MacroCommand {
                        id: "starter-hex-heartbeat".to_string(),
                        name: "Hex 心跳".to_string(),
                        payload: "AA 55 01 0D 0A".to_string(),
                        mode: MacroSendMode::Hex,
                        line_ending: MacroLineEnding::None,
                        shortcut: Some("Alt+4".to_string()),
                        note: "十六进制心跳测试报文".to_string(),
                    },
                ],
            }],
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.version != MACRO_LIBRARY_SCHEMA_VERSION {
            return Err(format!(
                "unsupported macro library version {}; expected version {MACRO_LIBRARY_SCHEMA_VERSION}",
                self.version
            ));
        }
        if self.groups.len() > MAX_MACRO_GROUPS {
            return Err(format!(
                "macro library contains {} groups, exceeding the maximum limit of {MAX_MACRO_GROUPS}",
                self.groups.len()
            ));
        }

        let mut total_commands: usize = 0;
        let mut seen_shortcuts: HashSet<&str> = HashSet::new();
        let mut seen_ids: HashSet<&str> = HashSet::new();

        for (group_idx, group) in self.groups.iter().enumerate() {
            if group.name.trim().is_empty() {
                return Err(format!(
                    "macro group at index {group_idx} has an empty name"
                ));
            }

            for (cmd_idx, cmd) in group.commands.iter().enumerate() {
                total_commands = total_commands.saturating_add(1);
                if total_commands > MAX_MACRO_COMMANDS_TOTAL {
                    return Err(format!(
                        "macro library exceeds the maximum limit of {MAX_MACRO_COMMANDS_TOTAL} total commands"
                    ));
                }

                if cmd.id.trim().is_empty() {
                    return Err(format!(
                        "macro command at group '{}' index {cmd_idx} has an empty id",
                        group.name
                    ));
                }
                if !seen_ids.insert(cmd.id.as_str()) {
                    return Err(format!("duplicate macro command id '{}'", cmd.id));
                }

                if cmd.name.trim().is_empty() {
                    return Err(format!(
                        "macro command '{}' in group '{}' has an empty name",
                        cmd.id, group.name
                    ));
                }

                cmd.build_payload()?;

                if let Some(shortcut) = cmd.shortcut.as_deref() {
                    if !is_valid_macro_shortcut(shortcut) {
                        return Err(format!(
                            "macro command '{}' has invalid shortcut '{shortcut}'; expected Alt+1..Alt+9",
                            cmd.name
                        ));
                    }
                    if !seen_shortcuts.insert(shortcut) {
                        return Err(format!(
                            "duplicate macro shortcut '{shortcut}' assigned to command '{}'",
                            cmd.name
                        ));
                    }
                }
            }
        }

        Ok(())
    }

    pub fn to_json_pretty(&self) -> Result<String, String> {
        self.validate()?;
        serde_json::to_string_pretty(self)
            .map_err(|err| format!("failed to serialize macro library to JSON: {err}"))
    }

    pub fn from_json_str(input: &str) -> Result<Self, String> {
        if input.len() > MAX_MACRO_IMPORT_BYTES {
            return Err(format!(
                "macro library JSON size ({} bytes) exceeds maximum allowed import size of {MAX_MACRO_IMPORT_BYTES} bytes",
                input.len()
            ));
        }
        let library: Self = serde_json::from_str(input)
            .map_err(|err| format!("failed to parse macro library JSON: {err}"))?;
        library.validate()?;
        Ok(library)
    }

    pub fn to_yaml_string(&self) -> Result<String, String> {
        self.validate()?;
        let mut out = String::with_capacity(256 + self.groups.len() * 128);
        out.push_str("version: ");
        out.push_str(&self.version.to_string());
        out.push('\n');

        if self.groups.is_empty() {
            out.push_str("groups: []\n");
            return Ok(out);
        }

        out.push_str("groups:\n");
        for group in &self.groups {
            out.push_str("  - name: ");
            write_yaml_double_quoted(&mut out, &group.name);
            out.push('\n');

            if group.commands.is_empty() {
                out.push_str("    commands: []\n");
                continue;
            }

            out.push_str("    commands:\n");
            for cmd in &group.commands {
                out.push_str("      - id: ");
                write_yaml_double_quoted(&mut out, &cmd.id);
                out.push('\n');

                out.push_str("        name: ");
                write_yaml_double_quoted(&mut out, &cmd.name);
                out.push('\n');

                out.push_str("        payload: ");
                write_yaml_double_quoted(&mut out, &cmd.payload);
                out.push('\n');

                out.push_str("        mode: ");
                write_yaml_double_quoted(&mut out, cmd.mode.as_yaml_str());
                out.push('\n');

                out.push_str("        line_ending: ");
                write_yaml_double_quoted(&mut out, cmd.line_ending.as_yaml_str());
                out.push('\n');

                out.push_str("        shortcut: ");
                match cmd.shortcut.as_deref() {
                    Some(sc) => write_yaml_double_quoted(&mut out, sc),
                    None => out.push_str("null"),
                }
                out.push('\n');

                out.push_str("        note: ");
                write_yaml_double_quoted(&mut out, &cmd.note);
                out.push('\n');
            }
        }

        Ok(out)
    }

    pub fn from_yaml_str(input: &str) -> Result<Self, String> {
        if input.len() > MAX_MACRO_IMPORT_BYTES {
            return Err(format!(
                "macro library YAML size ({} bytes) exceeds maximum allowed import size of {MAX_MACRO_IMPORT_BYTES} bytes",
                input.len()
            ));
        }
        let library = parse_macro_library_yaml(input)?;
        library.validate()?;
        Ok(library)
    }
}

fn push_hex_u32(out: &mut String, code: u32, digits: usize) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for shift in (0..digits).rev() {
        let nibble = ((code >> (shift * 4)) & 0xF) as usize;
        out.push(HEX[nibble] as char);
    }
}

fn write_yaml_double_quoted(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            c if (c as u32) < 0x20 || c == '\x7F' => {
                out.push_str("\\x");
                push_hex_u32(out, c as u32, 2);
            }
            c if matches!(c, '\u{0080}'..='\u{009F}' | '\u{2028}' | '\u{2029}') => {
                out.push_str("\\u");
                push_hex_u32(out, c as u32, 4);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[derive(Debug)]
enum ParsedScalar {
    Quoted(String),
    Plain(String),
}

impl ParsedScalar {
    fn into_string(self) -> String {
        match self {
            Self::Quoted(s) | Self::Plain(s) => s,
        }
    }

    fn into_optional_string(self) -> Option<String> {
        match self {
            Self::Quoted(s) => Some(s),
            Self::Plain(s) => {
                if s.is_empty() || s == "~" || s.eq_ignore_ascii_case("null") {
                    None
                } else {
                    Some(s)
                }
            }
        }
    }
}

fn verify_yaml_trailing_comment(trailing: &str, line_no: usize) -> Result<(), String> {
    let trimmed = trailing.trim_start_matches([' ', '\t']);
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.starts_with('#')
        && (trailing.starts_with(' ') || trailing.starts_with('\t') || trailing.starts_with('#'))
    {
        return Ok(());
    }
    Err(format!(
        "line {line_no}: unexpected trailing content after quoted YAML scalar: '{trimmed}'"
    ))
}

fn parse_hex_escape(
    chars: &mut std::str::Chars<'_>,
    digits: usize,
    line_no: usize,
) -> Result<char, String> {
    let mut code: u32 = 0;
    for _ in 0..digits {
        let Some(ch) = chars.next() else {
            return Err(format!(
                "line {line_no}: incomplete hex escape sequence in double-quoted string"
            ));
        };
        let Some(nibble) = ch.to_digit(16) else {
            return Err(format!(
                "line {line_no}: invalid hex digit '{ch}' in escape sequence"
            ));
        };
        code = (code << 4) | nibble;
    }
    char::from_u32(code).ok_or_else(|| {
        format!("line {line_no}: escape sequence U+{code:04X} is not a valid Unicode scalar")
    })
}

fn parse_double_quoted_scalar(input: &str, line_no: usize) -> Result<String, String> {
    let Some(rest) = input.strip_prefix('"') else {
        return Err(format!(
            "line {line_no}: expected opening double quote for YAML scalar"
        ));
    };
    let mut chars = rest.chars();
    let mut out = String::new();
    let mut closed = false;

    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                closed = true;
                break;
            }
            '\\' => {
                let Some(esc) = chars.next() else {
                    return Err(format!(
                        "line {line_no}: unterminated escape sequence in double-quoted string"
                    ));
                };
                match esc {
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '/' => out.push('/'),
                    '0' => out.push('\0'),
                    'a' => out.push('\x07'),
                    'b' => out.push('\x08'),
                    't' => out.push('\t'),
                    'n' => out.push('\n'),
                    'v' => out.push('\x0B'),
                    'f' => out.push('\x0C'),
                    'r' => out.push('\r'),
                    'e' => out.push('\x1B'),
                    ' ' => out.push(' '),
                    'x' => out.push(parse_hex_escape(&mut chars, 2, line_no)?),
                    'u' => out.push(parse_hex_escape(&mut chars, 4, line_no)?),
                    'U' => out.push(parse_hex_escape(&mut chars, 8, line_no)?),
                    other => {
                        return Err(format!(
                            "line {line_no}: unsupported escape sequence '\\{other}' in YAML string"
                        ));
                    }
                }
            }
            other => out.push(other),
        }
    }

    if !closed {
        return Err(format!(
            "line {line_no}: unterminated double-quoted YAML string"
        ));
    }

    verify_yaml_trailing_comment(chars.as_str(), line_no)?;
    Ok(out)
}

fn parse_single_quoted_scalar(input: &str, line_no: usize) -> Result<String, String> {
    let Some(rest) = input.strip_prefix('\'') else {
        return Err(format!(
            "line {line_no}: expected opening single quote for YAML scalar"
        ));
    };
    let mut chars = rest.chars().peekable();
    let mut out = String::new();
    let mut closed = false;

    while let Some(ch) = chars.next() {
        if ch == '\'' {
            if chars.peek() == Some(&'\'') {
                chars.next();
                out.push('\'');
            } else {
                closed = true;
                break;
            }
        } else {
            out.push(ch);
        }
    }

    if !closed {
        return Err(format!(
            "line {line_no}: unterminated single-quoted YAML string"
        ));
    }

    let trailing: String = chars.collect();
    verify_yaml_trailing_comment(&trailing, line_no)?;
    Ok(out)
}

fn strip_plain_yaml_comment(raw: &str) -> &str {
    let mut prev_was_space = true;
    for (byte_idx, ch) in raw.char_indices() {
        if ch == '#' && prev_was_space {
            return raw[..byte_idx].trim_end_matches([' ', '\t']);
        }
        prev_was_space = matches!(ch, ' ' | '\t');
    }
    raw.trim_end_matches([' ', '\t'])
}

fn parse_yaml_scalar(raw: &str, line_no: usize) -> Result<ParsedScalar, String> {
    let trimmed = raw.trim_start_matches([' ', '\t']);
    if trimmed.starts_with('"') {
        Ok(ParsedScalar::Quoted(parse_double_quoted_scalar(
            trimmed, line_no,
        )?))
    } else if trimmed.starts_with('\'') {
        Ok(ParsedScalar::Quoted(parse_single_quoted_scalar(
            trimmed, line_no,
        )?))
    } else {
        Ok(ParsedScalar::Plain(
            strip_plain_yaml_comment(trimmed).to_string(),
        ))
    }
}

fn split_yaml_key_value(content: &str, line_no: usize) -> Result<(&str, &str), String> {
    let Some(colon_idx) = content.find(':') else {
        return Err(format!(
            "line {line_no}: expected 'key: value' mapping entry, found '{content}'"
        ));
    };
    let after_colon = &content[colon_idx + 1..];
    if !after_colon.is_empty() && !after_colon.starts_with([' ', '\t']) {
        return Err(format!(
            "line {line_no}: YAML mapping ':' must be followed by whitespace or end of line"
        ));
    }
    let key = content[..colon_idx].trim();
    if key.is_empty() {
        return Err(format!("line {line_no}: empty YAML mapping key"));
    }
    Ok((key, after_colon))
}

fn strip_sequence_dash(rest: &str) -> Option<&str> {
    if rest == "-" {
        Some("")
    } else {
        rest.strip_prefix("- ")
    }
}

struct PendingCommand {
    id: Option<String>,
    name: Option<String>,
    payload: Option<String>,
    mode: Option<MacroSendMode>,
    line_ending: Option<MacroLineEnding>,
    shortcut: Option<Option<String>>,
    note: Option<String>,
    prop_indent: Option<usize>,
    start_line: usize,
}

impl PendingCommand {
    fn new(start_line: usize) -> Self {
        Self {
            id: None,
            name: None,
            payload: None,
            mode: None,
            line_ending: None,
            shortcut: None,
            note: None,
            prop_indent: None,
            start_line,
        }
    }

    fn apply_kv(
        &mut self,
        key: &str,
        raw_value: &str,
        key_col: usize,
        line_no: usize,
    ) -> Result<(), String> {
        check_or_set_prop_indent(&mut self.prop_indent, key_col, "command", line_no)?;
        let scalar = parse_yaml_scalar(raw_value, line_no)?;
        match key {
            "id" => {
                if self.id.is_some() {
                    return Err(format!("line {line_no}: duplicate command key 'id'"));
                }
                self.id = Some(scalar.into_string());
            }
            "name" => {
                if self.name.is_some() {
                    return Err(format!("line {line_no}: duplicate command key 'name'"));
                }
                self.name = Some(scalar.into_string());
            }
            "payload" => {
                if self.payload.is_some() {
                    return Err(format!("line {line_no}: duplicate command key 'payload'"));
                }
                self.payload = Some(scalar.into_string());
            }
            "mode" => {
                if self.mode.is_some() {
                    return Err(format!("line {line_no}: duplicate command key 'mode'"));
                }
                self.mode = Some(MacroSendMode::from_yaml_str(
                    &scalar.into_string(),
                    line_no,
                )?);
            }
            "line_ending" => {
                if self.line_ending.is_some() {
                    return Err(format!(
                        "line {line_no}: duplicate command key 'line_ending'"
                    ));
                }
                self.line_ending = Some(MacroLineEnding::from_yaml_str(
                    &scalar.into_string(),
                    line_no,
                )?);
            }
            "shortcut" => {
                if self.shortcut.is_some() {
                    return Err(format!("line {line_no}: duplicate command key 'shortcut'"));
                }
                self.shortcut = Some(scalar.into_optional_string());
            }
            "note" => {
                if self.note.is_some() {
                    return Err(format!("line {line_no}: duplicate command key 'note'"));
                }
                self.note = Some(scalar.into_string());
            }
            other => {
                return Err(format!("line {line_no}: unknown command key '{other}'"));
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<MacroCommand, String> {
        let id = self.id.ok_or_else(|| {
            format!(
                "line {}: macro command is missing required key 'id'",
                self.start_line
            )
        })?;
        let name = self.name.ok_or_else(|| {
            format!(
                "line {}: macro command '{id}' is missing required key 'name'",
                self.start_line
            )
        })?;
        let payload = self.payload.ok_or_else(|| {
            format!(
                "line {}: macro command '{id}' is missing required key 'payload'",
                self.start_line
            )
        })?;
        Ok(MacroCommand {
            id,
            name,
            payload,
            mode: self.mode.unwrap_or_default(),
            line_ending: self.line_ending.unwrap_or_default(),
            shortcut: self.shortcut.flatten(),
            note: self.note.unwrap_or_default(),
        })
    }
}

struct PendingGroup {
    name: Option<String>,
    commands: Vec<MacroCommand>,
    has_commands_key: bool,
    prop_indent: Option<usize>,
    start_line: usize,
}

impl PendingGroup {
    fn new(start_line: usize) -> Self {
        Self {
            name: None,
            commands: Vec::new(),
            has_commands_key: false,
            prop_indent: None,
            start_line,
        }
    }

    fn finish(self) -> Result<MacroGroup, String> {
        let name = self.name.ok_or_else(|| {
            format!(
                "line {}: macro group is missing required key 'name'",
                self.start_line
            )
        })?;
        Ok(MacroGroup {
            name,
            commands: self.commands,
        })
    }
}

#[derive(Clone, Copy)]
enum YamlSection {
    Root,
    InGroups {
        key_indent: usize,
        dash_indent: Option<usize>,
    },
    InCommands {
        group_key_indent: usize,
        group_dash_indent: usize,
        commands_key_indent: usize,
        cmd_dash_indent: Option<usize>,
    },
}

fn finalize_pending_command(
    current_group: &mut Option<PendingGroup>,
    current_cmd: &mut Option<PendingCommand>,
) -> Result<(), String> {
    if let Some(cmd) = current_cmd.take() {
        let finished = cmd.finish()?;
        let Some(group) = current_group.as_mut() else {
            return Err(
                "internal YAML parser state error: command without parent group".to_string(),
            );
        };
        group.commands.push(finished);
    }
    Ok(())
}

fn finalize_pending_group(
    groups: &mut Vec<MacroGroup>,
    current_group: &mut Option<PendingGroup>,
    current_cmd: &mut Option<PendingCommand>,
) -> Result<(), String> {
    finalize_pending_command(current_group, current_cmd)?;
    if let Some(group) = current_group.take() {
        groups.push(group.finish()?);
    }
    Ok(())
}

fn check_or_set_prop_indent(
    prop_indent: &mut Option<usize>,
    key_col: usize,
    scope: &str,
    line_no: usize,
) -> Result<(), String> {
    match *prop_indent {
        Some(expected) if expected != key_col => Err(format!(
            "line {line_no}: inconsistent indentation in {scope} mapping (expected column {expected}, found column {key_col})"
        )),
        Some(_) => Ok(()),
        None => {
            *prop_indent = Some(key_col);
            Ok(())
        }
    }
}

#[derive(Clone, Copy)]
struct GroupIndentContext {
    key_indent: usize,
    dash_indent: usize,
    key_col: usize,
}

fn apply_group_kv(
    group: &mut PendingGroup,
    section: &mut YamlSection,
    ctx: GroupIndentContext,
    key: &str,
    raw_value: &str,
    line_no: usize,
) -> Result<(), String> {
    check_or_set_prop_indent(&mut group.prop_indent, ctx.key_col, "group", line_no)?;
    match key {
        "name" => {
            if group.name.is_some() {
                return Err(format!("line {line_no}: duplicate group key 'name'"));
            }
            group.name = Some(parse_yaml_scalar(raw_value, line_no)?.into_string());
            Ok(())
        }
        "commands" => {
            if group.has_commands_key {
                return Err(format!("line {line_no}: duplicate group key 'commands'"));
            }
            group.has_commands_key = true;
            let trimmed = strip_plain_yaml_comment(raw_value.trim_start_matches([' ', '\t']));
            if trimmed == "[]" {
                Ok(())
            } else if trimmed.is_empty() {
                *section = YamlSection::InCommands {
                    group_key_indent: ctx.key_indent,
                    group_dash_indent: ctx.dash_indent,
                    commands_key_indent: ctx.key_col,
                    cmd_dash_indent: None,
                };
                Ok(())
            } else {
                Err(format!(
                    "line {line_no}: expected block sequence or '[]' for 'commands', found '{trimmed}'"
                ))
            }
        }
        other => Err(format!("line {line_no}: unknown group key '{other}'")),
    }
}

fn parse_macro_library_yaml(input: &str) -> Result<MacroLibrary, String> {
    let content = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let mut version: Option<u32> = None;
    let mut has_groups_key = false;
    let mut groups: Vec<MacroGroup> = Vec::new();
    let mut current_group: Option<PendingGroup> = None;
    let mut current_cmd: Option<PendingCommand> = None;
    let mut section = YamlSection::Root;

    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;

        let mut indent: usize = 0;
        for byte in line.bytes() {
            match byte {
                b' ' => indent += 1,
                b'\t' => {
                    return Err(format!(
                        "line {line_no}: tabs are not allowed for YAML indentation"
                    ));
                }
                _ => break,
            }
        }

        let rest = &line[indent..];
        if rest.is_empty() || rest.starts_with('#') {
            continue;
        }

        if rest.starts_with("-\t") {
            return Err(format!(
                "line {line_no}: tabs are not allowed for YAML indentation"
            ));
        }

        let seq_item = strip_sequence_dash(rest);

        // Step 1: Unwind InCommands if line belongs to enclosing group or root.
        if let YamlSection::InCommands {
            group_key_indent,
            group_dash_indent,
            commands_key_indent,
            cmd_dash_indent,
        } = section
        {
            let stays_in_commands = match seq_item {
                Some(_) => {
                    if indent == group_dash_indent && indent < commands_key_indent {
                        false
                    } else {
                        indent >= commands_key_indent
                    }
                }
                None => {
                    if let Some(cd) = cmd_dash_indent {
                        indent > cd
                    } else {
                        indent > commands_key_indent
                    }
                }
            };
            if !stays_in_commands {
                finalize_pending_command(&mut current_group, &mut current_cmd)?;
                section = YamlSection::InGroups {
                    key_indent: group_key_indent,
                    dash_indent: Some(group_dash_indent),
                };
            }
        }

        // Step 2: Unwind InGroups if line returns to Root (indent == 0 non-sequence line).
        if let YamlSection::InGroups {
            key_indent,
            dash_indent,
        } = section
        {
            let returns_to_root = match seq_item {
                Some(_) => indent < key_indent,
                None => {
                    if let Some(gd) = dash_indent {
                        indent <= gd && indent == 0
                    } else {
                        indent <= key_indent && indent == 0
                    }
                }
            };
            if returns_to_root {
                finalize_pending_group(&mut groups, &mut current_group, &mut current_cmd)?;
                section = YamlSection::Root;
            }
        }

        // Step 3: Dispatch line according to current section.
        match section {
            YamlSection::Root => {
                if indent != 0 {
                    return Err(format!(
                        "line {line_no}: unexpected top-level indentation ({indent} spaces)"
                    ));
                }
                if seq_item.is_some() {
                    return Err(format!(
                        "line {line_no}: unexpected sequence item at top level"
                    ));
                }
                let (key, raw_value) = split_yaml_key_value(rest, line_no)?;
                match key {
                    "version" => {
                        if version.is_some() {
                            return Err(format!(
                                "line {line_no}: duplicate top-level key 'version'"
                            ));
                        }
                        let scalar = parse_yaml_scalar(raw_value, line_no)?.into_string();
                        let parsed = scalar.parse::<u32>().map_err(|_| {
                            format!(
                                "line {line_no}: invalid version '{scalar}'; expected positive integer"
                            )
                        })?;
                        version = Some(parsed);
                    }
                    "groups" => {
                        if has_groups_key {
                            return Err(format!(
                                "line {line_no}: duplicate top-level key 'groups'"
                            ));
                        }
                        has_groups_key = true;
                        let trimmed =
                            strip_plain_yaml_comment(raw_value.trim_start_matches([' ', '\t']));
                        if trimmed == "[]" {
                            section = YamlSection::Root;
                        } else if trimmed.is_empty() {
                            section = YamlSection::InGroups {
                                key_indent: indent,
                                dash_indent: None,
                            };
                        } else {
                            return Err(format!(
                                "line {line_no}: expected block sequence or '[]' for 'groups', found '{trimmed}'"
                            ));
                        }
                    }
                    other => {
                        return Err(format!("line {line_no}: unknown top-level key '{other}'"));
                    }
                }
            }
            YamlSection::InGroups {
                key_indent,
                dash_indent,
            } => {
                if let Some(after_dash) = seq_item {
                    let expected_dash = match dash_indent {
                        Some(expected) => expected,
                        None => {
                            if indent < key_indent {
                                return Err(format!(
                                    "line {line_no}: invalid indentation for group sequence item"
                                ));
                            }
                            indent
                        }
                    };
                    if indent != expected_dash {
                        return Err(format!(
                            "line {line_no}: mismatched group sequence indentation (expected {expected_dash}, found {indent})"
                        ));
                    }
                    finalize_pending_group(&mut groups, &mut current_group, &mut current_cmd)?;
                    let mut group = PendingGroup::new(line_no);
                    section = YamlSection::InGroups {
                        key_indent,
                        dash_indent: Some(expected_dash),
                    };

                    let extra_spaces = after_dash.bytes().take_while(|&b| b == b' ').count();
                    let inline_rest = &after_dash[extra_spaces..];
                    if inline_rest.starts_with('\t') {
                        return Err(format!(
                            "line {line_no}: tabs are not allowed for YAML indentation"
                        ));
                    }
                    if !inline_rest.is_empty() && !inline_rest.starts_with('#') {
                        let key_col = indent + 2 + extra_spaces;
                        let (key, raw_value) = split_yaml_key_value(inline_rest, line_no)?;
                        apply_group_kv(
                            &mut group,
                            &mut section,
                            GroupIndentContext {
                                key_indent,
                                dash_indent: expected_dash,
                                key_col,
                            },
                            key,
                            raw_value,
                            line_no,
                        )?;
                    }
                    current_group = Some(group);
                } else {
                    let Some(gd) = dash_indent else {
                        return Err(format!(
                            "line {line_no}: expected '- ' group sequence item under 'groups'"
                        ));
                    };
                    if indent <= gd {
                        return Err(format!(
                            "line {line_no}: group property must be indented beyond '- ' (column {gd})"
                        ));
                    }
                    let Some(group) = current_group.as_mut() else {
                        return Err(format!(
                            "line {line_no}: group property appeared before any group sequence item"
                        ));
                    };
                    let (key, raw_value) = split_yaml_key_value(rest, line_no)?;
                    apply_group_kv(
                        group,
                        &mut section,
                        GroupIndentContext {
                            key_indent,
                            dash_indent: gd,
                            key_col: indent,
                        },
                        key,
                        raw_value,
                        line_no,
                    )?;
                }
            }
            YamlSection::InCommands {
                group_key_indent,
                group_dash_indent,
                commands_key_indent,
                cmd_dash_indent,
            } => {
                if let Some(after_dash) = seq_item {
                    let expected_dash = match cmd_dash_indent {
                        Some(expected) => expected,
                        None => {
                            if indent < commands_key_indent {
                                return Err(format!(
                                    "line {line_no}: invalid indentation for command sequence item"
                                ));
                            }
                            indent
                        }
                    };
                    if indent != expected_dash {
                        return Err(format!(
                            "line {line_no}: mismatched command sequence indentation (expected {expected_dash}, found {indent})"
                        ));
                    }
                    finalize_pending_command(&mut current_group, &mut current_cmd)?;
                    let mut cmd = PendingCommand::new(line_no);
                    section = YamlSection::InCommands {
                        group_key_indent,
                        group_dash_indent,
                        commands_key_indent,
                        cmd_dash_indent: Some(expected_dash),
                    };

                    let extra_spaces = after_dash.bytes().take_while(|&b| b == b' ').count();
                    let inline_rest = &after_dash[extra_spaces..];
                    if inline_rest.starts_with('\t') {
                        return Err(format!(
                            "line {line_no}: tabs are not allowed for YAML indentation"
                        ));
                    }
                    if !inline_rest.is_empty() && !inline_rest.starts_with('#') {
                        let key_col = indent + 2 + extra_spaces;
                        let (key, raw_value) = split_yaml_key_value(inline_rest, line_no)?;
                        cmd.apply_kv(key, raw_value, key_col, line_no)?;
                    }
                    current_cmd = Some(cmd);
                } else {
                    let Some(cd) = cmd_dash_indent else {
                        return Err(format!(
                            "line {line_no}: expected '- ' command sequence item under 'commands'"
                        ));
                    };
                    if indent <= cd {
                        return Err(format!(
                            "line {line_no}: command property must be indented beyond '- ' (column {cd})"
                        ));
                    }
                    let Some(cmd) = current_cmd.as_mut() else {
                        return Err(format!(
                            "line {line_no}: command property appeared before any command sequence item"
                        ));
                    };
                    let (key, raw_value) = split_yaml_key_value(rest, line_no)?;
                    cmd.apply_kv(key, raw_value, indent, line_no)?;
                }
            }
        }
    }

    finalize_pending_group(&mut groups, &mut current_group, &mut current_cmd)?;

    let version = version.ok_or_else(|| {
        "missing required top-level key 'version' in macro library YAML".to_string()
    })?;

    Ok(MacroLibrary { version, groups })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cmd(id: &str, name: &str, payload: &str) -> MacroCommand {
        MacroCommand {
            id: id.to_string(),
            name: name.to_string(),
            payload: payload.to_string(),
            mode: MacroSendMode::Ascii,
            line_ending: MacroLineEnding::CrLf,
            shortcut: None,
            note: String::new(),
        }
    }

    #[test]
    fn test_default_starter_is_valid_and_payloads_build() {
        let lib = MacroLibrary::default_starter();
        assert_eq!(lib.version, MACRO_LIBRARY_SCHEMA_VERSION);
        assert_eq!(lib.validate(), Ok(()));
        assert_eq!(MacroLibrary::default(), lib);
        assert!(!lib.groups.is_empty());
        assert_eq!(lib.groups[0].name, "常用调试");
        assert!(lib.groups[0].commands.len() >= 4);

        for cmd in &lib.groups[0].commands {
            let bytes = cmd
                .build_payload()
                .expect("starter command payload must build");
            assert!(!bytes.is_empty());
            assert!(bytes.len() <= MAX_MACRO_PAYLOAD_BYTES);
        }
    }

    #[test]
    fn test_macro_command_build_payload_ascii_hex_and_limits() {
        let ascii_crlf = MacroCommand {
            id: "a1".to_string(),
            name: "AT".to_string(),
            payload: "AT+GMR".to_string(),
            mode: MacroSendMode::Ascii,
            line_ending: MacroLineEnding::CrLf,
            shortcut: Some("Alt+1".to_string()),
            note: String::new(),
        };
        assert_eq!(ascii_crlf.build_payload().unwrap(), b"AT+GMR\r\n");

        let ascii_lf = MacroCommand {
            line_ending: MacroLineEnding::Lf,
            ..ascii_crlf.clone()
        };
        assert_eq!(ascii_lf.build_payload().unwrap(), b"AT+GMR\n");

        let ascii_cr = MacroCommand {
            line_ending: MacroLineEnding::Cr,
            ..ascii_crlf.clone()
        };
        assert_eq!(ascii_cr.build_payload().unwrap(), b"AT+GMR\r");

        let ascii_none = MacroCommand {
            line_ending: MacroLineEnding::None,
            ..ascii_crlf.clone()
        };
        assert_eq!(ascii_none.build_payload().unwrap(), b"AT+GMR");

        let hex_cmd = MacroCommand {
            id: "h1".to_string(),
            name: "Heartbeat".to_string(),
            payload: "AA 55\t01 0d 0a".to_string(),
            mode: MacroSendMode::Hex,
            line_ending: MacroLineEnding::None,
            shortcut: None,
            note: String::new(),
        };
        assert_eq!(
            hex_cmd.build_payload().unwrap(),
            vec![0xAA, 0x55, 0x01, 0x0D, 0x0A]
        );

        let hex_with_lf = MacroCommand {
            payload: "AA 55".to_string(),
            line_ending: MacroLineEnding::Lf,
            ..hex_cmd.clone()
        };
        assert_eq!(hex_with_lf.build_payload().unwrap(), vec![0xAA, 0x55, 0x0A]);

        // Invalid hex rejected
        let bad_hex = MacroCommand {
            payload: "AA 5".to_string(),
            ..hex_cmd.clone()
        };
        assert!(bad_hex.build_payload().is_err());

        let bad_hex_char = MacroCommand {
            payload: "AA ZZ".to_string(),
            ..hex_cmd
        };
        assert!(bad_hex_char.build_payload().is_err());

        // Exact 64 KiB boundary succeeds; 64 KiB + 1 fails
        let exact_limit = MacroCommand {
            id: "exact".to_string(),
            name: "ExactLimit".to_string(),
            payload: "A".repeat(MAX_MACRO_PAYLOAD_BYTES),
            mode: MacroSendMode::Ascii,
            line_ending: MacroLineEnding::None,
            shortcut: None,
            note: String::new(),
        };
        assert_eq!(
            exact_limit.build_payload().unwrap().len(),
            MAX_MACRO_PAYLOAD_BYTES
        );

        let over_limit_by_ending = MacroCommand {
            line_ending: MacroLineEnding::Lf,
            ..exact_limit
        };
        assert!(over_limit_by_ending.build_payload().is_err());
    }

    #[test]
    fn test_macro_library_validation_guards() {
        // Unsupported version
        let mut lib = MacroLibrary::default_starter();
        lib.version = 2;
        assert!(lib.validate().is_err());

        // Empty group name
        let bad_group = MacroLibrary {
            version: MACRO_LIBRARY_SCHEMA_VERSION,
            groups: vec![MacroGroup {
                name: "   ".to_string(),
                commands: Vec::new(),
            }],
        };
        assert!(bad_group.validate().is_err());

        // Empty command name / id
        let bad_cmd_name = MacroLibrary {
            version: MACRO_LIBRARY_SCHEMA_VERSION,
            groups: vec![MacroGroup {
                name: "G1".to_string(),
                commands: vec![sample_cmd("c1", "  ", "AT")],
            }],
        };
        assert!(bad_cmd_name.validate().is_err());

        let bad_cmd_id = MacroLibrary {
            version: MACRO_LIBRARY_SCHEMA_VERSION,
            groups: vec![MacroGroup {
                name: "G1".to_string(),
                commands: vec![sample_cmd("", "Ping", "AT")],
            }],
        };
        assert!(bad_cmd_id.validate().is_err());

        // Invalid shortcut format
        let mut bad_sc = sample_cmd("c1", "Ping", "AT");
        bad_sc.shortcut = Some("Ctrl+1".to_string());
        let bad_sc_lib = MacroLibrary {
            version: MACRO_LIBRARY_SCHEMA_VERSION,
            groups: vec![MacroGroup {
                name: "G1".to_string(),
                commands: vec![bad_sc],
            }],
        };
        assert!(bad_sc_lib.validate().is_err());

        // Duplicate shortcut across groups
        let mut c1 = sample_cmd("c1", "One", "AT");
        c1.shortcut = Some("Alt+1".to_string());
        let mut c2 = sample_cmd("c2", "Two", "AT");
        c2.shortcut = Some("Alt+1".to_string());
        let dup_sc_lib = MacroLibrary {
            version: MACRO_LIBRARY_SCHEMA_VERSION,
            groups: vec![
                MacroGroup {
                    name: "G1".to_string(),
                    commands: vec![c1],
                },
                MacroGroup {
                    name: "G2".to_string(),
                    commands: vec![c2],
                },
            ],
        };
        assert!(dup_sc_lib.validate().is_err());

        // Duplicate command ID across groups
        let dup_id_lib = MacroLibrary {
            version: MACRO_LIBRARY_SCHEMA_VERSION,
            groups: vec![
                MacroGroup {
                    name: "G1".to_string(),
                    commands: vec![sample_cmd("same-id", "One", "AT")],
                },
                MacroGroup {
                    name: "G2".to_string(),
                    commands: vec![sample_cmd("same-id", "Two", "AT")],
                },
            ],
        };
        assert!(dup_id_lib.validate().is_err());

        // Exceeding MAX_MACRO_GROUPS
        let too_many_groups = MacroLibrary {
            version: MACRO_LIBRARY_SCHEMA_VERSION,
            groups: (0..=MAX_MACRO_GROUPS)
                .map(|i| MacroGroup {
                    name: format!("Group {i}"),
                    commands: Vec::new(),
                })
                .collect(),
        };
        assert!(too_many_groups.validate().is_err());

        // Exceeding MAX_MACRO_COMMANDS_TOTAL
        let too_many_cmds = MacroLibrary {
            version: MACRO_LIBRARY_SCHEMA_VERSION,
            groups: vec![MacroGroup {
                name: "Bulk".to_string(),
                commands: (0..=MAX_MACRO_COMMANDS_TOTAL)
                    .map(|i| sample_cmd(&format!("id-{i}"), &format!("Cmd {i}"), "AT"))
                    .collect(),
            }],
        };
        assert!(too_many_cmds.validate().is_err());
    }

    #[test]
    fn test_macro_library_json_roundtrip_and_malformed_input() {
        let lib = MacroLibrary::default_starter();
        let json = lib.to_json_pretty().expect("serialize json");
        let parsed = MacroLibrary::from_json_str(&json).expect("deserialize json");
        assert_eq!(parsed, lib);

        // Malformed JSON
        assert!(MacroLibrary::from_json_str("{not valid json").is_err());

        // Valid JSON but fails post-deserialization validate() (version 99)
        let bad_version_json = r#"{"version": 99, "groups": []}"#;
        assert!(MacroLibrary::from_json_str(bad_version_json).is_err());

        // Oversized input (> 4 MiB) rejected before parsing
        let oversized = " ".repeat(MAX_MACRO_IMPORT_BYTES + 1);
        assert!(MacroLibrary::from_json_str(&oversized).is_err());
    }

    #[test]
    fn test_macro_library_yaml_lossless_roundtrip_with_special_characters() {
        let complex = MacroLibrary {
            version: MACRO_LIBRARY_SCHEMA_VERSION,
            groups: vec![
                MacroGroup {
                    name: "工业调试: \"核心\" #1 \\ 组".to_string(),
                    commands: vec![
                        MacroCommand {
                            id: "cmd-quote-newline".to_string(),
                            name: "带引号与换行: \"AT\" 'OK' #注释".to_string(),
                            payload: "AT+MSG=\"hello\\world\"\r\nline2\t# not a comment: yes\x01\0"
                                .to_string(),
                            mode: MacroSendMode::Ascii,
                            line_ending: MacroLineEnding::CrLf,
                            shortcut: Some("Alt+9".to_string()),
                            note: "备注含冒号: key: value, 反斜杠 \\, 空行\n第二行\u{2028}段落"
                                .to_string(),
                        },
                        MacroCommand {
                            id: "cmd-hex-empty-note".to_string(),
                            name: "Hex 报文".to_string(),
                            payload: "DE AD BE EF".to_string(),
                            mode: MacroSendMode::Hex,
                            line_ending: MacroLineEnding::None,
                            shortcut: None,
                            note: String::new(),
                        },
                        MacroCommand {
                            id: "cmd-yaml-keywords".to_string(),
                            name: "null".to_string(),
                            payload: "  ~ leading & trailing spaces  ".to_string(),
                            mode: MacroSendMode::Ascii,
                            line_ending: MacroLineEnding::Cr,
                            shortcut: None,
                            note: "true: false # literal".to_string(),
                        },
                    ],
                },
                MacroGroup {
                    name: "空命令组".to_string(),
                    commands: Vec::new(),
                },
            ],
        };

        let yaml = complex.to_yaml_string().expect("serialize yaml");
        let roundtripped = MacroLibrary::from_yaml_str(&yaml).expect("parse yaml");
        assert_eq!(roundtripped, complex);

        // Starter library roundtrip
        let starter = MacroLibrary::default_starter();
        let starter_yaml = starter.to_yaml_string().expect("starter yaml");
        assert_eq!(
            MacroLibrary::from_yaml_str(&starter_yaml).expect("parse starter yaml"),
            starter
        );

        // Empty groups library roundtrip
        let empty = MacroLibrary {
            version: MACRO_LIBRARY_SCHEMA_VERSION,
            groups: Vec::new(),
        };
        let empty_yaml = empty.to_yaml_string().expect("empty yaml");
        assert_eq!(
            MacroLibrary::from_yaml_str(&empty_yaml).expect("parse empty yaml"),
            empty
        );
    }

    #[test]
    fn test_macro_library_yaml_handwritten_comments_and_malformed_rejection() {
        let handwritten = "\u{FEFF}\
# BaudCraft Macro Library
version: 1 # schema version

groups:
  # First group with unquoted & single-quoted scalars and escaped single quote
  - name: '传感器''调试' # inline comment
    commands:
      - id: sensor-read
        name: 读取温度: CH1 # comment after space
        payload: 'TEMP? #1'
        mode: Ascii
        line_ending: Lf
        shortcut: Alt+1
        note: http://127.0.0.1:9000 # trailing comment
      - id: sensor-hex
        name: Hex触发
        payload: AA 55 01
        mode: hex
        line_ending: none
        shortcut: ~
";
        let parsed = MacroLibrary::from_yaml_str(handwritten).expect("parse handwritten yaml");
        assert_eq!(parsed.groups.len(), 1);
        assert_eq!(parsed.groups[0].name, "传感器'调试");
        assert_eq!(parsed.groups[0].commands.len(), 2);
        assert_eq!(parsed.groups[0].commands[0].name, "读取温度: CH1");
        assert_eq!(parsed.groups[0].commands[0].payload, "TEMP? #1");
        assert_eq!(
            parsed.groups[0].commands[0].shortcut.as_deref(),
            Some("Alt+1")
        );
        assert_eq!(parsed.groups[0].commands[0].note, "http://127.0.0.1:9000");
        assert_eq!(parsed.groups[0].commands[1].mode, MacroSendMode::Hex);
        assert_eq!(
            parsed.groups[0].commands[1].line_ending,
            MacroLineEnding::None
        );
        assert_eq!(parsed.groups[0].commands[1].shortcut, None);

        // Zero-indent block sequence and reversed key order (commands before name, groups before version)
        let reordered = r#"
groups:
- commands:
  - payload: "AT"
    name: "Ping"
    id: "p1"
  name: "ZeroIndent"
version: 1
"#;
        let parsed_reordered =
            MacroLibrary::from_yaml_str(reordered).expect("parse reordered yaml");
        assert_eq!(parsed_reordered.groups.len(), 1);
        assert_eq!(parsed_reordered.groups[0].name, "ZeroIndent");
        assert_eq!(parsed_reordered.groups[0].commands.len(), 1);
        assert_eq!(parsed_reordered.groups[0].commands[0].id, "p1");

        // Reject tabs in indentation
        assert!(MacroLibrary::from_yaml_str("version: 1\ngroups:\n\t- name: Bad\n").is_err());
        // Reject unterminated double quote
        assert!(
            MacroLibrary::from_yaml_str("version: 1\ngroups:\n  - name: \"unterminated\n").is_err()
        );
        // Reject trailing garbage after closing quote
        assert!(
            MacroLibrary::from_yaml_str("version: 1\ngroups:\n  - name: \"ok\" garbage\n").is_err()
        );
        // Reject unknown escape
        assert!(
            MacroLibrary::from_yaml_str("version: 1\ngroups:\n  - name: \"bad\\q\"\n").is_err()
        );
        // Reject missing version
        assert!(MacroLibrary::from_yaml_str("groups: []\n").is_err());
        // Reject invalid version (caught by validate)
        assert!(MacroLibrary::from_yaml_str("version: 99\ngroups: []\n").is_err());
        // Reject unknown top-level key
        assert!(MacroLibrary::from_yaml_str("version: 1\nunknown_key: 42\ngroups: []\n").is_err());
        // Reject duplicate keys
        assert!(MacroLibrary::from_yaml_str("version: 1\nversion: 1\ngroups: []\n").is_err());
        // Reject oversized YAML input
        let oversized = "#".repeat(MAX_MACRO_IMPORT_BYTES + 1);
        assert!(MacroLibrary::from_yaml_str(&oversized).is_err());
    }

    #[test]
    fn test_macro_library_yaml_strict_sibling_indentation_tabs_and_edge_scalars() {
        // 1. Misaligned sibling keys in group mapping rejected
        let misaligned_group = "\
version: 1
groups:
  - name: \"Group A\"
     commands: []
";
        let err = MacroLibrary::from_yaml_str(misaligned_group).unwrap_err();
        assert!(
            err.contains("inconsistent indentation"),
            "unexpected error: {err}"
        );

        // 2. Misaligned sibling keys in command mapping rejected
        let misaligned_cmd = "\
version: 1
groups:
  - name: \"Group A\"
    commands:
      - id: \"c1\"
         name: \"Misaligned\"
        payload: \"AT\"
";
        let err = MacroLibrary::from_yaml_str(misaligned_cmd).unwrap_err();
        assert!(
            err.contains("inconsistent indentation"),
            "unexpected error: {err}"
        );

        // 3. `commands:` before `name:` with misaligned `name:` must not drift
        let drifted_group_key = "\
version: 1
groups:
  - commands:
      - id: \"c1\"
        name: \"Ping\"
        payload: \"AT\"
     name: \"Drifted\"
";
        let err = MacroLibrary::from_yaml_str(drifted_group_key).unwrap_err();
        assert!(
            err.contains("inconsistent indentation"),
            "unexpected error: {err}"
        );

        // 4. Tabs after `- ` or immediately after `-` rejected in both group and command items
        for bad_tab in [
            "version: 1\ngroups:\n  - \tname: \"Bad\"\n",
            "version: 1\ngroups:\n  -\tname: \"Bad\"\n",
            "version: 1\ngroups:\n  - name: \"G\"\n    commands:\n      - \tid: \"c1\"\n",
        ] {
            let err = MacroLibrary::from_yaml_str(bad_tab).unwrap_err();
            assert!(
                err.contains("tabs are not allowed"),
                "unexpected error: {err}"
            );
        }

        // 5. Command without parent group rejected
        assert!(MacroLibrary::from_yaml_str("version: 1\ncommands:\n  - id: \"c1\"\n").is_err());
        assert!(MacroLibrary::from_yaml_str("version: 1\n- id: \"c1\"\n").is_err());

        // 6. CRLF line endings, leading "- " in scalars, emoji "🚀", and explicit `shortcut: null`
        let crlf_yaml = "version: 1\r\ngroups:\r\n  - name: \"- 🚀 遥测组\"\r\n    commands:\r\n      - id: \"emoji-1\"\r\n        name: \"- 启动火箭 🚀\"\r\n        payload: \"- LAUNCH 🚀\"\r\n        mode: \"Ascii\"\r\n        line_ending: \"CrLf\"\r\n        shortcut: null\r\n        note: \"- 含前导破折号与 🚀\"\r\n";
        let parsed = MacroLibrary::from_yaml_str(crlf_yaml).expect("parse CRLF + emoji yaml");
        assert_eq!(parsed.groups.len(), 1);
        assert_eq!(parsed.groups[0].name, "- 🚀 遥测组");
        let cmd = &parsed.groups[0].commands[0];
        assert_eq!(cmd.name, "- 启动火箭 🚀");
        assert_eq!(cmd.payload, "- LAUNCH 🚀");
        assert_eq!(cmd.shortcut, None);
        assert_eq!(cmd.note, "- 含前导破折号与 🚀");

        // Re-serialize and verify 100% lossless roundtrip
        let re_emitted = parsed.to_yaml_string().expect("emit yaml");
        assert_eq!(
            MacroLibrary::from_yaml_str(&re_emitted).expect("re-parse yaml"),
            parsed
        );
    }
}
