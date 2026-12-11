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
fn run(input: &[f32], keyboard: bool, duck_db: f32) -> (Vec<f32>, Vec<f32>, f32) {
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
        if keyboard {
            guard.process(&mut enh, lsnr, -5.0, duck_db, true);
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

    let (ref_df, lsnr_ref, rtf) = run(speech, false, 0.0);
    let (out_df, _, _) = run(&noisy, false, 0.0);
    println!("DeepFilterNet real-time factor: {:.3} ({:.1}% of one core)", rtf, rtf * 100.0);

    // The click's leftover = output with clicks − output without clicks (same pipeline).
    let resid = |a: &[f32], b: &[f32]| -> f64 { a.iter().zip(b).map(|(x, y)| ((x - y) as f64).powi(2)).sum() };
    let click_e = energy(&clicks);
    let df_resid = resid(&out_df, &ref_df);
    println!("{:<34} {:>10}", "configuration", "click level");
    println!("{:<34} {:>9.1} dB", "no processing", 0.0);
    println!("{:<34} {:>9.1} dB", "DeepFilterNet only", db(df_resid / click_e));

    // Split clicks into "during speech" / "in pauses" using the model's SNR on clean speech.
    let speech_frame = |p: usize| lsnr_ref.get(p / hop).map(|&l| l > 0.0).unwrap_or(false);
    let in_speech = pos.iter().filter(|&&p| speech_frame(p)).count();
    println!("clicks during speech: {in_speech}, in pauses: {}", pos.len() - in_speech);

    let ref_energy = energy(&ref_df);
    for duck in [0.0f32, 12.0, 18.0] {
        let (ref_kb, _, _) = run(speech, true, duck);
        let (out_kb, _, _) = run(&noisy, true, duck);
        // Keyboard mode is delayed by LOOKAHEAD hops relative to DF-only.
        let d = crate::dsp::LOOKAHEAD * hop;
        let r = resid(&out_kb[d..], &ref_kb[d..]);
        // Speech kept: keyboard-mode output vs DF-only output on click-free speech.
        let kept = energy(&ref_kb[d..]) / ref_energy;
        // Per-region click leftovers
        let (mut rs, mut cs, mut rp, mut cp) = (0f64, 0f64, 0f64, 0f64);
        for &p in &pos {
            let w = p..(p + 480).min(len);
            let ce = energy(&clicks[w.clone()]);
            let a = &out_kb[(w.start + d).min(len)..(w.end + d).min(len)];
            let b = &ref_kb[(w.start + d).min(len)..(w.end + d).min(len)];
            let re = resid(a, b);
            if speech_frame(p) {
                rs += re;
                cs += ce;
            } else {
                rp += re;
                cp += ce;
            }
        }
        println!(
            "{:<34} {:>9.1} dB   (during speech {:.1} dB, pauses {:.1} dB, speech kept {:.1}%)",
            format!("DF + keyboard mode, duck {duck} dB"),
            db(r / click_e),
            db(rs / cs.max(1e-20)),
            db(rp / cp.max(1e-20)),
            kept * 100.0
        );
        assert!(kept > 0.85, "keyboard mode removed too much speech: {kept}");
    }
    assert!(rtf < 1.0, "not real-time on this machine");
}


fn frame_hf(x: &[f32], hop: usize, fc: f32) -> Vec<f32> {
    let mut hp = crate::dsp::HighPass::new(fc, SR as f32);
    x.chunks_exact(hop).map(|f| hp.energy(f)).collect()
}

fn percentile(v: &mut Vec<f32>, q: f32) -> f32 {
    if v.is_empty() {
        return f32::NAN;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() - 1) as f32 * q) as usize]
}

/// Diagnostics for tuning the click detector: how well does "high-band energy jump over its
/// recent median" separate click frames from speech frames, on the raw input vs after the model?
#[test]
#[ignore]
fn eval_click_detector_features() {
    let path = std::env::var("QUIETMIC_EVAL_WAV").expect("set QUIETMIC_EVAL_WAV");
    let speech = load_wav(&path);
    let hop = 480;
    let len = speech.len() / hop * hop;
    let speech = &speech[..len];
    let peak = speech.iter().fold(0f32, |m, s| m.max(s.abs()));
    let (clicks, pos) = make_clicks(len, peak * 0.8);
    let noisy: Vec<f32> = speech.iter().zip(&clicks).map(|(a, b)| a + b).collect();
    let (ref_df, lsnr_ref, _) = run(speech, false, 0.0);
    let (out_df, _, _) = run(&noisy, false, 0.0);

    // Model delay via cross-correlation of output with input speech.
    let n = (SR * 4).min(len - 4000);
    let mut best = (0usize, f64::MIN);
    for lag in 0..3000 {
        let c: f64 = (0..n).step_by(2).map(|i| ref_df[i + lag] as f64 * speech[i] as f64).sum();
        if c > best.1 {
            best = (lag, c);
        }
    }
    let delay = best.0;
    println!("\n=== click detector diagnostics ===\nmodel delay: {delay} samples ({:.1} ms)", delay as f32 / 48.0);

    let click_frames: std::collections::HashSet<usize> = pos.iter().map(|p| p / hop).collect();
    for fc in [2000.0f32, 4000.0, 6000.0] {
        for (name, sig, d) in [("input ", &noisy, 0usize), ("output", &out_df, delay)] {
            let hf = frame_hf(sig, hop, fc);
            let mut click_r = Vec::new();
            let mut click_r_sp = Vec::new();
            let mut other_r = Vec::new();
            for k in 12..hf.len() - 3 {
                let mut prev: Vec<f32> = hf[k - 10..k].to_vec();
                let med = percentile(&mut prev, 0.5).max(1e-9);
                let r = hf[k].max(hf[k + 1]) / med; // allow for smear into next frame
                let src = (k * hop).saturating_sub(d) / hop; // input frame this corresponds to
                let is_click = click_frames.contains(&src) || click_frames.contains(&(src.saturating_sub(1)));
                let sp = lsnr_ref.get(src).map(|&l| l > 0.0).unwrap_or(false);
                if is_click {
                    click_r.push(r);
                    if sp {
                        click_r_sp.push(r);
                    }
                } else if !click_frames.contains(&(src + 1)) {
                    other_r.push(r);
                }
            }
            let fp = |t: f32| other_r.iter().filter(|&&r| r > t).count() as f32 / other_r.len() as f32 * 100.0;
            let tp = |v: &Vec<f32>, t: f32| v.iter().filter(|&&r| r > t).count() as f32 / v.len().max(1) as f32 * 100.0;
            println!(
                "{name} hp {fc:>4} Hz | click ratio p10 {:>6.1} p50 {:>6.1} | in-speech p10 {:>6.1} p50 {:>6.1} | detect@4x {:>3.0}%/{:>3.0}% fp {:>4.1}% | @8x {:>3.0}%/{:>3.0}% fp {:>4.1}% | @16x {:>3.0}%/{:>3.0}% fp {:>4.1}%",
                percentile(&mut click_r.clone(), 0.1),
                percentile(&mut click_r.clone(), 0.5),
                percentile(&mut click_r_sp.clone(), 0.1),
                percentile(&mut click_r_sp.clone(), 0.5),
                tp(&click_r, 4.0), tp(&click_r_sp, 4.0), fp(4.0),
                tp(&click_r, 8.0), tp(&click_r_sp, 8.0), fp(8.0),
                tp(&click_r, 16.0), tp(&click_r_sp, 16.0), fp(16.0),
            );
        }
    }
    let _ = (&out_df, &ref_df);
}
