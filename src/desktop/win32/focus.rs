//! Win32 visible-window enumeration and exact-HWND activation.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, HWND, LPARAM},
    Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
    Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
    System::{
        StationsAndDesktops::{
            CloseDesktop, DESKTOP_READOBJECTS, GetProcessWindowStation, GetUserObjectInformationW,
            OpenInputDesktop, UOI_FLAGS, USEROBJECTFLAGS,
        },
        Threading::OpenProcessToken,
    },
    UI::WindowsAndMessaging::{
        EnumWindows, GetForegroundWindow, GetPropW, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, SW_RESTORE,
        SetForegroundWindow, ShowWindowAsync,
    },
};

use super::{DesktopError, PILL_PROPERTY, win32_plan, window_class};
use crate::desktop::focus::{FocusCandidate, executable_basename};

const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
/// Winuser.h. The station has a visible display surface.
const WSF_VISIBLE: u32 = 1;
const FOREGROUND_SETTLE_TIMEOUT: Duration = Duration::from_millis(150);
const FOREGROUND_SETTLE_POLL: Duration = Duration::from_millis(10);

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(crate) fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    hr == 0 && cloaked != 0
}

pub(crate) fn window_process_name(hwnd: HWND) -> Option<String> {
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    if pid == 0 {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut buffer = vec![0u16; 1024];
    let mut len = buffer.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut len) };
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 || len == 0 {
        return None;
    }
    let full_path = String::from_utf16_lossy(&buffer[..len as usize]);
    executable_basename(&full_path)
}

/// Whether a window belongs to an elevated process, which ignores input from
/// this one. None if Windows does not say.
pub(crate) fn window_elevated(hwnd: HWND) -> Option<bool> {
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut token: HANDLE = std::ptr::null_mut();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token) != 0;
        let denied = !opened && GetLastError() == ERROR_ACCESS_DENIED;
        CloseHandle(process);
        if !opened {
            // A process of our own level always lets us read its token.
            return denied.then_some(true);
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut size = 0;
        let read = GetTokenInformation(
            token,
            TokenElevation,
            (&raw mut elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        );
        CloseHandle(token);
        (read != 0).then_some(elevation.TokenIsElevated != 0)
    }
}

/// Whether this process can see the desktop that the user is looking at. A
/// service or a remote shell gets an empty window list instead of an error.
pub(crate) fn interactive_desktop() -> Result<(), String> {
    unsafe {
        let station = GetProcessWindowStation();
        let mut flags = USEROBJECTFLAGS::default();
        let mut size = 0;
        if station.is_null()
            || GetUserObjectInformationW(
                station,
                UOI_FLAGS,
                (&raw mut flags).cast(),
                size_of::<USEROBJECTFLAGS>() as u32,
                &mut size,
            ) == 0
        {
            return Err("this process has no window station".into());
        }
        if flags.dwFlags & WSF_VISIBLE == 0 {
            return Err(
                "this process runs in a non-interactive window station, such as a service or an SSH session"
                    .into(),
            );
        }
        let desktop = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if desktop.is_null() {
            return Err("the input desktop is not accessible. It can be locked or belong to another session".into());
        }
        CloseDesktop(desktop);
    }
    Ok(())
}

fn enumerate_visible_windows() -> Result<Vec<FocusCandidate>, DesktopError> {
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> i32 {
        unsafe {
            if IsWindowVisible(hwnd) == 0 || is_window_cloaked(hwnd) {
                return 1;
            }
            if !GetPropW(hwnd, PILL_PROPERTY).is_null() {
                return 1;
            }
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return 1;
            }
            let mut title_buf = vec![0u16; len as usize + 1];
            let written = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
            if written <= 0 {
                return 1;
            }
            let title = String::from_utf16_lossy(&title_buf[..written as usize]);
            let app = window_process_name(hwnd);
            let class = window_class(hwnd);
            let out = &mut *(data as *mut Vec<FocusCandidate>);
            out.push(FocusCandidate {
                id: format!("{hwnd:p}"),
                title,
                app,
                class,
            });
        }
        1
    }

    win32_plan::enumerate_windows(|out| unsafe {
        EnumWindows(Some(collect), std::ptr::from_mut(out) as LPARAM)
    })
}

fn parse_hwnd_id(id: &str) -> Option<usize> {
    let trimmed = id.trim();
    let value = if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        usize::from_str_radix(hex, 16).ok()?
    } else {
        trimmed.parse::<usize>().ok()?
    };
    (value != 0).then_some(value)
}

fn activate_hwnd(raw: usize, id: &str, cancelled: &AtomicBool) -> Result<bool, DesktopError> {
    let hwnd = raw as HWND;
    if cancelled.load(Ordering::Acquire) {
        return Err(DesktopError::Cancelled);
    }
    unsafe {
        if IsWindow(hwnd) == 0 {
            return Err(DesktopError::Backend(format!(
                "focus_window failed: window {id} is no longer open"
            )));
        }
        if IsIconic(hwnd) != 0 && ShowWindowAsync(hwnd, SW_RESTORE) == 0 {
            return Err(DesktopError::Backend(format!(
                "ShowWindowAsync failed to restore window {id}"
            )));
        }
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(DesktopError::Cancelled);
    }
    // The shell or the restore may have activated the target in the meantime.
    if unsafe { GetForegroundWindow() } == hwnd {
        return Ok(true);
    }
    // An accepted request can settle asynchronously. Sample the actual HWND
    // even when another window has the same title.
    let accepted = unsafe { SetForegroundWindow(hwnd) } != 0;
    let deadline = Instant::now() + FOREGROUND_SETTLE_TIMEOUT;
    let mut foreground = unsafe { GetForegroundWindow() };
    while accepted && foreground != hwnd && Instant::now() < deadline {
        if cancelled.load(Ordering::Acquire) {
            return Err(DesktopError::Cancelled);
        }
        std::thread::sleep(FOREGROUND_SETTLE_POLL);
        foreground = unsafe { GetForegroundWindow() };
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(DesktopError::Cancelled);
    }
    win32_plan::activation_result(raw, accepted, foreground as usize)
}

pub(super) async fn list_windows() -> Result<Option<Vec<FocusCandidate>>, DesktopError> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let _guard = CancelOnDrop(cancelled.clone());
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        if !tx.is_closed() && !cancelled.load(Ordering::Acquire) {
            let _ = tx.send(enumerate_visible_windows());
        }
    });
    let windows = rx
        .await
        .map_err(|error| DesktopError::Backend(error.to_string()))??;
    Ok(Some(windows))
}

pub(super) async fn focus_window_by_id(id: &str) -> Result<bool, DesktopError> {
    let raw = parse_hwnd_id(id)
        .ok_or_else(|| DesktopError::InvalidInput(format!("Invalid Windows window ID: {id}")))?;
    let id_owned = id.to_owned();
    let cancelled = Arc::new(AtomicBool::new(false));
    let _guard = CancelOnDrop(cancelled.clone());
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        if !tx.is_closed() && !cancelled.load(Ordering::Acquire) {
            let _ = tx.send(activate_hwnd(raw, &id_owned, &cancelled));
        }
    });
    rx.await
        .map_err(|error| DesktopError::Backend(error.to_string()))?
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> HANDLE;
    fn QueryFullProcessImageNameW(
        process: HANDLE,
        flags: u32,
        exe_name: *mut u16,
        size: *mut u32,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hwnd_id_accepts_pointer_hex_and_rejects_zero_or_garbage() {
        assert_eq!(parse_hwnd_id("0x1a2b"), Some(0x1a2b));
        assert_eq!(parse_hwnd_id("0x0000000000010204"), Some(0x10204));
        assert_eq!(parse_hwnd_id("42"), Some(42));
        assert_eq!(parse_hwnd_id("0x0"), None);
        assert_eq!(parse_hwnd_id("not-a-handle"), None);
    }

    #[test]
    fn windows_enumeration_produces_process_and_class_names_for_own_window() {
        use std::ptr::{null, null_mut};
        use windows_sys::{
            Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, SetPropW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
                WS_POPUP, WS_VISIBLE,
            },
            core::w,
        };

        struct TempWindow(HWND);
        impl Drop for TempWindow {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        DestroyWindow(self.0);
                    }
                }
            }
        }

        let create_window = |title: &str| -> TempWindow {
            let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    wide.as_ptr(),
                    WS_POPUP | WS_VISIBLE,
                    -32_000,
                    -32_000,
                    1,
                    1,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null(),
                )
            };
            assert!(
                !hwnd.is_null(),
                "CreateWindowExW failed: {}",
                std::io::Error::last_os_error()
            );
            TempWindow(hwnd)
        };

        let pid = std::process::id();
        let own_title = format!("DeskDiveFocusEnumTest-{pid}");
        let pill_title = format!("DeskDiveFocusPillTest-{pid}");
        let own = create_window(&own_title);
        let second = create_window(&own_title);
        let pill = create_window(&pill_title);
        unsafe {
            assert_ne!(
                SetPropW(pill.0, PILL_PROPERTY, 1usize as HANDLE),
                0,
                "SetPropW failed: {}",
                std::io::Error::last_os_error()
            );
        }

        let candidates = enumerate_visible_windows().expect("EnumWindows should succeed");
        let own_id = format!("{:p}", own.0);
        let second_id = format!("{:p}", second.0);
        assert_ne!(own_id, second_id);
        assert!(
            candidates
                .iter()
                .any(|c| c.id == second_id && c.title == own_title)
        );
        let found = candidates
            .iter()
            .find(|c| c.id == own_id)
            .unwrap_or_else(|| {
                panic!("expected own test window {own_id} ({own_title}) in {candidates:?}")
            });
        let expected_exe = std::env::current_exe()
            .ok()
            .and_then(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()))
            .expect("current test executable should have a filename");
        assert_eq!(found.title, own_title);
        assert!(
            found
                .app
                .as_deref()
                .is_some_and(|app| app.eq_ignore_ascii_case(&expected_exe)),
            "expected executable basename {expected_exe:?}, got {:?}",
            found.app
        );
        assert_eq!(found.class.as_deref(), Some("Static"));

        let pill_id = format!("{:p}", pill.0);
        assert!(
            !candidates.iter().any(|c| c.id == pill_id),
            "PILL_PROPERTY window {pill_id} must be excluded from enumeration"
        );
    }
}
