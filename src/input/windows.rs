/// Windows: use GetSystemMetrics to get logical screen size (respects DPI scaling)
pub fn get_logical_screen_size() -> (u32, u32) {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    unsafe {
        let w = GetSystemMetrics(SM_CXSCREEN) as u32;
        let h = GetSystemMetrics(SM_CYSCREEN) as u32;
        if w > 0 && h > 0 {
            (w, h)
        } else {
            (1920, 1080)
        }
    }
}

/// Current cursor position in the same coordinate space SendInput uses.
/// Used to verify that injected input actually reaches the desktop instead of
/// being silently discarded (UIPI / secure desktop / wrong session).
pub fn get_cursor_pos() -> Option<(i32, i32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    unsafe {
        let mut p = POINT::default();
        if GetCursorPos(&mut p).is_ok() {
            Some((p.x, p.y))
        } else {
            None
        }
    }
}

/// Read a window's title, truncated to a sane length. Never panics.
fn window_title(hwnd: windows::Win32::Foundation::HWND) -> String {
    use windows::Win32::UI::WindowsAndMessaging::GetWindowTextW;

    if hwnd.0.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 160];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if n <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

/// Top-level window under a screen point: (HWND as isize, title). Used to see
/// whether an injected click lands on the intended window.
pub fn window_at_point(x: i32, y: i32) -> Option<(isize, String)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, WindowFromPoint, GA_ROOT};

    unsafe {
        let hwnd = WindowFromPoint(POINT { x, y });
        if hwnd.0.is_null() {
            return None;
        }
        let root = GetAncestor(hwnd, GA_ROOT);
        let top = if root.0.is_null() { hwnd } else { root };
        Some((top.0 as isize, window_title(top)))
    }
}

fn user_object_name(h: windows::Win32::Foundation::HANDLE) -> Option<String> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::StationsAndDesktops::{GetUserObjectInformationW, UOI_NAME};

    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    unsafe {
        GetUserObjectInformationW(
            HANDLE(h.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            (buf.len() * std::mem::size_of::<u16>()) as u32,
            Some(&mut needed),
        )
        .ok()?;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..n]))
}

/// Name of the desktop this thread is attached to (normally "Default").
pub fn thread_desktop_name() -> Option<String> {
    use windows::Win32::System::StationsAndDesktops::GetThreadDesktop;
    use windows::Win32::System::Threading::GetCurrentThreadId;

    unsafe {
        let h = GetThreadDesktop(GetCurrentThreadId()).ok()?;
        user_object_name(windows::Win32::Foundation::HANDLE(h.0))
    }
}

/// Name of the desktop that currently receives user input ("Default" when the
/// session is unlocked and active, "Winlogon" when the workstation is locked).
/// If this differs from `thread_desktop_name()`, SendInput is silently
/// discarded - which looks exactly like "clicks do nothing".
pub fn input_desktop_name() -> Option<String> {
    use windows::Win32::System::StationsAndDesktops::{
        OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
    };

    unsafe {
        let h = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS).ok()?;
        user_object_name(windows::Win32::Foundation::HANDLE(h.0))
    }
}

/// Whether this process runs elevated. A non-elevated process cannot inject
/// input into a higher-integrity (elevated) window; SendInput fails without
/// reporting an error, and enigo ignores the return value.
pub fn is_process_elevated() -> Option<bool> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut elev = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .ok()?;
        Some(elev.TokenIsElevated != 0)
    }
}

/// Whether the process owning a window runs elevated. `None` when the token
/// cannot be queried, which usually means the target has a higher integrity
/// level and UIPI will drop our injected input.
pub fn window_process_elevated(hwnd: isize) -> Option<bool> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(HWND(hwnd as *mut core::ffi::c_void), Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(proc, TOKEN_QUERY, &mut token).is_ok();
        let result = if opened {
            let mut elev = TOKEN_ELEVATION::default();
            let mut len = 0u32;
            GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elev as *mut _ as *mut core::ffi::c_void),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut len,
            )
            .ok()
            .map(|_| elev.TokenIsElevated != 0)
        } else {
            None
        };
        let _ = CloseHandle(proc);
        result
    }
}

/// Currently focused top-level window: (HWND as isize, title).
pub fn foreground_window() -> Option<(isize, String)> {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        Some((hwnd.0 as isize, window_title(hwnd)))
    }
}
