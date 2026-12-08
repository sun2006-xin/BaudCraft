use baudcraft_core::TransportError;

#[cfg(windows)]
use std::cell::UnsafeCell;
#[cfg(windows)]
use std::ffi::OsStr;
#[cfg(windows)]
use std::marker::PhantomData;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::{Arc, Mutex, PoisonError};

#[cfg(windows)]
use baudcraft_core::{
    DataBits, FlowControlMode, ParityMode, SerialConfig, SerialControl, StopBitsMode,
    TransportCanceller, TransportReader, TransportWriter,
};

#[cfg(windows)]
use crate::TransportParts;

// Standard Win32 system error codes defined platform-independently so classification
// logic and its unit tests compile and run identically on every target OS.
const WIN32_ERROR_INVALID_FUNCTION: u32 = 1;
const WIN32_ERROR_FILE_NOT_FOUND: u32 = 2;
const WIN32_ERROR_PATH_NOT_FOUND: u32 = 3;
const WIN32_ERROR_ACCESS_DENIED: u32 = 5;
const WIN32_ERROR_INVALID_HANDLE: u32 = 6;
const WIN32_ERROR_BAD_UNIT: u32 = 20;
const WIN32_ERROR_NOT_READY: u32 = 21;
const WIN32_ERROR_BAD_COMMAND: u32 = 22;
const WIN32_ERROR_GEN_FAILURE: u32 = 31;
const WIN32_ERROR_SHARING_VIOLATION: u32 = 32;
const WIN32_ERROR_NOT_SUPPORTED: u32 = 50;
const WIN32_ERROR_DEV_NOT_EXIST: u32 = 55;
const WIN32_ERROR_INVALID_PARAMETER: u32 = 87;
const WIN32_ERROR_BUSY: u32 = 170;
const WIN32_ERROR_NO_SUCH_DEVICE: u32 = 433;
const WIN32_ERROR_OPERATION_ABORTED: u32 = 995;
const WIN32_ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;
const WIN32_ERROR_PRIVILEGE_NOT_HELD: u32 = 1314;
const WIN32_ERROR_DEVICE_REMOVED: u32 = 1617;

/// Maximum wait time in milliseconds when an overlapped read finds an empty RX FIFO.
pub const READ_IDLE_TIMEOUT_MS: u32 = 15;

/// Number of consecutive 15ms empty read timeouts (~450ms total) before executing
/// `ClearCommError` to detect silent phantom USB-UART handles.
pub const PHANTOM_PROBE_IDLE_THRESHOLD: u32 = 30;

/// Per-byte write timeout multiplier in milliseconds (protects slow 1200/9600 bps large frames).
pub const WRITE_TIMEOUT_MULTIPLIER_MS: u32 = 10;

/// Constant write timeout allowance in milliseconds.
pub const WRITE_TIMEOUT_CONSTANT_MS: u32 = 500;

/// Normalizes a Windows COM port identifier (including `COM10`..`COM256` and virtual port names)
/// into the Win32 device namespace (`\\.\COMx`).
#[must_use]
pub fn normalize_com_path(port_name: &str) -> String {
    let trimmed = port_name.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with(r"\\.\") || trimmed.starts_with(r"\\?\") {
        trimmed.to_string()
    } else {
        format!(r"\\.\{trimmed}")
    }
}

/// Classifies a Win32 `GetLastError()` value into a domain [`TransportError`], taking into
/// account whether the port is already open (`is_connected == true`) or in the initial open phase.
#[must_use]
pub fn classify_win32_serial_error(is_connected: bool, code: u32) -> TransportError {
    if code == WIN32_ERROR_INVALID_PARAMETER {
        return TransportError::UnsupportedBaudRate(0);
    }
    if code == WIN32_ERROR_PRIVILEGE_NOT_HELD {
        return TransportError::PermissionDenied;
    }

    if is_connected {
        match code {
            WIN32_ERROR_FILE_NOT_FOUND
            | WIN32_ERROR_PATH_NOT_FOUND
            | WIN32_ERROR_ACCESS_DENIED
            | WIN32_ERROR_INVALID_HANDLE
            | WIN32_ERROR_BAD_UNIT
            | WIN32_ERROR_NOT_READY
            | WIN32_ERROR_BAD_COMMAND
            | WIN32_ERROR_GEN_FAILURE
            | WIN32_ERROR_DEV_NOT_EXIST
            | WIN32_ERROR_NO_SUCH_DEVICE
            | WIN32_ERROR_OPERATION_ABORTED
            | WIN32_ERROR_DEVICE_NOT_CONNECTED
            | WIN32_ERROR_DEVICE_REMOVED => TransportError::Disconnected(format!(
                "Win32 serial device disconnected (error code {code})"
            )),
            _ => TransportError::Io(format!(
                "Win32 serial I/O failure while connected (error code {code})"
            )),
        }
    } else {
        match code {
            WIN32_ERROR_FILE_NOT_FOUND
            | WIN32_ERROR_PATH_NOT_FOUND
            | WIN32_ERROR_DEV_NOT_EXIST
            | WIN32_ERROR_NO_SUCH_DEVICE
            | WIN32_ERROR_DEVICE_NOT_CONNECTED
            | WIN32_ERROR_DEVICE_REMOVED => TransportError::PortNotFound,
            WIN32_ERROR_ACCESS_DENIED | WIN32_ERROR_SHARING_VIOLATION | WIN32_ERROR_BUSY => {
                TransportError::PortBusy
            }
            _ => TransportError::Io(format!(
                "failed to open Win32 serial port (error code {code})"
            )),
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::Devices::Communication::{
        CLRDTR, CLRRTS, COMMTIMEOUTS, COMSTAT, ClearCommError, DCB, EVENPARITY, EscapeCommFunction,
        GetCommState, NOPARITY, ODDPARITY, ONESTOPBIT, PURGE_RXABORT, PURGE_RXCLEAR, PURGE_TXABORT,
        PURGE_TXCLEAR, PurgeComm, SETDTR, SETRTS, SetCommState, SetCommTimeouts, SetupComm,
        TWOSTOPBITS,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, ReadFile,
        WriteFile,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects,
    };

    // Win32 winbase.h DCB fDtrControl / fRtsControl 2-bit field constants.
    pub(crate) const DTR_CONTROL_DISABLE: u32 = 0x00;
    pub(crate) const DTR_CONTROL_ENABLE: u32 = 0x01;
    pub(crate) const RTS_CONTROL_DISABLE: u32 = 0x00;
    pub(crate) const RTS_CONTROL_ENABLE: u32 = 0x01;
    pub(crate) const RTS_CONTROL_HANDSHAKE: u32 = 0x02;

    const DRIVER_QUEUE_BYTES: u32 = 64 * 1024;
    const MAX_IO_CHUNK_BYTES: usize = 64 * 1024;
    const XON_CHAR_DC1: i8 = 0x11;
    const XOFF_CHAR_DC3: i8 = 0x13;

    // DCB._bitfield bit offsets per Win32 MSVC struct _DCB ABI layout.
    const BIT_FBINARY: u32 = 0;
    const BIT_FPARITY: u32 = 1;
    const BIT_FOUTX_CTS_FLOW: u32 = 2;
    const BIT_FOUTX_DSR_FLOW: u32 = 3;
    const SHIFT_FDTR_CONTROL: u32 = 4; // 2 bits (4..=5)
    const BIT_FDSR_SENSITIVITY: u32 = 6;
    const BIT_FOUTX: u32 = 8;
    const BIT_FINX: u32 = 9;
    const BIT_FERROR_CHAR: u32 = 10;
    const BIT_FNULL: u32 = 11;
    const SHIFT_FRTS_CONTROL: u32 = 12; // 2 bits (12..=13)
    const BIT_FABORT_ON_ERROR: u32 = 14;

    #[inline]
    fn set_dcb_flag(dcb: &mut DCB, bit: u32, enabled: bool) {
        if enabled {
            dcb._bitfield |= 1u32 << bit;
        } else {
            dcb._bitfield &= !(1u32 << bit);
        }
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn get_dcb_flag(dcb: &DCB, bit: u32) -> bool {
        (dcb._bitfield & (1u32 << bit)) != 0
    }

    #[inline]
    fn set_dcb_two_bit(dcb: &mut DCB, shift: u32, value: u32) {
        dcb._bitfield = (dcb._bitfield & !(0b11u32 << shift)) | ((value & 0b11u32) << shift);
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn get_dcb_dtr_control(dcb: &DCB) -> u32 {
        (dcb._bitfield >> SHIFT_FDTR_CONTROL) & 0b11
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn get_dcb_rts_control(dcb: &DCB) -> u32 {
        (dcb._bitfield >> SHIFT_FRTS_CONTROL) & 0b11
    }

    /// Sanitizes driver-populated [`DCB`] fields that can cause `SetCommState` to reject
    /// an otherwise valid configuration with `ERROR_INVALID_PARAMETER (87)`:
    /// - Win32 requires `wReserved == 0` (some USB-UART drivers leave non-zero reserved bytes).
    /// - Win32 rejects `XonChar == XoffChar` even when software flow control is disabled.
    pub(crate) fn sanitize_dcb_for_set_comm_state(dcb: &mut DCB) {
        dcb.wReserved = 0;
        if dcb.XonChar == dcb.XoffChar {
            dcb.XonChar = XON_CHAR_DC1;
            dcb.XoffChar = XOFF_CHAR_DC3;
        }
    }

    /// Updates baud rate and preserves active DTR/RTS policy on a driver-returned [`DCB`],
    /// sanitizing `wReserved` and `XonChar`/`XoffChar` before calling `SetCommState`.
    pub(crate) fn apply_baud_rate_to_dcb(
        dcb: &mut DCB,
        baud: u32,
        flow_control: FlowControlMode,
        dtr: bool,
        rts: bool,
    ) {
        dcb.DCBlength = std::mem::size_of::<DCB>() as u32;
        dcb.BaudRate = baud;
        set_dcb_two_bit(
            dcb,
            SHIFT_FDTR_CONTROL,
            if dtr {
                DTR_CONTROL_ENABLE
            } else {
                DTR_CONTROL_DISABLE
            },
        );
        if flow_control == FlowControlMode::HardwareRtsCts {
            set_dcb_two_bit(dcb, SHIFT_FRTS_CONTROL, RTS_CONTROL_HANDSHAKE);
        } else {
            set_dcb_two_bit(
                dcb,
                SHIFT_FRTS_CONTROL,
                if rts {
                    RTS_CONTROL_ENABLE
                } else {
                    RTS_CONTROL_DISABLE
                },
            );
        }
        sanitize_dcb_for_set_comm_state(dcb);
    }

    /// Populates a Win32 [`DCB`] in-place from [`SerialConfig`], writing `fDtrControl` and
    /// `fRtsControl` in the same pass before `SetCommState` so opening a port never produces
    /// a transient DTR/RTS pulse that could reset ESP32/STM32 auto-reset circuits.
    pub(crate) fn apply_config_to_dcb(
        dcb: &mut DCB,
        config: &SerialConfig,
    ) -> Result<(), TransportError> {
        config.validate()?;

        dcb.DCBlength = std::mem::size_of::<DCB>() as u32;
        dcb.BaudRate = config.baud_rate;
        dcb.ByteSize = match config.data_bits {
            DataBits::Five => 5,
            DataBits::Six => 6,
            DataBits::Seven => 7,
            DataBits::Eight => 8,
        };

        match config.parity {
            ParityMode::None => {
                dcb.Parity = NOPARITY;
                set_dcb_flag(dcb, BIT_FPARITY, false);
            }
            ParityMode::Odd => {
                dcb.Parity = ODDPARITY;
                set_dcb_flag(dcb, BIT_FPARITY, true);
            }
            ParityMode::Even => {
                dcb.Parity = EVENPARITY;
                set_dcb_flag(dcb, BIT_FPARITY, true);
            }
        }

        dcb.StopBits = match config.stop_bits {
            StopBitsMode::One => ONESTOPBIT,
            StopBitsMode::Two => TWOSTOPBITS,
        };

        // Win32 requires fBinary = TRUE; also disable null-byte stripping and error-abort stalls.
        set_dcb_flag(dcb, BIT_FBINARY, true);
        set_dcb_flag(dcb, BIT_FOUTX_DSR_FLOW, false);
        set_dcb_flag(dcb, BIT_FDSR_SENSITIVITY, false);
        set_dcb_flag(dcb, BIT_FERROR_CHAR, false);
        set_dcb_flag(dcb, BIT_FNULL, false);
        set_dcb_flag(dcb, BIT_FABORT_ON_ERROR, false);

        let dtr_mode = if config.initial_dtr {
            DTR_CONTROL_ENABLE
        } else {
            DTR_CONTROL_DISABLE
        };
        set_dcb_two_bit(dcb, SHIFT_FDTR_CONTROL, dtr_mode);

        match config.flow_control {
            FlowControlMode::HardwareRtsCts => {
                set_dcb_flag(dcb, BIT_FOUTX_CTS_FLOW, true);
                set_dcb_two_bit(dcb, SHIFT_FRTS_CONTROL, RTS_CONTROL_HANDSHAKE);
                set_dcb_flag(dcb, BIT_FOUTX, false);
                set_dcb_flag(dcb, BIT_FINX, false);
            }
            FlowControlMode::SoftwareXonXoff => {
                set_dcb_flag(dcb, BIT_FOUTX_CTS_FLOW, false);
                let rts_mode = if config.initial_rts {
                    RTS_CONTROL_ENABLE
                } else {
                    RTS_CONTROL_DISABLE
                };
                set_dcb_two_bit(dcb, SHIFT_FRTS_CONTROL, rts_mode);
                set_dcb_flag(dcb, BIT_FOUTX, true);
                set_dcb_flag(dcb, BIT_FINX, true);
                dcb.XonChar = XON_CHAR_DC1;
                dcb.XoffChar = XOFF_CHAR_DC3;
            }
            FlowControlMode::None => {
                set_dcb_flag(dcb, BIT_FOUTX_CTS_FLOW, false);
                let rts_mode = if config.initial_rts {
                    RTS_CONTROL_ENABLE
                } else {
                    RTS_CONTROL_DISABLE
                };
                set_dcb_two_bit(dcb, SHIFT_FRTS_CONTROL, rts_mode);
                set_dcb_flag(dcb, BIT_FOUTX, false);
                set_dcb_flag(dcb, BIT_FINX, false);
            }
        }

        sanitize_dcb_for_set_comm_state(dcb);

        Ok(())
    }

    #[must_use]
    pub(crate) const fn build_comm_timeouts() -> COMMTIMEOUTS {
        COMMTIMEOUTS {
            ReadIntervalTimeout: u32::MAX,
            ReadTotalTimeoutMultiplier: u32::MAX,
            ReadTotalTimeoutConstant: READ_IDLE_TIMEOUT_MS,
            WriteTotalTimeoutMultiplier: WRITE_TIMEOUT_MULTIPLIER_MS,
            WriteTotalTimeoutConstant: WRITE_TIMEOUT_CONSTANT_MS,
        }
    }

    /// RAII wrapper exclusively for `CreateFileW` handles whose invalid sentinel is
    /// `INVALID_HANDLE_VALUE` (`-1isize`) rather than `NULL` (`0`).
    pub(crate) struct CommHandle(HANDLE);

    // SAFETY: A Win32 handle opened with `FILE_FLAG_OVERLAPPED` permits concurrent full-duplex
    // `ReadFile` and `WriteFile` operations across threads provided each operation uses a distinct
    // `OVERLAPPED` structure and dedicated `Event` object. Control operations serialize `DCB`
    // read-modify-write via an explicit `Mutex`, and `Arc<CommHandle>` guarantees `CloseHandle`
    // is never invoked while any thread still holds a reference to the handle.
    unsafe impl Send for CommHandle {}
    // SAFETY: See `Send` safety rationale above.
    unsafe impl Sync for CommHandle {}

    impl CommHandle {
        pub(crate) fn open_overlapped(device_path: &str) -> Result<Self, TransportError> {
            if device_path.is_empty() {
                return Err(TransportError::PortNotFound);
            }
            if device_path.contains('\0') {
                return Err(TransportError::Io(
                    "invalid Win32 device path: embedded NUL character is not permitted"
                        .to_string(),
                ));
            }
            let wide_path: Vec<u16> = OsStr::new(device_path)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            // SAFETY: `wide_path` is freshly encoded from a NUL-free `&str` with an explicit
            // trailing NUL terminator and kept alive for the `CreateFileW` call; optional pointer
            // arguments (`lpSecurityAttributes`, `hTemplateFile`) are null as documented.
            let raw = unsafe {
                CreateFileW(
                    wide_path.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0, // exclusive access required for Win32 COM devices
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                    std::ptr::null_mut(),
                )
            };

            if raw == INVALID_HANDLE_VALUE || raw.is_null() {
                // SAFETY: `GetLastError` reads the calling thread's TEB error slot immediately
                // after `CreateFileW` failed without any intervening Win32 calls.
                let err = unsafe { GetLastError() };
                return Err(classify_win32_serial_error(false, err));
            }

            Ok(Self(raw))
        }

        #[cfg(test)]
        pub(crate) fn from_raw_file_handle(raw: HANDLE) -> Result<Self, TransportError> {
            if raw == INVALID_HANDLE_VALUE || raw.is_null() {
                // SAFETY: Reading thread-local Win32 error code immediately after handle creation failure.
                let err = unsafe { GetLastError() };
                return Err(classify_win32_serial_error(false, err));
            }
            Ok(Self(raw))
        }

        #[inline]
        pub(crate) fn raw(&self) -> HANDLE {
            self.0
        }
    }

    impl Drop for CommHandle {
        fn drop(&mut self) {
            // SAFETY: `self.0` was validated against `INVALID_HANDLE_VALUE` and `NULL` at construction
            // and is uniquely dropped once the final `Arc<CommHandle>` reference is released, meaning
            // no concurrent I/O calls can still be using `self.0`. Calling `CancelIoEx` with a null
            // `lpOverlapped` aborts any residual driver IRPs before `CloseHandle` releases the handle.
            unsafe {
                let _ = CancelIoEx(self.0, std::ptr::null());
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// RAII wrapper exclusively for `CreateEventW` handles whose failure return value is `NULL` (`0`).
    pub(crate) struct ManualResetEvent(HANDLE);

    // SAFETY: Win32 Event kernel objects are thread-safe synchronization primitives (`SetEvent`,
    // `ResetEvent`, `WaitForSingleObject`, `WaitForMultipleObjects` are safe across threads), and
    // `CloseHandle` runs only when `ManualResetEvent` is dropped.
    unsafe impl Send for ManualResetEvent {}
    // SAFETY: See `Send` safety rationale above.
    unsafe impl Sync for ManualResetEvent {}

    impl ManualResetEvent {
        pub(crate) fn new(initial_state: bool) -> Result<Self, TransportError> {
            // SAFETY: Passing null security attributes and null name creates an unnamed,
            // process-private manual-reset event object (`bManualReset = 1`).
            let raw = unsafe {
                CreateEventW(
                    std::ptr::null(),
                    1,
                    i32::from(initial_state),
                    std::ptr::null(),
                )
            };

            // `CreateEventW` returns NULL (0) on failure, NEVER `INVALID_HANDLE_VALUE`.
            if raw.is_null() {
                // SAFETY: Reading thread-local Win32 error code immediately after `CreateEventW` failed.
                let err = unsafe { GetLastError() };
                return Err(TransportError::Io(format!(
                    "CreateEventW failed (Win32 error {err})"
                )));
            }

            Ok(Self(raw))
        }

        #[inline]
        pub(crate) fn raw(&self) -> HANDLE {
            self.0
        }

        pub(crate) fn reset(&self) -> Result<(), TransportError> {
            // SAFETY: `self.0` is a valid manual-reset event handle owned by `self`.
            let ok = unsafe { ResetEvent(self.0) };
            if ok == 0 {
                // SAFETY: Reading thread-local Win32 error code immediately after `ResetEvent` failed.
                let err = unsafe { GetLastError() };
                return Err(TransportError::Io(format!(
                    "ResetEvent failed (Win32 error {err})"
                )));
            }
            Ok(())
        }

        pub(crate) fn set(&self) -> Result<(), TransportError> {
            // SAFETY: `self.0` is a valid manual-reset event handle owned by `self`.
            let ok = unsafe { SetEvent(self.0) };
            if ok == 0 {
                // SAFETY: Reading thread-local Win32 error code immediately after `SetEvent` failed.
                let err = unsafe { GetLastError() };
                return Err(TransportError::Io(format!(
                    "SetEvent failed (Win32 error {err})"
                )));
            }
            Ok(())
        }
    }

    impl Drop for ManualResetEvent {
        fn drop(&mut self) {
            // SAFETY: `self.0` is guaranteed non-null from `ManualResetEvent::new` and closed once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// Stack-lifetime guard enforcing the Win32 Overlapped DMA safety invariant:
    /// once `ReadFile` or `WriteFile` returns `ERROR_IO_PENDING`, the enclosing stack frame
    /// MUST NOT return or unwind until the kernel IRP referencing both the `OVERLAPPED` block
    /// and the caller's byte buffer has completely finished (via normal completion or
    /// `CancelIoEx` + blocking `GetOverlappedResult(..., bWait = TRUE)`).
    ///
    /// Holds the single raw pointer derived from `UnsafeCell<OVERLAPPED>::get()` rather than
    /// `&'a OVERLAPPED` so no immutable Rust reference aliases memory asynchronously mutated
    /// by the Windows kernel (`Internal` / `InternalHigh`) while the IRP is pending.
    struct PendingIoGuard<'a> {
        handle: HANDLE,
        overlapped: *mut OVERLAPPED,
        active: bool,
        _marker: PhantomData<&'a mut OVERLAPPED>,
    }

    impl<'a> PendingIoGuard<'a> {
        /// Arms the guard for an in-flight overlapped IRP.
        ///
        /// # Safety
        /// - `overlapped` MUST be the raw pointer derived from `owner.get()` prior to initiating
        ///   the overlapped Win32 call, and `owner` MUST be declared earlier in the same stack
        ///   frame so LIFO drop order drains the kernel IRP before `owner` is popped.
        /// - `handle` MUST remain open for the entire lifetime `'a`.
        #[inline]
        unsafe fn arm(
            handle: HANDLE,
            overlapped: *mut OVERLAPPED,
            owner: &'a UnsafeCell<OVERLAPPED>,
        ) -> Self {
            debug_assert!(std::ptr::eq(overlapped, owner.get()));
            let _ = owner;
            Self {
                handle,
                overlapped,
                active: true,
                _marker: PhantomData,
            }
        }

        #[inline]
        fn disarm(&mut self) {
            self.active = false;
        }

        fn cancel_and_drain(&mut self) {
            if self.active {
                let mut transferred = 0u32;
                // SAFETY: `self.handle` remains valid via the caller's `Arc<CommHandle>`, and
                // `self.overlapped` points into the caller's stack-pinned `UnsafeCell<OVERLAPPED>`
                // declared prior to `PendingIoGuard` (Rust drops locals in reverse declaration
                // order, so both the `OVERLAPPED` block and the caller's slice argument are still
                // live). Passing `bWait = 1` blocks until the kernel driver releases all
                // references to `self.overlapped` and the data buffer, and `cast_const()` avoids
                // forming any `&OVERLAPPED` reference while kernel writes may still be in flight.
                unsafe {
                    let _ = CancelIoEx(self.handle, self.overlapped.cast_const());
                    let _ = GetOverlappedResult(
                        self.handle,
                        self.overlapped.cast_const(),
                        &mut transferred,
                        1,
                    );
                }
                self.active = false;
            }
        }
    }

    impl Drop for PendingIoGuard<'_> {
        fn drop(&mut self) {
            self.cancel_and_drain();
        }
    }

    fn classify_unexpected_wait_status(
        op: &str,
        wait_status: u32,
        wait_failed_err: Option<u32>,
    ) -> TransportError {
        if let Some(err) = wait_failed_err {
            classify_win32_serial_error(true, err)
        } else {
            TransportError::Io(format!(
                "WaitForMultipleObjects returned unexpected status 0x{wait_status:08X} during Win32 serial {op}"
            ))
        }
    }

    /// Evaluates a `PurgeComm` failure `GetLastError()` code during port open.
    ///
    /// Fails fast on any device-disconnect error so a surprise-removed handle is never handed to
    /// the session engine, while tolerating known non-fatal codes that virtual serial drivers
    /// (e.g. `com0com`, Bluetooth SPP, minimal CDC-ACM shims) return when FIFO purge is unsupported.
    pub(crate) fn check_purge_comm_error(err: u32) -> Result<(), TransportError> {
        match err {
            // Virtual COM drivers may not implement the purge IOCTL and return
            // ERROR_INVALID_FUNCTION (1) or ERROR_NOT_SUPPORTED (50) on a healthy handle.
            WIN32_ERROR_INVALID_FUNCTION | WIN32_ERROR_NOT_SUPPORTED => Ok(()),
            _ => {
                let classified = classify_win32_serial_error(true, err);
                if matches!(classified, TransportError::Disconnected(_)) {
                    return Err(classified);
                }
                Ok(())
            }
        }
    }

    fn probe_handle_alive(handle: HANDLE) -> Result<(), TransportError> {
        let mut comm_errors: u32 = 0;
        // SAFETY: `COMSTAT` is a plain C struct of POD integer fields (`#[repr(C)]`), so all-zeros
        // is a valid initial bit pattern.
        let mut stat: COMSTAT = unsafe { std::mem::zeroed() };
        // SAFETY: `handle` is a valid open serial `HANDLE` and output pointers reference valid stack locals.
        let ok = unsafe { ClearCommError(handle, &mut comm_errors, &mut stat) };
        if ok == 0 {
            // SAFETY: Reading thread-local Win32 error code immediately after `ClearCommError` failed.
            let err = unsafe { GetLastError() };
            return Err(classify_win32_serial_error(true, err));
        }
        Ok(())
    }

    pub(crate) struct WinSerialCanceller {
        comm: Arc<CommHandle>,
        cancel_event: ManualResetEvent,
        cancelled: AtomicBool,
    }

    impl WinSerialCanceller {
        pub(crate) fn new(comm: Arc<CommHandle>, cancel_event: ManualResetEvent) -> Self {
            Self {
                comm,
                cancel_event,
                cancelled: AtomicBool::new(false),
            }
        }

        #[inline]
        pub(crate) fn is_cancelled(&self) -> bool {
            self.cancelled.load(Ordering::Acquire)
        }

        #[inline]
        pub(crate) fn cancel_event_raw(&self) -> HANDLE {
            self.cancel_event.raw()
        }
    }

    impl TransportCanceller for WinSerialCanceller {
        fn cancel(&self) {
            self.cancelled.store(true, Ordering::Release);
            let _ = self.cancel_event.set();
            // SAFETY: `self.comm` keeps the underlying `HANDLE` alive for the duration of `CancelIoEx`.
            // Passing `null()` cancels all pending overlapped operations on this file handle across threads.
            unsafe {
                let _ = CancelIoEx(self.comm.raw(), std::ptr::null());
            }
        }
    }

    pub(crate) struct WinSerialReader {
        comm: Arc<CommHandle>,
        read_event: ManualResetEvent,
        canceller: Arc<WinSerialCanceller>,
        consecutive_idle_timeouts: u32,
    }

    impl WinSerialReader {
        pub(crate) fn new(
            comm: Arc<CommHandle>,
            read_event: ManualResetEvent,
            canceller: Arc<WinSerialCanceller>,
        ) -> Self {
            Self {
                comm,
                read_event,
                canceller,
                consecutive_idle_timeouts: 0,
            }
        }
    }

    impl TransportReader for WinSerialReader {
        fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
            if self.canceller.is_cancelled() {
                return Err(TransportError::Disconnected(
                    "Win32 serial read cancelled".to_string(),
                ));
            }
            if buf.is_empty() {
                return Ok(0);
            }

            self.read_event.reset()?;

            // IMPORTANT: `overlapped` MUST be declared before `PendingIoGuard` so that on any
            // scope exit `PendingIoGuard::drop` drains kernel I/O before `overlapped` is popped.
            // Wrapping in `UnsafeCell` ensures kernel asynchronous writes to `Internal` /
            // `InternalHigh` never violate Rust's aliasing rules; no `&OVERLAPPED` is ever formed.
            // SAFETY: `OVERLAPPED` is a `#[repr(C)]` POD/pointer struct for which zero-initialization
            // is the canonical Win32 initialization state prior to setting `hEvent`.
            let overlapped = {
                let mut raw: OVERLAPPED = unsafe { std::mem::zeroed() };
                raw.hEvent = self.read_event.raw();
                UnsafeCell::new(raw)
            };
            let ov_ptr: *mut OVERLAPPED = overlapped.get();

            let to_read = buf.len().min(MAX_IO_CHUNK_BYTES) as u32;
            let mut transferred = 0u32;

            // SAFETY: `self.comm.raw()` is a valid overlapped handle; `buf.as_mut_ptr()` is valid
            // for `to_read` writable bytes (`to_read <= buf.len()`); `lpNumberOfBytesRead` is null
            // per Win32 overlapped `ReadFile` rules; `ov_ptr` points to `overlapped` pinned on
            // this stack frame until the IRP completes or is synchronously cancelled and drained.
            let read_ok = unsafe {
                ReadFile(
                    self.comm.raw(),
                    buf.as_mut_ptr(),
                    to_read,
                    std::ptr::null_mut(),
                    ov_ptr,
                )
            };

            if read_ok != 0 {
                // Completed synchronously; retrieve authoritative byte count from OVERLAPPED block.
                // SAFETY: `ReadFile` succeeded synchronously; `ov_ptr` holds completed status.
                let ov_ok = unsafe {
                    GetOverlappedResult(self.comm.raw(), ov_ptr.cast_const(), &mut transferred, 0)
                };
                if ov_ok == 0 {
                    // SAFETY: Reading thread-local Win32 error immediately after `GetOverlappedResult` failed.
                    let err = unsafe { GetLastError() };
                    return Err(classify_win32_serial_error(true, err));
                }
            } else {
                // SAFETY: Reading thread-local Win32 error immediately after `ReadFile` returned FALSE.
                let err = unsafe { GetLastError() };
                if err != ERROR_IO_PENDING {
                    return Err(classify_win32_serial_error(true, err));
                }

                // SAFETY: `overlapped` is declared prior to `pending_guard` in this stack frame,
                // `ov_ptr` came from `overlapped.get()`, and `self.comm` keeps the handle live.
                let mut pending_guard =
                    unsafe { PendingIoGuard::arm(self.comm.raw(), ov_ptr, &overlapped) };
                let wait_handles = [self.read_event.raw(), self.canceller.cancel_event_raw()];

                // SAFETY: Both handles in `wait_handles` are live manual-reset event objects owned
                // by `self.read_event` and `self.canceller` respectively (`ncount = 2`).
                let wait_status =
                    unsafe { WaitForMultipleObjects(2, wait_handles.as_ptr(), 0, INFINITE) };

                if wait_status == WAIT_OBJECT_0 {
                    // `read_event` signaled: kernel completed, timed out, or aborted the IRP.
                    // SAFETY: `ov_ptr` is the single raw pointer to `overlapped` and `bWait = 1`
                    // guarantees kernel completion before disarming `pending_guard`.
                    let ov_ok = unsafe {
                        GetOverlappedResult(
                            self.comm.raw(),
                            ov_ptr.cast_const(),
                            &mut transferred,
                            1,
                        )
                    };
                    pending_guard.disarm();

                    if ov_ok == 0 {
                        // SAFETY: Reading thread-local Win32 error immediately after `GetOverlappedResult` failed.
                        let ov_err = unsafe { GetLastError() };
                        return Err(classify_win32_serial_error(true, ov_err));
                    }
                    if self.canceller.is_cancelled() {
                        return Err(TransportError::Disconnected(
                            "Win32 serial read cancelled".to_string(),
                        ));
                    }
                } else {
                    // `cancel_event` signaled (`WAIT_OBJECT_0 + 1`), `WAIT_FAILED`, or an
                    // unexpected wait status (`WAIT_ABANDONED_*`, etc.): MUST cancel this specific
                    // OVERLAPPED and block until kernel finishes before returning!
                    // Per MSDN contract, `GetLastError()` is ONLY valid when `wait_status == WAIT_FAILED`.
                    let wait_failed_err = if wait_status == WAIT_FAILED {
                        // SAFETY: `WaitForMultipleObjects` returned `WAIT_FAILED`; capture the
                        // thread-local Win32 error before `cancel_and_drain` invokes Win32 APIs.
                        Some(unsafe { GetLastError() })
                    } else {
                        None
                    };
                    pending_guard.cancel_and_drain();

                    if self.canceller.is_cancelled() {
                        return Err(TransportError::Disconnected(
                            "Win32 serial read cancelled".to_string(),
                        ));
                    }
                    return Err(classify_unexpected_wait_status(
                        "read",
                        wait_status,
                        wait_failed_err,
                    ));
                }
            }

            if self.canceller.is_cancelled() {
                return Err(TransportError::Disconnected(
                    "Win32 serial read cancelled".to_string(),
                ));
            }

            if transferred > 0 {
                self.consecutive_idle_timeouts = 0;
                Ok(transferred as usize)
            } else {
                self.consecutive_idle_timeouts = self.consecutive_idle_timeouts.saturating_add(1);
                if self.consecutive_idle_timeouts >= PHANTOM_PROBE_IDLE_THRESHOLD {
                    self.consecutive_idle_timeouts = 0;
                    probe_handle_alive(self.comm.raw())?;
                }
                Ok(0)
            }
        }

        fn cancel(&self) {
            self.canceller.cancel();
        }

        fn canceller(&self) -> Arc<dyn TransportCanceller> {
            Arc::clone(&self.canceller) as Arc<dyn TransportCanceller>
        }
    }

    pub(crate) struct WinSerialWriter {
        comm: Arc<CommHandle>,
        write_event: ManualResetEvent,
        canceller: Arc<WinSerialCanceller>,
    }

    impl WinSerialWriter {
        pub(crate) fn new(
            comm: Arc<CommHandle>,
            write_event: ManualResetEvent,
            canceller: Arc<WinSerialCanceller>,
        ) -> Self {
            Self {
                comm,
                write_event,
                canceller,
            }
        }
    }

    impl TransportWriter for WinSerialWriter {
        fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError> {
            if self.canceller.is_cancelled() {
                return Err(TransportError::Disconnected(
                    "Win32 serial write cancelled".to_string(),
                ));
            }

            let mut offset = 0usize;
            while offset < data.len() {
                if self.canceller.is_cancelled() {
                    return Err(TransportError::Disconnected(
                        "Win32 serial write cancelled".to_string(),
                    ));
                }

                self.write_event.reset()?;

                let remaining = &data[offset..];
                let to_write = remaining.len().min(MAX_IO_CHUNK_BYTES) as u32;

                // IMPORTANT: Declare `overlapped` prior to `PendingIoGuard` to enforce LIFO DMA safety.
                // Wrapping in `UnsafeCell` prevents aliasing UB while the kernel mutates `Internal` /
                // `InternalHigh` asynchronously; no `&OVERLAPPED` is ever formed.
                // SAFETY: `OVERLAPPED` is a `#[repr(C)]` POD/pointer struct safe to zero-initialize.
                let overlapped = {
                    let mut raw: OVERLAPPED = unsafe { std::mem::zeroed() };
                    raw.hEvent = self.write_event.raw();
                    UnsafeCell::new(raw)
                };
                let ov_ptr: *mut OVERLAPPED = overlapped.get();

                let mut transferred = 0u32;

                // SAFETY: `self.comm.raw()` is a valid overlapped handle; `remaining.as_ptr()` is valid
                // for `to_write` readable bytes (`to_write <= remaining.len()`); `lpNumberOfBytesWritten`
                // is null per Win32 overlapped `WriteFile` rules; `ov_ptr` points to `overlapped` pinned
                // on the stack until kernel completion or `PendingIoGuard::cancel_and_drain`.
                let write_ok = unsafe {
                    WriteFile(
                        self.comm.raw(),
                        remaining.as_ptr(),
                        to_write,
                        std::ptr::null_mut(),
                        ov_ptr,
                    )
                };

                if write_ok != 0 {
                    // SAFETY: `WriteFile` completed synchronously; `ov_ptr` holds completion count.
                    let ov_ok = unsafe {
                        GetOverlappedResult(
                            self.comm.raw(),
                            ov_ptr.cast_const(),
                            &mut transferred,
                            0,
                        )
                    };
                    if ov_ok == 0 {
                        // SAFETY: Reading thread-local Win32 error immediately after `GetOverlappedResult` failed.
                        let err = unsafe { GetLastError() };
                        return Err(classify_win32_serial_error(true, err));
                    }
                } else {
                    // SAFETY: Reading thread-local Win32 error immediately after `WriteFile` returned FALSE.
                    let err = unsafe { GetLastError() };
                    if err != ERROR_IO_PENDING {
                        return Err(classify_win32_serial_error(true, err));
                    }

                    // SAFETY: `overlapped` is declared prior to `pending_guard` in this loop iteration,
                    // `ov_ptr` came from `overlapped.get()`, and `self.comm` keeps the handle live.
                    let mut pending_guard =
                        unsafe { PendingIoGuard::arm(self.comm.raw(), ov_ptr, &overlapped) };
                    let wait_handles = [self.write_event.raw(), self.canceller.cancel_event_raw()];

                    // SAFETY: Both handles in `wait_handles` are live manual-reset event objects
                    // owned by `self.write_event` and `self.canceller` respectively (`ncount = 2`).
                    let wait_status =
                        unsafe { WaitForMultipleObjects(2, wait_handles.as_ptr(), 0, INFINITE) };

                    if wait_status == WAIT_OBJECT_0 {
                        // `write_event` signaled: kernel completed, timed out, or aborted the IRP.
                        // SAFETY: `ov_ptr` is the single raw pointer to `overlapped` and `bWait = 1`
                        // guarantees kernel completion before disarming `pending_guard`.
                        let ov_ok = unsafe {
                            GetOverlappedResult(
                                self.comm.raw(),
                                ov_ptr.cast_const(),
                                &mut transferred,
                                1,
                            )
                        };
                        pending_guard.disarm();

                        if ov_ok == 0 {
                            // SAFETY: Reading thread-local Win32 error immediately after `GetOverlappedResult` failed.
                            let ov_err = unsafe { GetLastError() };
                            if self.canceller.is_cancelled() {
                                return Err(TransportError::Disconnected(
                                    "Win32 serial write cancelled".to_string(),
                                ));
                            }
                            return Err(classify_win32_serial_error(true, ov_err));
                        }
                        if self.canceller.is_cancelled() {
                            return Err(TransportError::Disconnected(
                                "Win32 serial write cancelled".to_string(),
                            ));
                        }
                    } else {
                        // `cancel_event` signaled (`WAIT_OBJECT_0 + 1`), `WAIT_FAILED`, or an
                        // unexpected wait status (`WAIT_ABANDONED_*`, etc.): MUST cancel this
                        // specific OVERLAPPED and block until kernel finishes before returning!
                        // Per MSDN contract, `GetLastError()` is ONLY valid when `wait_status == WAIT_FAILED`.
                        let wait_failed_err = if wait_status == WAIT_FAILED {
                            // SAFETY: `WaitForMultipleObjects` returned `WAIT_FAILED`; capture the
                            // thread-local Win32 error before `cancel_and_drain` invokes Win32 APIs.
                            Some(unsafe { GetLastError() })
                        } else {
                            None
                        };
                        pending_guard.cancel_and_drain();

                        if self.canceller.is_cancelled() {
                            return Err(TransportError::Disconnected(
                                "Win32 serial write cancelled".to_string(),
                            ));
                        }
                        return Err(classify_unexpected_wait_status(
                            "write",
                            wait_status,
                            wait_failed_err,
                        ));
                    }
                }

                if self.canceller.is_cancelled() {
                    return Err(TransportError::Disconnected(
                        "Win32 serial write cancelled".to_string(),
                    ));
                }

                if transferred == 0 {
                    // Probe handle health first so surprise USB removal surfaces as `Disconnected`
                    // rather than a generic write timeout.
                    probe_handle_alive(self.comm.raw())?;
                    return Err(TransportError::Io(
                        "Win32 serial write timed out (0 bytes transferred; verify CTS flow control or receiver readiness)"
                            .to_string(),
                    ));
                }

                offset += transferred as usize;
            }

            Ok(())
        }
    }

    struct ControlLineState {
        dtr: bool,
        rts: bool,
    }

    pub(crate) struct WinSerialControl {
        comm: Arc<CommHandle>,
        flow_control: FlowControlMode,
        dcb_lock: Mutex<ControlLineState>,
    }

    impl WinSerialControl {
        pub(crate) fn new(
            comm: Arc<CommHandle>,
            flow_control: FlowControlMode,
            initial_dtr: bool,
            initial_rts: bool,
        ) -> Self {
            Self {
                comm,
                flow_control,
                dcb_lock: Mutex::new(ControlLineState {
                    dtr: initial_dtr,
                    rts: initial_rts,
                }),
            }
        }

        pub(crate) fn validate_manual_rts_allowed(&self) -> Result<(), TransportError> {
            if self.flow_control == FlowControlMode::HardwareRtsCts {
                return Err(TransportError::Io(
                    "cannot manually toggle RTS while HardwareRtsCts flow control is enabled"
                        .to_string(),
                ));
            }
            Ok(())
        }
    }

    impl SerialControl for WinSerialControl {
        fn set_dtr(&self, level: bool) -> Result<(), TransportError> {
            let mut state = self.dcb_lock.lock().unwrap_or_else(PoisonError::into_inner);
            let func = if level { SETDTR } else { CLRDTR };
            // SAFETY: `self.comm.raw()` is a live serial handle and `func` is a valid `ESCAPE_COMM_FUNCTION`.
            let ok = unsafe { EscapeCommFunction(self.comm.raw(), func) };
            if ok == 0 {
                // SAFETY: Reading thread-local Win32 error immediately after `EscapeCommFunction` failed.
                let err = unsafe { GetLastError() };
                return Err(classify_win32_serial_error(true, err));
            }
            state.dtr = level;
            Ok(())
        }

        fn set_rts(&self, level: bool) -> Result<(), TransportError> {
            self.validate_manual_rts_allowed()?;

            let mut state = self.dcb_lock.lock().unwrap_or_else(PoisonError::into_inner);
            let func = if level { SETRTS } else { CLRRTS };
            // SAFETY: `self.comm.raw()` is a live serial handle and `func` is a valid `ESCAPE_COMM_FUNCTION`.
            let ok = unsafe { EscapeCommFunction(self.comm.raw(), func) };
            if ok == 0 {
                // SAFETY: Reading thread-local Win32 error immediately after `EscapeCommFunction` failed.
                let err = unsafe { GetLastError() };
                return Err(classify_win32_serial_error(true, err));
            }
            state.rts = level;
            Ok(())
        }

        fn set_baud_rate(&self, baud: u32) -> Result<(), TransportError> {
            if baud == 0 {
                return Err(TransportError::UnsupportedBaudRate(0));
            }

            let state = self.dcb_lock.lock().unwrap_or_else(PoisonError::into_inner);

            // SAFETY: `DCB` is a `#[repr(C)]` POD struct safe to zero-initialize before setting `DCBlength`.
            let mut dcb: DCB = unsafe { std::mem::zeroed() };
            dcb.DCBlength = std::mem::size_of::<DCB>() as u32;

            // SAFETY: `self.comm.raw()` is a valid serial handle and `&mut dcb` points to an initialized `DCB`.
            let get_ok = unsafe { GetCommState(self.comm.raw(), &mut dcb) };
            if get_ok == 0 {
                // SAFETY: Reading thread-local Win32 error immediately after `GetCommState` failed.
                let err = unsafe { GetLastError() };
                return Err(classify_win32_serial_error(true, err));
            }

            apply_baud_rate_to_dcb(&mut dcb, baud, self.flow_control, state.dtr, state.rts);

            // SAFETY: `self.comm.raw()` is a valid serial handle and `&dcb` points to a valid `DCB`.
            let set_ok = unsafe { SetCommState(self.comm.raw(), &dcb) };
            if set_ok == 0 {
                // SAFETY: Reading thread-local Win32 error immediately after `SetCommState` failed.
                let err = unsafe { GetLastError() };
                if err == WIN32_ERROR_INVALID_PARAMETER {
                    return Err(TransportError::UnsupportedBaudRate(baud));
                }
                return Err(classify_win32_serial_error(true, err));
            }

            Ok(())
        }
    }

    pub fn open_win_serial(config: &SerialConfig) -> Result<TransportParts, TransportError> {
        config.validate()?;
        if config.port_name.trim().is_empty() {
            return Err(TransportError::PortNotFound);
        }

        let normalized_path = normalize_com_path(&config.port_name);
        let comm = Arc::new(CommHandle::open_overlapped(&normalized_path)?);

        // SAFETY: `SetupComm` is an advisory driver queue sizing hint on a valid open serial handle;
        // virtual COM drivers (e.g. com0com) may ignore it and return FALSE without fatal failure.
        unsafe {
            let _ = SetupComm(comm.raw(), DRIVER_QUEUE_BYTES, DRIVER_QUEUE_BYTES);
        }

        // SAFETY: `DCB` is a `#[repr(C)]` POD struct safe to zero-initialize before setting `DCBlength`.
        let mut dcb: DCB = unsafe { std::mem::zeroed() };
        dcb.DCBlength = std::mem::size_of::<DCB>() as u32;

        // SAFETY: `comm.raw()` is a valid open serial handle and `&mut dcb` points to a valid `DCB`.
        let get_ok = unsafe { GetCommState(comm.raw(), &mut dcb) };
        if get_ok == 0 {
            // SAFETY: Reading thread-local Win32 error immediately after `GetCommState` failed.
            let err = unsafe { GetLastError() };
            return Err(classify_win32_serial_error(false, err));
        }

        apply_config_to_dcb(&mut dcb, config)?;

        // SAFETY: `comm.raw()` is a valid open serial handle and `&dcb` holds validated parameters.
        let set_ok = unsafe { SetCommState(comm.raw(), &dcb) };
        if set_ok == 0 {
            // SAFETY: Reading thread-local Win32 error immediately after `SetCommState` failed.
            let err = unsafe { GetLastError() };
            if err == WIN32_ERROR_INVALID_PARAMETER {
                return Err(TransportError::UnsupportedBaudRate(config.baud_rate));
            }
            return Err(classify_win32_serial_error(false, err));
        }

        let timeouts = build_comm_timeouts();
        // SAFETY: `comm.raw()` is a valid open serial handle and `&timeouts` is a valid `COMMTIMEOUTS`.
        let timeout_ok = unsafe { SetCommTimeouts(comm.raw(), &timeouts) };
        if timeout_ok == 0 {
            // SAFETY: Reading thread-local Win32 error immediately after `SetCommTimeouts` failed.
            let err = unsafe { GetLastError() };
            return Err(classify_win32_serial_error(false, err));
        }

        // SAFETY: Flush stale driver RX/TX FIFOs on the newly opened handle.
        let purge_ok = unsafe {
            PurgeComm(
                comm.raw(),
                PURGE_RXCLEAR | PURGE_TXCLEAR | PURGE_RXABORT | PURGE_TXABORT,
            )
        };
        if purge_ok == 0 {
            // SAFETY: Reading thread-local Win32 error immediately after `PurgeComm` failed.
            let err = unsafe { GetLastError() };
            check_purge_comm_error(err)?;
        }

        let read_event = ManualResetEvent::new(false)?;
        let write_event = ManualResetEvent::new(false)?;
        let cancel_event = ManualResetEvent::new(false)?;

        let canceller = Arc::new(WinSerialCanceller::new(Arc::clone(&comm), cancel_event));
        let reader = Box::new(WinSerialReader::new(
            Arc::clone(&comm),
            read_event,
            Arc::clone(&canceller),
        ));
        let writer = Box::new(WinSerialWriter::new(
            Arc::clone(&comm),
            write_event,
            Arc::clone(&canceller),
        ));
        let control = Arc::new(WinSerialControl::new(
            Arc::clone(&comm),
            config.flow_control,
            config.initial_dtr,
            config.initial_rts,
        ));

        Ok((reader, writer, control))
    }

    #[cfg(test)]
    mod tests {
        use std::sync::atomic::AtomicUsize;
        use std::time::{Duration, Instant};

        use windows_sys::Win32::Devices::Communication::{
            EVENPARITY, NOPARITY, ODDPARITY, ONESTOPBIT, TWOSTOPBITS,
        };
        use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows_sys::Win32::System::Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_READMODE_MESSAGE,
            PIPE_TYPE_BYTE, PIPE_TYPE_MESSAGE, PIPE_WAIT,
        };

        use super::*;

        static PIPE_COUNTER: AtomicUsize = AtomicUsize::new(1);

        fn create_overlapped_pipe_pair() -> (Arc<CommHandle>, Arc<CommHandle>) {
            create_overlapped_pipe_pair_with_buffer_size(16 * 1024)
        }

        fn create_overlapped_pipe_pair_with_buffer_size(
            buffer_size: u32,
        ) -> (Arc<CommHandle>, Arc<CommHandle>) {
            let seq = PIPE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let pipe_name = format!(r"\\.\pipe\baudcraft-overlapped-test-{pid}-{seq}");
            let wide_name: Vec<u16> = OsStr::new(&pipe_name)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            // SAFETY: Creating a local process-scoped duplex byte pipe with `FILE_FLAG_OVERLAPPED`.
            let server_raw = unsafe {
                CreateNamedPipeW(
                    wide_name.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    1,
                    buffer_size,
                    buffer_size,
                    0,
                    std::ptr::null(),
                )
            };
            let server = Arc::new(
                CommHandle::from_raw_file_handle(server_raw)
                    .expect("CreateNamedPipeW should succeed"),
            );

            let client = Arc::new(
                CommHandle::open_overlapped(&pipe_name)
                    .expect("client CreateFileW on named pipe should succeed"),
            );

            // Connect server side (non-blocking since client already connected via CreateFileW).
            let connect_event = ManualResetEvent::new(false).unwrap();
            // SAFETY: Zero-initialized stack `OVERLAPPED` wrapped in `UnsafeCell` to avoid aliasing UB.
            let ov = {
                let mut raw: OVERLAPPED = unsafe { std::mem::zeroed() };
                raw.hEvent = connect_event.raw();
                UnsafeCell::new(raw)
            };
            let ov_ptr: *mut OVERLAPPED = ov.get();
            // SAFETY: Connecting valid named pipe server handle; drained before `ov` leaves stack if pending.
            let conn_ok = unsafe { ConnectNamedPipe(server.raw(), ov_ptr) };
            if conn_ok == 0 && unsafe { GetLastError() } == ERROR_IO_PENDING {
                let mut xfer = 0u32;
                // SAFETY: Drain pending `ConnectNamedPipe` IRP before stack `ov` goes out of scope.
                unsafe {
                    let _ = GetOverlappedResult(server.raw(), ov_ptr.cast_const(), &mut xfer, 1);
                }
            }

            (client, server)
        }

        #[test]
        fn test_dcb_mapping_all_data_bits_parity_stop_bits_flow_control_and_glitch_free_dtr_rts() {
            // 1. Default 8N1, FlowControl::None, initial_dtr=false, initial_rts=false
            // SAFETY: POD zero-init for DCB test fixture.
            let mut dcb: DCB = unsafe { std::mem::zeroed() };
            let mut cfg = SerialConfig {
                port_name: "COM3".to_string(),
                baud_rate: 115_200,
                data_bits: DataBits::Eight,
                parity: ParityMode::None,
                stop_bits: StopBitsMode::One,
                flow_control: FlowControlMode::None,
                initial_dtr: false,
                initial_rts: false,
            };
            apply_config_to_dcb(&mut dcb, &cfg).unwrap();
            assert_eq!(dcb.DCBlength, std::mem::size_of::<DCB>() as u32);
            assert_eq!(dcb.BaudRate, 115_200);
            assert_eq!(dcb.ByteSize, 8);
            assert_eq!(dcb.Parity, NOPARITY);
            assert!(!get_dcb_flag(&dcb, BIT_FPARITY));
            assert_eq!(dcb.StopBits, ONESTOPBIT);
            assert!(get_dcb_flag(&dcb, BIT_FBINARY));
            assert!(!get_dcb_flag(&dcb, BIT_FNULL));
            assert!(!get_dcb_flag(&dcb, BIT_FABORT_ON_ERROR));
            assert!(!get_dcb_flag(&dcb, BIT_FOUTX_CTS_FLOW));
            assert!(!get_dcb_flag(&dcb, BIT_FOUTX));
            assert!(!get_dcb_flag(&dcb, BIT_FINX));
            assert_eq!(get_dcb_dtr_control(&dcb), DTR_CONTROL_DISABLE);
            assert_eq!(get_dcb_rts_control(&dcb), RTS_CONTROL_DISABLE);
            assert_ne!(dcb.XonChar, dcb.XoffChar);

            // 2. All DataBits variants (5, 6, 7, 8)
            for (bits, expected) in [
                (DataBits::Five, 5u8),
                (DataBits::Six, 6u8),
                (DataBits::Seven, 7u8),
                (DataBits::Eight, 8u8),
            ] {
                cfg.data_bits = bits;
                apply_config_to_dcb(&mut dcb, &cfg).unwrap();
                assert_eq!(dcb.ByteSize, expected);
            }

            // 3. Parity Odd & Even + Two StopBits + initial_dtr=true & initial_rts=true
            cfg.parity = ParityMode::Odd;
            cfg.stop_bits = StopBitsMode::Two;
            cfg.initial_dtr = true;
            cfg.initial_rts = true;
            apply_config_to_dcb(&mut dcb, &cfg).unwrap();
            assert_eq!(dcb.Parity, ODDPARITY);
            assert!(get_dcb_flag(&dcb, BIT_FPARITY));
            assert_eq!(dcb.StopBits, TWOSTOPBITS);
            assert_eq!(get_dcb_dtr_control(&dcb), DTR_CONTROL_ENABLE);
            assert_eq!(get_dcb_rts_control(&dcb), RTS_CONTROL_ENABLE);

            cfg.parity = ParityMode::Even;
            apply_config_to_dcb(&mut dcb, &cfg).unwrap();
            assert_eq!(dcb.Parity, EVENPARITY);
            assert!(get_dcb_flag(&dcb, BIT_FPARITY));

            // 4. HardwareRtsCts forces RTS_CONTROL_HANDSHAKE & fOutxCtsFlow=true regardless of initial_rts
            cfg.flow_control = FlowControlMode::HardwareRtsCts;
            cfg.initial_rts = false;
            apply_config_to_dcb(&mut dcb, &cfg).unwrap();
            assert!(get_dcb_flag(&dcb, BIT_FOUTX_CTS_FLOW));
            assert_eq!(get_dcb_rts_control(&dcb), RTS_CONTROL_HANDSHAKE);
            assert!(!get_dcb_flag(&dcb, BIT_FOUTX));
            assert!(!get_dcb_flag(&dcb, BIT_FINX));

            // 5. SoftwareXonXoff enables fOutX & fInX while honoring initial_rts
            cfg.flow_control = FlowControlMode::SoftwareXonXoff;
            cfg.initial_rts = true;
            apply_config_to_dcb(&mut dcb, &cfg).unwrap();
            assert!(!get_dcb_flag(&dcb, BIT_FOUTX_CTS_FLOW));
            assert_eq!(get_dcb_rts_control(&dcb), RTS_CONTROL_ENABLE);
            assert!(get_dcb_flag(&dcb, BIT_FOUTX));
            assert!(get_dcb_flag(&dcb, BIT_FINX));
            assert_eq!(dcb.XonChar, XON_CHAR_DC1);
            assert_eq!(dcb.XoffChar, XOFF_CHAR_DC3);

            // 6. Zero baud rate is rejected
            cfg.baud_rate = 0;
            assert_eq!(
                apply_config_to_dcb(&mut dcb, &cfg),
                Err(TransportError::UnsupportedBaudRate(0))
            );
        }

        #[test]
        fn test_comm_timeouts_constants_match_spec() {
            let timeouts = build_comm_timeouts();
            assert_eq!(timeouts.ReadIntervalTimeout, u32::MAX);
            assert_eq!(timeouts.ReadTotalTimeoutMultiplier, u32::MAX);
            assert_eq!(timeouts.ReadTotalTimeoutConstant, 15);
            assert_eq!(timeouts.WriteTotalTimeoutMultiplier, 10);
            assert_eq!(timeouts.WriteTotalTimeoutConstant, 500);
        }

        #[test]
        fn test_win_serial_control_rejects_manual_rts_in_hardware_flow_and_zero_baud() {
            let (client, _server) = create_overlapped_pipe_pair();
            let ctrl = WinSerialControl::new(client, FlowControlMode::HardwareRtsCts, false, false);

            let rts_err = ctrl
                .set_rts(true)
                .expect_err("HardwareRtsCts must reject manual set_rts");
            assert!(matches!(rts_err, TransportError::Io(_)));

            let baud_err = ctrl
                .set_baud_rate(0)
                .expect_err("0 bps must be rejected before FFI");
            assert_eq!(baud_err, TransportError::UnsupportedBaudRate(0));
        }

        #[test]
        fn test_win_serial_overlapped_full_duplex_and_cross_thread_cancel_io_ex() {
            let (client, server) = create_overlapped_pipe_pair();

            let client_canceller = Arc::new(WinSerialCanceller::new(
                Arc::clone(&client),
                ManualResetEvent::new(false).unwrap(),
            ));
            let mut client_reader = WinSerialReader::new(
                Arc::clone(&client),
                ManualResetEvent::new(false).unwrap(),
                Arc::clone(&client_canceller),
            );
            let mut client_writer = WinSerialWriter::new(
                Arc::clone(&client),
                ManualResetEvent::new(false).unwrap(),
                Arc::clone(&client_canceller),
            );

            let server_canceller = Arc::new(WinSerialCanceller::new(
                Arc::clone(&server),
                ManualResetEvent::new(false).unwrap(),
            ));
            let mut server_reader = WinSerialReader::new(
                Arc::clone(&server),
                ManualResetEvent::new(false).unwrap(),
                Arc::clone(&server_canceller),
            );
            let mut server_writer = WinSerialWriter::new(
                Arc::clone(&server),
                ManualResetEvent::new(false).unwrap(),
                server_canceller,
            );

            let detached_canceller = client_reader.canceller();

            // Spawn client_reader on a background thread: it immediately enters pending overlapped
            // `ReadFile` on `client` because `server` has not written anything yet.
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let reader_thread = std::thread::spawn(move || {
                let mut rx_first = [0u8; 32];
                entered_tx.send(()).unwrap();
                let n = client_reader
                    .read_chunk(&mut rx_first)
                    .expect("first overlapped read should receive server bytes");
                let received = rx_first[..n].to_vec();

                // Second read blocks in pending kernel ReadFile until cross-thread `canceller.cancel()`!
                let mut rx_second = [0u8; 32];
                let second_res = client_reader.read_chunk(&mut rx_second);
                (received, second_res)
            });

            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            // Give reader thread a brief moment to enter kernel `ERROR_IO_PENDING` wait.
            std::thread::sleep(Duration::from_millis(20));

            // Prove zero kernel handle serialization lock: while `client_reader` is blocked inside
            // pending `ReadFile` on `client`, `client_writer` writes concurrently on the SAME `client` handle!
            client_writer
                .write_all(b"TX_WHILE_RX_PENDING")
                .expect("concurrent overlapped WriteFile must not block behind pending ReadFile");

            let mut server_buf = [0u8; 64];
            let server_n = server_reader.read_chunk(&mut server_buf).unwrap();
            assert_eq!(&server_buf[..server_n], b"TX_WHILE_RX_PENDING");

            // Complete first client read from server side.
            server_writer.write_all(b"RX_PAYLOAD").unwrap();

            // Give client_reader 20ms to enter its second blocking pending `ReadFile`.
            std::thread::sleep(Duration::from_millis(20));

            // Now fire cross-thread cancellation and verify sub-100ms wakeup + clean stack teardown!
            let cancel_start = Instant::now();
            detached_canceller.cancel();

            let (first_bytes, second_result) =
                reader_thread.join().expect("reader thread must not panic");
            let cancel_elapsed = cancel_start.elapsed();

            assert_eq!(first_bytes, b"RX_PAYLOAD");
            assert!(
                matches!(second_result, Err(TransportError::Disconnected(_))),
                "cancelled overlapped read must return Disconnected, got {second_result:?}"
            );
            assert!(
                cancel_elapsed < Duration::from_millis(200),
                "CancelIoEx + cancel_event wakeup took too long: {cancel_elapsed:?}"
            );
        }

        #[test]
        fn test_win_serial_open_nonexistent_com_port_returns_port_not_found() {
            let cfg = SerialConfig {
                port_name: "COM65432".to_string(),
                ..SerialConfig::default()
            };
            let res = open_win_serial(&cfg);
            assert_eq!(res.err(), Some(TransportError::PortNotFound));
        }

        #[test]
        fn test_win_serial_phantom_probe_triggers_on_30th_idle_timeout_and_resets_on_data() {
            let seq = PIPE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let pipe_name = format!(r"\\.\pipe\baudcraft-msg-pipe-test-{pid}-{seq}");
            let wide_name: Vec<u16> = OsStr::new(&pipe_name)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            // Message-mode named pipe allows sending 0-byte messages so `ReadFile` completes
            // with `transferred == 0`, exercising the exact idle-timeout counter state machine.
            // SAFETY: Creating a local process-scoped duplex message pipe with `FILE_FLAG_OVERLAPPED`.
            let server_raw = unsafe {
                CreateNamedPipeW(
                    wide_name.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT,
                    1,
                    4096,
                    4096,
                    0,
                    std::ptr::null(),
                )
            };
            let server = Arc::new(CommHandle::from_raw_file_handle(server_raw).unwrap());
            let client = Arc::new(CommHandle::open_overlapped(&pipe_name).unwrap());

            let connect_event = ManualResetEvent::new(false).unwrap();
            // SAFETY: Zero-initialized stack `OVERLAPPED` wrapped in `UnsafeCell` to avoid aliasing UB.
            let ov = {
                let mut raw: OVERLAPPED = unsafe { std::mem::zeroed() };
                raw.hEvent = connect_event.raw();
                UnsafeCell::new(raw)
            };
            let ov_ptr: *mut OVERLAPPED = ov.get();
            // SAFETY: Connecting valid named pipe server handle; drained before `ov` leaves stack if pending.
            let conn_ok = unsafe { ConnectNamedPipe(server.raw(), ov_ptr) };
            if conn_ok == 0 && unsafe { GetLastError() } == ERROR_IO_PENDING {
                let mut xfer = 0u32;
                // SAFETY: Drain pending `ConnectNamedPipe` IRP before stack `ov` goes out of scope.
                unsafe {
                    let _ = GetOverlappedResult(server.raw(), ov_ptr.cast_const(), &mut xfer, 1);
                }
            }

            let canceller = Arc::new(WinSerialCanceller::new(
                Arc::clone(&client),
                ManualResetEvent::new(false).unwrap(),
            ));
            let mut reader = WinSerialReader::new(
                Arc::clone(&client),
                ManualResetEvent::new(false).unwrap(),
                canceller,
            );

            let send_zero_msg = || {
                let ev = ManualResetEvent::new(false).unwrap();
                // SAFETY: Zero-initialized stack `OVERLAPPED` wrapped in `UnsafeCell` for 0-byte write.
                let w_ov = {
                    let mut raw: OVERLAPPED = unsafe { std::mem::zeroed() };
                    raw.hEvent = ev.raw();
                    UnsafeCell::new(raw)
                };
                let w_ov_ptr: *mut OVERLAPPED = w_ov.get();
                let mut xfer = 0u32;
                // SAFETY: Writing 0-byte message on valid server handle; drained synchronously if pending.
                let ok = unsafe {
                    WriteFile(
                        server.raw(),
                        std::ptr::null(),
                        0,
                        std::ptr::null_mut(),
                        w_ov_ptr,
                    )
                };
                if ok == 0 {
                    // SAFETY: Waiting for completion of 0-byte message write before `w_ov` leaves stack.
                    unsafe {
                        let _ =
                            GetOverlappedResult(server.raw(), w_ov_ptr.cast_const(), &mut xfer, 1);
                    }
                }
            };

            let mut buf = [0u8; 16];

            // 29 consecutive 0-byte completions -> all return Ok(0) without triggering ClearCommError.
            for _ in 0..29 {
                send_zero_msg();
                assert_eq!(reader.read_chunk(&mut buf), Ok(0));
            }

            // Non-empty payload resets `consecutive_idle_timeouts` back to 0!
            let server_canceller = Arc::new(WinSerialCanceller::new(
                Arc::clone(&server),
                ManualResetEvent::new(false).unwrap(),
            ));
            let mut server_writer = WinSerialWriter::new(
                Arc::clone(&server),
                ManualResetEvent::new(false).unwrap(),
                server_canceller,
            );
            server_writer.write_all(b"A").unwrap();
            assert_eq!(reader.read_chunk(&mut buf), Ok(1));
            assert_eq!(buf[0], b'A');

            // Another 29 consecutive 0-byte completions -> still Ok(0) because counter was reset!
            for _ in 0..29 {
                send_zero_msg();
                assert_eq!(reader.read_chunk(&mut buf), Ok(0));
            }

            // 30th consecutive 0-byte completion -> triggers `ClearCommError` probe!
            // (On a named pipe handle, `ClearCommError` fails, proving the probe fired on #30.)
            send_zero_msg();
            assert!(reader.read_chunk(&mut buf).is_err());
        }

        #[test]
        fn test_win_serial_writer_pending_write_cancel_and_post_cancel_disconnected() {
            // Small 1024-byte pipe buffer with no reader guarantees a 64 KiB overlapped `WriteFile`
            // blocks in `ERROR_IO_PENDING` until cross-thread `canceller().cancel()` fires.
            let (client, _server) = create_overlapped_pipe_pair_with_buffer_size(1024);

            let canceller = Arc::new(WinSerialCanceller::new(
                Arc::clone(&client),
                ManualResetEvent::new(false).unwrap(),
            ));
            let reader = WinSerialReader::new(
                Arc::clone(&client),
                ManualResetEvent::new(false).unwrap(),
                Arc::clone(&canceller),
            );
            let mut writer = WinSerialWriter::new(
                Arc::clone(&client),
                ManualResetEvent::new(false).unwrap(),
                Arc::clone(&canceller),
            );
            let detached_canceller = reader.canceller();

            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let writer_thread = std::thread::spawn(move || {
                let payload = vec![0xA5u8; 64 * 1024];
                entered_tx.send(()).unwrap();
                let res = writer.write_all(&payload);
                (writer, res)
            });

            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            // Give writer thread a moment to enter pending `WriteFile` + `WaitForMultipleObjects`.
            std::thread::sleep(Duration::from_millis(30));

            let cancel_start = Instant::now();
            detached_canceller.cancel();

            let (mut writer, pending_write_res) =
                writer_thread.join().expect("writer thread must not panic");
            let cancel_elapsed = cancel_start.elapsed();

            assert!(
                matches!(pending_write_res, Err(TransportError::Disconnected(_))),
                "cancelled pending overlapped write must return Disconnected, got {pending_write_res:?}"
            );
            assert!(
                cancel_elapsed < Duration::from_millis(200),
                "writer CancelIoEx + cancel_event wakeup took too long: {cancel_elapsed:?}"
            );

            // Subsequent `write_all` calls after cancel must fail immediately with `Disconnected`.
            let post_start = Instant::now();
            let post_res = writer.write_all(b"POST_CANCEL");
            let post_empty_res = writer.write_all(b"");
            let post_elapsed = post_start.elapsed();

            assert!(
                matches!(post_res, Err(TransportError::Disconnected(_))),
                "write_all after cancel must return Disconnected, got {post_res:?}"
            );
            assert!(
                matches!(post_empty_res, Err(TransportError::Disconnected(_))),
                "empty write_all after cancel must return Disconnected, got {post_empty_res:?}"
            );
            assert!(
                post_elapsed < Duration::from_millis(50),
                "post-cancel write_all should return immediately, took {post_elapsed:?}"
            );
        }

        #[test]
        fn test_sanitize_dcb_clears_wreserved_and_guards_equal_xon_xoff_for_open_and_set_baud() {
            // 1. Direct sanitize: XonChar == XoffChar == 0 and non-zero wReserved are repaired.
            // SAFETY: POD zero-init for DCB test fixture.
            let mut dcb: DCB = unsafe { std::mem::zeroed() };
            dcb.wReserved = 0xBEEF;
            dcb.XonChar = 0;
            dcb.XoffChar = 0;
            sanitize_dcb_for_set_comm_state(&mut dcb);
            assert_eq!(dcb.wReserved, 0);
            assert_eq!(dcb.XonChar, XON_CHAR_DC1);
            assert_eq!(dcb.XoffChar, XOFF_CHAR_DC3);

            // 2. Direct sanitize preserves distinct Xon/Xoff while still clearing wReserved.
            dcb.wReserved = 0x1234;
            dcb.XonChar = 0x12;
            dcb.XoffChar = 0x14;
            sanitize_dcb_for_set_comm_state(&mut dcb);
            assert_eq!(dcb.wReserved, 0);
            assert_eq!(dcb.XonChar, 0x12);
            assert_eq!(dcb.XoffChar, 0x14);

            // 3. `apply_config_to_dcb` clears non-zero wReserved and repairs XonChar == XoffChar == 0.
            // SAFETY: POD zero-init for DCB test fixture.
            let mut open_dcb: DCB = unsafe { std::mem::zeroed() };
            open_dcb.wReserved = 0xABCD;
            open_dcb.XonChar = 0;
            open_dcb.XoffChar = 0;
            let cfg = SerialConfig::default();
            apply_config_to_dcb(&mut open_dcb, &cfg).unwrap();
            assert_eq!(open_dcb.wReserved, 0);
            assert_eq!(open_dcb.XonChar, XON_CHAR_DC1);
            assert_eq!(open_dcb.XoffChar, XOFF_CHAR_DC3);

            // 4. `apply_baud_rate_to_dcb` (used by `WinSerialControl::set_baud_rate`) clears
            //    non-zero wReserved and repairs XonChar == XoffChar == 0.
            // SAFETY: POD zero-init for DCB test fixture.
            let mut baud_dcb: DCB = unsafe { std::mem::zeroed() };
            baud_dcb.wReserved = 0xCAFE;
            baud_dcb.XonChar = 0;
            baud_dcb.XoffChar = 0;
            apply_baud_rate_to_dcb(&mut baud_dcb, 921_600, FlowControlMode::None, true, false);
            assert_eq!(baud_dcb.DCBlength, std::mem::size_of::<DCB>() as u32);
            assert_eq!(baud_dcb.BaudRate, 921_600);
            assert_eq!(baud_dcb.wReserved, 0);
            assert_eq!(baud_dcb.XonChar, XON_CHAR_DC1);
            assert_eq!(baud_dcb.XoffChar, XOFF_CHAR_DC3);
            assert_eq!(get_dcb_dtr_control(&baud_dcb), DTR_CONTROL_ENABLE);
            assert_eq!(get_dcb_rts_control(&baud_dcb), RTS_CONTROL_DISABLE);

            // 5. `apply_baud_rate_to_dcb` under HardwareRtsCts preserves RTS_CONTROL_HANDSHAKE.
            baud_dcb.wReserved = 0x00FF;
            baud_dcb.XonChar = 0x2A;
            baud_dcb.XoffChar = 0x2A;
            apply_baud_rate_to_dcb(
                &mut baud_dcb,
                460_800,
                FlowControlMode::HardwareRtsCts,
                false,
                true,
            );
            assert_eq!(baud_dcb.BaudRate, 460_800);
            assert_eq!(baud_dcb.wReserved, 0);
            assert_eq!(baud_dcb.XonChar, XON_CHAR_DC1);
            assert_eq!(baud_dcb.XoffChar, XOFF_CHAR_DC3);
            assert_eq!(get_dcb_dtr_control(&baud_dcb), DTR_CONTROL_DISABLE);
            assert_eq!(get_dcb_rts_control(&baud_dcb), RTS_CONTROL_HANDSHAKE);
        }

        #[test]
        fn test_open_overlapped_and_open_win_serial_reject_embedded_nul() {
            let direct_err = CommHandle::open_overlapped("\\\\.\\COM1\0EVIL")
                .err()
                .expect("device path containing embedded NUL must be rejected");
            assert!(
                matches!(direct_err, TransportError::Io(ref msg) if msg.contains("NUL")),
                "expected Io error mentioning NUL, got {direct_err:?}"
            );

            let cfg = SerialConfig {
                port_name: "COM3\0COM4".to_string(),
                ..SerialConfig::default()
            };
            let open_err = open_win_serial(&cfg)
                .err()
                .expect("port_name with embedded NUL must be rejected before CreateFileW");
            assert!(
                matches!(open_err, TransportError::Io(ref msg) if msg.contains("NUL")),
                "expected Io error mentioning NUL, got {open_err:?}"
            );
        }

        #[test]
        fn test_check_purge_comm_error_fails_fast_on_disconnect_and_tolerates_virtual_com_codes() {
            assert!(check_purge_comm_error(WIN32_ERROR_INVALID_FUNCTION).is_ok());
            assert!(check_purge_comm_error(WIN32_ERROR_NOT_SUPPORTED).is_ok());

            for fatal_code in [
                WIN32_ERROR_INVALID_HANDLE,
                WIN32_ERROR_GEN_FAILURE,
                WIN32_ERROR_DEV_NOT_EXIST,
                WIN32_ERROR_DEVICE_NOT_CONNECTED,
                WIN32_ERROR_DEVICE_REMOVED,
            ] {
                let err = check_purge_comm_error(fatal_code)
                    .expect_err("PurgeComm disconnect code must fail fast");
                assert!(
                    matches!(err, TransportError::Disconnected(_)),
                    "expected Disconnected for code {fatal_code}, got {err:?}"
                );
            }
        }

        #[test]
        fn test_classify_unexpected_wait_status_distinguishes_wait_failed_from_other_statuses() {
            // WAIT_FAILED uses captured GetLastError() through classify_win32_serial_error.
            let failed_err = classify_unexpected_wait_status(
                "read",
                WAIT_FAILED,
                Some(WIN32_ERROR_DEVICE_REMOVED),
            );
            assert!(matches!(failed_err, TransportError::Disconnected(_)));

            // Non-WAIT_FAILED status (e.g. WAIT_ABANDONED_0 = 0x80) reports hex status directly
            // without reading stale GetLastError().
            let abandoned_err = classify_unexpected_wait_status("write", 0x0000_0080, None);
            assert!(
                matches!(abandoned_err, TransportError::Io(ref msg) if msg.contains("0x00000080")),
                "expected Io error with hex status code, got {abandoned_err:?}"
            );
        }
    }
}

#[cfg(windows)]
pub use imp::open_win_serial;
