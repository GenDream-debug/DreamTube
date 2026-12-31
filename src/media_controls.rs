use crate::media_session::{self, Clock, Command, Snapshot, State};
use crate::player::controller::{Player, player, tab_players};
use crate::store;
use futures::{StreamExt, channel::mpsc};
use gpui_kit::{App, Window};
use parking_lot::Mutex;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering, fence};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use windows::Foundation::{TimeSpan, TypedEventHandler, Uri};
use windows::Media::{
    MediaPlaybackStatus, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
    SystemMediaTransportControls, SystemMediaTransportControlsButton as Button,
    SystemMediaTransportControlsButtonPressedEventArgs,
    SystemMediaTransportControlsTimelineProperties,
};
use windows::Storage::Streams::RandomAccessStreamReference;
use windows::Win32::Foundation::{E_NOINTERFACE, HWND, LPARAM, LRESULT, PROPERTYKEY, S_OK, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HDC,
};
use windows::Win32::Media::Audio::{
    DEVICE_STATE, DEVICE_STATE_DISABLED, DEVICE_STATE_NOTPRESENT, DEVICE_STATE_UNPLUGGED,
    EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Vtbl,
    MMDeviceEnumerator, eConsole, eMultimedia, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;
use windows::Win32::UI::Shell::{
    DefSubclassProc, ITaskbarList3, RemoveWindowSubclass, SetWindowSubclass, THB_FLAGS, THB_ICON,
    THB_TOOLTIP, THBF_DISABLED, THBF_ENABLED, THBN_CLICKED, THUMBBUTTON, TaskbarList,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyIcon, HICON, ICONINFO, RegisterWindowMessageW, WM_COMMAND,
    WM_NCDESTROY, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK,
};
use windows::core::{GUID, HRESULT, HSTRING, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, factory, w};

const SUBCLASS_ID: usize = 2;
const THUMB_PREV_ID: u32 = 101;
const THUMB_PLAY_PAUSE_ID: u32 = 102;
const THUMB_NEXT_ID: u32 = 103;

static TASKBAR_BTN_CREATED: OnceLock<u32> = OnceLock::new();
static WIN_EVENTS: OnceLock<mpsc::UnboundedSender<WinMediaEvent>> = OnceLock::new();

#[derive(Clone, Copy)]
enum WinMediaEvent {
    Previous,
    PlayPause,
    Next,
    AutoPause,
    TaskbarCreated,
}

#[derive(Clone, Copy)]
enum Glyph {
    Previous,
    Play,
    Pause,
    Next,
}

struct ThumbIcons {
    prev: HICON,
    play: HICON,
    pause: HICON,
    next: HICON,
}

impl ThumbIcons {
    fn create() -> Self {
        Self {
            prev: create_glyph_icon(Glyph::Previous),
            play: create_glyph_icon(Glyph::Play),
            pause: create_glyph_icon(Glyph::Pause),
            next: create_glyph_icon(Glyph::Next),
        }
    }

    fn destroy(&mut self) {
        // SAFETY: each HICON is owned exclusively by ThumbIcons and destroyed once.
        unsafe {
            for icon in [self.prev, self.play, self.pause, self.next] {
                if !icon.is_invalid() {
                    let _ = DestroyIcon(icon);
                }
            }
        }
        self.prev = HICON::default();
        self.play = HICON::default();
        self.pause = HICON::default();
        self.next = HICON::default();
    }
}

fn fill_pixel(buf: &mut [u32], size: usize, x: i32, y: i32, argb: u32) {
    if x >= 0 && y >= 0 && (x as usize) < size && (y as usize) < size {
        buf[y as usize * size + x as usize] = argb;
    }
}

fn draw_glyph_pixels(buf: &mut [u32], size: usize, glyph: Glyph, color: u32, pad: i32) {
    let s = size as i32;
    let cy = s / 2;
    let top = 2 + pad;
    let bot = s - 3 - pad;
    let half_h = (bot - top).max(2) as f32 / 2.0;
    match glyph {
        Glyph::Play => {
            let x0 = 4 - pad;
            let x1 = 12 + pad;
            let span = (x1 - x0).max(1) as f32;
            for y in top..=bot {
                let dy = (y as f32 - cy as f32).abs();
                let frac = (1.0 - dy / (half_h + 0.5)).clamp(0.0, 1.0);
                let max_x = x0 + (frac * span).round() as i32;
                for x in x0..=max_x {
                    fill_pixel(buf, size, x, y, color);
                }
            }
        }
        Glyph::Pause => {
            for y in top..=bot {
                for x in (3 - pad)..=(6 + pad) {
                    fill_pixel(buf, size, x, y, color);
                }
                for x in (9 - pad)..=(12 + pad) {
                    fill_pixel(buf, size, x, y, color);
                }
            }
        }
        Glyph::Next => {
            let x0 = 3 - pad;
            let x1 = 10 + pad;
            let span = (x1 - x0).max(1) as f32;
            for y in top..=bot {
                let dy = (y as f32 - cy as f32).abs();
                let frac = (1.0 - dy / (half_h + 0.5)).clamp(0.0, 1.0);
                let max_x = x0 + (frac * span).round() as i32;
                for x in x0..=max_x {
                    fill_pixel(buf, size, x, y, color);
                }
                for x in (11 - pad)..=(12 + pad) {
                    fill_pixel(buf, size, x, y, color);
                }
            }
        }
        Glyph::Previous => {
            let x0 = 5 - pad;
            let x1 = 12 + pad;
            let span = (x1 - x0).max(1) as f32;
            for y in top..=bot {
                let dy = (y as f32 - cy as f32).abs();
                let frac = (1.0 - dy / (half_h + 0.5)).clamp(0.0, 1.0);
                let min_x = x1 - (frac * span).round() as i32;
                for x in min_x..=x1 {
                    fill_pixel(buf, size, x, y, color);
                }
                for x in (3 - pad)..=(4 + pad) {
                    fill_pixel(buf, size, x, y, color);
                }
            }
        }
    }
}

fn create_glyph_icon(glyph: Glyph) -> HICON {
    const SIZE: usize = 16;
    let mut pixels = vec![0u32; SIZE * SIZE];
    // Subtle dark backing + crisp white foreground so buttons read well on light & dark taskbars.
    draw_glyph_pixels(&mut pixels, SIZE, glyph, 0xCC181818, 1);
    draw_glyph_pixels(&mut pixels, SIZE, glyph, 0xFFFFFFFF, 0);

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE as i32,
            biHeight: -(SIZE as i32), // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: CreateDIBSection / CreateBitmap / CreateIconIndirect use valid sizes and clean up bitmaps.
    unsafe {
        let Ok(color_bmp) =
            CreateDIBSection(Some(HDC::default()), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            return HICON::default();
        };
        if !bits.is_null() {
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u32, pixels.len());
        }
        let mask_bytes = [0u8; SIZE * 2];
        let mask_bmp = CreateBitmap(
            SIZE as i32,
            SIZE as i32,
            1,
            1,
            Some(mask_bytes.as_ptr() as *const std::ffi::c_void),
        );
        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(color_bmp.into());
        if !mask_bmp.is_invalid() {
            let _ = DeleteObject(mask_bmp.into());
        }
        icon
    }
}

fn fill_tooltip(dest: &mut [u16; 260], text: &str) {
    dest.fill(0);
    for (slot, ch) in dest.iter_mut().take(259).zip(text.encode_utf16()) {
        *slot = ch;
    }
}

fn make_thumb_button(id: u32, icon: HICON, tip: &str, enabled: bool) -> THUMBBUTTON {
    let mut btn = THUMBBUTTON {
        dwMask: THB_ICON | THB_TOOLTIP | THB_FLAGS,
        iId: id,
        hIcon: icon,
        dwFlags: if enabled { THBF_ENABLED } else { THBF_DISABLED },
        ..Default::default()
    };
    fill_tooltip(&mut btn.szTip, tip);
    btn
}

struct ThumbBar {
    hwnd: HWND,
    taskbar: Option<ITaskbarList3>,
    added: bool,
    icons: ThumbIcons,
    last: Option<(bool, bool, bool, bool)>,
}

impl ThumbBar {
    fn new(hwnd: HWND) -> Self {
        let mut bar = Self {
            hwnd,
            taskbar: None,
            added: false,
            icons: ThumbIcons::create(),
            last: None,
        };
        bar.ensure_init();
        bar
    }

    fn reset(&mut self) {
        self.added = false;
        self.last = None;
        self.ensure_init();
    }

    fn ensure_init(&mut self) {
        if self.added {
            return;
        }
        // SAFETY: ITaskbarList3 runs on the main window's STA UI thread.
        unsafe {
            let taskbar = match &self.taskbar {
                Some(t) => t.clone(),
                None => {
                    let Ok(t) =
                        CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
                    else {
                        return;
                    };
                    if t.HrInit().is_err() {
                        return;
                    }
                    self.taskbar = Some(t.clone());
                    t
                }
            };
            let buttons = [
                make_thumb_button(
                    THUMB_PREV_ID,
                    self.icons.prev,
                    crate::i18n::t("Previous"),
                    false,
                ),
                make_thumb_button(
                    THUMB_PLAY_PAUSE_ID,
                    self.icons.play,
                    crate::i18n::t("Play"),
                    false,
                ),
                make_thumb_button(
                    THUMB_NEXT_ID,
                    self.icons.next,
                    crate::i18n::t("Next"),
                    false,
                ),
            ];
            if taskbar.ThumbBarAddButtons(self.hwnd, &buttons).is_ok() {
                self.added = true;
            }
        }
    }

    fn update(&mut self, enabled: bool, playing: bool, prev: bool, next: bool) {
        if !self.added {
            self.ensure_init();
        }
        if !self.added || self.last == Some((enabled, playing, prev, next)) {
            return;
        }
        let Some(taskbar) = &self.taskbar else {
            return;
        };
        let (pp_icon, pp_tip) = if playing {
            (self.icons.pause, crate::i18n::t("Pause"))
        } else {
            (self.icons.play, crate::i18n::t("Play"))
        };
        let buttons = [
            make_thumb_button(
                THUMB_PREV_ID,
                self.icons.prev,
                crate::i18n::t("Previous"),
                enabled && prev,
            ),
            make_thumb_button(THUMB_PLAY_PAUSE_ID, pp_icon, pp_tip, enabled),
            make_thumb_button(
                THUMB_NEXT_ID,
                self.icons.next,
                crate::i18n::t("Next"),
                enabled && next,
            ),
        ];
        // SAFETY: buttons live on the stack for the duration of the COM call.
        if unsafe { taskbar.ThumbBarUpdateButtons(self.hwnd, &buttons) }.is_ok() {
            self.last = Some((enabled, playing, prev, next));
        }
    }

    fn sync_from_player(&mut self, p: &Player) {
        let enabled = p.video.is_some() && p.error.is_none();
        let playing = enabled && !p.paused && !p.eof;
        let next = p.queue_pos.is_some_and(|i| i + 1 < p.queue.len());
        let prev = p.queue_pos.is_some_and(|i| i > 0);
        self.update(enabled, playing, prev, next);
    }

    fn destroy(&mut self) {
        self.icons.destroy();
    }
}

fn to_timespan(secs: f64) -> TimeSpan {
    TimeSpan {
        Duration: (secs.max(0.0) * 10_000_000.0).round() as i64,
    }
}

#[derive(Default)]
struct Published {
    video: Option<(String, String, String)>,
    playback: Option<(MediaPlaybackStatus, bool, bool)>,
    rate: Option<f64>,
    timeline: Option<(f64, bool)>,
    clock: Clock,
}

impl Published {
    fn update(
        &mut self,
        transport: &SystemMediaTransportControls,
        thumbbar: &Rc<RefCell<ThumbBar>>,
        snapshot: Option<Snapshot>,
        time: f64,
    ) -> windows::core::Result<()> {
        let Some(snap) = snapshot else {
            thumbbar.borrow_mut().update(false, false, false, false);
            if self.video.is_some() || self.playback.is_some() {
                let display = transport.DisplayUpdater()?;
                display.ClearAll()?;
                display.Update()?;
                transport.SetIsEnabled(false)?;
                transport.SetPlaybackStatus(MediaPlaybackStatus::Closed)?;
                self.video = None;
                self.playback = None;
                self.rate = None;
                self.timeline = None;
                self.clock = Clock::default();
            }
            return Ok(());
        };

        let meta = (snap.id.clone(), snap.title.clone(), snap.channel.clone());
        let track_changed = self.video.as_ref() != Some(&meta);
        if track_changed {
            let display = transport.DisplayUpdater()?;
            display.SetType(MediaPlaybackType::Music)?;
            let properties = display.MusicProperties()?;
            properties.SetTitle(&HSTRING::from(&snap.title))?;
            properties.SetArtist(&HSTRING::from(&snap.channel))?;
            if let Ok(uri) = Uri::CreateUri(&HSTRING::from(media_session::thumbnail_url(&snap.id)))
            {
                if let Ok(thumb) = RandomAccessStreamReference::CreateFromUri(&uri) {
                    let _ = display.SetThumbnail(&thumb);
                }
            }
            display.Update()?;
            self.video = Some(meta);
        }

        let status = match snap.state {
            State::Playing => MediaPlaybackStatus::Playing,
            State::Paused => MediaPlaybackStatus::Paused,
            State::Stopped => MediaPlaybackStatus::Stopped,
        };
        thumbbar.borrow_mut().update(
            true,
            status == MediaPlaybackStatus::Playing,
            snap.can_previous,
            snap.can_next,
        );
        let pb = (status, snap.can_next, snap.can_previous);
        if self.playback != Some(pb) {
            transport.SetIsEnabled(true)?;
            transport.SetIsPlayEnabled(true)?;
            transport.SetIsPauseEnabled(true)?;
            transport.SetIsStopEnabled(true)?;
            transport.SetIsNextEnabled(snap.can_next)?;
            transport.SetIsPreviousEnabled(snap.can_previous)?;
            transport.SetPlaybackStatus(status)?;
            self.playback = Some(pb);
        }

        let prev_rate = self.rate.unwrap_or(0.0);
        let rate_changed = self.rate != Some(snap.rate);
        if rate_changed {
            let _ = transport.SetPlaybackRate(snap.rate);
            self.rate = Some(snap.rate);
        }

        let tl_meta = (snap.duration, snap.can_seek());
        let tl_changed = self.timeline != Some(tl_meta);
        if track_changed || rate_changed || tl_changed || self.clock.drifted(prev_rate, time) {
            let clamped = if snap.duration > 0.0 {
                time.clamp(0.0, snap.duration)
            } else {
                time.max(0.0)
            };
            let timeline = SystemMediaTransportControlsTimelineProperties::new()?;
            timeline.SetStartTime(to_timespan(0.0))?;
            timeline.SetMinSeekTime(to_timespan(0.0))?;
            timeline.SetEndTime(to_timespan(snap.duration))?;
            timeline.SetMaxSeekTime(to_timespan(if snap.can_seek() {
                snap.duration
            } else {
                0.0
            }))?;
            timeline.SetPosition(to_timespan(clamped))?;
            transport.UpdateTimelineProperties(&timeline)?;
            self.clock.set(clamped);
            self.timeline = Some(tl_meta);
        }

        Ok(())
    }
}

extern "system" fn media_subclass_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if message == WM_COMMAND {
        let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
        if code == THBN_CLICKED {
            let id = (wparam.0 & 0xFFFF) as u32;
            let event = match id {
                THUMB_PREV_ID => Some(WinMediaEvent::Previous),
                THUMB_PLAY_PAUSE_ID => Some(WinMediaEvent::PlayPause),
                THUMB_NEXT_ID => Some(WinMediaEvent::Next),
                _ => None,
            };
            if let (Some(ev), Some(tx)) = (event, WIN_EVENTS.get()) {
                let _ = tx.unbounded_send(ev);
                return LRESULT(0);
            }
        }
    } else if message == WM_WTSSESSION_CHANGE && wparam.0 as u32 == WTS_SESSION_LOCK {
        if let Some(tx) = WIN_EVENTS.get() {
            let _ = tx.unbounded_send(WinMediaEvent::AutoPause);
        }
    } else if TASKBAR_BTN_CREATED.get() == Some(&message) {
        if let Some(tx) = WIN_EVENTS.get() {
            let _ = tx.unbounded_send(WinMediaEvent::TaskbarCreated);
        }
    } else if message == WM_NCDESTROY {
        // SAFETY: unregister only notifications installed by this module on this HWND.
        unsafe {
            let _ = WTSUnRegisterSessionNotification(window);
            let _ = RemoveWindowSubclass(window, Some(media_subclass_proc), SUBCLASS_ID);
        }
    }
    // SAFETY: forward unhandled messages to the previous subclass/window procedure.
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}

unsafe fn pcwstr_to_string(ptr: &PCWSTR) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: caller provides a valid null-terminated UTF-16 string pointer from Core Audio.
    unsafe { ptr.to_string().ok() }
}

#[repr(C)]
struct AudioEndpointCom {
    vtbl: &'static IMMNotificationClient_Vtbl,
    ref_count: AtomicU32,
    tx: mpsc::UnboundedSender<WinMediaEvent>,
    current_default: Mutex<Option<String>>,
    last_fired: Mutex<Option<Instant>>,
}

impl AudioEndpointCom {
    fn fire_debounced(&self) {
        let mut last = self.last_fired.lock();
        if last.is_some_and(|t| t.elapsed() < Duration::from_millis(400)) {
            return;
        }
        *last = Some(Instant::now());
        let _ = self.tx.unbounded_send(WinMediaEvent::AutoPause);
    }
}

unsafe extern "system" fn watcher_query_interface(
    this: *mut std::ffi::c_void,
    iid: *const GUID,
    out: *mut *mut std::ffi::c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_NOINTERFACE;
    }
    // SAFETY: caller provides valid pointers for QueryInterface.
    unsafe {
        let want = *iid;
        if want == IUnknown::IID || want == IMMNotificationClient::IID {
            let obj = &*(this as *const AudioEndpointCom);
            obj.ref_count.fetch_add(1, Ordering::Relaxed);
            *out = this;
            S_OK
        } else {
            *out = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn watcher_add_ref(this: *mut std::ffi::c_void) -> u32 {
    // SAFETY: `this` points to a live Box-allocated AudioEndpointCom.
    unsafe {
        let obj = &*(this as *const AudioEndpointCom);
        obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }
}

unsafe extern "system" fn watcher_release(this: *mut std::ffi::c_void) -> u32 {
    // SAFETY: `this` points to a live Box-allocated AudioEndpointCom with ref_count >= 1.
    unsafe {
        let obj = &*(this as *const AudioEndpointCom);
        let prev = obj.ref_count.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            fence(Ordering::Acquire);
            drop(Box::from_raw(this as *mut AudioEndpointCom));
        }
        prev - 1
    }
}

unsafe extern "system" fn watcher_on_device_state_changed(
    this: *mut std::ffi::c_void,
    pwstrdeviceid: PCWSTR,
    dwnewstate: DEVICE_STATE,
) -> HRESULT {
    let disconnected = dwnewstate.0
        & (DEVICE_STATE_UNPLUGGED.0 | DEVICE_STATE_NOTPRESENT.0 | DEVICE_STATE_DISABLED.0)
        != 0;
    if disconnected {
        // SAFETY: `this` is valid for the duration of the callback.
        unsafe {
            let obj = &*(this as *const AudioEndpointCom);
            let id = pcwstr_to_string(&pwstrdeviceid);
            let matches_default = {
                let cur = obj.current_default.lock();
                cur.as_deref().is_some() && cur.as_deref() == id.as_deref()
            };
            if matches_default {
                obj.fire_debounced();
            }
        }
    }
    S_OK
}

unsafe extern "system" fn watcher_on_device_added(
    _this: *mut std::ffi::c_void,
    _pwstrdeviceid: PCWSTR,
) -> HRESULT {
    S_OK
}

unsafe extern "system" fn watcher_on_device_removed(
    _this: *mut std::ffi::c_void,
    _pwstrdeviceid: PCWSTR,
) -> HRESULT {
    S_OK
}

unsafe extern "system" fn watcher_on_default_device_changed(
    this: *mut std::ffi::c_void,
    flow: EDataFlow,
    role: ERole,
    pwstrdefaultdeviceid: PCWSTR,
) -> HRESULT {
    if flow == eRender && (role == eMultimedia || role == eConsole) {
        // SAFETY: `this` is valid for the duration of the callback.
        unsafe {
            let obj = &*(this as *const AudioEndpointCom);
            let next_id = pcwstr_to_string(&pwstrdefaultdeviceid);
            let changed_from_active = {
                let mut cur = obj.current_default.lock();
                let changed = cur.is_some() && *cur != next_id;
                *cur = next_id;
                changed
            };
            if changed_from_active {
                obj.fire_debounced();
            }
        }
    }
    S_OK
}

unsafe extern "system" fn watcher_on_property_value_changed(
    _this: *mut std::ffi::c_void,
    _pwstrdeviceid: PCWSTR,
    _key: PROPERTYKEY,
) -> HRESULT {
    S_OK
}

static AUDIO_WATCHER_VTBL: IMMNotificationClient_Vtbl = IMMNotificationClient_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: watcher_query_interface,
        AddRef: watcher_add_ref,
        Release: watcher_release,
    },
    OnDeviceStateChanged: watcher_on_device_state_changed,
    OnDeviceAdded: watcher_on_device_added,
    OnDeviceRemoved: watcher_on_device_removed,
    OnDefaultDeviceChanged: watcher_on_default_device_changed,
    OnPropertyValueChanged: watcher_on_property_value_changed,
};

fn spawn_audio_endpoint_watcher(
    tx: mpsc::UnboundedSender<WinMediaEvent>,
) -> std::sync::mpsc::Sender<()> {
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let _ = std::thread::Builder::new()
        .name("audio-endpoint-watch".into())
        .spawn(move || {
            // SAFETY: COM is initialized on this dedicated thread and torn down before exit.
            unsafe {
                let coinit = CoInitializeEx(None, COINIT_MULTITHREADED);
                if coinit.is_err() {
                    return;
                }
                let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(
                    &MMDeviceEnumerator,
                    None,
                    CLSCTX_ALL,
                ) else {
                    CoUninitialize();
                    return;
                };
                let initial = enumerator
                    .GetDefaultAudioEndpoint(eRender, eMultimedia)
                    .ok()
                    .and_then(|dev| {
                        let ptr = dev.GetId().ok()?;
                        let s = ptr.to_string().ok();
                        CoTaskMemFree(Some(ptr.0 as *const std::ffi::c_void));
                        s
                    });
                let raw = Box::into_raw(Box::new(AudioEndpointCom {
                    vtbl: &AUDIO_WATCHER_VTBL,
                    ref_count: AtomicU32::new(1),
                    tx,
                    current_default: Mutex::new(initial),
                    last_fired: Mutex::new(None),
                }));
                let client = IMMNotificationClient::from_raw(raw as *mut std::ffi::c_void);
                if enumerator
                    .RegisterEndpointNotificationCallback(&client)
                    .is_ok()
                {
                    let _ = stop_rx.recv();
                    let _ = enumerator.UnregisterEndpointNotificationCallback(&client);
                }
                drop(client);
                drop(enumerator);
                CoUninitialize();
            }
        });
    stop_tx
}

pub(crate) fn init(window: &Window, cx: &mut App) {
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return;
    };
    let hwnd = HWND(handle.hwnd.get() as _);

    let (win_tx, mut win_rx) = mpsc::unbounded();
    let _ = WIN_EVENTS.set(win_tx.clone());
    TASKBAR_BTN_CREATED.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) });

    // SAFETY: subclass ID 2 is distinct from tray.rs (ID 1) on the live main window thread.
    unsafe {
        let _ = SetWindowSubclass(hwnd, Some(media_subclass_proc), SUBCLASS_ID, 0);
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
    }

    let audio_stop = Arc::new(Mutex::new(Some(spawn_audio_endpoint_watcher(win_tx))));
    let thumbbar = Rc::new(RefCell::new(ThumbBar::new(hwnd)));

    // SMTC setup (best effort): full metadata, thumbnail, timeline & seeking via media_session.
    let smtc = factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()
        .ok()
        .and_then(|interop| {
            // SAFETY: the HWND belongs to the live main window on this thread.
            unsafe { interop.GetForWindow::<SystemMediaTransportControls>(hwnd).ok() }
        });
    let mut smtc_cleanup: Option<(SystemMediaTransportControls, i64, Option<i64>)> = None;
    if let Some(transport) = smtc {
        let (send, mut commands) = mpsc::unbounded();
        let btn_send = send.clone();
        let btn_handler = TypedEventHandler::<
            SystemMediaTransportControls,
            SystemMediaTransportControlsButtonPressedEventArgs,
        >::new(move |_, event| {
            if let Some(event) = event.as_ref() {
                if let Ok(button) = event.Button() {
                    let cmd = match button {
                        Button::Play => Some(Command::Play),
                        Button::Pause => Some(Command::Pause),
                        Button::Stop => Some(Command::Stop),
                        Button::Next => Some(Command::Next),
                        Button::Previous => Some(Command::Previous),
                        _ => None,
                    };
                    if let Some(cmd) = cmd {
                        let _ = btn_send.unbounded_send(cmd);
                    }
                }
            }
            Ok(())
        });
        if let Ok(btn_token) = transport.ButtonPressed(&btn_handler) {
            let seek_send = send;
            let seek_handler = TypedEventHandler::<
                SystemMediaTransportControls,
                PlaybackPositionChangeRequestedEventArgs,
            >::new(move |_, event| {
                if let Some(event) = event.as_ref() {
                    if let Ok(pos) = event.RequestedPlaybackPosition() {
                        let secs = (pos.Duration as f64 / 10_000_000.0).max(0.0);
                        let _ = seek_send.unbounded_send(Command::Seek(secs));
                    }
                }
                Ok(())
            });
            let seek_token = transport.PlaybackPositionChangeRequested(&seek_handler).ok();

            let mut published = Published::default();
            let observed = transport.clone();
            let tb_obs = thumbbar.clone();
            media_session::follow(cx, move |snapshot, time, _| {
                let _ = published.update(&observed, &tb_obs, snapshot, time);
            });

            cx.spawn(async move |cx| {
                while let Some(cmd) = commands.next().await {
                    let _ = cx.update(|cx| media_session::apply(cmd, cx));
                }
            })
            .detach();
            smtc_cleanup = Some((transport, btn_token, seek_token));
        }
    } else {
        let tb_obs = thumbbar.clone();
        media_session::follow(cx, move |snapshot, _, _| {
            if let Some(snap) = snapshot {
                tb_obs.borrow_mut().update(
                    true,
                    matches!(snap.state, State::Playing),
                    snap.can_previous,
                    snap.can_next,
                );
            } else {
                tb_obs.borrow_mut().update(false, false, false, false);
            }
        });
    }

    let tb_events = thumbbar.clone();
    cx.spawn(async move |cx| {
        while let Some(ev) = win_rx.next().await {
            let tb_events = tb_events.clone();
            let _ = cx.update(|cx| match ev {
                WinMediaEvent::PlayPause => {
                    player(cx).update(cx, |p, cx| {
                        if p.video.is_some() {
                            p.toggle_pause(cx);
                            cx.notify();
                        }
                    });
                }
                WinMediaEvent::Next => {
                    player(cx).update(cx, |p, cx| {
                        if let Some(index) = p.queue_pos.filter(|i| i + 1 < p.queue.len()) {
                            p.play_queue_index(index + 1, cx);
                            cx.notify();
                        }
                    });
                }
                WinMediaEvent::Previous => {
                    player(cx).update(cx, |p, cx| {
                        if let Some(index) = p.queue_pos.filter(|i| *i > 0) {
                            p.play_queue_index(index - 1, cx);
                            cx.notify();
                        }
                    });
                }
                WinMediaEvent::AutoPause => {
                    if store::settings_snapshot().auto_pause_on_lock_or_audio_disconnect {
                        for pl in tab_players(cx) {
                            pl.update(cx, |p, cx| {
                                if p.video.is_some() && !p.paused {
                                    p.set_paused(true, cx);
                                    cx.notify();
                                }
                            });
                        }
                    }
                }
                WinMediaEvent::TaskbarCreated => {
                    let active = player(cx);
                    let mut bar = tb_events.borrow_mut();
                    bar.reset();
                    bar.sync_from_player(active.read(cx));
                }
            });
        }
    })
    .detach();

    let tb_quit = thumbbar;
    cx.on_app_quit(move |_| {
        if let Some(stop) = audio_stop.lock().take() {
            let _ = stop.send(());
        }
        if let Some((transport, btn_token, seek_token)) = smtc_cleanup.as_ref() {
            let _ = transport.RemoveButtonPressed(*btn_token);
            if let Some(token) = seek_token {
                let _ = transport.RemovePlaybackPositionChangeRequested(*token);
            }
            let _ = transport.SetIsEnabled(false);
        }
        tb_quit.borrow_mut().destroy();
        std::future::ready(())
    })
    .detach();
}
