#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;
mod resample;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use eframe::egui;
use serde::{Deserialize, Serialize};

use engine::{Engine, Shared};

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
struct Settings {
    input: Option<String>,
    output: Option<String>,
    enabled: bool,
    /// Max noise reduction in dB. 100 = remove everything that isn't voice.
    strength_db: f32,
    gate: bool,
    gate_thresh_db: f32,
    autostart: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            input: None,
            output: engine::guess_cable_output(),
            enabled: true,
            strength_db: 100.0,
            gate: false,
            gate_thresh_db: -5.0,
            autostart: true,
        }
    }
}

fn settings_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("QuietMic").join("settings.json"))
}

fn load_settings() -> Settings {
    settings_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_settings(s: &Settings) {
    if let Some(p) = settings_path() {
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(p, serde_json::to_string_pretty(s).unwrap_or_default());
    }
}

struct App {
    s: Settings,
    shared: Arc<Shared>,
    engine: Option<Engine>,
    inputs: Vec<String>,
    outputs: Vec<String>,
    error: Option<String>,
    in_meter: f32,
    out_meter: f32,
}

impl App {
    fn new() -> Self {
        let s = load_settings();
        let shared = Shared::new();
        let mut app = Self {
            s,
            shared,
            engine: None,
            inputs: engine::input_names(),
            outputs: engine::output_names(),
            error: None,
            in_meter: 0.0,
            out_meter: 0.0,
        };
        app.push_settings();
        if app.s.autostart && app.s.output.is_some() {
            app.start();
        }
        app
    }

    fn push_settings(&self) {
        self.shared.enabled.store(self.s.enabled, Ordering::Relaxed);
        self.shared.set_atten_db(self.s.strength_db);
        self.shared.gate.store(self.s.gate, Ordering::Relaxed);
        self.shared.set_gate_thresh_db(self.s.gate_thresh_db);
    }

    fn start(&mut self) {
        self.engine = None;
        self.error = None;
        match Engine::start(self.s.input.as_deref(), self.s.output.as_deref(), self.shared.clone()) {
            Ok(e) => self.engine = Some(e),
            Err(e) => {
                self.error = Some(format!("{e:#}"));
                self.shared.set_status("Stopped");
            }
        }
    }

    fn stop(&mut self) {
        self.engine = None;
        self.shared.set_status("Stopped");
    }
}

fn db(x: f32) -> f32 {
    20.0 * x.max(1e-6).log10()
}

fn meter(ui: &mut egui::Ui, label: &str, level_db: f32) {
    let frac = ((level_db + 60.0) / 60.0).clamp(0.0, 1.0);
    ui.horizontal(|ui| {
        ui.add_sized([64.0, 18.0], egui::Label::new(label));
        ui.add(egui::ProgressBar::new(frac).desired_width(260.0).text(format!("{level_db:.0} dB")));
    });
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(50));
        // Peak meters with a little decay so they're readable.
        self.in_meter = (self.in_meter - 1.5).max(db(self.shared.in_peak()));
        self.out_meter = (self.out_meter - 1.5).max(db(self.shared.out_peak()));

        let mut changed = false;
        let mut restart = false;

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("QuietMic — AI noise suppression");
            ui.add_space(6.0);

            egui::Grid::new("devices").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                ui.label("Microphone");
                let cur = self.s.input.clone().unwrap_or_else(|| "System default".into());
                egui::ComboBox::from_id_source("in").width(300.0).selected_text(cur).show_ui(ui, |ui| {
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
                egui::ComboBox::from_id_source("out").width(300.0).selected_text(cur).show_ui(ui, |ui| {
                    for n in &self.outputs {
                        restart |= ui.selectable_value(&mut self.s.output, Some(n.clone()), n).changed();
                    }
                });
                ui.end_row();
            });

            if ui.small_button("⟳ Refresh devices").clicked() {
                self.inputs = engine::input_names();
                self.outputs = engine::output_names();
            }
            if self.s.output.as_deref().map_or(true, |o| !o.to_lowercase().contains("cable")) {
                ui.colored_label(
                    egui::Color32::from_rgb(230, 170, 60),
                    "Install VB-Audio Virtual Cable, pick \"CABLE Input\" here,\nthen choose \"CABLE Output\" as the mic in Discord.",
                );
            }

            ui.separator();
            ui.horizontal(|ui| {
                let running = self.engine.is_some();
                if ui.add_sized([110.0, 32.0], egui::Button::new(if running { "■ Stop" } else { "▶ Start" })).clicked() {
                    if running { self.stop() } else { self.start() }
                }
                let label = if self.s.enabled { "🔇 Noise suppression ON" } else { "Noise suppression OFF" };
                changed |= ui.toggle_value(&mut self.s.enabled, label).changed();
            });

            ui.add_space(4.0);
            changed |= ui
                .add(egui::Slider::new(&mut self.s.strength_db, 6.0..=100.0).text("strength (dB)").step_by(1.0))
                .on_hover_text("How much noise is removed. 100 = everything that isn't voice (Krisp-like). Lower keeps some room sound.")
                .changed();
            changed |= ui
                .checkbox(&mut self.s.gate, "Full silence between words (voice gate)")
                .on_hover_text("Mutes the mic completely when the model hears no speech.")
                .changed();
            if self.s.gate {
                changed |= ui
                    .add(egui::Slider::new(&mut self.s.gate_thresh_db, -15.0..=15.0).text("gate sensitivity (SNR dB)"))
                    .on_hover_text("Lower = opens more easily for quiet voices. Raise if noise still slips through.")
                    .changed();
            }
            changed |= ui.checkbox(&mut self.s.autostart, "Start automatically when QuietMic opens").changed();

            ui.separator();
            meter(ui, "Mic in", self.in_meter);
            meter(ui, "Cleaned", self.out_meter);
            ui.add_space(4.0);

            let status = self.shared.status();
            ui.label(format!(
                "Status: {status}   ·   voice SNR {:.0} dB   ·   CPU {:.0}% of a core",
                self.shared.lsnr().min(40.0),
                self.shared.load() * 100.0
            ));
            if let Some(e) = &self.engine {
                ui.small(e.info.as_str());
            }
            if let Some(err) = &self.error {
                ui.colored_label(egui::Color32::LIGHT_RED, err.as_str());
            }
        });

        if changed || restart {
            self.push_settings();
            save_settings(&self.s);
        }
        if restart && self.engine.is_some() {
            self.start();
        }
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([470.0, 460.0])
            .with_min_inner_size([420.0, 380.0])
            .with_title("QuietMic"),
        ..Default::default()
    };
    eframe::run_native("QuietMic", options, Box::new(|_cc| Box::new(App::new())))
}
