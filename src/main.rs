#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod dsp;
mod engine;
#[cfg(test)]
mod eval;
mod platform;
mod resample;
#[cfg(windows)]
mod tray;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use serde::{Deserialize, Serialize};

use engine::{Engine, Shared};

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
        }
    }
}

/// v2: voice gate opens at 0 dB (CI: keystrokes while silent fully blocked, speech unchanged).
/// v3: click sensitivity 0 (only crisp clicks; CI: zero false hits on speech).
const SETTINGS_VERSION: u32 = 3;

fn settings_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("QuietMic").join("settings.json"))
}

fn load_settings() -> Settings {
    let mut s: Settings = settings_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if s.output.is_none() {
        s.output = engine::guess_cable_output();
    }
    if s.version < 2 {
        if (s.gate_thresh_db + 5.0).abs() < 1e-3 {
            s.gate_thresh_db = 0.0; // old default → new default; keep values the user chose
        }
    }
    if s.version < 3 {
        if (s.click_sensitivity - 0.5).abs() < 1e-3 {
            s.click_sensitivity = 0.0;
        }
    }
    if s.version < SETTINGS_VERSION {
        s.version = SETTINGS_VERSION;
        save_settings(&s);
    }
    s
}

fn save_settings(s: &Settings) {
    if let Some(p) = settings_path() {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, serde_json::to_string_pretty(s).unwrap_or_default());
    }
}

struct App {
    s: Settings,
    shared: Arc<Shared>,
    engine: Option<Engine>,
    /// What the user asked for; if true and the engine dies we keep retrying.
    want_running: bool,
    retry_at: Option<Instant>,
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
    player: Option<cpal::Stream>,
    clip_seen: u64,
    clip_warn_until: Option<Instant>,
    #[cfg(windows)]
    tray: Option<tray::Tray>,
}

impl App {
    fn new(ctx: &egui::Context, start_minimized: bool, lock: Option<platform::InstanceLock>) -> Self {
        let s = load_settings();
        let mut app = Self {
            want_running: s.autostart && s.output.is_some(),
            s,
            shared: Shared::new(),
            engine: None,
            retry_at: None,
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
            clip_seen: 0,
            clip_warn_until: None,
            #[cfg(windows)]
            tray: None,
        };
        app.push_settings();
        #[cfg(windows)]
        {
            app.tray = tray::Tray::new(ctx.clone(), app.shared.clone());
        }
        #[cfg(not(windows))]
        let _ = ctx;
        if app.want_running {
            app.start();
        }
        app
    }

    fn push_settings(&self) {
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
        self.engine = None;
        if self.s.output.is_none() {
            // Never fall back to the default speakers: you'd hear yourself (and maybe feedback).
            self.error = Some("Pick where to send your cleaned voice first (\"CABLE Input\").".into());
            self.retry_at = None;
            return;
        }
        let monitor = if self.s.monitor {
            Some(self.s.monitor_device.clone().unwrap_or_default())
        } else {
            None
        };
        match Engine::start(
            self.s.input.as_deref(),
            self.s.output.as_deref(),
            monitor.as_deref(),
            self.shared.clone(),
        ) {
            Ok(e) => {
                self.engine = Some(e);
                self.error = None;
                self.retry_at = None;
            }
            Err(e) => {
                self.error = Some(format!("{e:#}"));
                self.shared.set_status("Waiting for device…");
                self.retry_at = Some(Instant::now() + Duration::from_secs(3));
            }
        }
    }

    fn stop(&mut self) {
        self.engine = None;
        self.retry_at = None;
        self.error = None;
        self.shared.set_status("Stopped");
    }

    /// Recover from unplugged/changed devices and failed starts (e.g. at Windows login,
    /// when audio devices show up a few seconds after the app).
    fn supervise(&mut self) {
        if !self.want_running {
            return;
        }
        let dead = match &self.engine {
            Some(e) => !e.is_alive() || self.shared.device_error.load(Ordering::Relaxed),
            None => false,
        };
        if dead {
            let st = self.shared.status();
            self.engine = None;
            self.error = Some(format!("{st} — reconnecting…"));
            self.retry_at = Some(Instant::now() + Duration::from_secs(2));
        }
        if self.engine.is_none() {
            if let Some(t) = self.retry_at {
                if Instant::now() >= t {
                    self.inputs = engine::input_names();
                    self.outputs = engine::output_names();
                    self.start();
                }
            }
        }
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
        self.supervise();

        // Noise suppression may have been toggled from the tray menu.
        let shared_on = self.shared.enabled.load(Ordering::Relaxed);
        if shared_on != self.s.enabled {
            self.s.enabled = shared_on;
            save_settings(&self.s);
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
                });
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
                    let running = self.engine.is_some();
                    let label = if running || self.retry_at.is_some() { "■ Stop" } else { "▶ Start" };
                    if ui.add_sized([110.0, 32.0], egui::Button::new(label)).clicked() {
                        toggle_run = true;
                    }
                    let label = if self.s.enabled { "🔇 Noise suppression ON" } else { "Noise suppression OFF" };
                    changed |= ui.toggle_value(&mut self.s.enabled, label).changed();
                });

                ui.add_space(4.0);
                changed |= ui
                    .add(egui::Slider::new(&mut self.s.strength_db, 6.0..=100.0).text("strength (dB)").step_by(1.0))
                    .on_hover_text("How much noise is removed. 100 = everything that isn't voice (Krisp-like). Lower keeps some room sound and can sound more natural.")
                    .changed();
                changed |= ui
                    .add(egui::Slider::new(&mut self.s.volume_db, -12.0..=12.0).text("output volume (dB)").step_by(0.5))
                    .on_hover_text("Make your voice louder or quieter. A limiter stops it from ever clipping.")
                    .changed();
                ui.horizontal(|ui| {
                    changed |= ui
                        .checkbox(&mut self.s.keyboard_mode, "⌨ Keyboard & mouse mode")
                        .on_hover_text("Removes key and mouse clicks before the AI hears them, and clicks can never open your mic on their own. Looks ahead so words aren't cut off (adds about 40 ms delay).")
                        .changed();
                    if (self.s.keyboard_mode || self.s.gate) && self.engine.is_some() && self.s.enabled {
                        let (c, t) = if self.shared.gate_open() {
                            (egui::Color32::from_rgb(70, 180, 100), "● mic open")
                        } else {
                            (egui::Color32::GRAY, "● muted (no voice)")
                        };
                        ui.colored_label(c, t);
                    }
                });
                if self.s.keyboard_mode {
                    changed |= ui
                        .add(egui::Slider::new(&mut self.s.click_duck_db, 0.0..=40.0).text("click removal (dB)").step_by(1.0))
                        .on_hover_text("How strongly each detected click is removed before the AI hears it. 0 = off.")
                        .changed();
                    changed |= ui
                        .add(egui::Slider::new(&mut self.s.click_sensitivity, 0.0..=1.0).text("click detection sensitivity"))
                        .on_hover_text("Higher catches softer clicks but may slightly dull sharp consonants like \"t\" and \"k\".")
                        .changed();
                } else {
                    changed |= ui
                        .checkbox(&mut self.s.gate, "Full silence between words")
                        .on_hover_text("Mutes the mic completely when the model hears no speech.")
                        .changed();
                }
                if self.s.gate || self.s.keyboard_mode {
                    changed |= ui
                        .add(egui::Slider::new(&mut self.s.gate_thresh_db, -15.0..=15.0).text("voice sensitivity (SNR dB)"))
                        .on_hover_text("Lower = opens more easily for quiet voices. Raise if noise still slips through.")
                        .changed();
                }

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
                }

                ui.collapsing("🎙 Test your voice", |ui| {
                    ui.small("Records 6 seconds. Talk (and type) normally, then compare in your headphones.");
                    if let Some(p) = self.shared.recording_progress() {
                        ui.add(egui::ProgressBar::new(p).text("recording… talk now"));
                    } else {
                        let has_clip = self.shared.has_recording();
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(self.engine.is_some(), egui::Button::new("⏺ Record 6 s"))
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
                    }
                });

                ui.collapsing("Startup & reset", |ui| {
                    changed |= ui.checkbox(&mut self.s.autostart, "Turn on automatically when QuietMic opens").changed();
                    changed |= ui
                        .checkbox(&mut self.s.close_to_tray, "Closing the window keeps QuietMic running in the tray")
                        .on_hover_text("Right-click the tray icon to show the window, toggle noise suppression, or quit.")
                        .changed();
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
                        );
                        self.s = Settings::default();
                        self.s.input = keep.0;
                        self.s.output = keep.1;
                        self.s.monitor_device = keep.2;
                        self.s.run_at_login = keep.3;
                        changed = true;
                        restart = true;
                    }
                    if ui.checkbox(&mut self.s.run_at_login, "Open QuietMic when Windows starts (in the tray)").changed() {
                        changed = true;
                        login_changed = true;
                    }
                });

                ui.separator();
                meter(ui, "Mic in", self.in_meter);
                meter(ui, "Cleaned", self.out_meter);
                ui.add_space(4.0);

                let status = self.shared.status();
                let load = self.shared.load();
                ui.label(format!(
                    "Status: {status}   ·   voice SNR {:.0} dB   ·   CPU {:.0}% of a core   ·   glitches {}",
                    self.shared.lsnr().clamp(-15.0, 40.0),
                    load * 100.0,
                    self.shared.glitches()
                ))
                .on_hover_text("Glitches = moments the audio buffer ran dry or overflowed. If this keeps rising while you talk, your voice may sound choppy or robotic: close heavy apps, and set mic and CABLE to 48 kHz in Windows Sound settings.");
                if clip_warn {
                    ui.colored_label(
                        egui::Color32::LIGHT_RED,
                        "Your mic is clipping (too loud) — this distorts your voice before any cleaning.\nLower the mic volume in Windows Sound settings (Recording → your mic → Levels).",
                    );
                }
                if self.engine.is_some() {
                    ui.small(format!(
                        "Added delay ≈ {:.0} ms{}",
                        engine::latency_ms(self.s.keyboard_mode && self.s.enabled),
                        if self.s.keyboard_mode && self.s.enabled { " (keyboard mode adds ~41 ms)" } else { "" }
                    ));
                }
                if self.engine.is_some() && load > 0.8 {
                    ui.colored_label(
                        egui::Color32::LIGHT_RED,
                        "Your CPU is barely keeping up — close heavy apps or expect crackles.",
                    );
                }
                if let Some(e) = &self.engine {
                    ui.small(e.info.as_str());
                }
                if let Some(err) = &self.error {
                    ui.colored_label(egui::Color32::LIGHT_RED, err.as_str());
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
            if self.engine.is_some() || self.retry_at.is_some() {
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
            if let Some(t) = &self.tray {
                t.set_enabled(self.s.enabled);
            }
        }
        if restart && self.want_running {
            self.start();
        }
    }
}

fn main() -> eframe::Result<()> {
    let Some(lock) = platform::single_instance() else {
        // Another QuietMic is already running; two copies would fight over the cable.
        return Ok(());
    };
    let minimized = std::env::args().any(|a| a == "--minimized");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([500.0, 600.0])
            .with_min_inner_size([440.0, 420.0])
            .with_title("QuietMic"),
        ..Default::default()
    };
    eframe::run_native(
        "QuietMic",
        options,
        Box::new(move |cc| Box::new(App::new(&cc.egui_ctx, minimized, Some(lock)))),
    )
}
