//! End-to-end evaluation on real speech, run in CI:
//!   QUIETMIC_EVAL_WAV=noisy.wav cargo test --release eval -- --ignored --nocapture
//! Adds synthetic keyboard/mouse clicks to a real noisy speech recording and measures how much
//! of the clicks survive (a) DeepFilterNet alone and (b) DeepFilterNet + keyboard mode, and how
//! much speech keyboard mode costs. Prints a table; asserts only loose sanity bounds.

use std::time::Instant;

use df::tract::{DfParams, DfTract, RuntimeParams};
use ndarray::{ArrayView2, ArrayViewMut2};

use crate::dsp::ClickGuard;
use crate::resample::Resampler;

const SR: usize = 48_000;

fn load_wav(path: &str) -> Vec<f32> {
    let mut r = hound::WavReader::open(path).expect("open wav");
    let spec = r.spec();
    let ch = spec.channels as usize;
    let all: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => r.samples::<f32>().map(|s| s.unwrap()).collect(),
        hound::SampleFormat::Int => {
            let scale = (1i64 << (spec.bits_per_sample - 1)) as f32;
            r.samples::<i32>().map(|s| s.unwrap() as f32 / scale).collect()
        }
    };
    let mono: Vec<f32> = all.chunks(ch).map(|c| c[0]).collect();
    let mut out = Vec::new();
    Resampler::new(spec.sample_rate, SR as u32).process(&mono, &mut out);
    out
}

struct Lcg(u32);
impl Lcg {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (self.0 >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0
    }
    fn below(&mut self, n: usize) -> usize {
        ((self.next() * 0.5 + 0.5) * n as f32) as usize % n.max(1)
    }
}

/// Keyboard-like clicks: a 1–4 ms broadband burst with a resonant "body", ~7 keys/s,
/// plus some quieter mouse clicks.
fn make_clicks(len: usize, amp: f32) -> (Vec<f32>, Vec<usize>) {
    let mut rng = Lcg(12345);
    let mut c = vec![0f32; len];
    let mut pos = Vec::new();
    let mut t = SR / 5;
    while t + 400 < len {
        let a = amp * (0.5 + 0.5 * (rng.next() * 0.5 + 0.5));
        let decay = 8.0 + 30.0 * (rng.next() * 0.5 + 0.5);
        let f0 = 1500.0 + 3000.0 * (rng.next() * 0.5 + 0.5);
        for i in 0..300 {
            let env = (-(i as f32) / decay).exp();
            let body = (2.0 * std::f32::consts::PI * f0 * i as f32 / SR as f32).sin();
            c[t + i] += a * env * (0.6 * rng.next() + 0.4 * body);
        }
        pos.push(t);
        t += SR / 14 + rng.below(SR / 6);
    }
    (c, pos)
}

/// Runs the real-time pipeline exactly like the app does (10 ms hops).
/// Returns output, per-frame lsnr, real-time factor.
fn run(input: &[f32], keyboard: Option<(f32, f32)>) -> (Vec<f32>, Vec<f32>, f32) {
    let rp = RuntimeParams::default_with_ch(1).with_atten_lim(100.0);
    let mut df = DfTract::new(DfParams::default(), &rp).unwrap();
    let hop = df.hop_size;
    let mut guard = ClickGuard::new(hop, SR as f32);
    let mut out = Vec::with_capacity(input.len());
    let mut lsnrs = Vec::new();
    let mut enh = vec![0f32; hop];
    let t0 = Instant::now();
    for frame in input.chunks_exact(hop) {
        let lsnr = df
            .process(
                ArrayView2::from_shape((1, hop), frame).unwrap(),
                ArrayViewMut2::from_shape((1, hop), &mut enh[..]).unwrap(),
            )
            .unwrap();
        if let Some((duck, ratio)) = keyboard {
            guard.process(&mut enh, frame, lsnr, -5.0, duck, ratio);
        }
        lsnrs.push(lsnr);
        out.extend_from_slice(&enh);
    }
    let rtf = t0.elapsed().as_secs_f32() / (input.len() as f32 / SR as f32);
    (out, lsnrs, rtf)
}

fn energy(x: &[f32]) -> f64 {
    x.iter().map(|&v| (v as f64) * (v as f64)).sum()
}

fn db(x: f64) -> f64 {
    10.0 * x.max(1e-20).log10()
}

fn resid(a: &[f32], b: &[f32]) -> f64 {
    a.iter().zip(b).map(|(x, y)| ((x - y) as f64).powi(2)).sum()
}

/// Click leftovers (dB re. the clicks themselves), split into during-speech / in-pauses.
fn click_levels(out: &[f32], reference: &[f32], clicks: &[f32], pos: &[usize], delay: usize, is_speech: &dyn Fn(usize) -> bool) -> (f64, f64) {
    let len = out.len();
    let (mut rs, mut cs, mut rp, mut cp) = (0f64, 0f64, 0f64, 0f64);
    for &p in pos {
        let a = (p + delay).saturating_sub(240).min(len);
        let b = (p + delay + 960).min(len);
        let re = resid(&out[a..b], &reference[a..b]);
        let ce = energy(&clicks[p..(p + 480).min(clicks.len())]);
        if is_speech(p) {
            rs += re;
            cs += ce;
        } else {
            rp += re;
            cp += ce;
        }
    }
    (db(rs / cs.max(1e-20)), db(rp / cp.max(1e-20)))
}

#[test]
#[ignore]
fn eval_keyboard_clicks_on_real_speech() {
    let path = std::env::var("QUIETMIC_EVAL_WAV").expect("set QUIETMIC_EVAL_WAV");
    let speech = load_wav(&path);
    let hop = 480;
    let len = speech.len() / hop * hop;
    let speech = &speech[..len];
    let peak = speech.iter().fold(0f32, |m, s| m.max(s.abs()));
    let (clicks, pos) = make_clicks(len, peak * 0.8);
    let noisy: Vec<f32> = speech.iter().zip(&clicks).map(|(a, b)| a + b).collect();

    println!("\n=== QuietMic evaluation: {} s of real speech, {} clicks ===", len / SR, pos.len());
    let (ref_df, lsnr_ref, rtf) = run(speech, None);
    let (out_df, _, _) = run(&noisy, None);
    println!("DeepFilterNet real-time factor: {:.3} ({:.1}% of one core)", rtf, rtf * 100.0);
    let is_speech = |p: usize| lsnr_ref.get(p / hop).map(|&l| l > 0.0).unwrap_or(false);
    let in_speech = pos.iter().filter(|&&p| is_speech(p)).count();
    println!("clicks during speech: {in_speech}, in pauses: {}", pos.len() - in_speech);
    println!("{:<40} {:>14} {:>12} {:>12}", "configuration", "during speech", "in pauses", "speech kept");
    let (s, p) = click_levels(&out_df, &ref_df, &clicks, &pos, crate::dsp::DF_DELAY, &is_speech);
    println!("{:<40} {:>11.1} dB {:>9.1} dB {:>11}", "DeepFilterNet only", s, p, "100%");

    let ref_energy = energy(&ref_df);
    let d = crate::dsp::DF_DELAY + crate::dsp::keyboard_delay(hop);
    for (duck, sens) in [(12.0f32, 0.5f32), (18.0, 0.5), (18.0, 0.3), (18.0, 0.7), (24.0, 0.5)] {
        let ratio = crate::dsp::ratio_from_sensitivity(sens);
        let (ref_kb, _, _) = run(speech, Some((duck, ratio)));
        let (out_kb, _, _) = run(&noisy, Some((duck, ratio)));
        let (s, p) = click_levels(&out_kb, &ref_kb, &clicks, &pos, d, &is_speech);
        // How much the guard alters click-free speech (false detections + gate).
        let kd = crate::dsp::keyboard_delay(hop);
        let kept = energy(&ref_kb[kd..]) / ref_energy;
        let distortion = db(resid(&ref_kb[kd..], &ref_df[..len - kd]) / ref_energy);
        println!(
            "{:<40} {:>11.1} dB {:>9.1} dB {:>10.1}%   (change to clean speech {:.1} dB)",
            format!("keyboard mode, remove {duck} dB, sens {sens}"),
            s,
            p,
            kept * 100.0,
            distortion
        );
        assert!(kept > 0.85, "keyboard mode removed too much speech: {kept}");
    }
    assert!(rtf < 1.0, "not real-time on this machine");
}
