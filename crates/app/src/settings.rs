//! Atomic workspace settings persistence (`baudcraft-settings.json` / `%APPDATA%\BaudCraft\settings.json`)
//! with portable-mode detection, bounded reads, schema/semantic validation, and corrupt-file recovery.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use baudcraft_core::{DisplayMode, MacroLibrary, ProtocolKind, ProtocolTemplate, SerialConfig};
use serde::{Deserialize, Serialize};

use crate::app::WorkspacePreset;
use crate::theme::ThemeMode;
use crate::ui::send_panel::{LineEnding, MAX_SEND_HISTORY, SendMode};

/// Current workspace settings schema version.
pub const SETTINGS_SCHEMA_VERSION: u32 = 1;

/// Maximum permitted settings file size loaded into memory or serialized (4 MiB).
pub const MAX_SETTINGS_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Portable settings file name checked alongside the executable before falling back to OS config dir.
pub const PORTABLE_SETTINGS_FILENAME: &str = "baudcraft-settings.json";

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

const fn default_schema_version() -> u32 {
    SETTINGS_SCHEMA_VERSION
}

const fn default_true() -> bool {
    true
}

/// Persistent BaudCraft workbench settings stored across restarts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub theme_mode: ThemeMode,
    #[serde(default)]
    pub workspace_preset: WorkspacePreset,
    #[serde(default)]
    pub serial_config: SerialConfig,
    #[serde(default)]
    pub protocol_kind: ProtocolKind,
    #[serde(default = "ProtocolTemplate::generic_binary_example")]
    pub active_template: ProtocolTemplate,
    #[serde(default)]
    pub terminal_display_mode: DisplayMode,
    #[serde(default = "default_true")]
    pub terminal_show_timestamp: bool,
    #[serde(default = "default_true")]
    pub terminal_auto_scroll: bool,
    #[serde(default)]
    pub send_mode: SendMode,
    #[serde(default)]
    pub send_line_ending: LineEnding,
    #[serde(default)]
    pub send_history: Vec<String>,
    #[serde(default)]
    pub send_history_modes: Vec<SendMode>,
    #[serde(default)]
    pub macro_library: MacroLibrary,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            theme_mode: ThemeMode::default(),
            workspace_preset: WorkspacePreset::default(),
            serial_config: SerialConfig::default(),
            protocol_kind: ProtocolKind::default(),
            active_template: ProtocolTemplate::generic_binary_example(),
            terminal_display_mode: DisplayMode::default(),
            terminal_show_timestamp: true,
            terminal_auto_scroll: true,
            send_mode: SendMode::default(),
            send_line_ending: LineEnding::default(),
            send_history: Vec::new(),
            send_history_modes: Vec::new(),
            macro_library: MacroLibrary::default(),
        }
    }
}

/// Result of attempting to load workspace settings from disk.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsLoadOutcome {
    /// Settings file existed, parsed cleanly, and passed all semantic validations.
    Loaded(AppSettings),
    /// Settings file does not exist yet (first run) — no warning needed.
    Missing,
    /// File was unreadable, oversized, corrupted JSON, or contained invalid fields;
    /// valid defaults/repaired fields were returned alongside a clear user-facing warning.
    FallbackWithWarning {
        settings: AppSettings,
        warning: String,
    },
}

/// Resolves the default workspace settings path.
///
/// Resolution priority:
/// 1. Portable mode: `<exe_dir>/baudcraft-settings.json` if it already exists.
/// 2. Windows: `%APPDATA%\BaudCraft\settings.json`; non-Windows: `$XDG_CONFIG_HOME/baudcraft/settings.json`
///    or `$HOME/.config/baudcraft/settings.json`.
/// 3. Fallback: `<exe_dir>/baudcraft-settings.json` or `<temp_dir>/baudcraft-settings.json`.
#[must_use]
pub fn default_settings_path() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));

    if let Some(ref dir) = exe_dir {
        let portable = dir.join(PORTABLE_SETTINGS_FILENAME);
        if portable.exists() {
            return portable;
        }
    }

    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA")
        && !appdata.is_empty()
    {
        return PathBuf::from(appdata)
            .join("BaudCraft")
            .join("settings.json");
    }

    #[cfg(not(windows))]
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("baudcraft").join("settings.json");
    }

    #[cfg(not(windows))]
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home)
            .join(".config")
            .join("baudcraft")
            .join("settings.json");
    }

    if let Some(dir) = exe_dir {
        return dir.join(PORTABLE_SETTINGS_FILENAME);
    }

    std::env::temp_dir().join(PORTABLE_SETTINGS_FILENAME)
}

fn sanitize_send_history(history: &mut Vec<String>, modes: &mut Vec<SendMode>) {
    let cap = history.len().min(MAX_SEND_HISTORY);
    let mut seen: HashSet<String> = HashSet::with_capacity(cap);
    let mut cleaned: Vec<String> = Vec::with_capacity(cap);
    let mut cleaned_modes: Vec<SendMode> = Vec::with_capacity(cap);
    let old_modes = std::mem::take(modes);
    for (idx, entry) in history.drain(..).enumerate() {
        if entry.trim().is_empty() {
            continue;
        }
        if seen.insert(entry.clone()) {
            let mode = old_modes.get(idx).copied().unwrap_or(SendMode::Ascii);
            cleaned.push(entry);
            cleaned_modes.push(mode);
            if cleaned.len() >= MAX_SEND_HISTORY {
                break;
            }
        }
    }
    *history = cleaned;
    *modes = cleaned_modes;
}

/// Loads and validates workspace settings from `path`, enforcing [`MAX_SETTINGS_FILE_BYTES`].
///
/// Never panics and never mutates `path` on error so corrupted user files remain intact for inspection.
#[must_use]
pub fn load_settings(path: &Path) -> SettingsLoadOutcome {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return SettingsLoadOutcome::Missing,
        Err(err) => {
            return SettingsLoadOutcome::FallbackWithWarning {
                settings: AppSettings::default(),
                warning: format!(
                    "无法读取工作区配置文件 {}（{err}），已使用默认配置启动",
                    path.display()
                ),
            };
        }
    };

    if let Ok(meta) = file.metadata()
        && meta.len() > MAX_SETTINGS_FILE_BYTES
    {
        return SettingsLoadOutcome::FallbackWithWarning {
            settings: AppSettings::default(),
            warning: format!(
                "工作区配置文件 {} 大小 {} 字节超出上限（{MAX_SETTINGS_FILE_BYTES} 字节），已保留原文件并回退默认配置",
                path.display(),
                meta.len()
            ),
        };
    }

    let mut raw = Vec::new();
    let mut limited = file.take(MAX_SETTINGS_FILE_BYTES.saturating_add(1));
    if let Err(err) = limited.read_to_end(&mut raw) {
        return SettingsLoadOutcome::FallbackWithWarning {
            settings: AppSettings::default(),
            warning: format!(
                "读取工作区配置文件 {} 失败（{err}），已保留原文件并回退默认配置",
                path.display()
            ),
        };
    }

    if raw.len() as u64 > MAX_SETTINGS_FILE_BYTES {
        return SettingsLoadOutcome::FallbackWithWarning {
            settings: AppSettings::default(),
            warning: format!(
                "工作区配置文件 {} 超出最大允许大小（{MAX_SETTINGS_FILE_BYTES} 字节），已保留原文件并回退默认配置",
                path.display()
            ),
        };
    }

    let text = match std::str::from_utf8(&raw) {
        Ok(s) => s.strip_prefix('\u{FEFF}').unwrap_or(s),
        Err(err) => {
            return SettingsLoadOutcome::FallbackWithWarning {
                settings: AppSettings::default(),
                warning: format!(
                    "工作区配置文件 {} 不是有效 UTF-8（{err}），已保留原文件并回退默认配置",
                    path.display()
                ),
            };
        }
    };

    let mut settings: AppSettings = match serde_json::from_str(text) {
        Ok(parsed) => parsed,
        Err(err) => {
            return SettingsLoadOutcome::FallbackWithWarning {
                settings: AppSettings::default(),
                warning: format!(
                    "工作区配置文件 {} JSON 解析失败（{err}），已保留原文件并回退默认配置",
                    path.display()
                ),
            };
        }
    };

    let mut warnings: Vec<String> = Vec::new();

    if settings.schema_version == 0 || settings.schema_version > SETTINGS_SCHEMA_VERSION {
        warnings.push(format!(
            "配置版本号 {} 不受支持（支持 1..={SETTINGS_SCHEMA_VERSION}），已按兼容模式加载",
            settings.schema_version
        ));
        settings.schema_version = SETTINGS_SCHEMA_VERSION;
    }

    if let Err(err) = settings.serial_config.validate() {
        let default_baud = SerialConfig::default().baud_rate;
        settings.serial_config.baud_rate = default_baud;
        warnings.push(format!(
            "串口参数非法（{err}），已恢复默认波特率 {default_baud} bps"
        ));
    }

    if let Err(err) = settings.active_template.validate() {
        settings.active_template = ProtocolTemplate::generic_binary_example();
        warnings.push(format!("自定义协议模板无效（{err}），已恢复内置示例模板"));
    }

    if let Err(err) = settings.macro_library.validate() {
        settings.macro_library = MacroLibrary::default();
        warnings.push(format!("快捷指令库无效（{err}），已恢复默认指令库"));
    }

    sanitize_send_history(&mut settings.send_history, &mut settings.send_history_modes);

    if warnings.is_empty() {
        SettingsLoadOutcome::Loaded(settings)
    } else {
        SettingsLoadOutcome::FallbackWithWarning {
            settings,
            warning: format!(
                "工作区配置 {} 部分字段异常，已自动修复：{}",
                path.display(),
                warnings.join("；")
            ),
        }
    }
}

fn cleanup_temp_file(tmp_path: &Path) -> Option<String> {
    match std::fs::remove_file(tmp_path) {
        Ok(()) => None,
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => Some(format!(
            "additionally failed to remove temporary file '{}': {err}",
            tmp_path.display()
        )),
    }
}

fn format_error_with_cleanup(base: String, tmp_path: &Path) -> String {
    match cleanup_temp_file(tmp_path) {
        Some(cleanup_err) => format!("{base}; {cleanup_err}"),
        None => base,
    }
}

#[cfg(windows)]
fn encode_wide_path(path: &Path) -> std::io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt as _;

    let mut wide = Vec::new();
    for unit in path.as_os_str().encode_wide() {
        if unit == 0 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "path contains embedded NUL",
            ));
        }
        wide.push(unit);
    }
    wide.push(0);
    Ok(wide)
}

#[cfg(windows)]
fn replace_file_atomic(tmp_path: &Path, target_path: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let src = encode_wide_path(tmp_path)?;
    let dst = encode_wide_path(target_path)?;

    // SAFETY: `src` and `dst` are validated NUL-terminated UTF-16 paths with no interior NULs,
    // alive for the full duration of the `MoveFileExW` call.
    let ok = unsafe {
        MoveFileExW(
            src.as_ptr(),
            dst.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn replace_file_atomic(tmp_path: &Path, target_path: &Path) -> std::io::Result<()> {
    std::fs::rename(tmp_path, target_path)
}

const MAX_TEMP_CREATE_ATTEMPTS: usize = 16;

fn create_unique_temp_file(path: &Path) -> Result<(PathBuf, File), String> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("settings.json");

    let mut last_collision = PathBuf::new();
    for _ in 0..MAX_TEMP_CREATE_ATTEMPTS {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!("{file_name}.tmp.{}.{seq}", std::process::id());
        let tmp_path = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
            _ => PathBuf::from(tmp_name),
        };
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
        {
            Ok(file) => return Ok((tmp_path, file)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                last_collision = tmp_path;
                continue;
            }
            Err(err) => {
                return Err(format!(
                    "failed to create temporary settings file '{}': {err}",
                    tmp_path.display()
                ));
            }
        }
    }

    Err(format!(
        "failed to create unique temporary settings file near '{}' after {MAX_TEMP_CREATE_ATTEMPTS} attempts (last collision: '{}')",
        path.display(),
        last_collision.display()
    ))
}

/// Atomically persists `settings` to `path` via same-directory temp file -> `sync_all()` -> atomic replace.
pub fn save_settings_atomic(path: &Path, settings: &AppSettings) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| {
            format!(
                "failed to create settings directory '{}': {err}",
                parent.display()
            )
        })?;
    }

    let mut sanitized = settings.clone();
    sanitized.schema_version = SETTINGS_SCHEMA_VERSION;
    sanitize_send_history(
        &mut sanitized.send_history,
        &mut sanitized.send_history_modes,
    );

    let json = serde_json::to_string_pretty(&sanitized)
        .map_err(|err| format!("failed to serialize workspace settings to JSON: {err}"))?;
    if json.len() as u64 > MAX_SETTINGS_FILE_BYTES {
        return Err(format!(
            "serialized workspace settings size ({} bytes) exceeds maximum limit ({MAX_SETTINGS_FILE_BYTES} bytes)",
            json.len()
        ));
    }

    let (tmp_path, mut tmp_file) = create_unique_temp_file(path)?;

    if let Err(err) = tmp_file.write_all(json.as_bytes()) {
        drop(tmp_file);
        return Err(format_error_with_cleanup(
            format!(
                "failed to write temporary settings file '{}': {err}",
                tmp_path.display()
            ),
            &tmp_path,
        ));
    }

    if let Err(err) = tmp_file.sync_all() {
        drop(tmp_file);
        return Err(format_error_with_cleanup(
            format!(
                "failed to sync temporary settings file '{}': {err}",
                tmp_path.display()
            ),
            &tmp_path,
        ));
    }

    // Close the handle before atomic replacement (required on Windows for MoveFileExW).
    drop(tmp_file);

    replace_file_atomic(&tmp_path, path).map_err(|err| {
        format_error_with_cleanup(
            format!(
                "failed to atomically replace settings file '{}' from '{}': {err}",
                path.display(),
                tmp_path.display()
            ),
            &tmp_path,
        )
    })
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use baudcraft_core::{
        DataBits, FlowControlMode, MacroCommand, MacroGroup, MacroLineEnding, MacroSendMode,
        ParityMode, StopBitsMode,
    };

    use super::*;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "baudcraft_settings_{tag}_{}_{nanos}_{seq}",
            std::process::id()
        ))
    }

    fn remove_dir_if_exists(dir: &Path) {
        if dir.exists() {
            std::fs::remove_dir_all(dir).unwrap_or_else(|err| {
                panic!("failed to remove test dir '{}': {err}", dir.display())
            });
        }
    }

    #[test]
    fn test_settings_atomic_save_and_reload_roundtrip() {
        let dir = unique_test_dir("roundtrip");
        let path = dir.join("nested").join("settings.json");

        assert_eq!(load_settings(&path), SettingsLoadOutcome::Missing);

        let mut custom_tpl = ProtocolTemplate::generic_binary_example();
        custom_tpl.name = "产线电机控制帧".to_string();
        custom_tpl.header = vec![0xEB, 0x90];

        let mut macros = MacroLibrary::default_starter();
        macros.groups.push(MacroGroup {
            name: "电机调参".to_string(),
            commands: vec![MacroCommand {
                id: "motor-stop".to_string(),
                name: "紧急停机".to_string(),
                payload: "01 06 00 00 00 00".to_string(),
                mode: MacroSendMode::Hex,
                line_ending: MacroLineEnding::None,
                shortcut: Some("Alt+9".to_string()),
                note: "立即停止电机输出".to_string(),
            }],
        });

        let mut history = Vec::new();
        for idx in 0..(MAX_SEND_HISTORY + 10) {
            history.push(format!("CMD_{idx}"));
        }
        history.push("CMD_0".to_string()); // duplicate should be removed
        history.push("   ".to_string()); // blank should be removed

        let settings = AppSettings {
            schema_version: SETTINGS_SCHEMA_VERSION,
            theme_mode: ThemeMode::Dark,
            workspace_preset: WorkspacePreset::Oscilloscope,
            serial_config: SerialConfig {
                port_name: "COM7".to_string(),
                baud_rate: 921_600,
                data_bits: DataBits::Seven,
                parity: ParityMode::Even,
                stop_bits: StopBitsMode::Two,
                flow_control: FlowControlMode::HardwareRtsCts,
                initial_dtr: true,
                initial_rts: false,
            },
            protocol_kind: ProtocolKind::CustomTemplate,
            active_template: custom_tpl.clone(),
            terminal_display_mode: DisplayMode::Hex,
            terminal_show_timestamp: false,
            terminal_auto_scroll: false,
            send_mode: SendMode::Hex,
            send_line_ending: LineEnding::Lf,
            send_history: history,
            send_history_modes: vec![SendMode::Hex, SendMode::Ascii],
            macro_library: macros.clone(),
        };

        save_settings_atomic(&path, &settings).expect("initial atomic save");

        // Overwriting an existing settings file must also succeed atomically without leaving `.tmp` files
        let mut updated = settings.clone();
        updated.serial_config.baud_rate = 460_800;
        save_settings_atomic(&path, &updated).expect("atomic overwrite");

        let leftovers: Vec<_> = std::fs::read_dir(path.parent().expect("parent"))
            .expect("read settings dir")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "atomic save must not leave temporary files behind: {leftovers:?}"
        );

        let loaded = match load_settings(&path) {
            SettingsLoadOutcome::Loaded(s) => s,
            other => panic!("expected SettingsLoadOutcome::Loaded, got {other:?}"),
        };

        assert_eq!(loaded.schema_version, SETTINGS_SCHEMA_VERSION);
        assert_eq!(loaded.theme_mode, ThemeMode::Dark);
        assert_eq!(loaded.workspace_preset, WorkspacePreset::Oscilloscope);
        assert_eq!(loaded.serial_config.port_name, "COM7");
        assert_eq!(loaded.serial_config.baud_rate, 460_800);
        assert_eq!(loaded.serial_config.data_bits, DataBits::Seven);
        assert_eq!(loaded.serial_config.parity, ParityMode::Even);
        assert_eq!(loaded.serial_config.stop_bits, StopBitsMode::Two);
        assert_eq!(
            loaded.serial_config.flow_control,
            FlowControlMode::HardwareRtsCts
        );
        assert!(loaded.serial_config.initial_dtr);
        assert!(!loaded.serial_config.initial_rts);
        assert_eq!(loaded.protocol_kind, ProtocolKind::CustomTemplate);
        assert_eq!(loaded.active_template, custom_tpl);
        assert_eq!(loaded.terminal_display_mode, DisplayMode::Hex);
        assert!(!loaded.terminal_show_timestamp);
        assert!(!loaded.terminal_auto_scroll);
        assert_eq!(loaded.send_mode, SendMode::Hex);
        assert_eq!(loaded.send_line_ending, LineEnding::Lf);
        assert_eq!(loaded.send_history.len(), MAX_SEND_HISTORY);
        assert_eq!(loaded.send_history[0], "CMD_0");
        assert_eq!(loaded.send_history_modes.len(), MAX_SEND_HISTORY);
        assert_eq!(loaded.send_history_modes[0], SendMode::Hex);
        assert_eq!(loaded.send_history_modes[1], SendMode::Ascii);
        assert_eq!(loaded.macro_library, macros);

        remove_dir_if_exists(&dir);
    }

    #[test]
    fn test_settings_corrupt_json_and_oversized_file_fall_back_with_warning() {
        let dir = unique_test_dir("corrupt_oversized");
        std::fs::create_dir_all(&dir).expect("create test dir");

        // 1. Corrupt/half-written JSON must fall back gracefully with warning and NOT clobber the file
        let corrupt_path = dir.join("corrupt.json");
        let corrupt_payload = "{\"theme_mode\":\"Dark\", \"serial_config\": { broken";
        std::fs::write(&corrupt_path, corrupt_payload).expect("write corrupt JSON");

        match load_settings(&corrupt_path) {
            SettingsLoadOutcome::FallbackWithWarning { settings, warning } => {
                assert_eq!(settings, AppSettings::default());
                assert!(
                    warning.contains("JSON") || warning.contains("解析失败"),
                    "warning must explain JSON corruption: {warning}"
                );
            }
            other => panic!("expected FallbackWithWarning for corrupt JSON, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(&corrupt_path).expect("corrupt file must remain untouched"),
            corrupt_payload
        );

        // 2. Oversized file (> 4 MiB) must be rejected before JSON parsing and fall back with warning
        let huge_path = dir.join("oversized.json");
        let oversized_len =
            usize::try_from(MAX_SETTINGS_FILE_BYTES).expect("4 MiB fits in usize") + 64;
        std::fs::write(&huge_path, vec![b' '; oversized_len]).expect("write oversized file");

        match load_settings(&huge_path) {
            SettingsLoadOutcome::FallbackWithWarning { settings, warning } => {
                assert_eq!(settings, AppSettings::default());
                assert!(
                    warning.contains("上限") || warning.contains("大小"),
                    "warning must mention size guard: {warning}"
                );
            }
            other => panic!("expected FallbackWithWarning for oversized file, got {other:?}"),
        }

        remove_dir_if_exists(&dir);
    }

    #[test]
    fn test_settings_invalid_template_or_zero_baud_recovers_gracefully_with_warning() {
        let dir = unique_test_dir("semantic_recover");
        std::fs::create_dir_all(&dir).expect("create test dir");

        let path = dir.join("invalid_fields.json");
        let mut bad = AppSettings {
            theme_mode: ThemeMode::Dark,
            workspace_preset: WorkspacePreset::SerialOnly,
            ..AppSettings::default()
        };
        bad.serial_config.baud_rate = 0;
        bad.active_template.header.clear(); // invalid empty header
        bad.macro_library.version = 999; // invalid schema version

        let raw_json = serde_json::to_string_pretty(&bad).expect("serialize bad settings");
        std::fs::write(&path, raw_json).expect("write invalid settings");

        match load_settings(&path) {
            SettingsLoadOutcome::FallbackWithWarning { settings, warning } => {
                // Valid fields are preserved while invalid ones recover cleanly
                assert_eq!(settings.theme_mode, ThemeMode::Dark);
                assert_eq!(settings.workspace_preset, WorkspacePreset::SerialOnly);
                assert_eq!(settings.serial_config.baud_rate, 115_200);
                assert_eq!(settings.serial_config.validate(), Ok(()));
                assert_eq!(
                    settings.active_template,
                    ProtocolTemplate::generic_binary_example()
                );
                assert_eq!(settings.active_template.validate(), Ok(()));
                assert_eq!(settings.macro_library, MacroLibrary::default());
                assert_eq!(settings.macro_library.validate(), Ok(()));
                assert!(
                    warning.contains("波特率") && warning.contains("协议模板"),
                    "warning must report repaired baud & template: {warning}"
                );
            }
            other => panic!("expected FallbackWithWarning for invalid fields, got {other:?}"),
        }

        remove_dir_if_exists(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn test_encode_wide_path_and_replace_file_atomic_reject_embedded_nul() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt as _;

        let valid = Path::new(r"C:\BaudCraft\settings.json");
        let encoded = encode_wide_path(valid).expect("valid path must encode cleanly");
        assert_eq!(encoded.last(), Some(&0));
        assert!(
            !encoded[..encoded.len() - 1].contains(&0),
            "valid encoded path must not contain interior NULs"
        );

        let bad_os = OsString::from_wide(&[u16::from(b'a'), 0, u16::from(b'b')]);
        let bad_path = PathBuf::from(bad_os);
        let err = encode_wide_path(&bad_path).expect_err("embedded NUL must be rejected");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("embedded NUL"),
            "unexpected error: {err}"
        );

        // Both src and dst paths passed to replace_file_atomic must reject embedded NULs
        let err_src =
            replace_file_atomic(&bad_path, valid).expect_err("src embedded NUL must be rejected");
        assert_eq!(err_src.kind(), ErrorKind::InvalidInput);
        let err_dst =
            replace_file_atomic(valid, &bad_path).expect_err("dst embedded NUL must be rejected");
        assert_eq!(err_dst.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn test_settings_atomic_save_retries_on_stale_temp_collision() {
        let dir = unique_test_dir("temp_collision");
        std::fs::create_dir_all(&dir).expect("create collision test dir");
        let target = dir.join("collision_target.json");

        // Pre-seed several consecutive sequence slots so `create_new(true)` hits `AlreadyExists`
        // and exercises the bounded retry loop cleanly even alongside parallel tests.
        let base_seq = TEMP_FILE_SEQ.load(Ordering::Relaxed);
        let pid = std::process::id();
        for offset in 0..6u64 {
            let stale = dir.join(format!(
                "collision_target.json.tmp.{pid}.{}",
                base_seq + offset
            ));
            std::fs::write(&stale, b"stale").expect("seed stale temp file");
        }

        let expected = AppSettings {
            theme_mode: ThemeMode::Dark,
            ..AppSettings::default()
        };
        save_settings_atomic(&target, &expected)
            .expect("save_settings_atomic must retry past stale temp collisions");

        match load_settings(&target) {
            SettingsLoadOutcome::Loaded(reloaded) => assert_eq!(reloaded, expected),
            other => panic!("expected Loaded after collision retry, got {other:?}"),
        }

        remove_dir_if_exists(&dir);
    }

    #[test]
    fn test_settings_v050_json_without_send_history_modes_loads_cleanly() {
        let dir = unique_test_dir("v050_compat");
        std::fs::create_dir_all(&dir).expect("create compat dir");
        let path = dir.join("settings.json");

        // v0.5.0 JSON had `send_history` without `send_history_modes`
        let v050_json = r#"{
            "schema_version": 1,
            "send_mode": "Ascii",
            "send_line_ending": "CrLf",
            "send_history": ["AT+VER", "AT+RST"]
        }"#;
        std::fs::write(&path, v050_json).expect("write v0.5.0 settings");

        let loaded = match load_settings(&path) {
            SettingsLoadOutcome::Loaded(s) => s,
            other => panic!(
                "v0.5.0 settings without send_history_modes must load cleanly, got {other:?}"
            ),
        };
        assert_eq!(loaded.send_history, vec!["AT+VER", "AT+RST"]);
        assert_eq!(
            loaded.send_history_modes,
            vec![SendMode::Ascii, SendMode::Ascii]
        );

        remove_dir_if_exists(&dir);
    }
}
