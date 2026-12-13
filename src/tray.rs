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

pub struct Tray {
    icon: TrayIcon,
    toggle: CheckMenuItem,
    mute: CheckMenuItem,
    shown_on: std::cell::Cell<bool>,
}

impl Tray {
    pub fn new(ctx: egui::Context, shared: Arc<Shared>) -> Option<Self> {
        let menu = Menu::new();
        let show = MenuItem::new("Show QuietMic", true, None);
        let toggle = CheckMenuItem::new("Noise suppression   (Ctrl+Alt+N)", true, shared.enabled.load(Ordering::Relaxed), None);
        let mute = CheckMenuItem::new("Mute mic   (Ctrl+Alt+M)", true, shared.muted.load(Ordering::Relaxed), None);
        let quit = MenuItem::new("Quit QuietMic", true, None);
        menu.append_items(&[&show, &toggle, &mute, &PredefinedMenuItem::separator(), &quit]).ok()?;

        let on = shared.enabled.load(Ordering::Relaxed);
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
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
                ctx.request_repaint();
                crate::persist_enabled(on);
            } else if e.id == mute_id {
                let m = !shared.muted.load(Ordering::Relaxed);
                shared.muted.store(m, Ordering::Relaxed);
                crate::engine::play_mute_cue(m);
                ctx.request_repaint();
            } else if e.id == quit_id {
                std::process::exit(0);
            }
        }));
        Some(Self { icon, toggle, mute, shown_on: std::cell::Cell::new(on) })
    }

    /// Keep the tray checkbox in sync when suppression is toggled from the window.
    pub fn set_muted(&self, m: bool) {
        self.mute.set_checked(m);
    }

    pub fn set_enabled(&self, on: bool) {
        self.toggle.set_checked(on);
        if self.shown_on.get() != on {
            self.shown_on.set(on);
            let _ = self.icon.set_icon(make_icon(on));
            let _ = self.icon.set_tooltip(Some(if on {
                "QuietMic — noise suppression ON"
            } else {
                "QuietMic — noise suppression OFF"
            }));
        }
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
