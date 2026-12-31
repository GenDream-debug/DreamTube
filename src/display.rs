//! Picks the Linux display server before the window opens.
//!
//! Some Wayland compositors (ChromeOS's Linux container among them) accept the
//! window but never show it. X11, through XWayland, works there. The choice is:
//! `STREAMTUBE_BACKEND=x11|wayland` if set, else the "Display server" setting,
//! else X11 inside ChromeOS and Wayland elsewhere. If a Wayland window still
//! hasn't drawn anything after a while, the app restarts itself on X11 and keeps
//! that setting.
use std::sync::atomic::{AtomicBool, Ordering};

/// Set once the main window has drawn its first frame.
static DRAWN: AtomicBool = AtomicBool::new(false);
/// Set in the environment of a copy started by the fallback.
const RELAUNCHED: &str = "STREAMTUBE_RELAUNCHED";
/// How long a Wayland window may take to show up before falling back.
#[cfg(target_os = "linux")]
const GRACE: std::time::Duration = std::time::Duration::from_secs(12);

pub fn mark_drawn() {
    DRAWN.store(true, Ordering::Relaxed);
}

/// Whether this process was started by the fallback (it must not hand over to
/// the copy that started it).
pub fn relaunched() -> bool {
    std::env::var_os(RELAUNCHED).is_some()
}

/// Call at startup, before any threads that read the environment.
#[cfg(target_os = "linux")]
pub fn choose() {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    if !wayland || !x11 {
        // only one of them is available: nothing to choose
        return;
    }
    let forced = std::env::var("STREAMTUBE_BACKEND")
        .unwrap_or_default()
        .to_lowercase();
    let setting = crate::store::settings_snapshot().display_server.clone();
    let use_x11 = match forced.as_str() {
        "x11" => true,
        "wayland" => false,
        _ => setting == "x11" || (setting == "auto" && in_chromeos()),
    };
    if use_x11 {
        // SAFETY: called from main before other threads start
        unsafe { std::env::remove_var("WAYLAND_DISPLAY") };
        return;
    }
    if forced == "wayland" || setting == "wayland" || relaunched() {
        return;
    }
    // safety net: no frame on screen after a while means the window never appeared
    std::thread::spawn(|| {
        std::thread::sleep(GRACE);
        if DRAWN.load(Ordering::Relaxed) {
            return;
        }
        eprintln!(
            "DreamTube: the Wayland window didn't appear; restarting on X11 (Settings → Backend & network → Display server)"
        );
        crate::store::update_settings(|s| s.display_server = "x11".into());
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let started = std::process::Command::new(exe)
            .args(std::env::args_os().skip(1))
            .env_remove("WAYLAND_DISPLAY")
            .env(RELAUNCHED, "1")
            .spawn();
        if started.is_ok() {
            std::process::exit(0);
        }
    });
}

#[cfg(not(target_os = "linux"))]
pub fn choose() {}

#[derive(Clone, Debug, PartialEq)]
pub struct MonitorChoice {
    pub id: String,
    pub label: String,
    pub is_primary: bool,
}

pub fn detected_monitors(cx: &gpui_kit::App) -> Vec<MonitorChoice> {
    let primary_id = cx.primary_display().map(|d| d.id());
    cx.displays()
        .into_iter()
        .enumerate()
        .filter_map(|(i, d)| {
            let id = d.uuid().ok()?.to_string();
            let is_primary = primary_id == Some(d.id());
            let (w, h) = monitor_resolution(d.as_ref());
            let label = if is_primary {
                format!(
                    "{} {} · {}×{} ({})",
                    crate::i18n::t("Monitor"),
                    i + 1,
                    w,
                    h,
                    crate::i18n::t("Primary")
                )
            } else {
                format!("{} {} · {}×{}", crate::i18n::t("Monitor"), i + 1, w, h)
            };
            Some(MonitorChoice {
                id,
                label,
                is_primary,
            })
        })
        .collect()
}

pub fn preferred_display(cx: &gpui_kit::App) -> Option<std::rc::Rc<dyn gpui_kit::PlatformDisplay>> {
    let pref = crate::store::settings_snapshot().preferred_monitor.clone();
    if pref.is_empty() {
        return None;
    }
    cx.displays()
        .into_iter()
        .find(|d| d.uuid().is_ok_and(|u| u.to_string() == pref))
}

#[cfg(windows)]
fn monitor_resolution(d: &dyn gpui_kit::PlatformDisplay) -> (i32, i32) {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
    let hmon = HMONITOR(u64::from(d.id()) as _);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: cbSize is initialized properly before calling GetMonitorInfoW.
    if unsafe { GetMonitorInfoW(hmon, &mut info).as_bool() } {
        let rc = info.rcMonitor;
        return (rc.right - rc.left, rc.bottom - rc.top);
    }
    let sz = d.bounds().size;
    (f32::from(sz.width) as i32, f32::from(sz.height) as i32)
}

#[cfg(not(windows))]
fn monitor_resolution(d: &dyn gpui_kit::PlatformDisplay) -> (i32, i32) {
    let sz = d.bounds().size;
    (f32::from(sz.width) as i32, f32::from(sz.height) as i32)
}

#[cfg(windows)]
thread_local! {
    static PRE_FS_RECT: std::cell::Cell<Option<(isize, windows::Win32::Foundation::RECT)>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(windows)]
pub fn prepare_fullscreen_monitor(window: &gpui_kit::Window, cx: &gpui_kit::App) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowRect, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos,
    };

    let Some(target) = preferred_display(cx) else {
        return;
    };
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(raw) = handle.as_raw() else {
        return;
    };
    let hwnd = HWND(raw.hwnd.get() as _);
    let target_hmon = HMONITOR(u64::from(target.id()) as _);
    // SAFETY: hwnd belongs to the live main window; info.cbSize is initialized.
    unsafe {
        let current = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if current == target_hmon {
            PRE_FS_RECT.set(None);
            return;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_ok() {
            PRE_FS_RECT.set(Some((raw.hwnd.get(), rect)));
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(target_hmon, &mut info).as_bool() {
            return;
        }
        let work = info.rcWork;
        let cur_w = (rect.right - rect.left).max(640);
        let cur_h = (rect.bottom - rect.top).max(400);
        let work_w = (work.right - work.left).max(640);
        let work_h = (work.bottom - work.top).max(400);
        let _ = SetWindowPos(
            hwnd,
            None,
            work.left + 40,
            work.top + 40,
            cur_w.min(work_w),
            cur_h.min(work_h),
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

#[cfg(windows)]
pub fn restore_pre_fullscreen_monitor(window: &gpui_kit::Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos};

    let Some((saved_hwnd, rect)) = PRE_FS_RECT.take() else {
        return;
    };
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(raw) = handle.as_raw() else {
        return;
    };
    if raw.hwnd.get() != saved_hwnd {
        return;
    }
    let hwnd = HWND(raw.hwnd.get() as _);
    // SAFETY: hwnd matches the saved live window handle.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

#[cfg(not(windows))]
pub fn prepare_fullscreen_monitor(_window: &gpui_kit::Window, _cx: &gpui_kit::App) {}

#[cfg(not(windows))]
pub fn restore_pre_fullscreen_monitor(_window: &gpui_kit::Window) {}

/// ChromeOS runs Linux apps in a container that has this folder.
#[cfg(target_os = "linux")]
fn in_chromeos() -> bool {
    std::path::Path::new("/opt/google/cros-containers").is_dir()
        || std::env::var_os("SOMMELIER_VERSION").is_some()
}
