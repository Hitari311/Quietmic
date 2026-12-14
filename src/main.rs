#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod analysis;
mod cablevol;
mod dsp;
mod engine;
#[cfg(test)]
mod eval;
mod platform;
mod resample;
mod updater;
#[cfg(windows)]
mod hotkeys;
#[cfg(windows)]
mod tray;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use serde::{Deserialize, Serialize};

use engine::Shared;

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
struct Settings {
    /// Settings format version (for migrating old defaults).
    #[serde(default)]
    version: u32,
    input: Option<String>,
    output: Option<String>,
    enabled: bool,
    /// Max noise reduction in dB. 100 = remove everything that isn't voice.
    strength_db: f32,
    gate: bool,
    gate_thresh_db: f32,
    /// Look-ahead gate + click ducker for keyboard/mouse noise.
    keyboard_mode: bool,
    click_duck_db: f32,
    /// 0 = only loud clicks … 1 = very sensitive.
    click_sensitivity: f32,
    /// Output volume in dB (limited so it never clips).
    volume_db: f32,
    monitor: bool,
    /// None = system default speakers/headphones.
    monitor_device: Option<String>,
    autostart: bool,
    run_at_login: bool,
    /// Closing the window keeps QuietMic running in the tray.
    close_to_tray: bool,
    /// Start hidden in the tray instead of opening the window (once QuietMic is set up).
    start_minimized: bool,
    /// Put the cable's recording volume back to 100 % when a call app turns it down.
    keep_cable_volume: bool,
    /// Download new versions in the background and install them (see updater.rs).
    auto_update: bool,
    /// Read-only GitHub token, only needed while the repository is private.
    github_token: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            input: None,
            output: None,
            enabled: true,
            strength_db: 100.0,
            gate: false,
            gate_thresh_db: 0.0,
            keyboard_mode: true,
            click_duck_db: 30.0,
            click_sensitivity: 0.0,
            volume_db: 0.0,
            monitor: false,
            monitor_device: None,
            autostart: true,
            run_at_login: false,
            close_to_tray: true,
            start_minimized: true,
            keep_cable_volume: true,
            auto_update: true,
            github_token: String::new(),
        }
    }
}

/// v2: voice gate opens at 0 dB (CI: keystrokes while silent fully blocked, speech unchanged).
/// v3: click sensitivity 0 (only crisp clicks; CI: zero false hits on speech).
const SETTINGS_VERSION: u32 = 3;

/// Build identifier: the GitHub commit this exe was built from (set by Actions), or "dev".
pub(crate) fn build_id() -> String {
    match option_env!("GITHUB_SHA") {
        Some(sha) if sha.len() >= 7 => format!("{} build {}", env!("CARGO_PKG_VERSION"), &sha[..7]),
        _ => format!("{} dev", env!("CARGO_PKG_VERSION")),
    }
}

fn settings_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("QuietMic").join("settings.json"))
}

fn load_settings() -> Settings {
    let text = settings_path().and_then(|p| std::fs::read_to_string(p).ok());
    let (mut s, migrated) = parse_settings(text.as_deref());
    if s.output.is_none() {
        s.output = engine::guess_cable_output();
    }
    if migrated {
        save_settings(&s);
    }
    s
}

/// Parses a settings file (None / garbage → defaults) and migrates old defaults to new ones,
/// keeping any value the user chose themselves. Returns (settings, whether it was migrated).
fn parse_settings(text: Option<&str>) -> (Settings, bool) {
    let mut s: Settings = text.and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();
    if s.version >= SETTINGS_VERSION {
        return (s, false);
    }
    if s.version < 2 && (s.gate_thresh_db + 5.0).abs() < 1e-3 {
        s.gate_thresh_db = 0.0; // old default → new default
    }
    if s.version < 3 && (s.click_sensitivity - 0.5).abs() < 1e-3 {
        s.click_sensitivity = 0.0;
    }
    s.version = SETTINGS_VERSION;
    (s, true)
}

/// Saves the noise-suppression on/off state right away (used by the tray menu and hotkeys,
/// which can fire while the window is hidden and the UI isn't running).
pub(crate) fn persist_enabled(on: bool) {
    let mut s = load_settings();
    if s.enabled != on {
        s.enabled = on;
        save_settings(&s);
    }
}

fn save_settings(s: &Settings) {
    if let Some(p) = settings_path() {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Write a temp file and rename it over the old one, so a crash or power cut mid-write
        // can never leave a half-written settings file (which would reset everything).
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, serde_json::to_string_pretty(s).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

struct App {
    s: Settings,
    shared: Arc<Shared>,
    /// Background thread that owns the audio engine (keeps working while hidden in the tray).
    host: engine::AudioHost,
    /// What the user asked for.
    want_running: bool,
    inputs: Vec<String>,
    outputs: Vec<String>,
    error: Option<String>,
    note: Option<String>,
    in_meter: f32,
    out_meter: f32,
    start_minimized: bool,
    first_frame: bool,
    _lock: Option<platform::InstanceLock>,
    /// Voice-test playback (dropping it stops playback).
    player: Option<engine::ClipPlayer>,
    /// (time, glitch count) samples for "glitches in the last minute".
    glitch_hist: std::collections::VecDeque<(Instant, u64)>,
    /// True on the very first launch (no settings file yet): open the setup help.
    first_run: bool,
    /// Result of analysing the last voice test (None until one is recorded).
    test_result: Option<Option<analysis::Analysis>>,
    clip_seen: u64,
    clip_warn_until: Option<Instant>,
    updater: updater::Updater,
    #[cfg(windows)]
    tray: Option<tray::Tray>,
    #[cfg(windows)]
    hotkeys: Option<hotkeys::Hotkeys>,
}

impl App {
    fn new(ctx: &egui::Context, start_minimized: bool, lock: Option<platform::InstanceLock>) -> Self {
        let first_run = settings_path().map_or(false, |p| !p.exists());
        let s = load_settings();
        // Hidden in the tray when asked to (--minimized, e.g. at Windows login) or by the setting —
        // but never before QuietMic is set up, and not when explicitly shown (--show).
        let show = std::env::args().any(|a| a == "--show");
        let start_minimized = !show && (start_minimized || (s.start_minimized && !first_run && s.output.is_some()));
        let shared = Shared::new();
        let updater = updater::Updater::spawn(s.auto_update, s.github_token.clone(), shared.clone());
        cablevol::set_enabled(s.keep_cable_volume);
        cablevol::set_output(s.output.as_deref());
        cablevol::spawn();
        let mut app = Self {
            updater,
            want_running: s.autostart && s.output.is_some(),
            s,
            host: engine::AudioHost::spawn(shared.clone()),
            shared,
            inputs: engine::input_names(),
            outputs: engine::output_names(),
            error: None,
            note: None,
            in_meter: -60.0,
            out_meter: -60.0,
            start_minimized,
            first_frame: true,
            _lock: lock,
            player: None,
            test_result: None,
            first_run,
            glitch_hist: std::collections::VecDeque::new(),
            clip_seen: 0,
            clip_warn_until: None,
            #[cfg(windows)]
            tray: None,
            #[cfg(windows)]
            hotkeys: None,
        };
        app.push_settings();
        // Keep "start with Windows" pointing at this exe even if it was moved or replaced.
        if app.s.run_at_login {
            if let Err(e) = platform::set_run_at_login(true) {
                platform::log(&format!("couldn't refresh start-with-Windows entry: {e}"));
            }
        }
        #[cfg(windows)]
        {
            app.tray = tray::Tray::new(ctx.clone(), app.shared.clone());
            app.hotkeys = hotkeys::setup(app.shared.clone(), ctx.clone());
            if let Some(lock) = &app._lock {
                let ctx = ctx.clone();
                lock.listen(
                    build_id(),
                    move || {
                        tray::show_window();
                        ctx.request_repaint();
                    },
                    || {
                        tray::request_quit();
                    },
                );
            }
        }
        #[cfg(not(windows))]
        let _ = ctx;
        if app.want_running {
            app.start();
        }
        app
    }

    fn push_settings(&self) {
        cablevol::set_enabled(self.s.keep_cable_volume);
        cablevol::set_output(self.s.output.as_deref());
        self.shared.enabled.store(self.s.enabled, Ordering::Relaxed);
        self.shared.set_atten_db(self.s.strength_db);
        self.shared.gate.store(self.s.gate, Ordering::Relaxed);
        self.shared.set_gate_thresh_db(self.s.gate_thresh_db);
        self.shared.keyboard_mode.store(self.s.keyboard_mode, Ordering::Relaxed);
        self.shared.set_click_duck_db(self.s.click_duck_db);
        self.shared.set_click_sensitivity(self.s.click_sensitivity);
        self.shared.set_volume(10f32.powf(self.s.volume_db / 20.0));
    }

    fn start(&mut self) {
        if self.s.output.is_none() {
            // Never fall back to the default speakers: you'd hear yourself (and maybe feedback).
            self.error = Some("Pick where to send your cleaned voice first (\"CABLE Input\").".into());
            self.want_running = false;
            self.host.stop();
            return;
        }
        self.error = None;
        let monitor = if self.s.monitor {
            Some(self.s.monitor_device.clone().unwrap_or_default())
        } else {
            None
        };
        self.host.run(engine::RunConfig { input: self.s.input.clone(), output: self.s.output.clone(), monitor });
    }

    fn stop(&mut self) {
        self.error = None;
        self.host.stop();
    }

    fn running(&self) -> bool {
        self.shared.running.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Copy)]
enum TestAction {
    Record,
    Play(bool),
    StopPlay,
    Save,
}

impl App {
    fn handle_test(&mut self, a: TestAction) {
        match a {
            TestAction::Record => {
                self.player = None;
                self.test_result = None;
                self.shared.start_recording(6.0);
                self.note = None;
            }
            TestAction::Play(cleaned) => {
                self.player = None;
                let (raw, clean) = self.shared.recording();
                let clip = if cleaned { clean } else { raw };
                // Play where the user listens: the monitor device if chosen, else default speakers.
                let dev = if self.s.monitor { self.s.monitor_device.clone() } else { None };
                match engine::play_clip(dev.as_deref(), &clip) {
                    Ok(st) => self.player = Some(st),
                    Err(e) => self.note = Some(format!("Couldn't play: {e:#}")),
                }
            }
            TestAction::StopPlay => self.player = None,
            TestAction::Save => {
                let (raw, clean) = self.shared.recording();
                let dir = dirs::document_dir().or_else(dirs::home_dir).unwrap_or_default();
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let a = dir.join(format!("QuietMic test {stamp} - original.wav"));
                let b = dir.join(format!("QuietMic test {stamp} - cleaned.wav"));
                self.note = Some(
                    match engine::write_wav16(&a, &raw, 48_000).and_then(|_| engine::write_wav16(&b, &clean, 48_000)) {
                        Ok(()) => format!("Saved to {}", dir.display()),
                        Err(e) => format!("Couldn't save: {e}"),
                    },
                );
            }
        }
    }
}

fn db(x: f32) -> f32 {
    20.0 * x.max(1e-6).log10()
}

fn meter(ui: &mut egui::Ui, label: &str, level_db: f32) {
    let frac = ((level_db + 60.0) / 60.0).clamp(0.0, 1.0);
    let color = if level_db > -3.0 {
        egui::Color32::from_rgb(220, 70, 60)
    } else if level_db > -12.0 {
        egui::Color32::from_rgb(220, 180, 60)
    } else {
        egui::Color32::from_rgb(70, 180, 100)
    };
    ui.horizontal(|ui| {
        ui.add_sized([64.0, 18.0], egui::Label::new(label));
        ui.add(
            egui::ProgressBar::new(frac)
                .desired_width(280.0)
                .fill(color)
                .text(format!("{level_db:.0} dB")),
        );
    });
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.first_frame {
            self.first_frame = false;
            if self.start_minimized {
                #[cfg(windows)]
                if self.tray.is_some() {
                    tray::hide_window();
                } else {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                #[cfg(not(windows))]
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
        }
        ctx.request_repaint_after(Duration::from_millis(50));

        // Noise suppression may have been toggled from the tray menu.
        let shared_on = self.shared.enabled.load(Ordering::Relaxed);
        if shared_on != self.s.enabled {
            self.s.enabled = shared_on;
            save_settings(&self.s);
        }
        #[cfg(windows)]
        if self.tray.is_some() {
            tray::sync(self.s.enabled, self.shared.muted.load(Ordering::Relaxed));
        }
        // Closing the window hides it to the tray; the mic keeps working in Discord/Telegram.
        #[cfg(windows)]
        if self.s.close_to_tray && self.tray.is_some() && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            tray::hide_window();
        }

        let clipped = self.shared.clipped_frames.load(Ordering::Relaxed);
        if clipped > self.clip_seen {
            self.clip_seen = clipped;
            self.clip_warn_until = Some(Instant::now() + Duration::from_secs(6));
        }
        let clip_warn = self.clip_warn_until.map_or(false, |t| Instant::now() < t);

        // Analyse a finished voice test once.
        if self.test_result.is_none() && self.shared.has_recording() {
            let (raw, clean) = self.shared.recording();
            let r = analysis::analyze(&raw, &clean);
            if let Some(a) = &r {
                platform::log(&format!("voice test: {a:?}"));
            }
            self.test_result = Some(r);
        }

        // Glitch history (one sample per second, last ~70 s).
        let g_now = self.shared.glitches();
        if self.glitch_hist.back().map_or(true, |(t, _)| t.elapsed() >= Duration::from_secs(1)) {
            self.glitch_hist.push_back((Instant::now(), g_now));
            while self.glitch_hist.len() > 70 {
                self.glitch_hist.pop_front();
            }
        }
        let g_minute = self
            .glitch_hist
            .iter()
            .find(|(t, _)| t.elapsed() <= Duration::from_secs(60))
            .map_or(0, |&(_, c)| g_now.saturating_sub(c));

        // Voice-test playback ends by itself at the end of the clip.
        if self.player.as_ref().map_or(false, |p| p.finished()) {
            self.player = None;
        }

        // Peak meters with a little decay so they're readable.
        self.in_meter = (self.in_meter - 1.5).max(db(self.shared.in_peak()));
        self.out_meter = (self.out_meter - 1.5).max(db(self.shared.out_peak()));

        let mut changed = false;
        let mut restart = false;
        let mut toggle_run = false;
        let mut login_changed = false;
        let mut test_action: Option<TestAction> = None;

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("QuietMic");
                    ui.label("AI noise suppression");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.small(build_id()).on_hover_text("Mention this when reporting a problem");
                    });
                });
                if self.updater.status() == updater::Status::NeedsToken {
                    ui.small("Automatic updates need a GitHub token while the repository is private — see ⬆ Updates below.");
                }
                if let updater::Status::Ready(v) = self.updater.status() {
                    ui.horizontal(|ui| {
                        ui.colored_label(egui::Color32::LIGHT_GREEN, format!("⬆ Update {v} is ready."));
                        if ui
                            .button("Restart now")
                            .on_hover_text("Takes about 2 seconds. Otherwise it installs itself after 10 quiet minutes, or the next time QuietMic starts.")
                            .clicked()
                        {
                            self.updater.restart_now();
                        }
                    });
                }
                ui.add_space(6.0);

                egui::Grid::new("devices").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                    ui.label("Microphone");
                    let cur = self.s.input.clone().unwrap_or_else(|| "System default".into());
                    egui::ComboBox::from_id_source("in").width(320.0).selected_text(cur).show_ui(ui, |ui| {
                        restart |= ui.selectable_value(&mut self.s.input, None, "System default").changed();
                        for n in &self.inputs {
                            if n.to_lowercase().contains("cable output") {
                                continue; // don't feed the cable back into itself
                            }
                            restart |= ui.selectable_value(&mut self.s.input, Some(n.clone()), n).changed();
                        }
                    });
                    ui.end_row();

                    ui.label("Send to");
                    let cur = self.s.output.clone().unwrap_or_else(|| "— pick CABLE Input —".into());
                    egui::ComboBox::from_id_source("out").width(320.0).selected_text(cur).show_ui(ui, |ui| {
                        for n in &self.outputs {
                            restart |= ui.selectable_value(&mut self.s.output, Some(n.clone()), n).changed();
                        }
                    });
                    ui.end_row();
                });

                if ui.small_button("⟳ Refresh devices").clicked() {
                    self.inputs = engine::input_names();
                    self.outputs = engine::output_names();
                    if self.s.output.is_none() {
                        self.s.output = engine::guess_cable_output();
                        restart = self.s.output.is_some();
                    }
                }

                let out_is_cable = self.s.output.as_deref().map_or(false, engine::is_virtual_cable);
                if !out_is_cable {
                    ui.colored_label(
                        egui::Color32::from_rgb(230, 170, 60),
                        "Install VB-Audio Virtual Cable (free), pick \"CABLE Input\" above,\nthen choose \"CABLE Output\" as the microphone in Discord.",
                    );
                    if ui.link("Download VB-Cable").clicked() {
                        ui.ctx().open_url(egui::OpenUrl::new_tab("https://vb-audio.com/Cable/"));
                    }
                } else if engine::default_output_name().as_deref() == self.s.output.as_deref() {
                    ui.colored_label(
                        egui::Color32::from_rgb(230, 170, 60),
                        "\"CABLE Input\" is your Windows default speaker, so you won't hear\nother sounds. Set your real speakers/headphones as default in Windows.",
                    );
                }

                ui.separator();
                ui.horizontal(|ui| {
                    let label = if self.want_running { "■ Stop" } else { "▶ Start" };
                    if ui.add_sized([110.0, 32.0], egui::Button::new(label)).clicked() {
                        toggle_run = true;
                    }
                    let muted = self.shared.muted.load(Ordering::Relaxed);
                    let mute_text = if muted {
                        egui::RichText::new("🎤 MUTED").color(egui::Color32::from_rgb(230, 80, 70)).strong()
                    } else {
                        egui::RichText::new("🎤 Mute")
                    };
                    if ui
                        .selectable_label(muted, mute_text)
                        .on_hover_text("Mute your cleaned mic everywhere. Hotkey: Ctrl+Alt+M (works in any app)")
                        .clicked()
                    {
                        self.shared.muted.store(!muted, Ordering::Relaxed);
                    }
                    let label = if self.s.enabled { "🔇 Noise suppression ON" } else { "Noise suppression OFF" };
                    changed |= ui.toggle_value(&mut self.s.enabled, label).changed();
                });

                ui.add_space(4.0);
                changed |= ui
                    .add(egui::Slider::new(&mut self.s.strength_db, 6.0..=100.0).text("strength (dB)").step_by(1.0))
                    .on_hover_text("How much noise is removed. 100 = everything that isn't voice (Krisp-like). Lower keeps some room sound and can sound more natural.")
                    .changed();
                ui.horizontal(|ui| {
                    ui.small("presets:");
                    for (name, db, tip) in [
                        ("Natural", 30.0, "Keeps a little room sound — most natural voice"),
                        ("Balanced", 60.0, "Strong cleaning, fewer artifacts — try this if your voice sounds robotic"),
                        ("Max", 100.0, "Removes everything that isn't voice (Krisp-like)"),
                    ] {
                        let sel = (self.s.strength_db - db).abs() < 0.5;
                        if ui.selectable_label(sel, name).on_hover_text(tip).clicked() {
                            self.s.strength_db = db;
                            changed = true;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    changed |= ui
                        .checkbox(&mut self.s.keyboard_mode, "⌨ Keyboard & mouse mode")
                        .on_hover_text("Removes key and mouse clicks before the AI hears them, and clicks can never open your mic on their own. Looks ahead so words aren't cut off (adds about 31 ms delay).")
                        .changed();
                    if (self.s.keyboard_mode || self.s.gate) && self.running() && self.s.enabled {
                        let (c, t) = if self.shared.gate_open() {
                            (egui::Color32::from_rgb(70, 180, 100), "● mic open")
                        } else {
                            (egui::Color32::GRAY, "● muted (no voice)")
                        };
                        ui.colored_label(c, t);
                    }
                });
                if !self.s.keyboard_mode {
                    changed |= ui
                        .checkbox(&mut self.s.gate, "Full silence between words")
                        .on_hover_text("Mutes the mic completely when the model hears no speech.")
                        .changed();
                }
                ui.collapsing("⚙ Advanced", |ui| {
                    changed |= ui
                        .add(egui::Slider::new(&mut self.s.volume_db, -12.0..=12.0).text("output volume (dB)").step_by(0.5))
                        .on_hover_text("Make your voice louder or quieter. A limiter stops it from ever clipping.")
                        .changed();
                    changed |= ui
                        .checkbox(&mut self.s.keep_cable_volume, "Keep the cable's volume at 100%")
                        .on_hover_text("Call apps with automatic gain control (Telegram, Discord, browsers) sometimes turn the cable's recording volume down — your voice gets very quiet for a few minutes. QuietMic sets it back to 100% right away.")
                        .changed();
                    if self.s.keyboard_mode {
                        changed |= ui
                            .add(egui::Slider::new(&mut self.s.click_duck_db, 0.0..=40.0).text("click removal (dB)").step_by(1.0))
                            .on_hover_text("How strongly each detected click is removed before the AI hears it. 0 = off.")
                            .changed();
                        changed |= ui
                            .add(egui::Slider::new(&mut self.s.click_sensitivity, 0.0..=1.0).text("click detection sensitivity"))
                            .on_hover_text("Higher catches softer clicks but may slightly dull sharp consonants like \"t\" and \"k\".")
                            .changed();
                    }
                    if self.s.gate || self.s.keyboard_mode {
                        changed |= ui
                            .add(egui::Slider::new(&mut self.s.gate_thresh_db, -15.0..=15.0).text("voice sensitivity (SNR dB)"))
                            .on_hover_text("Lower = opens more easily for quiet voices. Raise if noise still slips through.")
                            .changed();
                    }
                });

                ui.horizontal(|ui| {
                    restart |= ui
                        .checkbox(&mut self.s.monitor, "Hear myself")
                        .on_hover_text("Play the cleaned voice to your headphones so you can test the settings.")
                        .changed();
                    if self.s.monitor {
                        let cur = self.s.monitor_device.clone().unwrap_or_else(|| "Default speakers".into());
                        egui::ComboBox::from_id_source("mon").width(220.0).selected_text(cur).show_ui(ui, |ui| {
                            restart |= ui.selectable_value(&mut self.s.monitor_device, None, "Default speakers").changed();
                            for n in &self.outputs {
                                if engine::is_virtual_cable(n) {
                                    continue;
                                }
                                restart |= ui
                                    .selectable_value(&mut self.s.monitor_device, Some(n.clone()), n)
                                    .changed();
                            }
                        });
                    }
                });
                if self.s.monitor {
                    ui.small("Use headphones, or your speakers will feed back into the mic.");
                    ui.small(format!(
                        "You hear yourself ~{:.0} ms late, which can sound distant or echo-y even when the\nsound is fine. To judge quality, use 🎙 Test your voice → ▶ Cleaned instead.",
                        engine::latency_ms(self.s.keyboard_mode, self.shared.buffer_ms()) + 10.0
                    ));
                }
                #[cfg(windows)]
                {
                    let hk = self.hotkeys.as_ref().map_or(false, |h| h.registered);
                    if hk {
                        ui.small("Hotkeys: Ctrl+Alt+M mute · Ctrl+Alt+N noise suppression (work in any app)");
                    } else {
                        ui.small("Hotkeys unavailable (another app is using Ctrl+Alt+M / N). Use the tray menu instead.");
                    }
                }

                egui::CollapsingHeader::new("❓ Setup for Discord / Telegram").default_open(self.first_run).show(ui, |ui| {
                    ui.label("1. Here: Send to = \"CABLE Input (VB-Audio Virtual Cable)\", then Start.");
                    ui.label("2. Discord → Settings → Voice & Video:");
                    ui.label("     Input device = \"CABLE Output\"   ·   Noise Suppression = None");
                    ui.label("     (optional) Echo Cancellation & Automatic Gain Control off if your voice pumps");
                    ui.label("3. Telegram: in its call / voice settings (also reachable during a call),");
                    ui.label("     Microphone = \"CABLE Output\"   ·   turn off its noise suppression if it has one");
                    ui.label("4. Windows: keep your real headphones/speakers as the default playback device.");
                    ui.small("Two noise suppressors in a row (QuietMic + the app's own) often sound robotic.");
                });

                ui.collapsing("🎙 Test your voice", |ui| {
                    ui.small("Records 6 seconds. Talk (and type) normally, then compare in your headphones.");
                    if let Some(p) = self.shared.recording_progress() {
                        ui.add(egui::ProgressBar::new(p).text("recording… talk now"));
                    } else {
                        let has_clip = self.shared.has_recording();
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(self.running(), egui::Button::new("⏺ Record 6 s"))
                                .on_disabled_hover_text("Press Start first")
                                .clicked()
                            {
                                test_action = Some(TestAction::Record);
                            }
                            if has_clip {
                                if ui.button("▶ Original").clicked() {
                                    test_action = Some(TestAction::Play(false));
                                }
                                if ui.button("▶ Cleaned").clicked() {
                                    test_action = Some(TestAction::Play(true));
                                }
                                if self.player.is_some() && ui.button("■").clicked() {
                                    test_action = Some(TestAction::StopPlay);
                                }
                                if ui
                                    .button("💾 Save")
                                    .on_hover_text("Saves both versions as WAV files in your Documents folder")
                                    .clicked()
                                {
                                    test_action = Some(TestAction::Save);
                                }
                            }
                        });
                        match &self.test_result {
                            Some(Some(a)) => {
                                for (ok, text) in a.verdicts() {
                                    let (c, mark) = if ok {
                                        (egui::Color32::from_rgb(70, 180, 100), "✓")
                                    } else {
                                        (egui::Color32::from_rgb(230, 170, 60), "⚠")
                                    };
                                    ui.colored_label(c, format!("{mark} {text}"));
                                }
                            }
                            Some(None) => {
                                ui.small("Not enough speech in the recording to judge — talk during the 6 seconds.");
                            }
                            None => {}
                        }
                    }
                });

                ui.collapsing("Startup & reset", |ui| {
                    changed |= ui.checkbox(&mut self.s.autostart, "Turn on automatically when QuietMic opens").changed();
                    changed |= ui
                        .checkbox(&mut self.s.close_to_tray, "Closing the window keeps QuietMic running in the tray")
                        .on_hover_text("Right-click the tray icon to show the window, toggle noise suppression, or quit.")
                        .changed();
                    changed |= ui
                        .checkbox(&mut self.s.start_minimized, "Start minimized (in the tray)")
                        .on_hover_text("QuietMic opens straight into the tray. Click the tray icon (or open QuietMic again) to show the window.")
                        .changed();
                    if ui
                        .button("📋 Copy diagnostics")
                        .on_hover_text("Copies build, devices, settings, glitches and CPU load — paste it when reporting a problem")
                        .clicked()
                    {
                        let text = format!(
                            "QuietMic {}\nrunning: {}  status: {}\ndevices: {}\nbuffer: {:.0} ms ({})  glitches: {}  CPU: {:.0}% of a core  voice SNR: {:.0} dB\nmic clipped frames: {}  cable volume put back: {}x\nerror: {}\nlast voice test: {}\nsettings: {}",
                            build_id(),
                            self.running(),
                            self.shared.status(),
                            self.shared.info().replace('\n', " | "),
                            self.shared.buffer_ms(),
                            self.shared.buffer_why(),
                            self.shared.glitches(),
                            self.shared.load() * 100.0,
                            self.shared.lsnr(),
                            self.shared.clipped_frames.load(Ordering::Relaxed),
                            cablevol::restores(),
                            self.error.clone().or_else(|| self.shared.error()).unwrap_or_else(|| "none".into()),
                            match &self.test_result {
                                Some(Some(a)) => format!(
                                    "level {:+.1} dB, flutter {:.1} dB, dropouts {}, mic clipping {:.2}%, delay {:.0} ms",
                                    a.level_db, a.flutter_db, a.dropouts, a.mic_clip_pct, a.delay_ms
                                ),
                                Some(None) => "not enough speech".into(),
                                None => "none".into(),
                            },
                            {
                                let mut redacted = self.s.clone();
                                if !redacted.github_token.is_empty() {
                                    redacted.github_token = "(set)".into();
                                }
                                format!("{}\nupdates: {}", serde_json::to_string(&redacted).unwrap_or_default(), self.updater.status().text())
                            }
                        );
                        ui.output_mut(|o| o.copied_text = text);
                        self.note = Some("Diagnostics copied to the clipboard.".into());
                    }
                    if ui.button("📂 Open log folder").on_hover_text("quietmic.log: starts, errors, reconnects. Attach it when reporting a problem.").clicked() {
                        if let Some(d) = platform::app_dir() {
                            platform::open_folder(&d);
                        }
                    }
                    if ui
                        .button("↺ Reset to recommended settings")
                        .on_hover_text("Restores the tested defaults. Your microphone / cable / headphone choices are kept.")
                        .clicked()
                    {
                        let keep = (
                            self.s.input.clone(),
                            self.s.output.clone(),
                            self.s.monitor_device.clone(),
                            self.s.run_at_login,
                            (self.s.auto_update, self.s.github_token.clone()),
                        );
                        self.s = Settings::default();
                        self.s.input = keep.0;
                        self.s.output = keep.1;
                        self.s.monitor_device = keep.2;
                        self.s.run_at_login = keep.3;
                        (self.s.auto_update, self.s.github_token) = keep.4;
                        changed = true;
                        restart = true;
                    }
                    if ui.checkbox(&mut self.s.run_at_login, "Open QuietMic when Windows starts (in the tray)").changed() {
                        changed = true;
                        login_changed = true;
                    }
                });

                let upd = self.updater.status();
                egui::CollapsingHeader::new("⬆ Updates").default_open(upd == updater::Status::NeedsToken).show(ui, |ui| {
                    let mut upd_changed = ui
                        .checkbox(&mut self.s.auto_update, "Update automatically")
                        .on_hover_text("Checks GitHub every few hours. A new version downloads in the background and installs itself after 10 minutes without talking (never while muted), or when you click Restart now.")
                        .changed();
                    ui.label(upd.text());
                    ui.horizontal(|ui| {
                        let busy = matches!(upd, updater::Status::Checking | updater::Status::Downloading(_) | updater::Status::Ready(_) | updater::Status::DevBuild);
                        if ui.add_enabled(!busy, egui::Button::new("Check now")).clicked() {
                            self.updater.check_now();
                        }
                        if matches!(upd, updater::Status::Ready(_)) && ui.button("Restart now").clicked() {
                            self.updater.restart_now();
                        }
                    });
                    if matches!(upd, updater::Status::Ready(_)) {
                        let notes = self.updater.notes();
                        if !notes.is_empty() {
                            ui.label("What's new:");
                            for n in notes {
                                ui.small(format!("• {n}"));
                            }
                        }
                    }
                    if upd == updater::Status::NeedsToken || !self.s.github_token.is_empty() {
                        ui.horizontal(|ui| {
                            ui.label("GitHub token");
                            upd_changed |= ui
                                .add(egui::TextEdit::singleline(&mut self.s.github_token).password(true).desired_width(260.0))
                                .on_hover_text(format!(
                                    "Only needed while the repository is private.\nGitHub → Settings → Developer settings → Fine-grained tokens → Generate:\nRepository access: only {}  ·  Permissions: Contents → Read-only.\nStored in %APPDATA%\\QuietMic\\settings.json.",
                                    updater::REPO
                                ))
                                .changed();
                        });
                    }
                    if upd_changed {
                        self.s.github_token = self.s.github_token.trim().to_string();
                        self.updater.configure(self.s.auto_update, &self.s.github_token);
                        changed = true;
                    }
                });

                ui.separator();
                meter(ui, "Mic in", self.in_meter);
                meter(ui, "Cleaned", self.out_meter);
                ui.add_space(4.0);

                let status = self.shared.status();
                let load = self.shared.load();
                ui.label(format!(
                    "Status: {status}   ·   voice SNR {:.0} dB   ·   CPU {:.0}% of a core   ·   glitches {} ({} in the last minute)   ·   buffer {:.0} ms",
                    self.shared.lsnr().clamp(-15.0, 40.0),
                    load * 100.0,
                    g_now,
                    g_minute,
                    self.shared.buffer_ms()
                ))
                .on_hover_text("Glitches = moments the audio buffer ran dry or overflowed. If this keeps rising while you talk, your voice may sound choppy or robotic: close heavy apps, and set mic and CABLE to 48 kHz in Windows Sound settings.");
                if let Some(n) = cablevol::recent_note() {
                    ui.colored_label(egui::Color32::from_rgb(230, 190, 90), format!("🔊 {n}"));
                }
                if clip_warn {
                    ui.colored_label(
                        egui::Color32::LIGHT_RED,
                        "Your mic is clipping (too loud) — this distorts your voice before any cleaning.\nLower the mic volume in Windows Sound settings (Recording → your mic → Levels).",
                    );
                }
                if self.running() {
                    ui.small(format!(
                        "Added delay ≈ {:.0} ms{}",
                        engine::latency_ms(self.s.keyboard_mode, self.shared.buffer_ms()),
                        if self.s.keyboard_mode { " (keyboard mode adds ~31 ms)" } else { "" }
                    ));
                }
                if self.running() && load > 0.8 {
                    ui.colored_label(
                        egui::Color32::LIGHT_RED,
                        "Your CPU is barely keeping up — close heavy apps or expect crackles.",
                    );
                }
                let info = self.shared.info();
                if !info.is_empty() {
                    ui.small(info);
                }
                if let Some(err) = self.error.clone().or_else(|| self.shared.error()) {
                    ui.colored_label(egui::Color32::LIGHT_RED, err);
                }
                if let Some(n) = &self.note {
                    ui.small(n.as_str());
                }
            });
        });

        if let Some(a) = test_action {
            self.handle_test(a);
        }
        if toggle_run {
            if self.want_running {
                self.want_running = false;
                self.stop();
            } else {
                self.want_running = true;
                self.start();
            }
        }
        if login_changed {
            self.note = match platform::set_run_at_login(self.s.run_at_login) {
                Ok(()) => None,
                Err(e) => {
                    self.s.run_at_login = !self.s.run_at_login;
                    Some(format!("Couldn't change startup setting: {e}"))
                }
            };
        }
        if changed || restart {
            self.push_settings();
            save_settings(&self.s);
            #[cfg(windows)]
            if self.tray.is_some() {
                tray::sync(self.s.enabled, self.shared.muted.load(Ordering::Relaxed));
            }
        }
        if restart && self.want_running {
            self.start();
        }
    }
}

fn main() -> eframe::Result<()> {
    platform::install_panic_log();
    if std::env::args().any(|a| a == "--self-test") {
        let r = engine::self_test();
        let msg = match &r {
            Ok(m) => m.clone(),
            Err(e) => format!("self-test FAILED: {e:#}"),
        };
        platform::log(&format!("{} {msg}", build_id()));
        // The exe has no console; CI reads the exit code and this file.
        if let Some(p) = std::env::args().skip_while(|a| a != "--self-test").nth(1) {
            let _ = std::fs::write(p, &msg);
        }
        std::process::exit(if r.is_ok() { 0 } else { 3 });
    }
    let lock = match platform::single_instance() {
        Some(l) => l,
        // Another QuietMic is running (maybe hidden in the tray). Same build → it shows its
        // window and we exit. Different build (an update) → it exits and we take over.
        None => match platform::handover_from_existing_instance(&build_id()) {
            Some(l) => l,
            None => return Ok(()),
        },
    };
    let minimized = std::env::args().any(|a| a == "--minimized");
    platform::log(&format!("QuietMic {} starting{}", build_id(), if minimized { " (minimized)" } else { "" }));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([500.0, 600.0])
            .with_min_inner_size([440.0, 420.0])
            .with_title("QuietMic")
            .with_icon(std::sync::Arc::new(egui::IconData {
                rgba: platform::icon_rgba(true, 64),
                width: 64,
                height: 64,
            })),
        ..Default::default()
    };
    let r = eframe::run_native(
        "QuietMic",
        options,
        Box::new(move |cc| Box::new(App::new(&cc.egui_ctx, minimized, Some(lock)))),
    );
    if let Err(e) = &r {
        platform::log(&format!("window failed: {e}"));
        updater::rollback_if_fresh_update("window failed to open");
    }
    r
}

#[cfg(test)]
mod settings_tests {
    use super::*;

    #[test]
    fn missing_or_corrupt_file_gives_defaults() {
        let (s, m) = parse_settings(None);
        assert_eq!(s.version, SETTINGS_VERSION);
        assert!(!m);
        let (s, _) = parse_settings(Some("{ this is not json"));
        assert_eq!(s.strength_db, Settings::default().strength_db);
        assert!(s.keyboard_mode);
    }

    #[test]
    fn old_defaults_are_migrated() {
        // a v1 file (no "version" field) written with the old defaults
        let old = r#"{"enabled":true,"strength_db":100.0,"gate_thresh_db":-5.0,"click_sensitivity":0.5,"keyboard_mode":true}"#;
        let (s, m) = parse_settings(Some(old));
        assert!(m);
        assert_eq!(s.version, SETTINGS_VERSION);
        assert_eq!(s.gate_thresh_db, 0.0);
        assert_eq!(s.click_sensitivity, 0.0);
        assert!(s.close_to_tray, "fields missing from old files get their defaults");
        assert!(s.start_minimized);
        assert!(s.auto_update, "updating from 0.2 turns auto-update on");
        assert!(s.github_token.is_empty());
    }

    #[test]
    fn user_choices_are_kept() {
        let old = r#"{"gate_thresh_db":4.0,"click_sensitivity":0.8,"strength_db":42.0,"input":"My Mic"}"#;
        let (s, _) = parse_settings(Some(old));
        assert_eq!(s.gate_thresh_db, 4.0);
        assert_eq!(s.click_sensitivity, 0.8);
        assert_eq!(s.strength_db, 42.0);
        assert_eq!(s.input.as_deref(), Some("My Mic"));
    }

    #[test]
    fn current_version_round_trips_unchanged() {
        let mut d = Settings::default();
        d.gate_thresh_db = -5.0; // a deliberate user value equal to an OLD default
        let text = serde_json::to_string(&d).unwrap();
        let (s, m) = parse_settings(Some(&text));
        assert!(!m);
        assert_eq!(s.gate_thresh_db, -5.0, "must not be 'migrated' again");
    }
}
