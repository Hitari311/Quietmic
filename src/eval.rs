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
fn run(input: &[f32], keyboard: Option<(f32, f32)>) -> (Vec<f32>, Vec<f32>, f32, u64) {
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
        if let Some((duck, onset)) = keyboard {
            guard.process(&mut enh, frame, lsnr, -5.0, duck, onset);
        }
        lsnrs.push(lsnr);
        out.extend_from_slice(&enh);
    }
    let rtf = t0.elapsed().as_secs_f32() / (input.len() as f32 / SR as f32);
    (out, lsnrs, rtf, guard.clicks_detected)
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

fn highpass2(x: &[f32]) -> Vec<f32> {
    let mut a = crate::dsp::HighPass::new(2000.0, SR as f32);
    let mut b = crate::dsp::HighPass::new(2000.0, SR as f32);
    x.iter().map(|&v| b.tick(a.tick(v))).collect()
}

/// Click leftovers (dB re. the clicks themselves) during speech / in pauses, full-band and
/// high band only (> 2 kHz, where the click itself lives).
fn click_levels(
    out: &[f32],
    reference: &[f32],
    clicks: &[f32],
    pos: &[usize],
    delay: usize,
    is_speech: &dyn Fn(usize) -> bool,
) -> [f64; 4] {
    let len = out.len().min(reference.len());
    let diff: Vec<f32> = out[..len].iter().zip(&reference[..len]).map(|(a, b)| a - b).collect();
    let diff_hf = highpass2(&diff);
    let clicks_hf = highpass2(clicks);
    let mut acc = [0f64; 8]; // full-sp, ce-sp, full-pa, ce-pa, hf-sp, hce-sp, hf-pa, hce-pa
    for &p in pos {
        let a = (p + delay).saturating_sub(240).min(len);
        let b = (p + delay + 960).min(len);
        let ce = energy(&clicks[p..(p + 480).min(clicks.len())]);
        let hce = energy(&clicks_hf[p..(p + 480).min(clicks.len())]);
        let (re, hre) = (energy(&diff[a..b]), energy(&diff_hf[a..b]));
        let o = if is_speech(p) { 0 } else { 2 };
        acc[o] += re;
        acc[o + 1] += ce;
        acc[4 + o] += hre;
        acc[4 + o + 1] += hce;
    }
    [
        db(acc[0] / acc[1].max(1e-20)),
        db(acc[2] / acc[3].max(1e-20)),
        db(acc[4] / acc[5].max(1e-20)),
        db(acc[6] / acc[7].max(1e-20)),
    ]
}

fn write_wav(path: &str, x: &[f32]) {
    let spec = hound::WavSpec { channels: 1, sample_rate: SR as u32, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    if let Ok(mut w) = hound::WavWriter::create(path, spec) {
        for &v in x {
            let _ = w.write_sample((v.clamp(-1.0, 1.0) * 32767.0) as i16);
        }
        let _ = w.finalize();
    }
}

#[test]
#[ignore]
fn eval_keyboard_clicks_on_real_speech() {
    let path = std::env::var("QUIETMIC_EVAL_WAV").expect("set QUIETMIC_EVAL_WAV");
    let speech = load_wav(&path);
    let len = speech.len() / 480 * 480;
    let noisy_room = &speech[..len];
    let (clean, _, _, _) = run(noisy_room, None);
    let mut rng = Lcg(42);
    let quiet_room: Vec<f32> = clean.iter().map(|&v| v + 0.002 * rng.next()).collect();
    scenario("quiet room (clean voice + light hiss)", &quiet_room, "quiet");
    scenario("noisy room (0 dB SNR)", noisy_room, "noisy");
}

fn scenario(label: &str, speech: &[f32], tag: &str) {
    let hop = 480;
    let len = speech.len() / hop * hop;
    let speech = &speech[..len];
    let peak = speech.iter().fold(0f32, |m, s| m.max(s.abs()));
    let (clicks, pos) = make_clicks(len, peak * 0.8);
    let noisy: Vec<f32> = speech.iter().zip(&clicks).map(|(a, b)| a + b).collect();
    println!("\n--- scenario: {label} ---");
    println!("\n=== QuietMic evaluation: {} s of real speech, {} clicks ===", len / SR, pos.len());
    let (ref_df, lsnr_ref, rtf, _) = run(speech, None);
    let (out_df, _, _, _) = run(&noisy, None);
    println!("DeepFilterNet real-time factor: {:.3} ({:.1}% of one core)", rtf, rtf * 100.0);
    let is_speech = |p: usize| lsnr_ref.get(p / hop).map(|&l| l > 0.0).unwrap_or(false);
    let in_speech = pos.iter().filter(|&&p| is_speech(p)).count();
    println!("clicks during speech: {in_speech}, in pauses: {}", pos.len() - in_speech);
    println!("leftover click energy vs. original click (lower is better):");
    println!("{:<38} {:>9} {:>9} {:>9} {:>9} {:>7} {:>7} {:>8}", "configuration", "sp full", "pa full", "sp >2k", "pa >2k", "found", "false", "kept");
    let l = click_levels(&out_df, &ref_df, &clicks, &pos, crate::dsp::DF_DELAY, &is_speech);
    println!("{:<38} {:>6.1} dB {:>6.1} dB {:>6.1} dB {:>6.1} dB {:>7} {:>7} {:>8}", "DeepFilterNet only", l[0], l[1], l[2], l[3], "-", "-", "100%");

    let _ = std::fs::create_dir_all("eval-audio");
    write_wav(&format!("eval-audio/{tag}_1_input_with_clicks.wav"), &noisy);
    write_wav(&format!("eval-audio/{tag}_2_deepfilternet_only.wav"), &out_df);

    let ref_energy = energy(&ref_df);
    let d = crate::dsp::DF_DELAY + crate::dsp::keyboard_delay(hop);
    for (duck, sens) in [(18.0f32, 0.0f32), (18.0, 0.5), (24.0, 0.5), (18.0, 0.8)] {
        let onset = crate::dsp::onset_from_sensitivity(sens);
        let (ref_kb, _, _, false_det) = run(speech, Some((duck, onset)));
        let (out_kb, _, _, found) = run(&noisy, Some((duck, onset)));
        let l = click_levels(&out_kb, &ref_kb, &clicks, &pos, d, &is_speech);
        let kd = crate::dsp::keyboard_delay(hop);
        let kept = energy(&ref_kb[kd..]) / ref_energy;
        println!(
            "{:<38} {:>6.1} dB {:>6.1} dB {:>6.1} dB {:>6.1} dB {:>7} {:>7} {:>7.1}%",
            format!("keyboard mode, -{duck} dB, sens {sens}"),
            l[0], l[1], l[2], l[3], found, false_det, kept * 100.0
        );
        if (sens - 0.5).abs() < 1e-3 {
            write_wav(&format!("eval-audio/{tag}_3_keyboard_mode.wav"), &out_kb);
        }
        assert!(kept > 0.85, "keyboard mode removed too much speech: {kept}");
    }
    assert!(rtf < 1.0, "not real-time on this machine");
}


fn score(dets: &[i64], truth: &[usize]) -> (usize, usize) {
    // matched = detections within [p − 2 ms, p + 6 ms] of a true click
    let mut hit = vec![false; truth.len()];
    let mut false_pos = 0;
    for &d in dets {
        let mut ok = false;
        for (i, &p) in truth.iter().enumerate() {
            let dp = d - p as i64;
            if (-96..=288).contains(&dp) {
                hit[i] = true;
                ok = true;
                break;
            }
        }
        if !ok {
            false_pos += 1;
        }
    }
    (hit.iter().filter(|&&h| h).count(), false_pos)
}

/// Grid search for the click detector on two scenarios:
///  A) very noisy speech (0 dB SNR) + clicks,  B) clean-ish speech (model output) + light hiss + clicks.
#[test]
#[ignore]
fn eval_detector_grid() {
    use crate::dsp::{detect_clicks, DetParams};
    let path = std::env::var("QUIETMIC_EVAL_WAV").expect("set QUIETMIC_EVAL_WAV");
    let speech = load_wav(&path);
    let hop = 480;
    let len = speech.len() / hop * hop;
    let noisy_speech = &speech[..len];
    let (clean, lsnr, _, _) = run(noisy_speech, None);
    let mut rng = Lcg(42);
    let quiet_room: Vec<f32> = clean.iter().map(|&v| v + 0.002 * rng.next()).collect();
    let secs = len as f32 / SR as f32;

    println!("\n=== click detector grid search ({secs:.0} s) ===");
    println!("{:<44} {:>18} {:>18}  {:>6}", "params", "A noisy: hit/fp/s", "B quiet: hit/fp/s", "score");
    let mut rows = Vec::new();
    for &(name, base) in &[("A", noisy_speech), ("B", &quiet_room[..])] {
        let _ = name;
        let _ = base;
    }
    for &fc in &[5000.0f32, 6000.0, 8000.0] {
        for &ratio in &[3.0f32, 6.0, 12.0] {
            for &onset in &[6.0f32, 10.0, 16.0, 25.0] {
                for &decay in &[0.3f32, 0.5] {
                    let p = DetParams { ratio, onset, fc, decay };
                    let mut res = Vec::new();
                    for base in [noisy_speech, &quiet_room[..]] {
                        let peak = base.iter().fold(0f32, |m, s| m.max(s.abs()));
                        let (clicks, pos) = make_clicks(len, peak * 0.5);
                        let with: Vec<f32> = base.iter().zip(&clicks).map(|(a, b)| a + b).collect();
                        let (hit, fp_with) = score(&detect_clicks(&with, SR as f32, p), &pos);
                        let fp_clean = detect_clicks(base, SR as f32, p).len();
                        let _ = fp_with;
                        res.push((hit as f32 / pos.len() as f32, fp_clean as f32 / secs));
                    }
                    // Score: favour recall in the quiet room, punish false hits (≈ muffled consonants).
                    let sc = res[1].0 * 2.0 + res[0].0 - 0.15 * (res[0].1 + 2.0 * res[1].1);
                    rows.push((sc, p, res));
                }
            }
        }
    }
    rows.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
    for (sc, p, r) in rows.iter().take(15) {
        println!(
            "fc {:>5} ratio {:>4} onset {:>4} decay {:>4} {:>9.0}% {:>5.1}/s {:>11.0}% {:>5.1}/s  {:>6.2}",
            p.fc, p.ratio, p.onset, p.decay, r[0].0 * 100.0, r[0].1, r[1].0 * 100.0, r[1].1, sc
        );
    }
    let d = DetParams::default();
    if let Some((sc, _, r)) = rows.iter().find(|(_, p, _)| p.fc == d.fc && p.ratio == d.ratio && p.onset == d.onset && p.decay == d.decay) {
        println!("current default: A {:.0}% {:.1}/s  B {:.0}% {:.1}/s  score {:.2}", r[0].0 * 100.0, r[0].1, r[1].0 * 100.0, r[1].1, sc);
    }
    let speech_frames = lsnr.iter().filter(|&&l| l > 0.0).count();
    println!("(speech frames: {speech_frames} of {})", lsnr.len());
}
