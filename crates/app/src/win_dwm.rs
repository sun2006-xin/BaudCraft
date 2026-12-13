//! Windows 11 DWM titlebar synchronization (`DwmSetWindowAttribute`).
//!
//! Synchronizes native window non-client titlebar attributes (immersive dark mode, border,
//! caption background, and caption text colors) across the main window and all detached
//! secondary viewport windows on the GUI thread, preventing Windows 11 from rendering mismatched
//! or white-on-white titlebars at startup, on focus loss, or when detaching panels.

use crate::theme::ThemeMode;
#[cfg(windows)]
use crate::theme::ThemePalette;

/// Win32 `S_OK` HRESULT (`0x0000_0000`).
#[cfg(any(windows, test))]
const HRESULT_S_OK: i32 = 0;

/// Win32 `E_INVALIDARG` HRESULT (`0x8007_0057`), returned by Windows 10 for Win11-only DWM
/// color attributes (`DWMWA_BORDER_COLOR`, `DWMWA_CAPTION_COLOR`, `DWMWA_TEXT_COLOR`).
#[cfg(any(windows, test))]
const HRESULT_E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;

/// Outcome of a single `DwmSetWindowAttribute` call.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DwmSetOutcome {
    Applied,
    UnsupportedOnOs,
    Failed(i32),
}

#[cfg(any(windows, test))]
#[inline]
const fn classify_dwm_hresult(hr: i32, tolerate_win10_invalid_arg: bool) -> DwmSetOutcome {
    if hr >= HRESULT_S_OK {
        DwmSetOutcome::Applied
    } else if tolerate_win10_invalid_arg && hr == HRESULT_E_INVALIDARG {
        DwmSetOutcome::UnsupportedOnOs
    } else {
        DwmSetOutcome::Failed(hr)
    }
}

/// Encodes [`ThemeMode`] into a Win32 `LPARAM` immediate value (`0 = Light`, `1 = Dark`) so
/// `EnumThreadWindows` callbacks require no pointer dereferencing across the FFI boundary.
#[cfg(any(windows, test))]
#[inline]
const fn mode_to_lparam(mode: ThemeMode) -> isize {
    match mode {
        ThemeMode::Light => 0,
        ThemeMode::Dark => 1,
    }
}

/// Decodes a Win32 `LPARAM` immediate value produced by [`mode_to_lparam`].
#[cfg(any(windows, test))]
#[inline]
const fn mode_from_lparam(lparam: isize) -> ThemeMode {
    if lparam == 0 {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    }
}

/// Converts an `egui::Color32` into a Win32 `COLORREF` (`0x00BBGGRR` byte order).
#[must_use]
pub const fn rgb_to_colorref(color: egui::Color32) -> u32 {
    (color.r() as u32) | ((color.g() as u32) << 8) | ((color.b() as u32) << 16)
}

/// Extracts the Win32 `HWND` (as `isize`) from any `raw_window_handle::HasWindowHandle` provider
/// such as `eframe::CreationContext` or `eframe::Frame`.
#[cfg(windows)]
#[must_use]
pub fn extract_hwnd<H: raw_window_handle::HasWindowHandle>(handle_owner: &H) -> Option<isize> {
    let window_handle = handle_owner.window_handle().ok()?;
    match window_handle.as_raw() {
        raw_window_handle::RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

/// Non-Windows stub for [`extract_hwnd`].
#[cfg(not(windows))]
#[must_use]
pub fn extract_hwnd<H: raw_window_handle::HasWindowHandle>(_handle_owner: &H) -> Option<isize> {
    None
}

/// Synchronizes the native Windows titlebar dark mode, border, caption background, and text colors
/// for a single `HWND` with `mode`.
///
/// On Windows 11 (build 22000+), all four DWM attributes are applied explicitly so both focused
/// and unfocused titlebars maintain exact palette contrast. On Windows 10, `E_INVALIDARG` on
/// Win11-only attributes (34/35/36) is gracefully tolerated while `DWMWA_USE_IMMERSIVE_DARK_MODE`
/// remains active. On non-Windows platforms this is a no-op.
#[cfg(windows)]
pub fn sync_window_titlebar_theme(hwnd: isize, mode: ThemeMode) {
    if hwnd == 0 {
        return;
    }

    use windows_sys::Win32::Foundation::{BOOL, HWND};
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
        DwmSetWindowAttribute,
    };

    let palette = ThemePalette::for_mode(mode);
    let hwnd_ptr: HWND = hwnd as HWND;

    let apply_attr = |attr: i32,
                      name: &str,
                      value_ptr: *const core::ffi::c_void,
                      size: u32,
                      tolerate_win10: bool| {
        // SAFETY: `hwnd_ptr` is a non-null native Win32 HWND obtained from `raw-window-handle`
        // or `EnumThreadWindows`, and `value_ptr` points to a properly aligned stack variable of
        // `size` bytes matching the documented Win32 DWM attribute type (`BOOL` or `COLORREF`).
        let hr = unsafe { DwmSetWindowAttribute(hwnd_ptr, attr as u32, value_ptr, size) };
        match classify_dwm_hresult(hr, tolerate_win10) {
            DwmSetOutcome::Applied | DwmSetOutcome::UnsupportedOnOs => {}
            DwmSetOutcome::Failed(code) => {
                eprintln!(
                    "[baudcraft-app][win_dwm] DwmSetWindowAttribute({name}, mode={mode:?}) failed with HRESULT 0x{:08X}",
                    code as u32
                );
            }
        }
    };

    let dark_mode: BOOL = i32::from(mode.is_dark());
    apply_attr(
        DWMWA_USE_IMMERSIVE_DARK_MODE,
        "DWMWA_USE_IMMERSIVE_DARK_MODE",
        (&raw const dark_mode).cast(),
        size_of::<BOOL>() as u32,
        false,
    );

    let border_color: u32 = rgb_to_colorref(palette.border);
    apply_attr(
        DWMWA_BORDER_COLOR,
        "DWMWA_BORDER_COLOR",
        (&raw const border_color).cast(),
        size_of::<u32>() as u32,
        true,
    );

    let caption_color: u32 = rgb_to_colorref(palette.titlebar_bg);
    apply_attr(
        DWMWA_CAPTION_COLOR,
        "DWMWA_CAPTION_COLOR",
        (&raw const caption_color).cast(),
        size_of::<u32>() as u32,
        true,
    );

    let text_color: u32 = rgb_to_colorref(palette.titlebar_text);
    apply_attr(
        DWMWA_TEXT_COLOR,
        "DWMWA_TEXT_COLOR",
        (&raw const text_color).cast(),
        size_of::<u32>() as u32,
        true,
    );
}

/// Non-Windows no-op for [`sync_window_titlebar_theme`].
#[cfg(not(windows))]
pub fn sync_window_titlebar_theme(_hwnd: isize, _mode: ThemeMode) {}

#[cfg(windows)]
unsafe extern "system" fn enum_thread_window_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::BOOL {
    if !hwnd.is_null() {
        // SAFETY: `hwnd` is a valid top-level window handle passed by `EnumThreadWindows`.
        let visible = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd) };
        if visible != 0 {
            sync_window_titlebar_theme(hwnd as isize, mode_from_lparam(lparam));
        }
    }
    1
}

/// Synchronizes native Win11 DWM titlebar colors (attributes 20/34/35/36) for every visible
/// top-level window belonging to the current GUI thread (both the main window and any detached
/// secondary viewport windows).
#[cfg(windows)]
pub fn sync_current_thread_windows_titlebar_theme(mode: ThemeMode) {
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::EnumThreadWindows;

    // SAFETY: `GetCurrentThreadId` and `SetLastError` have no preconditions.
    let thread_id = unsafe { GetCurrentThreadId() };
    let lparam = mode_to_lparam(mode);
    // Reset the thread's last-error code so an empty window list (`GetLastError() == 0`)
    // can be distinguished cleanly from an actual Win32 enumeration failure.
    unsafe { SetLastError(0) };
    // SAFETY: `enum_thread_window_proc` is a valid `WNDENUMPROC` callback and `lparam` encodes
    // `ThemeMode` as an immediate integer (0 = Light, 1 = Dark), requiring no pointer dereference.
    let ok = unsafe { EnumThreadWindows(thread_id, Some(enum_thread_window_proc), lparam) };
    if ok == 0 {
        // SAFETY: `GetLastError` reads the calling thread's last-error code set by Win32.
        let last_error = unsafe { GetLastError() };
        if last_error != 0 {
            eprintln!(
                "[baudcraft-app][win_dwm] EnumThreadWindows(tid={thread_id}, mode={mode:?}) failed with Win32 error 0x{last_error:08X}"
            );
        }
    }
}

/// Non-Windows no-op for [`sync_current_thread_windows_titlebar_theme`].
#[cfg(not(windows))]
pub fn sync_current_thread_windows_titlebar_theme(_mode: ThemeMode) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rgb_to_win32_colorref_byte_order() {
        // Win32 COLORREF is 0x00BBGGRR: R=0x12, G=0x34, B=0x56 -> 0x00563412
        assert_eq!(
            rgb_to_colorref(egui::Color32::from_rgb(0x12, 0x34, 0x56)),
            0x0056_3412
        );
        assert_eq!(
            rgb_to_colorref(egui::Color32::from_rgb(0xFF, 0xFF, 0xFF)),
            0x00FF_FFFF
        );
        assert_eq!(
            rgb_to_colorref(egui::Color32::from_rgb(0x0F, 0x17, 0x2A)),
            0x002A_170F
        );
    }

    #[test]
    fn test_dwm_hresult_classification_distinguishes_win10_invalid_arg_from_unexpected_errors() {
        assert_eq!(
            classify_dwm_hresult(HRESULT_S_OK, false),
            DwmSetOutcome::Applied
        );
        assert_eq!(
            classify_dwm_hresult(HRESULT_S_OK, true),
            DwmSetOutcome::Applied
        );

        // Win11-only color attributes tolerate E_INVALIDARG on Windows 10
        assert_eq!(
            classify_dwm_hresult(HRESULT_E_INVALIDARG, true),
            DwmSetOutcome::UnsupportedOnOs
        );
        // Core immersive dark mode attribute treats E_INVALIDARG as a real failure
        assert_eq!(
            classify_dwm_hresult(HRESULT_E_INVALIDARG, false),
            DwmSetOutcome::Failed(HRESULT_E_INVALIDARG)
        );

        // Non-E_INVALIDARG failures (e.g. E_HANDLE = 0x80070006) are always surfaced as Failed
        let e_handle = 0x8007_0006_u32 as i32;
        assert_eq!(
            classify_dwm_hresult(e_handle, true),
            DwmSetOutcome::Failed(e_handle)
        );
    }

    #[test]
    fn test_sync_window_titlebar_theme_ignores_null_hwnd_safely() {
        sync_window_titlebar_theme(0, ThemeMode::Light);
        sync_window_titlebar_theme(0, ThemeMode::Dark);
    }

    #[test]
    fn test_theme_mode_lparam_roundtrip_and_thread_window_sync_is_safe_without_windows() {
        assert_eq!(
            mode_from_lparam(mode_to_lparam(ThemeMode::Light)),
            ThemeMode::Light
        );
        assert_eq!(
            mode_from_lparam(mode_to_lparam(ThemeMode::Dark)),
            ThemeMode::Dark
        );

        // Safe to invoke on a headless test thread with zero native HWNDs
        sync_current_thread_windows_titlebar_theme(ThemeMode::Light);
        sync_current_thread_windows_titlebar_theme(ThemeMode::Dark);
    }
}
