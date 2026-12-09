//! Picture-in-picture: the player in a small always-on-top window that stays
//! visible over other apps.
use crate::player::controller::{KeyboardFeedback, Player, player};
use crate::player::view::PlayerView;
use crate::store;
use crate::ui::*;
use std::time::{Duration, Instant};

const PLACEMENT_KEY: &str = "pip-placement";
const MIN_WIDTH: f32 = 256.;
const MIN_HEIGHT: f32 = 144.;

#[derive(Default)]
pub struct PipWindow(Option<(AnyWindowHandle, Entity<Player>)>);
impl Global for PipWindow {}

pub struct PipView {
    view: Entity<PlayerView>,
    player: Entity<Player>,
    focus: FocusHandle,
    last_bounds_save: Instant,
    // kept alive for as long as the window exists
    _bounds_sub: Subscription,
}

pub fn handle(cx: &App) -> Option<AnyWindowHandle> {
    cx.try_global::<PipWindow>().and_then(|p| p.0.as_ref().map(|(handle, _)| *handle))
}

/// The main app window: any open window that isn't the picture-in-picture one.
/// Works while the app is minimized, hidden to the tray or behind another app,
/// when `cx.active_window()` is `None`.
pub fn main_window(cx: &App) -> Option<AnyWindowHandle> {
    let pip = handle(cx);
    cx.windows().into_iter().find(|w| Some(*w) != pip)
}

pub(crate) fn owner(cx: &App) -> Option<Entity<Player>> {
    cx.try_global::<PipWindow>().and_then(|p| p.0.as_ref().map(|(_, player)| player.clone()))
}

/// The last PiP placement, clamped to the display it was on. A monitor may
/// have been unplugged since, so never restore a window completely off-screen.
fn saved_placement(cx: &App) -> Option<Bounds<Pixels>> {
    let v = store::kv_get(PLACEMENT_KEY).and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())?;
    let f = |k: &str| v.get(k).and_then(|x| x.as_f64()).map(|x| x as f32).unwrap_or(0.0);
    let (w, h) = (f("w"), f("h"));
    if !w.is_finite() || !h.is_finite() || w < MIN_WIDTH || h < MIN_HEIGHT {
        return None;
    }
    let saved = Bounds::new(point(px(f("x")), px(f("y"))), size(px(w), px(h)));
    let saved_display = v.get("display").and_then(|d| d.as_str());
    let display = cx
        .displays()
        .into_iter()
        .filter(|d| d.bounds().intersects(&saved))
        .max_by_key(|d| {
            let matches_saved = saved_display.is_some_and(|id| d.uuid().is_ok_and(|u| u.to_string() == id));
            (d.bounds().contains(&saved.center()), matches_saved)
        })?;
    let b = display.bounds();
    let w = w.min(f32::from(b.size.width));
    let h = h.min(f32::from(b.size.height));
    let x = f("x").clamp(
        f32::from(b.origin.x),
        f32::from(b.origin.x) + f32::from(b.size.width) - w,
    );
    let y = f("y").clamp(
        f32::from(b.origin.y),
        f32::from(b.origin.y) + f32::from(b.size.height) - h,
    );
    Some(Bounds::new(point(px(x), px(y)), size(px(w), px(h))))
}

fn save_placement(window: &Window, cx: &App) {
    let b = window.window_bounds().get_bounds();
    if f32::from(b.size.width) < MIN_WIDTH || f32::from(b.size.height) < MIN_HEIGHT {
        return;
    }
    let display = window.display(cx).and_then(|d| d.uuid().ok()).map(|id| id.to_string());
    let v = serde_json::json!({
        "x": f32::from(b.origin.x), "y": f32::from(b.origin.y),
        "w": f32::from(b.size.width), "h": f32::from(b.size.height),
        "display": display,
    });
    store::kv_set(PLACEMENT_KEY, &v.to_string());
}

pub fn open(cx: &mut App) {
    let active = player(cx);
    if let Some(h) = handle(cx) {
        if owner(cx).as_ref() == Some(&active) {
            if h.update(cx, |_, window, _| window.activate_window()).is_ok() { return; }
        } else {
            let _ = h.update(cx, |_, window, cx| close(window, cx));
        }
    }
    let (origin, size) = match saved_placement(cx) {
        Some(b) => (b.origin, b.size),
        None => {
            let size = size(px(480.), px(270.));
            let origin = cx
                .primary_display()
                .map(|d| {
                    let b = d.bounds();
                    point(
                        b.origin.x + b.size.width - size.width - px(24.),
                        b.origin.y + b.size.height - size.height - px(72.),
                    )
                })
                .unwrap_or(point(px(80.), px(80.)));
            (origin, size)
        }
    };
    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(origin, size))),
        titlebar: None,
        kind: WindowKind::PopUp,
        is_resizable: true,
        is_minimizable: false,
        window_min_size: Some(gpui_kit::size(px(256.), px(144.))),
        // never the active window (see focus), which GPUI otherwise limits to ~30 fps
        inactive_frame_interval: None,
        // no 30 fps cap in the "power-saver" profile either (see main.rs)
        low_power_frame_interval: None,
        ..Default::default()
    };
    let res = gpui_kit::open_window(opts, cx, |window, cx| {
        let pl = active.clone();
        let view = cx.new(|cx| {
            let mut v = PlayerView::new(pl.clone(), false, cx);
            v.pip = true;
            v
        });
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let pip = cx.new(|cx| {
            let bounds_sub = cx.observe_window_bounds(window, |this: &mut PipView, window, cx| {
                // Persist placement at most twice a second while dragging or resizing.
                if this.last_bounds_save.elapsed() >= Duration::from_millis(500) {
                    this.last_bounds_save = Instant::now();
                    save_placement(window, cx);
                }
            });
            PipView {
                view,
                player: pl,
                focus,
                last_bounds_save: Instant::now() - Duration::from_secs(1),
                _bounds_sub: bounds_sub,
            }
        });
        make_resizable(window);
        window.on_window_should_close(cx, |window, cx| {
            save_placement(window, cx);
            true
        });
        pip
    });
    match res {
        Ok((h, _)) => {
            cx.set_global(PipWindow(Some((h, active.clone()))));
            active.update(cx, |p, cx| p.set_in_pip(true, cx));
            let _ = h.update(cx, |_, window, cx| {
                crate::idle_inhibit::set_pip_window(cx, Some(window));
            });
        }
        Err(e) => toast(cx, crate::ui::friendly_error(&e.to_string())),
    }
    cx.refresh_windows();
}

pub fn close(window: &mut Window, cx: &mut App) {
    save_placement(window, cx);
    clear(cx);
    window.remove_window();
    cx.refresh_windows();
}

/// Close PiP and bring the main player back to the foreground. Double-clicking
/// the floating picture does this, like returning to the YouTube tab.
pub fn return_to_main(window: &mut Window, cx: &mut App) {
    let main = main_window(cx);
    close(window, cx);
    if let Some(main) = main {
        let _ = main.update(cx, |_, window, _| window.activate_window());
    }
}

fn clear(cx: &mut App) {
    let previous = owner(cx);
    cx.set_global(PipWindow(None));
    crate::idle_inhibit::set_pip_window(cx, None);
    if let Some(previous) = previous {
        previous.update(cx, |p, cx| p.set_in_pip(false, cx));
    }
    player(cx).update(cx, |p, cx| p.refresh_idle_guard(cx));
}

/// Starts moving the window under the pointer, as if its title bar was pressed.
/// GPUI's Windows backend has no `start_window_move`, so Windows asks the
/// system directly. The request is posted, not sent: the system's move loop
/// must start from the message loop, not inside this event handler (it calls
/// back into GPUI, which is busy handling the event).
pub(crate) fn begin_window_move(window: &Window) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        #[repr(C)]
        struct Pt {
            x: i32,
            y: i32,
        }
        #[link(name = "user32")]
        unsafe extern "system" {
            fn ReleaseCapture() -> i32;
            fn GetCursorPos(p: *mut Pt) -> i32;
            fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
        }
        const WM_NCLBUTTONDOWN: u32 = 0x00A1;
        const HTCAPTION: usize = 2;
        if let Ok(h) = HasWindowHandle::window_handle(window) {
            if let RawWindowHandle::Win32(w) = h.as_raw() {
                // SAFETY: plain Win32 calls on a live window owned by this process
                unsafe {
                    let mut p = Pt { x: 0, y: 0 };
                    GetCursorPos(&mut p);
                    let lparam = ((p.y as u16 as isize) << 16) | (p.x as u16 as isize);
                    ReleaseCapture();
                    PostMessageW(w.hwnd.get(), WM_NCLBUTTONDOWN, HTCAPTION, lparam);
                }
            }
        }
    }
    #[cfg(not(windows))]
    window.start_window_move();
}

/// The Windows PiP window is an `WS_EX_TOPMOST` popup without a title bar, so
/// GPUI gives it no sizing frame. Add one invisibly; the resize grips below
/// start the system's own resize loop.
#[cfg(windows)]
fn make_resizable(window: &Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
        fn SetWindowLongPtrW(hwnd: isize, index: i32, value: isize) -> isize;
        fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
    }
    const GWL_STYLE: i32 = -16;
    const WS_THICKFRAME: isize = 0x0004_0000;
    const WS_MAXIMIZEBOX: isize = 0x0001_0000;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;
    if let Ok(h) = HasWindowHandle::window_handle(window) {
        if let RawWindowHandle::Win32(w) = h.as_raw() {
            // SAFETY: plain Win32 calls on a live window owned by this process
            unsafe {
                let hwnd = w.hwnd.get();
                let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                SetWindowLongPtrW(hwnd, GWL_STYLE, style | WS_THICKFRAME | WS_MAXIMIZEBOX);
                SetWindowPos(
                    hwnd,
                    0,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
        }
    }
}

#[cfg(not(windows))]
fn make_resizable(_: &Window) {}

/// Starts the system resize loop under the pointer.
pub(crate) fn begin_window_resize(edge: ResizeEdge, window: &Window) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        #[repr(C)]
        struct Pt {
            x: i32,
            y: i32,
        }
        #[link(name = "user32")]
        unsafe extern "system" {
            fn ReleaseCapture() -> i32;
            fn GetCursorPos(p: *mut Pt) -> i32;
            fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
        }
        const WM_NCLBUTTONDOWN: u32 = 0x00A1;
        let hit = match edge {
            ResizeEdge::Top => 12,
            ResizeEdge::TopRight => 14,
            ResizeEdge::Right => 11,
            ResizeEdge::BottomRight => 17,
            ResizeEdge::Bottom => 15,
            ResizeEdge::BottomLeft => 16,
            ResizeEdge::Left => 10,
            ResizeEdge::TopLeft => 13,
        };
        if let Ok(h) = HasWindowHandle::window_handle(window) {
            if let RawWindowHandle::Win32(w) = h.as_raw() {
                // SAFETY: plain Win32 calls on a live window owned by this process
                unsafe {
                    let mut p = Pt { x: 0, y: 0 };
                    GetCursorPos(&mut p);
                    let lparam = ((p.y as u16 as isize) << 16) | (p.x as u16 as isize);
                    ReleaseCapture();
                    PostMessageW(w.hwnd.get(), WM_NCLBUTTONDOWN, hit, lparam);
                }
            }
        }
    }
    #[cfg(not(windows))]
    window.start_window_resize(edge);
}

/// The PiP window was closed some other way (e.g. Alt+F4): forget it so the
/// main window shows the video again.
pub fn window_closed(id: WindowId, cx: &mut App) {
    if handle(cx).is_some_and(|h| h.window_id() == id) {
        clear(cx);
        cx.refresh_windows();
    }
}

/// What the main window shows where the player sits: the video, or while
/// the PiP window plays it, a placeholder (like YouTube) so the picture
/// isn't drawn twice.
pub(super) fn main_surface(view: &Entity<PlayerView>, cx: &App) -> super::slot::SlotFollower {
    let content = if handle(cx).is_some() {
        placeholder().into_any_element()
    } else {
        view.clone().into_any_element()
    };
    super::slot::SlotFollower::new(cx, content)
}

fn placeholder() -> impl IntoElement {
    div()
        .size_full()
        .bg(black())
        .text_color(white())
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_3()
        .child(icon("picture-in-picture").size_8().text_color(white()))
        .child(crate::i18n::t("Playing in picture-in-picture").to_string())
        .child(
            div()
                .id("return-from-pip")
                .px_4()
                .py_2()
                .rounded_full()
                .bg(hsla(0., 0., 1., 0.15))
                .hover(|s| s.bg(hsla(0., 0., 1., 0.25)))
                .cursor_pointer()
                .text_sm()
                .child(crate::i18n::t("Return to player").to_string())
                .on_click(|_, _, cx| {
                    if let Some(h) = handle(cx) {
                        let _ = h.update(cx, |_, window, cx| close(window, cx));
                    }
                }),
        )
}

impl PipView {
    /// The main window's playback keys, for when the PiP window has the focus.
    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let m = &ev.keystroke.modifiers;
        if m.control || m.platform || m.alt {
            return;
        }
        let k = super::app::shortcut_key(&ev.keystroke.key);
        if k == "escape" {
            close(window, cx);
            return;
        }
        let key = match ev.keystroke.key_char.as_deref() {
            Some(c @ ("-" | "+" | "<" | ">")) => c,
            _ => k,
        };
        let step = crate::store::settings_snapshot().seek_step;
        let handled = self.player.update(cx, |pl, cx| {
            if pl.video.is_none() {
                return false;
            }
            match (key, m.shift) {
                ("space", _) | ("k", false) => {
                    if !ev.is_held {
                        pl.toggle_pause_with_feedback(cx);
                    }
                }
                ("j", false) => pl.seek_by_with_feedback(-10.0, cx),
                ("l", false) => pl.seek_by_with_feedback(10.0, cx),
                ("left" | "right", _) => pl.seek_by_with_feedback(if key == "left" { -step } else { step }, cx),
                ("up" | "down", _) => {
                    pl.set_volume(pl.volume + if key == "up" { 5.0 } else { -5.0 });
                    pl.show_keyboard_feedback(KeyboardFeedback::Volume(pl.volume), cx);
                }
                ("m", false) => pl.toggle_mute_with_feedback(cx),
                ("," | "." | "=", true) | ("<" | ">" | "-" | "+", _) => {
                    pl.step_speed_with_feedback(matches!(key, "." | "=" | ">" | "+"), cx);
                }
                _ => return false,
            }
            cx.notify();
            true
        });
        if handled {
            cx.stop_propagation();
        }
    }
}

impl Render for PipView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // the player's right-click menu opens here, at the pointer (#280)
        let menu = crate::ui::app::menu_element(window, cx);
        div()
            .id("pip")
            .group("pip")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| window.focus(&this.focus, cx)))
            .relative()
            .size_full()
            .bg(black())
            .child(self.view.clone())
            // top strip: drag to move, close button
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(32.))
                    .flex()
                    .items_center()
                    .justify_end()
                    .invisible()
                    .group_hover("pip", |s| s.visible())
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(hsla(0., 0., 0., 0.6), 0.),
                        linear_color_stop(hsla(0., 0., 0., 0.), 1.),
                    ))
                    .child(
                        div()
                            .id("pip-drag")
                            .flex_1()
                            .h_full()
                            .window_control_area(WindowControlArea::Drag),
                    )
                    .child(
                        div()
                            .id("pip-close")
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(32.))
                            .cursor_pointer()
                            .hover(|s| s.bg(hsla(0., 0., 1., 0.15)))
                            .child(icon("x").size_4().text_color(white()))
                            .on_click(|_, window, cx| {
                                cx.stop_propagation();
                                close(window, cx);
                            }),
                    ),
            )
            // The borderless popup has no native sizing frame on Windows; these
            // grips start the system resize loop, and the bounds observer saves
            // the result for the next session.
            .child(
                div()
                    .id("pip-resize-n")
                    .absolute()
                    .top_0()
                    .left(px(8.))
                    .right(px(8.))
                    .h(px(5.))
                    .cursor(CursorStyle::ResizeUp)
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        cx.stop_propagation();
                        begin_window_resize(ResizeEdge::Top, window);
                    }),
            )
            .child(
                div()
                    .id("pip-resize-s")
                    .absolute()
                    .bottom_0()
                    .left(px(8.))
                    .right(px(8.))
                    .h(px(5.))
                    .cursor(CursorStyle::ResizeDown)
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        cx.stop_propagation();
                        begin_window_resize(ResizeEdge::Bottom, window);
                    }),
            )
            .child(
                div()
                    .id("pip-resize-w")
                    .absolute()
                    .left_0()
                    .top(px(8.))
                    .bottom(px(8.))
                    .w(px(5.))
                    .cursor(CursorStyle::ResizeLeft)
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        cx.stop_propagation();
                        begin_window_resize(ResizeEdge::Left, window);
                    }),
            )
            .child(
                div()
                    .id("pip-resize-e")
                    .absolute()
                    .right_0()
                    .top(px(8.))
                    .bottom(px(8.))
                    .w(px(5.))
                    .cursor(CursorStyle::ResizeRight)
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        cx.stop_propagation();
                        begin_window_resize(ResizeEdge::Right, window);
                    }),
            )
            .child(
                div()
                    .id("pip-resize-nw")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size(px(8.))
                    .cursor(CursorStyle::ResizeUpLeftDownRight)
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        cx.stop_propagation();
                        begin_window_resize(ResizeEdge::TopLeft, window);
                    }),
            )
            .child(
                div()
                    .id("pip-resize-ne")
                    .absolute()
                    .top_0()
                    .right_0()
                    .size(px(8.))
                    .cursor(CursorStyle::ResizeUpRightDownLeft)
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        cx.stop_propagation();
                        begin_window_resize(ResizeEdge::TopRight, window);
                    }),
            )
            .child(
                div()
                    .id("pip-resize-sw")
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .size(px(8.))
                    .cursor(CursorStyle::ResizeUpRightDownLeft)
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        cx.stop_propagation();
                        begin_window_resize(ResizeEdge::BottomLeft, window);
                    }),
            )
            .child(
                div()
                    .id("pip-resize-se")
                    .absolute()
                    .bottom_0()
                    .right_0()
                    .size(px(8.))
                    .cursor(CursorStyle::ResizeUpLeftDownRight)
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        cx.stop_propagation();
                        begin_window_resize(ResizeEdge::BottomRight, window);
                    }),
            )
            .children(menu)
    }
}
