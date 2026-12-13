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

/// Keyboard-mode options for an evaluation run.
#[derive(Clone, Copy)]
struct Kb {
    post_duck: f32,
    onset: f32,
    pre_floor: f32,
    cutoff: f32,
    only_speech: bool,
    lf_floor: f32,
    ratio: f32,
    gate_thr: f32,
    /// keyboard-mode look-ahead / min speech run in frames (0 = defaults)
    la: usize,
}

/// Runs the real-time pipeline exactly like the app does (10 ms hops).
/// Returns output, per-frame lsnr, real-time factor, clicks found (pre + post).
fn run(input: &[f32], kb: Option<Kb>) -> (Vec<f32>, Vec<f32>, f32, u64) {
    let rp = crate::engine::model_params(100.0);
    let mut df = DfTract::new(DfParams::default(), &rp).unwrap();
    let hop = df.hop_size;
    let mut guard = ClickGuard::new(hop, SR as f32);
    let mut pre = crate::dsp::PreDeclick::with_cutoff(SR as f32, kb.map(|k| k.cutoff).unwrap_or(2000.0));
    let mut recent = [-15f32; 5];
    if let Some(k) = kb {
        if k.la > 0 {
            guard.set_timing(k.la, k.la);
        }
        pre.lf_floor_db = k.lf_floor;
        pre.set_detector(crate::dsp::DetParams { ratio: k.ratio, ..Default::default() }, SR as f32);
    }
    let mut declicked = vec![0f32; hop];
    let mut out = Vec::with_capacity(input.len());
    let mut lsnrs = Vec::new();
    let mut enh = vec![0f32; hop];
    let t0 = Instant::now();
    for frame in input.chunks_exact(hop) {
        let model_in: &[f32] = match kb {
            Some(k) if k.pre_floor > 0.0 => {
                let active = !k.only_speech || recent.iter().any(|&l| l > 0.0);
                pre.process(frame, &mut declicked, k.onset, k.pre_floor, active);
                &declicked
            }
            _ => frame,
        };
        let lsnr = df
            .process(
                ArrayView2::from_shape((1, hop), model_in).unwrap(),
                ArrayViewMut2::from_shape((1, hop), &mut enh[..]).unwrap(),
            )
            .unwrap();
        if let Some(k) = kb {
            guard.process(&mut enh, frame, lsnr, k.gate_thr, k.post_duck, k.onset);
        }
        recent.rotate_left(1);
        recent[4] = lsnr;
        lsnrs.push(lsnr);
        out.extend_from_slice(&enh);
    }
    let rtf = t0.elapsed().as_secs_f32() / (input.len() as f32 / SR as f32);
    (out, lsnrs, rtf, guard.clicks_detected + pre.detected)
}

fn kb_delay(k: &Kb) -> usize {
    let la = if k.la > 0 { k.la } else { crate::dsp::LOOKAHEAD };
    la * 480 + crate::dsp::FIR_DELAY + if k.pre_floor > 0.0 { crate::dsp::PRE_DELAY } else { 0 }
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
    for (var, label, tag) in [
        ("QUIETMIC_EVAL_TYPING_HUMAN", "HUMAN TYPING (10 recordings) + quiet room", "human"),
        ("QUIETMIC_EVAL_TYPING", "GENERATED TYPING (real key samples) + quiet room", "real"),
    ] {
        if let Ok(list) = std::env::var(var) {
            let mut t = Vec::new();
            for f in list.split(';').filter(|f| !f.is_empty()) {
                match std::panic::catch_unwind(|| load_wav(f)) {
                    Ok(x) => {
                        // normalise each file so quiet recordings still count
                        let pk = x.iter().fold(0f32, |m, s| m.max(s.abs())).max(1e-6);
                        t.extend(x.iter().map(|v| v / pk));
                    }
                    Err(_) => println!("(could not load {f})"),
                }
            }
            if t.len() > SR {
                scenario(label, &quiet_room, tag, Some(&t));
                if tag == "human" {
                    typing_while_silent(&t, quiet_room.len());
                }
            }
        }
    }
    scenario("quiet room (clean voice + light hiss)", &quiet_room, "quiet", None);
    scenario("noisy room (0 dB SNR)", noisy_room, "noisy", None);
}

/// Loops/trims a real typing recording to `len`, scales its peaks to `peak`, and finds keystroke
/// onsets (ground truth) from the isolated typing track itself.
fn real_typing(t: &[f32], len: usize, peak: f32) -> (Vec<f32>, Vec<usize>) {
    let mut x: Vec<f32> = (0..len).map(|i| t[i % t.len()]).collect();
    let pk = x.iter().fold(0f32, |m, s| m.max(s.abs())).max(1e-6);
    for v in x.iter_mut() {
        *v *= peak / pk;
    }
    // 1 ms energy envelope; onsets where energy jumps over the 100 ms median, 60 ms refractory
    let env: Vec<f32> = x.chunks(48).map(|c| c.iter().map(|v| v * v).sum::<f32>() / 48.0).collect();
    let mut pos = Vec::new();
    let mut last = 0usize;
    let maxe = env.iter().fold(0f32, |m, &e| m.max(e));
    for i in 100..env.len() {
        let mut w: Vec<f32> = env[i - 100..i].to_vec();
        w.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let med = w[50].max(1e-9);
        if env[i] > med * 30.0 && env[i] > maxe * 0.002 && (pos.is_empty() || i - last > 60) {
            pos.push(i * 48);
            last = i;
        }
    }
    (x, pos)
}

fn scenario(label: &str, speech: &[f32], tag: &str, typing: Option<&[f32]>) {
    let hop = 480;
    let len = speech.len() / hop * hop;
    let speech = &speech[..len];
    let peak = speech.iter().fold(0f32, |m, s| m.max(s.abs()));
    let (clicks, pos) = match typing {
        Some(t) => real_typing(t, len, peak * 0.8),
        None => make_clicks(len, peak * 0.8),
    };
    let noisy: Vec<f32> = speech.iter().zip(&clicks).map(|(a, b)| a + b).collect();
    println!("\n--- scenario: {label} ---");
    println!("\n=== QuietMic evaluation: {} s of real speech, {} clicks ===", len / SR, pos.len());
    let (ideal, lsnr_ref, rtf, _) = run(speech, None);
    let (out_df, _, _, _) = run(&noisy, None);
    println!("DeepFilterNet real-time factor: {:.3} ({:.1}% of one core)", rtf, rtf * 100.0);
    let is_speech = |p: usize| lsnr_ref.get(p / hop).map(|&l| l > 0.0).unwrap_or(false);
    let in_speech = pos.iter().filter(|&&p| is_speech(p)).count();
    println!("clicks during speech: {in_speech}, in pauses: {}", pos.len() - in_speech);
    println!("error vs. ideal output (click-free speech through the model), relative to the click energy; lower is better:");
    println!("{:<44} {:>9} {:>9} {:>9} {:>9} {:>6} {:>6} {:>9}", "configuration", "sp full", "pa full", "sp >2k", "pa >2k", "found", "false", "speech Δ");
    let l = click_levels(&out_df, &ideal, &clicks, &pos, crate::dsp::DF_DELAY, &is_speech);
    println!("{:<44} {:>6.1} dB {:>6.1} dB {:>6.1} dB {:>6.1} dB {:>6} {:>6} {:>9}", "DeepFilterNet only", l[0], l[1], l[2], l[3], "-", "-", "-");
    println!("{:<44} overall error vs typing energy: {:.1} dB", "", db(resid(&out_df, &ideal) / energy(&clicks)));

    let _ = std::fs::create_dir_all("eval-audio");
    write_wav(&format!("eval-audio/{tag}_1_input_with_clicks.wav"), &noisy);
    write_wav(&format!("eval-audio/{tag}_2_deepfilternet_only.wav"), &out_df);

    let ideal_e = energy(&ideal);
    let k = |pre_floor: f32, cutoff: f32, ratio: f32, onset: f32| Kb {
        post_duck: 0.0,
        onset,
        pre_floor,
        cutoff,
        only_speech: false,
        lf_floor: 0.0,
        ratio,
        gate_thr: 0.0,
        la: 0,
    };
    let dflt = k(30.0, crate::dsp::PRE_CUTOFF, 6.0, 10.0);
    let configs = [
        ("gate only", k(0.0, 1000.0, 6.0, 10.0)),
        ("keyboard mode, sensitivity 0.5 (old default)", dflt),
        ("keyboard mode (default, sensitivity 0)", Kb { onset: 25.0, ..dflt }),
    ];
    for (name, k) in configs {
        let (ref_kb, _, _, false_det) = run(speech, Some(k));
        let (out_kb, _, _, found) = run(&noisy, Some(k));
        let sh = kb_delay(&k);
        // align keyboard-mode output with the ideal timeline
        let o = &out_kb[sh..];
        let l = click_levels(o, &ideal[..len - sh], &clicks, &pos, crate::dsp::DF_DELAY, &is_speech);
        // damage to click-free speech (false detections, gate), in dB re. the speech itself
        let dmg = db(resid(&ref_kb[sh..], &ideal[..len - sh]) / ideal_e);
        println!(
            "{:<44} {:>6.1} dB {:>6.1} dB {:>6.1} dB {:>6.1} dB {:>6} {:>6} {:>6.1} dB",
            name, l[0], l[1], l[2], l[3], found, false_det, dmg
        );
        let total = db(resid(o, &ideal[..len - sh]) / energy(&clicks));
        println!("{:<44} overall error vs typing energy: {:.1} dB", "", total);
        if name.starts_with("keyboard mode (default") {
            write_wav(&format!("eval-audio/{tag}_3_keyboard_mode.wav"), &out_kb);
        }
    }
    assert!(rtf < 1.0, "not real-time on this machine");
}


/// The most common Discord case: typing while NOT talking. Ideal output is silence.
fn typing_while_silent(t: &[f32], len: usize) {
    let len = len / 480 * 480;
    let mut rng = Lcg(9);
    let (typing, pos) = real_typing(t, len, 0.3);
    let input: Vec<f32> = typing.iter().map(|&v| v + 0.002 * rng.next()).collect();
    let te = energy(&typing);
    println!("\n--- scenario: typing while silent ({} keystrokes, ideal = silence) ---", pos.len());
    println!("{:<44} {:>12} {:>16} {:>16}", "configuration", "leak energy", "audible frames", "loudest frame");
    let report = |name: &str, out: &[f32]| {
        let e = energy(out);
        let frames: Vec<f32> = out.chunks(480).map(|f| f.iter().fold(0f32, |m, v| m.max(v.abs()))).collect();
        let audible = frames.iter().filter(|&&p| p > 0.003).count(); // > -50 dBFS
        let loudest = frames.iter().fold(0f32, |m, &p| m.max(p));
        println!(
            "{:<44} {:>9.1} dB {:>9} of {:<4} {:>11.1} dBFS",
            name,
            db(e / te),
            audible,
            frames.len(),
            20.0 * (loudest.max(1e-9) as f64).log10()
        );
    };
    let (out_df, _, _, _) = run(&input, None);
    report("DeepFilterNet only", &out_df);
    let k = |pre_floor: f32, onset: f32| Kb { post_duck: 0.0, onset, pre_floor, cutoff: crate::dsp::PRE_CUTOFF, only_speech: false, lf_floor: 0.0, ratio: 6.0, gate_thr: 0.0, la: 0 };
    for (name, kb) in [
        ("keyboard mode: gate only", k(0.0, 10.0)),
        ("old default (gate opened at -5 dB)", Kb { gate_thr: -5.0, ..k(30.0, 10.0) }),
        ("keyboard mode (default)", k(30.0, 10.0)),
        ("keyboard mode: gate + crisp declick", k(30.0, 25.0)),
    ] {
        let (o, _, _, _) = run(&input, Some(kb));
        report(name, &o);
    }
}

/// Plain RBJ biquad for band measurements.
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    z: [f64; 4],
}

impl Biquad {
    fn new(kind: &str, fc: f64) -> Self {
        let w = 2.0 * std::f64::consts::PI * fc / SR as f64;
        let (sn, cs) = w.sin_cos();
        let al = sn / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
        let a0 = 1.0 + al;
        let b = if kind == "lp" {
            [(1.0 - cs) / 2.0, 1.0 - cs, (1.0 - cs) / 2.0]
        } else {
            [(1.0 + cs) / 2.0, -(1.0 + cs), (1.0 + cs) / 2.0]
        };
        Self { b: [b[0] / a0, b[1] / a0, b[2] / a0], a: [-2.0 * cs / a0, (1.0 - al) / a0], z: [0.0; 4] }
    }
    fn tick(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.b[1] * self.z[0] + self.b[2] * self.z[1] - self.a[0] * self.z[2] - self.a[1] * self.z[3];
        self.z = [x, self.z[0], y, self.z[2]];
        y
    }
}

/// Energy of `x` in [lo, hi) Hz over the given 10 ms frames (4th-order band-pass).
fn band_energy(x: &[f32], lo: f64, hi: f64, frames: &[usize]) -> f64 {
    let mut f = [Biquad::new("hp", lo), Biquad::new("hp", lo), Biquad::new("lp", hi), Biquad::new("lp", hi)];
    let y: Vec<f64> = x.iter().map(|&v| f.iter_mut().fold(v as f64, |acc, b| b.tick(acc))).collect();
    frames.iter().map(|&k| y[k * 480..((k + 1) * 480).min(y.len())].iter().map(|v| v * v).sum::<f64>()).sum()
}

fn run_with_atten(input: &[f32], atten: f32, kb: bool) -> Vec<f32> {
    let rp = crate::engine::model_params(atten);
    let mut df = DfTract::new(DfParams::default(), &rp).unwrap();
    let mut guard = ClickGuard::new(480, SR as f32);
    let mut pre = crate::dsp::PreDeclick::new(SR as f32);
    let mut declicked = vec![0f32; 480];
    let mut enh = vec![0f32; 480];
    let mut out = Vec::with_capacity(input.len());
    for frame in input.chunks_exact(480) {
        let model_in: &[f32] = if kb {
            pre.process(frame, &mut declicked, 25.0, 30.0, true);
            &declicked
        } else {
            frame
        };
        let l = df
            .process(
                ArrayView2::from_shape((1, 480), model_in).unwrap(),
                ArrayViewMut2::from_shape((1, 480), &mut enh[..]).unwrap(),
            )
            .unwrap();
        if kb {
            guard.process(&mut enh, frame, l, 0.0, 0.0, 25.0);
        }
        out.extend_from_slice(&enh);
    }
    out
}

/// "My voice sounds far away": how much does the model change the level and tonal balance of
/// an already clean voice (per band), at each strength preset and with keyboard mode?
#[test]
#[ignore]
fn eval_voice_coloration() {
    // Genuinely clean, unprocessed studio/audiobook speech (VoiceBank + LibriSpeech samples).
    // (Feeding the model its own output would show no change at all.)
    let Ok(list) = std::env::var("QUIETMIC_EVAL_CLEAN") else {
        println!("(no clean speech files; skipping coloration)");
        return;
    };
    let mut clean = Vec::new();
    for f in list.split(';').filter(|f| !f.is_empty()) {
        if let Ok(x) = std::panic::catch_unwind(|| load_wav(f)) {
            let pk = x.iter().fold(0f32, |m, v| m.max(v.abs())).max(1e-6);
            clean.extend(x.iter().map(|v| v * 0.5 / pk));
            clean.extend(std::iter::repeat(0.0).take(SR / 4));
        }
    }
    if clean.len() < SR * 2 {
        println!("(clean speech too short; skipping coloration)");
        return;
    }
    let len = clean.len() / 480 * 480;
    println!("\n(coloration test on {:.1} s of clean speech)", len as f32 / SR as f32);
    // the voice in a quiet room (light hiss, like a decent mic)
    let mut rng = Lcg(77);
    let input: Vec<f32> = clean[..len].iter().map(|&v| v + 0.001 * rng.next()).collect();
    // speech frames = the loudest 40 % of 10 ms frames of the input
    let mut lv: Vec<(f32, usize)> = input.chunks(480).enumerate().map(|(k, f)| (f.iter().map(|v| v * v).sum::<f32>(), k)).collect();
    lv.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
    let mut frames: Vec<usize> = lv.iter().take(lv.len() * 2 / 5).map(|x| x.1).filter(|&k| k > 10 && k + 20 < lv.len()).collect();
    frames.sort();
    let bands = [(60.0, 250.0, "bass"), (250.0, 1000.0, "body"), (1000.0, 3000.0, "presence"), (3000.0, 6000.0, "clarity"), (6000.0, 12000.0, "air"), (12000.0, 20000.0, "top")];
    println!("\n=== voice coloration: change on a clean voice (0 dB = untouched) ===");
    print!("{:<34} {:>8}", "configuration", "level");
    for b in &bands {
        print!(" {:>9}", b.2);
    }
    println!();
    // Reference = the clean voice itself (no noise), so the numbers show what happens to the
    // VOICE: negative = that part of the voice got quieter (dull/thin/"far away").
    let clean_only: Vec<f32> = clean[..len].to_vec();
    let ref_bands: Vec<f64> = bands.iter().map(|b| band_energy(&clean_only, b.0, b.1, &frames)).collect();
    let ref_total: f64 = frames.iter().map(|&k| clean_only[k * 480..(k + 1) * 480].iter().map(|&v| (v as f64).powi(2)).sum::<f64>()).sum();
    // Fan / PC-like noise: pink noise (Paul Kellet filter) at a given voice-to-noise ratio.
    let pink = |snr_db: f32| -> Vec<f32> {
        let mut r = Lcg(1234);
        let (mut b0, mut b1, mut b2) = (0f32, 0f32, 0f32);
        let n: Vec<f32> = (0..len)
            .map(|_| {
                let w = r.next();
                b0 = 0.99765 * b0 + w * 0.0990460;
                b1 = 0.96300 * b1 + w * 0.2965164;
                b2 = 0.57000 * b2 + w * 1.0526913;
                b0 + b1 + b2 + w * 0.1848
            })
            .collect();
        let pe: f32 = frames.iter().map(|&k| n[k * 480..(k + 1) * 480].iter().map(|v| v * v).sum::<f32>()).sum();
        let g = ((ref_total as f32 / pe) / 10f32.powf(snr_db / 10.0)).sqrt();
        clean_only.iter().zip(&n).map(|(c, v)| c + v * g).collect()
    };
    let quiet_in = input.clone();
    let fan20 = pink(20.0);
    let fan10 = pink(10.0);
    let fan5 = pink(5.0);
    for (name, atten, kb, inp) in [
        ("quiet room, Max", 100.0f32, false, &quiet_in),
        ("quiet room, Max + keyboard mode", 100.0, true, &quiet_in),
        ("fan noise 20 dB, Max", 100.0, false, &fan20),
        ("fan noise 10 dB, Max", 100.0, false, &fan10),
        ("fan noise 10 dB, Balanced", 60.0, false, &fan10),
        ("fan noise 10 dB, Natural", 30.0, false, &fan10),
        ("fan noise 5 dB, Max", 100.0, false, &fan5),
        ("fan noise 5 dB, Natural", 30.0, false, &fan5),
        ("UNPROCESSED fan 10 dB (for scale)", -1.0, false, &fan10),
    ] {
        let out = if atten < 0.0 { inp.clone() } else { run_with_atten(inp, atten, kb) };
        let kb = kb && atten >= 0.0;
        let atten = atten.max(0.0);
        let _ = atten;
        let d = if name.starts_with("UNPROCESSED") { 0 } else { crate::dsp::DF_DELAY }
            + if kb { crate::dsp::keyboard_delay(480) + crate::dsp::PRE_DELAY } else { 0 };
        let aligned: Vec<f32> = out[d..].to_vec();
        let fr: Vec<usize> = frames.iter().copied().filter(|&k| (k + 1) * 480 <= aligned.len()).collect();
        let total: f64 = fr.iter().map(|&k| aligned[k * 480..(k + 1) * 480].iter().map(|&v| (v as f64).powi(2)).sum::<f64>()).sum();
        print!("{:<34} {:>+6.1} dB", name, 10.0 * (total / ref_total).log10());
        for (i, b) in bands.iter().enumerate() {
            let e = band_energy(&aligned, b.0, b.1, &fr);
            print!(" {:>+6.1} dB", 10.0 * (e / ref_bands[i].max(1e-20)).log10());
        }
        println!();
    }
}


fn fe0(x: &[f32], k: usize) -> f64 {
    x[k * 480..(k + 1) * 480].iter().map(|&v| (v as f64).powi(2)).sum::<f64>()
}

/// Runs the model with explicit stage thresholds (None = library defaults).
fn run_df_cfg(input: &[f32], thr: Option<(f32, f32, f32)>, post_filter: Option<f32>) -> Vec<f32> {
    let mut rp = RuntimeParams::default_with_ch(1).with_atten_lim(100.0);
    if let Some((a, b, c)) = thr {
        rp.min_db_thresh = a;
        rp.max_db_erb_thresh = b;
        rp.max_db_df_thresh = c;
    }
    if let Some(beta) = post_filter {
        rp = rp.with_post_filter(beta);
    }
    let mut df = DfTract::new(DfParams::default(), &rp).unwrap();
    let mut enh = vec![0f32; 480];
    let mut out = Vec::with_capacity(input.len());
    for frame in input.chunks_exact(480) {
        df.process(
            ArrayView2::from_shape((1, 480), frame).unwrap(),
            ArrayViewMut2::from_shape((1, 480), &mut enh[..]).unwrap(),
        )
        .unwrap();
        out.extend_from_slice(&enh);
    }
    out
}

/// SNR sweep: where does the model turn the voice down / make it flutter, for the library's
/// default stage thresholds vs. alternatives — and does noise removal stay as strong?
#[test]
#[ignore]
fn eval_voice_level_sweep() {
    for (var, who) in [("QUIETMIC_EVAL_CLEAN", "male voices"), ("QUIETMIC_EVAL_CLEAN_F", "FEMALE voice")] {
        if let Ok(list) = std::env::var(var) {
            println!("\n##### {who} #####");
            sweep(&list);
        }
    }
}

fn sweep(list: &str) {
    let mut clean = Vec::new();
    for f in list.split(';').filter(|f| !f.is_empty()) {
        if let Ok(x) = std::panic::catch_unwind(|| load_wav(f)) {
            let pk = x.iter().fold(0f32, |m, v| m.max(v.abs())).max(1e-6);
            clean.extend(x.iter().map(|v| v * 0.5 / pk));
            clean.extend(std::iter::repeat(0.0).take(SR / 4));
        }
    }
    let len = clean.len() / 480 * 480;
    let clean = &clean[..len];
    let mut lv: Vec<(f32, usize)> = clean.chunks(480).enumerate().map(|(k, f)| (f.iter().map(|v| v * v).sum::<f32>(), k)).collect();
    lv.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
    let frames: Vec<usize> = lv.iter().take(lv.len() * 2 / 5).map(|x| x.1).filter(|&k| k > 10 && (k + 4) * 480 < len).collect();
    // soft speech = frames ranked 40–70 % by clean energy (quiet syllables, word endings)
    let soft: Vec<usize> = lv[lv.len() * 2 / 5..lv.len() * 7 / 10]
        .iter()
        .map(|x| x.1)
        .filter(|&k| k > 10 && (k + 4) * 480 < len && fe0(clean, k) > 1e-6)
        .collect();
    // pause frames = the quietest 15 % (for measuring leftover noise)
    let pauses: Vec<usize> = lv.iter().rev().take(lv.len() * 15 / 100).map(|x| x.1).filter(|&k| k > 10 && (k + 4) * 480 < len).collect();
    let fe = |x: &[f32], k: usize| x[k * 480..(k + 1) * 480].iter().map(|&v| (v as f64).powi(2)).sum::<f64>();
    let ref_total: f64 = frames.iter().map(|&k| fe(clean, k)).sum();
    let soft_ref: f64 = soft.iter().map(|&k| fe(clean, k)).sum();
    let d = RuntimeParams::default_with_ch(1);
    println!(
        "\n=== voice level vs. background noise ===\nlibrary default thresholds: min {} / erb {} / df {}",
        d.min_db_thresh, d.max_db_erb_thresh, d.max_db_df_thresh
    );
    println!("{:<20} {:<26} {:>10} {:>9} {:>12} {:>12} {:>11}", "noise", "thresholds", "voice", "flutter", "dips>6dB", "noise left", "soft voice");
    let variants: [(&str, Option<(f32, f32, f32)>, Option<f32>); 7] = [
        ("library default", None, None),
        ("df = erb (-10/30/30)", Some((-10.0, 30.0, 30.0)), None),
        ("old APP + post-filter 0.02", Some((-10.0, 30.0, 30.0)), Some(0.02)),
        ("old APP + post-filter 0.05", Some((-10.0, 30.0, 30.0)), Some(0.05)),
        ("APP (-5/30/30)", Some((-5.0, 30.0, 30.0)), None),
        ("try -5/35/35", Some((-5.0, 35.0, 35.0)), None),
        ("try -5/30/40", Some((-5.0, 30.0, 40.0)), None),
    ];
    // Collect problems and report them at the end, so the whole table is always printed.
    let mut problems = Vec::new();
    for (kind, snr) in [("pink", 40.0f32), ("pink", 30.0), ("pink", 25.0), ("pink", 20.0), ("pink", 10.0), ("white", 20.0)] {
        let mut r = Lcg(99);
        let (mut b0, mut b1, mut b2) = (0f32, 0f32, 0f32);
        let n: Vec<f32> = (0..len)
            .map(|_| {
                let w = r.next();
                if kind == "white" {
                    return w;
                }
                b0 = 0.99765 * b0 + w * 0.0990460;
                b1 = 0.96300 * b1 + w * 0.2965164;
                b2 = 0.57000 * b2 + w * 1.0526913;
                b0 + b1 + b2 + w * 0.1848
            })
            .collect();
        let pe: f64 = frames.iter().map(|&k| fe(&n, k)).sum();
        let g = ((ref_total / pe) / 10f64.powf(snr as f64 / 10.0)).sqrt() as f32;
        let input: Vec<f32> = clean.iter().zip(&n).map(|(c, v)| c + v * g).collect();
        let noise_in: f64 = pauses.iter().map(|&k| fe(&input, k)).sum();
        for (vname, thr, pf) in variants {
            let out = run_df_cfg(&input, thr, pf);
            let o = &out[crate::dsp::DF_DELAY..];
            let total: f64 = frames.iter().map(|&k| fe(o, k)).sum();
            let gains: Vec<f64> = frames.iter().map(|&k| 10.0 * (fe(o, k) / fe(clean, k).max(1e-12)).log10()).collect();
            let mean = gains.iter().sum::<f64>() / gains.len() as f64;
            let sd = (gains.iter().map(|g| (g - mean).powi(2)).sum::<f64>() / gains.len() as f64).sqrt();
            let low = gains.iter().filter(|&&g| g < -6.0).count();
            let noise_out: f64 = pauses.iter().map(|&k| fe(o, k)).sum();
            if vname.starts_with("APP") && snr >= 20.0 {
                // The app's settings (engine::model_params): the voice must keep its level.
                // (1.5 dB: VoiceBank's female voice measures 1.2 dB at 30 dB SNR with every
                // threshold setting, while the library default flutters by ~5 dB.)
                if sd >= 1.5 {
                    problems.push(format!("voice flutters by {sd:.1} dB at {kind} {snr} dB"));
                }
                if 10.0 * (total / ref_total).log10() <= -1.0 {
                    problems.push(format!("voice turned down at {kind} {snr} dB"));
                }
            }
            let soft_out: f64 = soft.iter().map(|&k| fe(o, k)).sum();
            println!(
                "{:<20} {:<26} {:>+7.1} dB {:>6.1} dB {:>5} of {:<4} {:>+8.1} dB {:>+8.1} dB",
                format!("{kind} {snr} dB"),
                vname,
                10.0 * (total / ref_total).log10(),
                sd,
                low,
                gains.len(),
                10.0 * (noise_out / noise_in.max(1e-20)).log10(),
                10.0 * (soft_out / soft_ref.max(1e-20)).log10()
            );
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("; "));
}
