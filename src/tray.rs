//! System tray icon (Windows): keeps QuietMic running when the window is closed, like Krisp.
//! Menu: Show QuietMic · Noise suppression (checkbox) · Quit.
//! Menu clicks are handled on a background thread, so they work even while the window is
//! minimized and egui isn't redrawing.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use eframe::egui;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::engine::Shared;

/// The tray icon and its check items live on the main (UI) thread. The tray-menu and
/// global-hotkey libraries also deliver their events on that thread, so their handlers can
/// update the tray directly — even while the window is hidden and egui isn't redrawing.
struct TrayState {
    icon: TrayIcon,
    toggle: CheckMenuItem,
    mute: CheckMenuItem,
    menu: Menu,
    update_item: MenuItem,
    update_shown: bool,
    shown_on: bool,
    last: Option<(bool, bool)>,
}

static QUIT_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

thread_local! {
    static TICK_SHARED: std::cell::RefCell<Option<Arc<Shared>>> = const { std::cell::RefCell::new(None) };
    static STATE: std::cell::RefCell<Option<TrayState>> = const { std::cell::RefCell::new(None) };
}

/// Make the tray match the current state (checkmarks, grey icon when off, tooltip).
/// Safe to call from any thread: off the main thread it simply does nothing.
pub fn sync(enabled: bool, muted: bool) {
    STATE.with(|st| {
        if let Ok(mut g) = st.try_borrow_mut() {
            if let Some(t) = g.as_mut() {
                if t.last == Some((enabled, muted)) {
                    return; // nothing changed (the window calls this every frame)
                }
                t.last = Some((enabled, muted));
                t.toggle.set_checked(enabled);
                t.mute.set_checked(muted);
                if t.shown_on != enabled {
                    t.shown_on = enabled;
                    let _ = t.icon.set_icon(make_icon(enabled));
                }
                let tip = match (enabled, muted) {
                    (_, true) => "QuietMic — MIC MUTED",
                    (true, false) => "QuietMic — noise suppression ON",
                    (false, false) => "QuietMic — noise suppression OFF",
                };
                let _ = t.icon.set_tooltip(Some(tip));
            }
        }
    });
}

unsafe extern "system" fn tick(_hwnd: isize, _msg: u32, _id: usize, _time: u32) {
    if QUIT_REQUESTED.load(Ordering::Relaxed) {
        quit_now();
    }
    let st = TICK_SHARED.with(|t| t.try_borrow().ok().and_then(|g| g.as_ref().map(|s| (s.enabled.load(Ordering::Relaxed), s.muted.load(Ordering::Relaxed)))));
    if let Some((on, muted)) = st {
        sync(on, muted);
    }
    // An update was downloaded: offer the restart at the top of the tray menu.
    if crate::updater::update_ready() {
        STATE.with(|st| {
            if let Ok(mut g) = st.try_borrow_mut() {
                if let Some(t) = g.as_mut() {
                    if !t.update_shown {
                        t.update_shown = t.menu.insert(&t.update_item, 0).is_ok();
                        let _ = t.icon.set_tooltip(Some("QuietMic — update ready (restart to install)"));
                    }
                }
            }
        });
    }
}

/// Remove the tray icon (on the main thread) and exit.
fn quit_now() -> ! {
    STATE.with(|st| {
        if let Ok(mut g) = st.try_borrow_mut() {
            drop(g.take()); // TrayIcon's drop deletes the icon from the taskbar
        }
    });
    std::process::exit(0)
}

/// Quit from any thread (e.g. a newer copy took over): the main-thread timer removes the tray
/// icon and exits. Falls back to a plain exit if that doesn't happen within 3 seconds.
pub fn request_quit() -> ! {
    QUIT_REQUESTED.store(true, Ordering::Relaxed);
    std::thread::sleep(std::time::Duration::from_secs(3));
    std::process::exit(0)
}

/// Marker that the tray exists (the state itself is in `STATE`).
pub struct Tray;

impl Tray {
    pub fn new(ctx: egui::Context, shared: Arc<Shared>) -> Option<Self> {
        let menu = Menu::new();
        let show = MenuItem::new("Show QuietMic", true, None);
        let toggle = CheckMenuItem::new("Noise suppression   (Ctrl+Alt+N)", true, shared.enabled.load(Ordering::Relaxed), None);
        let mute = CheckMenuItem::new("Mute mic   (Ctrl+Alt+M)", true, shared.muted.load(Ordering::Relaxed), None);
        let quit = MenuItem::new("Quit QuietMic", true, None);
        let update_item = MenuItem::new("⬆ Restart to install update", true, None);
        let update_id = update_item.id().clone();
        menu.append_items(&[&show, &toggle, &mute, &PredefinedMenuItem::separator(), &quit]).ok()?;

        let shared_for_tick = shared.clone();
        let on = shared.enabled.load(Ordering::Relaxed);
        let shared_muted0 = shared.muted.load(Ordering::Relaxed);
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu.clone()))
            .with_tooltip("QuietMic — AI noise suppression")
            .with_icon(make_icon(on)?)
            .build()
            .ok()?;

        // Left-click on the icon brings the window back (right-click opens the menu).
        let click_ctx = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                show_window();
                click_ctx.request_repaint();
            }
        }));

        let (show_id, toggle_id, quit_id) = (show.id().clone(), toggle.id().clone(), quit.id().clone());
        let mute_id = mute.id().clone();
        MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
            if e.id == show_id {
                show_window();
                ctx.request_repaint();
            } else if e.id == toggle_id {
                let on = !shared.enabled.load(Ordering::Relaxed);
                shared.enabled.store(on, Ordering::Relaxed);
                sync(on, shared.muted.load(Ordering::Relaxed));
                ctx.request_repaint();
                crate::persist_enabled(on);
            } else if e.id == mute_id {
                let m = !shared.muted.load(Ordering::Relaxed);
                shared.muted.store(m, Ordering::Relaxed);
                sync(shared.enabled.load(Ordering::Relaxed), m);
                crate::engine::play_mute_cue(m);
                ctx.request_repaint();
            } else if e.id == update_id {
                crate::updater::request_restart();
            } else if e.id == quit_id {
                quit_now();
            }
        }));
        STATE.with(|st| *st.borrow_mut() = Some(TrayState { icon, toggle, mute, menu, update_item, update_shown: false, shown_on: on, last: None }));
        TICK_SHARED.with(|t| *t.borrow_mut() = Some(shared_for_tick));
        // A main-thread timer (fires from the window message loop even while the window is
        // hidden and egui isn't drawing): keeps the tray in sync and handles quit requests
        // from other threads, so the icon is removed properly instead of lingering as a ghost.
        unsafe {
            win::SetTimer(0, 0, 300, Some(tick));
        }
        sync(on, shared_muted0);
        Some(Self)
    }
}

/// Tray icon (drawn in code, see `platform::icon_rgba`).
fn make_icon(on: bool) -> Option<Icon> {
    Icon::from_rgba(crate::platform::icon_rgba(on, 32), 32, 32).ok()
}

mod win {
    #[link(name = "user32")]
    extern "system" {
        pub fn FindWindowW(class: *const u16, title: *const u16) -> isize;
        pub fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
        pub fn SetForegroundWindow(hwnd: isize) -> i32;
        pub fn IsWindowVisible(hwnd: isize) -> i32;
        pub fn IsIconic(hwnd: isize) -> i32;
        pub fn SetTimer(hwnd: isize, id: usize, ms: u32, f: Option<unsafe extern "system" fn(isize, u32, usize, u32)>) -> usize;
    }
}

fn main_window() -> isize {
    let title: Vec<u16> = "QuietMic".encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { win::FindWindowW(std::ptr::null(), title.as_ptr()) }
}

/// Bring the window back (works from any thread, even while egui isn't redrawing).
pub fn show_window() {
    let h = main_window();
    if h != 0 {
        unsafe {
            win::ShowWindow(h, 5); // SW_SHOW
            win::ShowWindow(h, 9); // SW_RESTORE
            win::SetForegroundWindow(h);
        }
    }
}

/// Hide the window to the tray (audio keeps running).
pub fn hide_window() {
    let h = main_window();
    if h != 0 {
        unsafe {
            win::ShowWindow(h, 0); // SW_HIDE
        }
    }
}

/// True when the window is on screen (not hidden in the tray and not minimized).
pub fn window_visible() -> bool {
    let h = main_window();
    h != 0 && unsafe { win::IsWindowVisible(h) != 0 && win::IsIconic(h) == 0 }
}
