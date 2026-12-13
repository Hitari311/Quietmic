//! Global hotkeys (Windows), work while any app is focused:
//!   Ctrl+Alt+M  mute / unmute the cleaned mic (everything listening to the cable)
//!   Ctrl+Alt+N  noise suppression on / off
//! Created on the UI thread (which runs the Win32 event loop); events are handled on a
//! background thread so they work even while the window is hidden in the tray.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use eframe::egui;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

use crate::engine::Shared;

pub struct Hotkeys {
    _manager: GlobalHotKeyManager,
    pub registered: bool,
}

pub fn setup(shared: Arc<Shared>, ctx: egui::Context) -> Option<Hotkeys> {
    let manager = GlobalHotKeyManager::new().ok()?;
    // Ctrl+Alt (not Ctrl+Shift): Ctrl+Shift+M is Discord's own "toggle mute" shortcut, and a
    // global hotkey would steal it from Discord.
    let mods = Some(Modifiers::CONTROL | Modifiers::ALT);
    let mute = HotKey::new(mods, Code::KeyM);
    let toggle = HotKey::new(mods, Code::KeyN);
    let (mute_id, toggle_id) = (mute.id(), toggle.id());
    // Another app may already own a combo; keep whatever registers.
    let a = manager.register(mute).is_ok();
    let b = manager.register(toggle).is_ok();
    GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
        if e.state != HotKeyState::Pressed {
            return;
        }
        if e.id == mute_id {
            let m = !shared.muted.load(Ordering::Relaxed);
            shared.muted.store(m, Ordering::Relaxed);
            crate::tray::sync(shared.enabled.load(Ordering::Relaxed), m);
            crate::engine::play_mute_cue(m);
        } else if e.id == toggle_id {
            let on = !shared.enabled.load(Ordering::Relaxed);
            shared.enabled.store(on, Ordering::Relaxed);
            crate::tray::sync(on, shared.muted.load(Ordering::Relaxed));
            crate::persist_enabled(on);
        }
        ctx.request_repaint();
    }));
    Some(Hotkeys { _manager: manager, registered: a || b })
}
