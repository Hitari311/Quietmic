//! Offline end-to-end tests of the audio host with simulated devices (see cpal.rs `sim`):
//! real threads and real timing, a pure-delay stand-in for the neural net.
use crate::engine::{AudioHost, RunConfig, Shared};
use cpal::sim;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

fn cfg(input: Option<&str>, output: &str) -> RunConfig {
    RunConfig { input: input.map(Into::into), output: Some(output.into()), monitor: None }
}

fn wait_until(secs: f32, mut f: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs_f32(secs) {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

struct Report { gaps: usize, max_step: f32, peak: f32, crossings_per_s: f32, longest_gap_ms: f32 }

/// Looks at played audio: silent runs > 2 ms (dropouts), biggest sample-to-sample jump, level,
/// and the tone's frequency (zero crossings / 2).
fn report(x: &[f32], rate: f32) -> Report {
    let mut gaps = 0;
    let mut run = 0;
    let mut longest = 0;
    for &v in x {
        if v.abs() < 1e-4 { run += 1; longest = longest.max(run); } else { if run > (rate / 500.0) as usize { gaps += 1; } run = 0; }
    }
    if run > (rate / 500.0) as usize { gaps += 1; }
    let max_step = x.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0f32, f32::max);
    let peak = x.iter().fold(0f32, |m, v| m.max(v.abs()));
    let zc = x.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
    Report { gaps, max_step, peak, crossings_per_s: zc as f32 / (x.len() as f32 / rate) / 2.0, longest_gap_ms: longest as f32 * 1000.0 / rate }
}

fn settle(name: &str, secs: f32) -> Vec<f32> {
    let _ = sim::take_output(name);
    std::thread::sleep(Duration::from_secs_f32(secs));
    sim::take_output(name)
}

#[test]
fn sim_plays_the_mic_into_the_cable_cleanly() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    sim::reset();
    sim::mic("Mic", 48_000, 1, vec![(200.0, 0.3)]).plug();
    sim::speaker("CABLE Input", 48_000, 2, 480).plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(cfg(Some("Mic"), "CABLE Input"));
    assert!(wait_until(5.0, || shared.running.load(Ordering::Relaxed) && shared.model_ready.load(Ordering::Relaxed)), "never started: {}", shared.status());
    std::thread::sleep(Duration::from_millis(800));
    let r = report(&settle("CABLE Input", 3.0), 48_000.0);
    eprintln!("clean: gaps {} step {:.4} peak {:.3} f {:.0} Hz, underruns {}, buffer {:.0} ms", r.gaps, r.max_step, r.peak, r.crossings_per_s, shared.underruns.load(Ordering::Relaxed), shared.buffer_ms());
    assert_eq!(r.gaps, 0, "dropouts");
    assert!(r.max_step < 0.03, "clicks: {}", r.max_step);
    assert!((r.peak - 0.3).abs() < 0.03, "level {}", r.peak);
    assert!((r.crossings_per_s - 200.0).abs() < 3.0, "pitch {}", r.crossings_per_s);
    assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);
}

#[test]
fn sim_survives_odd_rates_big_callbacks_and_clock_drift() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    sim::reset();
    // 44.1 kHz stereo mic with the voice on the RIGHT only; the cable asks for 1056 frames
    // (22 ms) at a time and its clock runs 0.5 % fast.
    sim::mic("USB Mic", 44_100, 2, vec![(0.0, 0.0), (220.0, 0.3)]).format(cpal::SampleFormat::I16).plug();
    sim::speaker("CABLE Input", 48_000, 2, 1056).drift(0.005).plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(cfg(Some("USB Mic"), "CABLE Input"));
    assert!(wait_until(5.0, || shared.running.load(Ordering::Relaxed)), "never started: {}", shared.status());
    std::thread::sleep(Duration::from_secs(3)); // settle buffer + drift control
    let u0 = shared.underruns.load(Ordering::Relaxed);
    let r = report(&settle("CABLE Input", 6.0), 48_000.0);
    let u = shared.underruns.load(Ordering::Relaxed) - u0;
    eprintln!("drift: gaps {} step {:.4} peak {:.3} f {:.1} Hz, underruns {u} (+{u0} at start), buffer {:.0} ms", r.gaps, r.max_step, r.peak, r.crossings_per_s, shared.buffer_ms());
    assert_eq!(u, 0, "glitches after settling");
    assert_eq!(r.gaps, 0);
    assert!(r.max_step < 0.03, "clicks: {}", r.max_step);
    assert!((r.crossings_per_s - 220.0).abs() < 3.0, "pitch {}", r.crossings_per_s);
    drop(host);
}

#[test]
fn sim_reconnects_after_the_mic_is_unplugged() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    sim::reset();
    sim::mic("Mic", 48_000, 1, vec![(200.0, 0.3)]).plug();
    sim::speaker("CABLE Input", 48_000, 2, 480).plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(cfg(Some("Mic"), "CABLE Input"));
    assert!(wait_until(5.0, || shared.running.load(Ordering::Relaxed)));
    std::thread::sleep(Duration::from_millis(500));
    sim::unplug("Mic");
    assert!(wait_until(3.0, || !shared.running.load(Ordering::Relaxed)), "didn't notice the unplug");
    eprintln!("unplugged → status: {}", shared.status());
    assert_ne!(shared.status(), "Stopped", "the window must not say Stopped while reconnecting");
    std::thread::sleep(Duration::from_secs(2));
    sim::mic("Mic", 48_000, 1, vec![(200.0, 0.3)]).plug();
    let t = Instant::now();
    assert!(wait_until(8.0, || shared.running.load(Ordering::Relaxed)), "never came back: {}", shared.status());
    eprintln!("replugged → running again after {:.1} s", t.elapsed().as_secs_f32());
    std::thread::sleep(Duration::from_millis(800));
    let r = report(&settle("CABLE Input", 2.0), 48_000.0);
    assert_eq!(r.gaps, 0);
    assert!((r.peak - 0.3).abs() < 0.03);
}

#[test]
fn sim_follows_the_windows_default_mic() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    sim::reset();
    sim::mic("Laptop Mic", 48_000, 1, vec![(200.0, 0.3)]).plug();
    sim::speaker("CABLE Input", 48_000, 2, 480).plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(cfg(None, "CABLE Input"));
    assert!(wait_until(5.0, || shared.running.load(Ordering::Relaxed)));
    std::thread::sleep(Duration::from_millis(500));
    sim::mic("Headset Mic", 48_000, 1, vec![(330.0, 0.3)]).plug();
    sim::set_default("Headset Mic", true);
    let t = Instant::now();
    let mut x = Vec::new();
    let switched = wait_until(6.0, || {
        x.extend(sim::take_output("CABLE Input"));
        x.len() > 4_800 && (report(&x[x.len() - 4_800..], 48_000.0).crossings_per_s - 330.0).abs() < 10.0
    });
    eprintln!("default mic change followed after {:.1} s; longest silence in the cable {:.0} ms", t.elapsed().as_secs_f32(), report(&x, 48_000.0).longest_gap_ms);
    assert!(switched, "kept using the old default mic");
}

#[test]
fn sim_recovers_from_a_silently_stalled_mic() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    sim::reset();
    sim::mic("Mic", 48_000, 1, vec![(200.0, 0.3)]).plug();
    sim::speaker("CABLE Input", 48_000, 2, 480).plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(cfg(Some("Mic"), "CABLE Input"));
    assert!(wait_until(5.0, || shared.running.load(Ordering::Relaxed)));
    std::thread::sleep(Duration::from_millis(500));
    sim::stall("Mic", true); // e.g. after sleep/resume: no callbacks, no error
    let noticed = wait_until(6.0, || shared.status().contains("stopped responding") || shared.error().is_some());
    eprintln!("stall → {}", shared.status());
    assert!(noticed, "watchdog didn't notice");
    sim::stall("Mic", false);
    let t = Instant::now();
    let mut x = Vec::new();
    assert!(wait_until(8.0, || {
        x.extend(sim::take_output("CABLE Input"));
        x.len() > 4_800 && report(&x[x.len() - 4_800..], 48_000.0).peak > 0.2
    }), "audio never came back: {}", shared.status());
    eprintln!("stall cleared → audio back after {:.1} s", t.elapsed().as_secs_f32());
}

#[test]
fn sim_waits_for_the_cable_and_starts_when_it_appears() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    sim::reset();
    sim::mic("Mic", 48_000, 1, vec![(200.0, 0.3)]).plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(cfg(Some("Mic"), "CABLE Input")); // e.g. at Windows login, before the cable driver is up
    std::thread::sleep(Duration::from_secs(1));
    assert!(!shared.running.load(Ordering::Relaxed));
    eprintln!("no cable → {}", shared.status());
    sim::speaker("CABLE Input", 48_000, 2, 480).plug();
    assert!(wait_until(6.0, || shared.running.load(Ordering::Relaxed)), "didn't start when the cable appeared");
    host.stop();
    assert!(wait_until(2.0, || !shared.running.load(Ordering::Relaxed)));
}

#[test]
fn sim_handles_a_jittery_bursty_cable() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    sim::reset();
    // The robotic-voice case: the cable's callbacks come up to 25 ms late (then catch up), and
    // the mic's up to 8 ms late.
    sim::mic("Mic", 48_000, 1, vec![(200.0, 0.3)]).jitter(8).plug();
    sim::speaker("CABLE Input", 48_000, 2, 480).jitter(25).plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(cfg(Some("Mic"), "CABLE Input"));
    assert!(wait_until(5.0, || shared.running.load(Ordering::Relaxed)));
    std::thread::sleep(Duration::from_secs(4)); // the adaptive buffer learns the jitter
    let u0 = shared.underruns.load(Ordering::Relaxed);
    let r = report(&settle("CABLE Input", 8.0), 48_000.0);
    let u = shared.underruns.load(Ordering::Relaxed) - u0;
    eprintln!("jitter: gaps {} step {:.4}, underruns {u} after settling (+{u0} while learning), buffer {:.0} ms", r.gaps, r.max_step, shared.buffer_ms());
    assert_eq!(u + u0, 0, "the buffer must learn the lateness before it causes a glitch");
    assert_eq!(r.gaps, 0);
    assert!(r.max_step < 0.03, "{}", r.max_step);
}

fn run_case(mic: sim::Dev, cable: sim::Dev, settle_s: u64, measure_s: f32) -> (Report, u64, u64, f32) {
    sim::reset();
    let (mic_name, cable_name) = (mic.name.clone(), cable.name.clone());
    mic.plug();
    cable.plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(cfg(Some(&mic_name), &cable_name));
    assert!(wait_until(5.0, || shared.running.load(Ordering::Relaxed)), "never started: {}", shared.status());
    std::thread::sleep(Duration::from_secs(settle_s));
    let u0 = shared.underruns.load(Ordering::Relaxed);
    let r = report(&settle(&cable_name, measure_s), 48_000.0);
    let u = shared.underruns.load(Ordering::Relaxed) - u0;
    let b = shared.buffer_ms();
    drop(host);
    (r, u, u0, b)
}

#[test]
fn sim_bluetooth_mic_delivering_big_chunks() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // A Bluetooth headset mic: 16 kHz, 60 ms per callback.
    let (r, u, u0, b) = run_case(
        sim::mic("Headset", 16_000, 1, vec![(200.0, 0.3)]).frames(960),
        sim::speaker("CABLE Input", 48_000, 2, 480),
        4,
        6.0,
    );
    eprintln!("bluetooth: gaps {} step {:.4}, underruns {u} after settling (+{u0} while learning), buffer {b:.0} ms", r.gaps, r.max_step);
    assert_eq!(u + u0, 0, "the buffer must size itself for the mic's chunks before any glitch");
    assert_eq!(r.gaps, 0);
}

#[test]
fn sim_odd_formats_and_rates() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for (rate, fmt) in [(8_000, cpal::SampleFormat::U8), (22_050, cpal::SampleFormat::I32), (96_000, cpal::SampleFormat::F64)] {
        let (r, u, u0, b) = run_case(
            sim::mic("Mic", rate, 1, vec![(200.0, 0.3)]).format(fmt),
            sim::speaker("CABLE Input", 44_100, 2, 441).format(cpal::SampleFormat::I16),
            2,
            3.0,
        );
        eprintln!("{rate} Hz {fmt:?} → 44.1k I16: gaps {} step {:.4} peak {:.3}, underruns {u} (+{u0}), buffer {b:.0} ms", r.gaps, r.max_step, r.peak);
        assert_eq!(u, 0);
        assert_eq!(r.gaps, 0);
        assert!(r.peak > 0.25 && r.peak < 0.33, "level {}", r.peak);
    }
}

#[test]
fn sim_headphone_monitor_unplug_keeps_the_cable_going() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    sim::reset();
    sim::mic("Mic", 48_000, 1, vec![(200.0, 0.3)]).plug();
    sim::speaker("Headphones", 48_000, 2, 480).plug(); // first output = Windows default
    sim::speaker("CABLE Input", 48_000, 2, 480).plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(RunConfig { input: Some("Mic".into()), output: Some("CABLE Input".into()), monitor: Some(String::new()) });
    assert!(wait_until(5.0, || shared.running.load(Ordering::Relaxed)));
    std::thread::sleep(Duration::from_millis(800));
    let mon = report(&settle("Headphones", 1.0), 48_000.0);
    assert!(mon.peak > 0.25, "monitor silent ({})", mon.peak);
    let _ = sim::take_output("CABLE Input");
    sim::unplug("Headphones");
    // For a while there are no speakers at all: the voice must keep flowing to the cable.
    std::thread::sleep(Duration::from_secs(3));
    let during = report(&sim::take_output("CABLE Input"), 48_000.0);
    eprintln!("headphones gone: cable gaps {} peak {:.3}", during.gaps, during.peak);
    assert_eq!(during.gaps, 0, "losing the headphone monitor interrupted the voice");
    sim::speaker("Speakers", 48_000, 2, 480).plug(); // then Windows switches to the speakers
    sim::set_default("Speakers", false);
    let mut x = Vec::new();
    let back = wait_until(8.0, || {
        x.extend(sim::take_output("Speakers"));
        x.len() > 4_800 && report(&x[x.len() - 4_800..], 48_000.0).peak > 0.25
    });
    eprintln!("monitor followed to the speakers: {back}; status {}", shared.status());
    assert!(back, "monitor didn't move to the new default speakers");
    std::thread::sleep(Duration::from_millis(500));
    let r = report(&settle("CABLE Input", 2.0), 48_000.0);
    assert_eq!(r.gaps, 0, "the cable must keep playing");
}

#[test]
fn sim_cable_driver_restart_recovers() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    sim::reset();
    sim::mic("Mic", 48_000, 1, vec![(200.0, 0.3)]).plug();
    sim::speaker("CABLE Input", 48_000, 2, 480).plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(cfg(Some("Mic"), "CABLE Input"));
    assert!(wait_until(5.0, || shared.running.load(Ordering::Relaxed)));
    std::thread::sleep(Duration::from_millis(500));
    sim::unplug("CABLE Input");
    assert!(wait_until(3.0, || !shared.running.load(Ordering::Relaxed)));
    std::thread::sleep(Duration::from_millis(1500));
    sim::speaker("CABLE Input", 48_000, 2, 480).plug();
    let t = Instant::now();
    assert!(wait_until(8.0, || shared.running.load(Ordering::Relaxed)), "{}", shared.status());
    eprintln!("cable back → running after {:.1} s", t.elapsed().as_secs_f32());
    std::thread::sleep(Duration::from_millis(800));
    let r = report(&settle("CABLE Input", 2.0), 48_000.0);
    assert_eq!(r.gaps, 0);
    assert!((r.peak - 0.3).abs() < 0.03);
}

#[test]
fn sim_mashing_start_stop_never_hangs() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    sim::reset();
    sim::mic("Mic", 48_000, 1, vec![(200.0, 0.3)]).plug();
    sim::speaker("CABLE Input", 48_000, 2, 480).plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    for i in 0..30 {
        host.run(cfg(Some("Mic"), "CABLE Input"));
        std::thread::sleep(Duration::from_millis(7 * (i % 5)));
        host.stop();
    }
    host.run(cfg(Some("Mic"), "CABLE Input"));
    assert!(wait_until(5.0, || shared.running.load(Ordering::Relaxed)), "{}", shared.status());
    std::thread::sleep(Duration::from_millis(800));
    let r = report(&settle("CABLE Input", 1.5), 48_000.0);
    assert_eq!(r.gaps, 0);
    host.stop();
    assert!(wait_until(3.0, || !shared.running.load(Ordering::Relaxed)));
    assert_eq!(shared.status(), "Stopped");
}

#[test]
fn sim_sleep_and_resume() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    sim::reset();
    sim::mic("Mic", 48_000, 1, vec![(200.0, 0.3)]).plug();
    sim::speaker("CABLE Input", 48_000, 2, 480).plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(cfg(Some("Mic"), "CABLE Input"));
    assert!(wait_until(5.0, || shared.running.load(Ordering::Relaxed)));
    std::thread::sleep(Duration::from_millis(500));
    // The PC sleeps: every device stops calling back (no errors), then wakes up 5 s later.
    sim::stall("Mic", true);
    sim::stall("CABLE Input", true);
    std::thread::sleep(Duration::from_secs(5));
    let _ = sim::take_output("CABLE Input");
    sim::stall("Mic", false);
    sim::stall("CABLE Input", false);
    let t = Instant::now();
    let mut x = Vec::new();
    assert!(wait_until(10.0, || {
        x.extend(sim::take_output("CABLE Input"));
        x.len() > 9_600 && report(&x[x.len() - 9_600..], 48_000.0).gaps == 0 && report(&x[x.len() - 9_600..], 48_000.0).peak > 0.25
    }), "no clean audio after resume: {}", shared.status());
    eprintln!("resume → clean audio after {:.1} s, buffer {:.0} ms", t.elapsed().as_secs_f32(), shared.buffer_ms());
    std::thread::sleep(Duration::from_secs(2));
    let r = report(&settle("CABLE Input", 2.0), 48_000.0);
    assert_eq!(r.gaps, 0);
    assert!(shared.buffer_ms() < 60.0, "buffer stuck high after resume: {}", shared.buffer_ms());
}

/// Two minutes of a realistic messy setup (44.1 kHz mic, cable 0.2 % fast with late callbacks).
/// Opt-in: `./run.sh --ignored sim_long_run --nocapture`.
#[test]
#[ignore]
fn sim_long_run() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    sim::reset();
    sim::mic("Mic", 44_100, 1, vec![(200.0, 0.3)]).jitter(4).plug();
    sim::speaker("CABLE Input", 48_000, 2, 480).drift(0.002).jitter(12).plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(cfg(Some("Mic"), "CABLE Input"));
    assert!(wait_until(5.0, || shared.running.load(Ordering::Relaxed)));
    let mut gaps = 0;
    for s in 0..24 {
        let r = report(&settle("CABLE Input", 5.0), 48_000.0);
        gaps += r.gaps;
        eprintln!("{:>3} s: buffer {:.0} ms, underruns {}, drops {}, gaps {}, max step {:.4}", (s + 1) * 5, shared.buffer_ms(), shared.underruns.load(Ordering::Relaxed), shared.drops.load(Ordering::Relaxed), r.gaps, r.max_step);
    }
    assert!(gaps <= 1, "{gaps} dropouts in 2 minutes");
}

/// The latency the window shows ("adds ~N ms") must match what really happens: the time from a
/// sound reaching the mic to it leaving through the cable (data timing; the device's own output
/// buffer, ~10 ms, is part of the readout).
#[test]
fn sim_latency_matches_the_readout() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for kb in [true, false] {
        sim::reset();
        let onset = 96_000u64; // the tone starts 2 s in
        sim::mic("Latency Mic", 48_000, 1, vec![(200.0, 0.3)]).silent_for(onset).plug();
        sim::speaker("Latency CABLE Input", 48_000, 2, 480).plug();
        let shared = Shared::new();
        shared.keyboard_mode.store(kb, Ordering::Relaxed);
        let host = AudioHost::spawn(shared.clone());
        host.run(cfg(Some("Latency Mic"), "Latency CABLE Input"));
        assert!(wait_until(5.0, || shared.running.load(Ordering::Relaxed)));
        std::thread::sleep(Duration::from_millis(3_000));
        let out = sim::take_output("Latency CABLE Input");
        let first = out.iter().position(|v| v.abs() > 0.01).expect("tone never came out");
        // Output sample m is handed to the device one callback (10 ms) after its slot starts.
        let t_out = sim::t0("Latency CABLE Input").unwrap() + Duration::from_secs_f64(first as f64 / 48_000.0 + 0.010);
        let t_in = sim::t0("Latency Mic").unwrap() + Duration::from_secs_f64(onset as f64 / 48_000.0);
        let measured = t_out.duration_since(t_in).as_secs_f32() * 1000.0;
        let shown = crate::engine::latency_ms(kb, shared.buffer_ms());
        eprintln!("keyboard mode {kb}: measured {measured:.0} ms (+10 ms device buffer = {:.0}), window shows {shown:.0} ms", measured + 10.0);
        assert!((measured + 10.0 - shown).abs() < 12.0, "readout {shown:.0} ms vs real {:.0} ms", measured + 10.0);
        host.stop();
        drop(host);
        std::thread::sleep(Duration::from_millis(600)); // let the old streams wind down
    }
}

/// A badly clocked device (1.5 % off — beyond what drift control may correct without an audible
/// pitch change): the audio must still never crackle; occasional crossfaded skips are OK.
#[test]
fn sim_badly_clocked_cable() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for drift in [0.015f64, -0.015, 0.005, -0.005] {
        let (r, u, u0, b) = run_case(
            sim::mic("Mic", 48_000, 1, vec![(200.0, 0.3)]),
            sim::speaker("CABLE Input", 48_000, 2, 480).drift(drift),
            2,
            15.0,
        );
        eprintln!("cable {:+.1} %: gaps {} longest {:.0} ms step {:.4}, underruns {u} (+{u0}), buffer {b:.0} ms", drift * 100.0, r.gaps, r.longest_gap_ms, r.max_step, );
        assert!(r.max_step < 0.05, "crackle: {}", r.max_step);
    }
}

#[test]
#[ignore]
fn sim_drift_trace() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let drift: f64 = std::env::var("DRIFT").ok().and_then(|v| v.parse().ok()).unwrap_or(-0.015);
    sim::reset();
    sim::mic("Mic", 48_000, 1, vec![(200.0, 0.3)]).plug();
    sim::speaker("CABLE Input", 48_000, 2, 480).drift(drift).plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(cfg(Some("Mic"), "CABLE Input"));
    for t in 0..20 {
        std::thread::sleep(Duration::from_secs(1));
        eprintln!("{t:>2} s: underruns {} drops {} buffer {:.0}", shared.underruns.load(Ordering::Relaxed), shared.drops.load(Ordering::Relaxed), shared.buffer_ms());
    }
}

/// Chaos: a random minute of unplugging, re-plugging, default changes, stalls, setting changes
/// and start/stop. Afterwards QuietMic must be running and sound clean. Opt-in (slow):
/// `./run.sh --ignored sim_chaos --nocapture` (SEED=n to vary).
#[test]
#[ignore]
fn sim_chaos() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut seed: u32 = std::env::var("SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(7);
    let mut rnd = move |n: u32| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) % n
    };
    sim::reset();
    let mics = ["Mic A", "Mic B"];
    let mk_mic = |name: &str, r: u32| sim::mic(name, [48_000, 44_100, 16_000][r as usize % 3], 1 + (r % 2) as u16, vec![(200.0, 0.3), (200.0, 0.3)]).frames([480, 441, 960][r as usize % 3]);
    mk_mic("Mic A", 0).plug();
    mk_mic("Mic B", 1).plug();
    let mon = std::env::var("MON").is_ok();
    if mon {
        sim::speaker("Speakers", 44_100, 2, 441).plug();
        sim::set_default("Speakers", false);
    }
    sim::speaker("CABLE Input", 48_000, 2, 480).jitter(5).plug();
    let run_cfg = move || RunConfig { input: None, output: Some("CABLE Input".into()), monitor: if mon { Some(String::new()) } else { None } };
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(run_cfg());
    let t0 = Instant::now();
    let mut n = 0;
    while t0.elapsed() < Duration::from_secs(std::env::var("CHAOS_S").ok().and_then(|v| v.parse().ok()).unwrap_or(60)) {
        let pick = mics[rnd(2) as usize];
        match rnd(10) {
            0 => sim::unplug(pick),
            1 => { let r = rnd(3); mk_mic(pick, r).plug(); }
            2 => if sim::names(true).iter().any(|m| m == pick) { sim::set_default(pick, true) },
            3 => sim::stall(pick, rnd(2) == 0),
            4 => { sim::unplug("CABLE Input"); std::thread::sleep(Duration::from_millis(rnd(1500) as u64)); sim::speaker("CABLE Input", 48_000, 2, 480).jitter(5).plug(); }
            5 => shared.keyboard_mode.store(rnd(2) == 0, Ordering::Relaxed),
            6 => shared.set_volume(0.5 + rnd(3) as f32 * 0.5),
            7 => shared.enabled.store(rnd(4) != 0, Ordering::Relaxed),
            8 => { host.stop(); std::thread::sleep(Duration::from_millis(rnd(300) as u64)); host.run(run_cfg()); }
            9 if mon => { sim::unplug("Speakers"); std::thread::sleep(Duration::from_millis(rnd(2000) as u64)); sim::speaker("Speakers", 44_100, 2, 441).plug(); sim::set_default("Speakers", false); }
            _ => {}
        }
        n += 1;
        std::thread::sleep(Duration::from_millis(200 + rnd(1500) as u64));
    }
    // Calm down: everything plugged, nothing stalled.
    for m in mics {
        if !sim::names(true).iter().any(|x| x == m) { mk_mic(m, 0).plug(); }
        sim::stall(m, false);
    }
    sim::set_default("Mic A", true);
    if mon && !sim::names(false).iter().any(|x| x == "Speakers") {
        sim::speaker("Speakers", 44_100, 2, 441).plug();
        sim::set_default("Speakers", false);
    }
    shared.set_volume(1.0);
    shared.enabled.store(true, Ordering::Relaxed);
    let ok = wait_until(15.0, || shared.running.load(Ordering::Relaxed));
    eprintln!("chaos: {n} events; running again: {ok}; status {}", shared.status());
    assert!(ok, "didn't recover: {}", shared.status());
    std::thread::sleep(Duration::from_secs(3));
    let _ = sim::take_mic_gap("Mic A");
    let r = report(&settle("CABLE Input", 3.0), 48_000.0);
    eprintln!("threads alive: {}", std::fs::read_dir("/proc/self/task").map(|d| d.count()).unwrap_or(0));
    eprintln!("Mic A's longest pause between callbacks while measuring: {:.1} ms", sim::take_mic_gap("Mic A") as f64 / 1000.0);
    eprintln!("after chaos: gaps {} step {:.4} peak {:.3} buffer {:.0} ms", r.gaps, r.max_step, r.peak, shared.buffer_ms());
    assert_eq!(r.gaps, 0, "dropouts after recovering");
    assert!(r.max_step < 0.03);
    assert!((r.peak - 0.3).abs() < 0.03);
}

#[test]
#[ignore]
fn sim_startup_glitch_probe() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let jit: u64 = std::env::var("JIT").ok().and_then(|v| v.parse().ok()).unwrap_or(5);
    let mut total = 0;
    for _ in 0..5 {
        sim::reset();
        sim::mic("Mic", 48_000, 1, vec![(200.0, 0.3)]).plug();
        sim::speaker("CABLE Input", 48_000, 2, 480).jitter(jit).plug();
        let shared = Shared::new();
        if std::env::var("KBOFF").is_ok() { shared.keyboard_mode.store(false, Ordering::Relaxed); }
        if std::env::var("OFF").is_ok() { shared.enabled.store(false, Ordering::Relaxed); }
        if let Some(v) = std::env::var("VOL").ok().and_then(|v| v.parse::<f32>().ok()) { shared.set_volume(v); }
        let host = AudioHost::spawn(shared.clone());
        host.run(cfg(Some("Mic"), "CABLE Input"));
        if std::env::var("CYCLE").is_ok() {
            std::thread::sleep(Duration::from_secs(2));
            sim::stall("Mic", true);
            std::thread::sleep(Duration::from_secs(4));
            sim::stall("Mic", false);
            host.stop();
            std::thread::sleep(Duration::from_millis(300));
            host.run(cfg(Some("Mic"), "CABLE Input"));
        }
        let u_before = shared.underruns.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_secs(std::env::var("DUR").ok().and_then(|v| v.parse().ok()).unwrap_or(8)));
        if std::env::var("CYCLE").is_ok() { eprintln!("underruns after the cycle: {}", shared.underruns.load(Ordering::Relaxed) - u_before); }
        let u = shared.underruns.load(Ordering::Relaxed);
        eprintln!("jitter {jit} ms: underruns in 8 s: {u}, buffer {:.0} ({})", shared.buffer_ms(), shared.buffer_why());
        total += u;
        host.stop();
        drop(host);
        std::thread::sleep(Duration::from_millis(500));
    }
    eprintln!("total {total}");
}

/// Regression: the buffer size from the previous session (105 ms for a Bluetooth mic) leaked
/// into the next one, so after switching to a normal mic the output waited for 79 ms of audio
/// to (re)start while drift control held ~30 ms — found by the chaos test.
#[test]
fn sim_switching_from_bluetooth_to_a_normal_mic_starts_clean() {
    let _s = sim::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    sim::reset();
    sim::mic("Headset", 16_000, 1, vec![(200.0, 0.3)]).frames(960).plug();
    sim::speaker("CABLE Input", 48_000, 2, 480).plug();
    let shared = Shared::new();
    let host = AudioHost::spawn(shared.clone());
    host.run(cfg(None, "CABLE Input"));
    assert!(wait_until(5.0, || shared.running.load(Ordering::Relaxed)));
    std::thread::sleep(Duration::from_secs(2));
    assert!(shared.buffer_ms() > 90.0, "{}", shared.buffer_ms());
    sim::mic("USB Mic", 48_000, 1, vec![(200.0, 0.3)]).plug();
    sim::set_default("USB Mic", true);
    assert!(wait_until(5.0, || shared.buffer_why().is_empty() || shared.buffer_ms() < 40.0), "{}", shared.buffer_ms());
    std::thread::sleep(Duration::from_secs(2));
    let u0 = shared.underruns.load(Ordering::Relaxed);
    let r = report(&settle("CABLE Input", 5.0), 48_000.0);
    let u = shared.underruns.load(Ordering::Relaxed) - u0;
    eprintln!("after switching to the USB mic: buffer {:.0} ms, gaps {}, underruns {u}", shared.buffer_ms(), r.gaps);
    assert!(shared.buffer_ms() < 40.0);
    assert_eq!((r.gaps, u), (0, 0));
}
