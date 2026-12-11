//! System tray icon (Windows): keeps QuietMic running when the window is closed, like Krisp.
//! Menu: Show QuietMic · Noise suppression (checkbox) · Quit.
//! Menu clicks are handled on a background thread, so they work even while the window is
//! minimized and egui isn't redrawing.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use eframe::egui;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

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
        let toggle = CheckMenuItem::new("Noise suppression   (Ctrl+Shift+N)", true, shared.enabled.load(Ordering::Relaxed), None);
        let mute = CheckMenuItem::new("Mute mic   (Ctrl+Shift+M)", true, shared.muted.load(Ordering::Relaxed), None);
        let quit = MenuItem::new("Quit QuietMic", true, None);
        menu.append_items(&[&show, &toggle, &mute, &PredefinedMenuItem::separator(), &quit]).ok()?;

        let on = shared.enabled.load(Ordering::Relaxed);
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("QuietMic — AI noise suppression")
            .with_icon(make_icon(on)?)
            .build()
            .ok()?;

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

/// 32×32 round icon drawn in code: teal when on (grey when off), with a white mic.
fn make_icon(on: bool) -> Option<Icon> {
    let n = 32usize;
    let mut px = vec![0u8; n * n * 4];
    let (r, g, b) = if on { (32u8, 178u8, 150u8) } else { (120u8, 120u8, 120u8) };
    for y in 0..n {
        for x in 0..n {
            let (fx, fy) = (x as f32 + 0.5 - 16.0, y as f32 + 0.5 - 16.0);
            let d = (fx * fx + fy * fy).sqrt();
            let a = (15.5 - d).clamp(0.0, 1.0);
            if a <= 0.0 {
                continue;
            }
            let i = (y * n + x) * 4;
            // mic capsule (rounded rect) + stand
            let capsule = fx.abs() <= 4.0 && (-9.0..=3.0).contains(&fy)
                && !(fy < -5.0 && (fx * fx + (fy + 5.0) * (fy + 5.0)) > 16.0)
                && !(fy > -1.0 && (fx * fx + (fy + 1.0) * (fy + 1.0)) > 16.0);
            let stand = (fx.abs() <= 1.0 && (4.0..=9.0).contains(&fy)) || (fx.abs() <= 5.0 && (9.0..=10.5).contains(&fy));
            let white = capsule || stand;
            let (cr, cg, cb) = if white { (255, 255, 255) } else { (r, g, b) };
            px[i] = cr;
            px[i + 1] = cg;
            px[i + 2] = cb;
            px[i + 3] = (a * 255.0) as u8;
        }
    }
    Icon::from_rgba(px, n as u32, n as u32).ok()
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
