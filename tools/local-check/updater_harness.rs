#![allow(dead_code)]
//! Local harness: updater.rs with tiny stand-ins for the rest of the app.
pub mod engine {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    #[derive(Default)]
    pub struct Shared { pub muted: AtomicBool, pub running: AtomicBool, pub retrying: AtomicBool, pub peak: AtomicU32 }
    impl Shared { pub fn out_peak(&self) -> f32 { f32::from_bits(self.peak.load(Ordering::Relaxed)) } }
}
pub mod platform {
    pub fn log(m: &str) { eprintln!("[log] {m}") }
    pub fn app_dir() -> Option<std::path::PathBuf> { Some(std::env::temp_dir().join("qm-local-appdir")) }
}
#[path = "../../src/updater.rs"] pub mod updater;
