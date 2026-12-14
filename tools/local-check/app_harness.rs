#![allow(dead_code)]
//! Local harness: every module except the window (main.rs, tray, hotkeys), with stand-in crates.
#[path = "../../src/analysis.rs"] pub mod analysis;
#[path = "../../src/dsp.rs"] pub mod dsp;
#[path = "../../src/resample.rs"] pub mod resample;
#[path = "../../src/engine.rs"] pub mod engine;
#[path = "../../src/updater.rs"] pub mod updater;
#[path = "../../src/platform.rs"] pub mod platform;
#[path = "../../src/cablevol.rs"] pub mod cablevol;
#[cfg(test)]
#[path = "engine_sim.rs"]
mod engine_sim;
#[cfg(test)]
#[path = "platform_sim.rs"]
mod platform_sim;
