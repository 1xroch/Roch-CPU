//! The few calls the window makes to the desktop itself: the modal Yes/No prompts, the work
//! area, the light or dark preference and opening links. Win32 on Windows; on Linux links go to
//! `xdg-open`, and the window draws its prompts itself (see `main_window`).

#[cfg(windows)]
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
#[cfg(windows)]
use windows_sys::Win32::UI::Shell::ShellExecuteW;
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_ICONWARNING, MB_YESNO, MessageBoxW, SW_SHOWNORMAL,
};

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prompt {
    /// Warning icon, "No" as the default button (the dangerous-value prompt).
    Warning,
    /// Question icon, "Yes" as the default button.
    Question,
}

/// A modal Yes/No message box owned by the active window, like `MessageBox.Show(this, …)`.
#[cfg(windows)]
pub fn confirm(text: &str, caption: &str, kind: Prompt) -> bool {
    let (text, caption) = (wide(text), wide(caption));
    let flags = match kind {
        Prompt::Warning => MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        Prompt::Question => MB_YESNO | MB_ICONQUESTION,
    };
    // SAFETY: both strings are NUL-terminated UTF-16 buffers that outlive the call.
    unsafe { MessageBoxW(GetActiveWindow(), text.as_ptr(), caption.as_ptr(), flags) == IDYES }
}

/// The work area (desktop minus the taskbar) of the monitor containing `point`, in physical
/// pixels as `(left, top, right, bottom)` - WinForms' `Screen.FromPoint(p).WorkingArea`.
#[cfg(windows)]
pub fn work_area_at(x: i32, y: i32) -> Option<(i32, i32, i32, i32)> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint};
    // SAFETY: plain Win32 calls; `info` is a correctly sized MONITORINFO that outlives the call.
    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null() {
            return None;
        }
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return None;
        }
        let r = info.rcWork;
        Some((r.left, r.top, r.right, r.bottom))
    }
}

/// Whether a window with its corner at `at`, in screen pixels, would have its title bar on a
/// monitor. A position saved on one since unplugged must not open it out of reach.
#[cfg(windows)]
fn on_screen(at: (i32, i32)) -> bool {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint};
    let probe = POINT { x: at.0.saturating_add(40), y: at.1.saturating_add(10) };
    // SAFETY: a pure query.
    !unsafe { MonitorFromPoint(probe, MONITOR_DEFAULTTONULL) }.is_null()
}

/// Puts the main window back at a saved corner, before it is first shown. In screen pixels, on the
/// window itself: a position given in points is scaled by whichever monitor the window happens to be
/// created on, which is not always the one it belongs on.
#[cfg(windows)]
pub fn place_window(title: &str, at: (i32, i32)) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumThreadWindows, GetWindowTextW, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
    };
    struct Move<'a> {
        title: &'a str,
        at: (i32, i32),
    }
    unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> i32 {
        // SAFETY: lparam is the caller's Move, alive for the whole enumeration.
        let wanted = unsafe { &*(lparam as *const Move) };
        let mut text = [0u16; 96];
        // SAFETY: a bounded read of a window title into our buffer.
        let n = unsafe { GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32) };
        if n <= 0 || String::from_utf16_lossy(&text[..n as usize]) != wanted.title {
            return 1;
        }
        // SAFETY: moves a window owned by this thread.
        unsafe {
            SetWindowPos(hwnd, std::ptr::null_mut(), wanted.at.0, wanted.at.1, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE)
        };
        0
    }
    if on_screen(at) {
        let wanted = Move { title, at };
        // SAFETY: the callback reads `wanted` synchronously.
        unsafe { EnumThreadWindows(GetCurrentThreadId(), Some(visit), &wanted as *const Move as LPARAM) };
    }
}

/// Opens a URL or folder in the default shell handler (`Process.Start` with `UseShellExecute`).
#[cfg(windows)]
pub fn open_url(url: &str) {
    let (verb, file) = (wide("open"), wide(url));
    // SAFETY: NUL-terminated buffers that outlive the call; null parameters and directory are allowed.
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Whether Windows Apps are currently set to dark mode (`AppsUseLightTheme == 0`).
#[cfg(windows)]
pub fn system_dark() -> bool {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value_name = wide("AppsUseLightTheme");
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: NUL-terminated UTF-16 strings; plain read-only registry lookup.
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != ERROR_SUCCESS {
            return false;
        }
        let mut data = 1u32;
        let mut data_len = std::mem::size_of::<u32>() as u32;
        let mut val_type = 0u32;
        let status = RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null(),
            &mut val_type,
            &mut data as *mut u32 as *mut u8,
            &mut data_len,
        );
        RegCloseKey(hkey);
        status == ERROR_SUCCESS && val_type == REG_DWORD && data == 0
    }
}

/// Trim unused pages from the process working set (e.g. when minimised or after startup settles).
#[cfg(windows)]
pub fn trim_working_set() {
    use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: GetCurrentProcess returns the current-process pseudo-handle.
    unsafe {
        K32EmptyWorkingSet(GetCurrentProcess());
    }
}

/// Apply window opacity (`0.3..=1.0`) to every visible top-level window on the UI thread, and keep
/// DWM native title bars on child windows aligned with `dark`.
#[cfg(windows)]
pub fn apply_process_window_style(opacity: f32, dark: bool) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmGetWindowAttribute, DwmSetWindowAttribute,
    };
    use windows_sys::Win32::Graphics::Gdi::{RDW_FRAME, RDW_INVALIDATE, RedrawWindow};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumThreadWindows, GWL_EXSTYLE, GWL_STYLE, GetWindowLongW, IsWindowVisible, LWA_ALPHA,
        SetLayeredWindowAttributes, SetWindowLongW, WS_CAPTION, WS_EX_LAYERED,
    };

    const DWMWA_COLOR_DEFAULT: u32 = 0xFFFF_FFFF;

    struct State {
        alpha: u8,
        dark: bool,
    }

    unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> i32 {
        // SAFETY: lparam points to `State` on the stack for the duration of EnumThreadWindows.
        let state = unsafe { &*(lparam as *const State) };
        let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
        let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        // Apply opacity to top-level visible windows.
        if unsafe { IsWindowVisible(hwnd) } != 0 {
            if state.alpha < 255 {
                if (ex & WS_EX_LAYERED) == 0 {
                    unsafe { SetWindowLongW(hwnd, GWL_EXSTYLE, (ex | WS_EX_LAYERED) as i32) };
                }
                unsafe { SetLayeredWindowAttributes(hwnd, 0, state.alpha, LWA_ALPHA) };
            } else if (ex & WS_EX_LAYERED) != 0 {
                unsafe { SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) };
                unsafe { SetWindowLongW(hwnd, GWL_EXSTYLE, (ex & !WS_EX_LAYERED) as i32) };
            }
        }
        // Sync native DWM title bar on decorated child windows (Settings, Log, Per-Core, CO).
        if (style & WS_CAPTION) == WS_CAPTION {
            let mut current: i32 = 0;
            let got = unsafe {
                DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                    &mut current as *mut i32 as *mut _,
                    4,
                )
            };
            let want: i32 = state.dark.into();
            if got == 0 && (current != 0) != state.dark {
                let hr = unsafe {
                    DwmSetWindowAttribute(
                        hwnd,
                        DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                        &want as *const i32 as *const _,
                        4,
                    )
                };
                if hr == 0 && unsafe { IsWindowVisible(hwnd) } != 0 {
                    let nudge: u32 = if state.dark { 0x0020_2020 } else { 0x00FF_FFFF };
                    let default = DWMWA_COLOR_DEFAULT;
                    unsafe {
                        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR as u32, &nudge as *const u32 as *const _, 4);
                        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR as u32, &default as *const u32 as *const _, 4);
                        let _ = RedrawWindow(hwnd, std::ptr::null(), std::ptr::null_mut(), RDW_FRAME | RDW_INVALIDATE);
                    }
                }
            }
        }
        1
    }

    let alpha = (opacity.clamp(0.3, 1.0) * 255.0).round() as u8;
    let state = State { alpha, dark };
    // SAFETY: callback reads `state` synchronously during EnumThreadWindows.
    unsafe { EnumThreadWindows(GetCurrentThreadId(), Some(visit), &state as *const State as LPARAM) };
}

/// No portable way to ask a Wayland compositor for the work area; the caller uses the monitor.
#[cfg(not(windows))]
pub fn work_area_at(_x: i32, _y: i32) -> Option<(i32, i32, i32, i32)> {
    None
}

/// Opens a URL or folder with the desktop's handler. Errors are ignored; the child is reaped in the background.
#[cfg(not(windows))]
pub fn open_url(url: &str) {
    if let Ok(mut child) = std::process::Command::new("xdg-open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// The desktop's light or dark preference. Asking starts a process, which the window cannot stop for
/// every couple of seconds, so only the first call waits for the answer. Later ones say what is known
/// and ask again on the side, which puts a change on screen one check later.
#[cfg(not(windows))]
pub fn system_dark() -> bool {
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    const UNKNOWN: u8 = 0;
    const LIGHT: u8 = 1;
    const DARK: u8 = 2;
    static KNOWN: AtomicU8 = AtomicU8::new(UNKNOWN);
    static ASKING: AtomicBool = AtomicBool::new(false);
    let learn = |dark: bool| KNOWN.store(if dark { DARK } else { LIGHT }, Ordering::SeqCst);

    let known = KNOWN.load(Ordering::SeqCst);
    if known == UNKNOWN {
        let dark = ask_system_dark();
        learn(dark);
        return dark;
    }
    if !ASKING.swap(true, Ordering::SeqCst) {
        let spawned = std::thread::Builder::new().name("RochCPU theme".into()).spawn(move || {
            learn(ask_system_dark());
            ASKING.store(false, Ordering::SeqCst);
        });
        if spawned.is_err() {
            ASKING.store(false, Ordering::SeqCst);
        }
    }
    known == DARK
}

/// The GNOME setting, which most desktops keep in step with their own, else the GTK theme's name.
/// A desktop with neither gets the app's own default (light).
#[cfg(not(windows))]
fn ask_system_dark() -> bool {
    let scheme = std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "color-scheme"])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).to_lowercase());
    match scheme {
        Some(scheme) => scheme.contains("dark"),
        None => std::env::var("GTK_THEME").is_ok_and(|t| t.to_lowercase().contains("dark")),
    }
}

/// Whether a window may put itself above the others. Wayland gives a program no way to ask.
pub fn can_stay_on_top() -> bool {
    let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    cfg!(windows) || !(set("WAYLAND_DISPLAY") || set("WAYLAND_SOCKET"))
}

#[cfg(not(windows))]
pub fn place_window(_title: &str, _at: (i32, i32)) {}

#[cfg(not(windows))]
pub fn trim_working_set() {}

#[cfg(not(windows))]
pub fn apply_process_window_style(_opacity: f32, _dark: bool) {}

#[cfg(all(test, windows))]
mod tests {
    use super::on_screen;

    #[test]
    fn a_position_on_no_monitor_is_not_restored() {
        assert!(!on_screen((-200_000, -200_000)));
        assert!(!on_screen((i32::MAX, i32::MAX)));
    }
}
