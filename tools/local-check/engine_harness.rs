#![allow(dead_code)]
//! Local harness: engine.rs + dsp + resample with shim crates (no real model, no devices).
pub mod platform {
    pub fn log(m: &str) { eprintln!("[log] {m}") }
    pub fn boost_current_thread() {}
    pub fn app_dir() -> Option<std::path::PathBuf> { Some(std::env::temp_dir().join("qm-local-appdir")) }
}
#[path = "../../src/dsp.rs"] pub mod dsp;
#[path = "../../src/resample.rs"] pub mod resample;
#[path = "../../src/engine.rs"] pub mod engine;
#[cfg(test)]
#[path = "engine_sim.rs"]
mod engine_sim;
