//! Small post-processing blocks after DeepFilterNet. Dependency-free and unit-tested.

use std::collections::VecDeque;

/// Voice gate driven by the model's local SNR estimate. Opens fast, holds, closes gently.
pub struct Gate {
    gain: f32,
    hold: u32,
    hold_frames: u32,
}

impl Gate {
    pub fn new(frame_secs: f32) -> Self {
        Self { gain: 1.0, hold: 0, hold_frames: (0.30 / frame_secs).round() as u32 }
    }

    /// Returns whether the gate is (being) open.
    pub fn process(&mut self, buf: &mut [f32], lsnr: f32, on: bool, thresh_db: f32) -> bool {
        let target = if on {
            if lsnr > thresh_db {
                self.hold = self.hold_frames;
            } else {
                self.hold = self.hold.saturating_sub(1);
            }
            if self.hold > 0 { 1.0 } else { 0.0 }
        } else {
            self.hold = self.hold_frames;
            1.0
        };
        let k = if target > self.gain { 0.7 } else { 0.15 }; // ~10 ms open, ~60 ms close
        let g0 = self.gain;
        let mut g1 = g0 + (target - g0) * k;
        if (g1 - target).abs() < 1e-3 {
            g1 = target;
        }
        ramp(buf, g0, g1);
        self.gain = g1;
        target > 0.5
    }
}

/// Output volume with a peak limiter so boosted voices never clip in Discord.
pub struct Limiter {
    gain: f32,
}

pub const CEILING: f32 = 0.89; // about -1 dBFS

impl Limiter {
    pub fn new() -> Self {
        Self { gain: 1.0 }
    }

    pub fn process(&mut self, buf: &mut [f32], volume: f32) {
        let pk = buf.iter().fold(0f32, |m, s| m.max(s.abs())) * volume;
        let target = if pk > CEILING { CEILING / pk } else { 1.0 };
        let g0 = self.gain;
        let g1 = if target < g0 {
            // Attack: apply the reduction to the whole frame (no look-ahead → no overshoot).
            for s in buf.iter_mut() {
                *s *= volume * target;
            }
            self.gain = target;
            return;
        } else {
            (g0 + (1.0 - g0) * 0.02).min(target) // ~0.5 s release
        };
        let n = buf.len().max(1) as f32;
        for (i, s) in buf.iter_mut().enumerate() {
            let g = g0 + (g1 - g0) * (i as f32 / n);
            *s = (*s * volume * g).clamp(-1.0, 1.0);
        }
        self.gain = g1;
    }
}

impl Default for Limiter {
    fn default() -> Self {
        Self::new()
    }
}

/// RBJ biquad high-pass, used to measure the "click band" (clicks are broadband and sharp;
/// voice energy sits mostly below 3 kHz).
pub(crate) struct HighPass {
    b0: f32, b1: f32, b2: f32, a1: f32, a2: f32,
    x1: f32, x2: f32, y1: f32, y2: f32,
}

impl HighPass {
    pub(crate) fn new(fc: f32, sr: f32) -> Self {
        let w = 2.0 * std::f32::consts::PI * fc / sr;
        let (sn, cs) = w.sin_cos();
        let alpha = sn / (2.0 * std::f32::consts::FRAC_1_SQRT_2);
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 + cs) / 2.0 / a0,
            b1: -(1.0 + cs) / a0,
            b2: (1.0 + cs) / 2.0 / a0,
            a1: -2.0 * cs / a0,
            a2: (1.0 - alpha) / a0,
            x1: 0.0, x2: 0.0, y1: 0.0, y2: 0.0,
        }
    }
    /// Mean energy of the high-passed frame.
    pub(crate) fn energy(&mut self, buf: &[f32]) -> f32 {
        let mut e = 0.0;
        for &x in buf {
            let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2 - self.a1 * self.y1 - self.a2 * self.y2;
            self.x2 = self.x1;
            self.x1 = x;
            self.y2 = self.y1;
            self.y1 = y;
            e += y * y;
        }
        e / buf.len().max(1) as f32
    }
}

struct FrameInfo {
    hf: f32,
    lsnr: f32,
}

/// "Keyboard mode": a look-ahead voice gate + click ducker.
///
/// * Delays audio by `LOOKAHEAD` frames (30 ms) so decisions can use the future.
/// * The gate only opens for *sustained* speech (≥ 3 consecutive speech frames). A key or mouse
///   click is 2–10 ms long, so it can never open the gate on its own — but because we look
///   ahead, the start of real words is not cut off.
/// * While you talk, short broadband bursts (energy above 3 kHz jumps ≥ 9 dB over its recent
///   level and falls back within 20 ms) are ducked by `duck_db`.
pub struct ClickGuard {
    hop: usize,
    audio: VecDeque<Vec<f32>>,
    info: VecDeque<FrameInfo>,
    hpf: HighPass,
    hf_base: f32,
    gate_gain: f32,
    duck_gain: f32,
    hold: u32,
    hold_frames: u32,
    spare: Vec<f32>,
}

pub const LOOKAHEAD: usize = 3;
const MIN_RUN: usize = 3;

impl ClickGuard {
    pub fn new(hop: usize, sr: f32) -> Self {
        let frame_secs = hop as f32 / sr;
        let mut g = Self {
            hop,
            audio: VecDeque::with_capacity(LOOKAHEAD + 2),
            info: VecDeque::with_capacity(LOOKAHEAD + 2),
            hpf: HighPass::new(3000.0, sr),
            hf_base: 1e-7,
            gate_gain: 0.0,
            duck_gain: 1.0,
            hold: 0,
            hold_frames: (0.25 / frame_secs).round() as u32,
            spare: vec![0.0; hop],
        };
        g.reset();
        g
    }

    pub fn reset(&mut self) {
        self.audio.clear();
        self.info.clear();
        for _ in 0..LOOKAHEAD {
            self.audio.push_back(vec![0.0; self.hop]);
            self.info.push_back(FrameInfo { hf: 0.0, lsnr: -15.0 });
        }
        self.gate_gain = 0.0;
        self.duck_gain = 1.0;
        self.hold = 0;
    }

    fn is_click(&self, i: usize) -> bool {
        let e = self.info[i].hf;
        if e < 1e-7 || e < self.hf_base * 8.0 {
            return false;
        }
        // Must fall back quickly: clicks are short, sibilants ("s", "sh") are long.
        let next = self.info.get(i + 1).map(|f| f.hf).unwrap_or(e);
        let next2 = self.info.get(i + 2).map(|f| f.hf).unwrap_or(e);
        next < e * 0.3 || next2 < e * 0.3
    }

    /// Processes one hop in place; the output is the frame from `LOOKAHEAD` hops ago.
    /// Returns whether the gate is open. `use_gate` false = only duck clicks.
    pub fn process(&mut self, buf: &mut [f32], lsnr: f32, thresh_db: f32, duck_db: f32, use_gate: bool) -> bool {
        let hf = self.hpf.energy(buf);
        let mut incoming = std::mem::take(&mut self.spare);
        incoming.clear();
        incoming.extend_from_slice(buf);
        self.audio.push_back(incoming);
        self.info.push_back(FrameInfo { hf, lsnr });

        // --- gate decision for frame 0 using frames 0..=LOOKAHEAD
        let speechy: Vec<bool> = self.info.iter().map(|f| f.lsnr > thresh_db).collect();
        let sustained = (0..=speechy.len().saturating_sub(MIN_RUN))
            .any(|j| speechy[j..j + MIN_RUN].iter().all(|&b| b));
        if sustained {
            self.hold = self.hold_frames;
        } else {
            self.hold = self.hold.saturating_sub(1);
        }
        let gate_target = if !use_gate || self.hold > 0 { 1.0 } else { 0.0 };

        // --- click ducking for frame 0
        let click = self.is_click(0);
        if !click {
            let e = self.info[0].hf;
            self.hf_base = (self.hf_base * 0.9 + e * 0.1).max(1e-7);
        }
        let duck_target = if click { 10f32.powf(-duck_db.max(0.0) / 20.0) } else { 1.0 };

        // Gains: open/duck fast (we have look-ahead, so no onset is lost), close gently.
        let g_from = self.gate_gain;
        let g_to = if gate_target > g_from { 1.0 } else { g_from + (gate_target - g_from) * 0.2 };
        let g_to = if g_to < 1e-3 { 0.0 } else { g_to };
        let d_from = self.duck_gain;
        let d_to = duck_target;

        let mut out = self.audio.pop_front().unwrap_or_else(|| vec![0.0; self.hop]);
        self.info.pop_front();
        let n = out.len();
        let fast = (n / 5).max(1); // ~2 ms ramp
        for (i, s) in out.iter_mut().enumerate() {
            let t_fast = (i as f32 / fast as f32).min(1.0);
            let t_slow = i as f32 / n as f32;
            let g = if g_to >= g_from { g_from + (g_to - g_from) * t_fast } else { g_from + (g_to - g_from) * t_slow };
            let d = d_from + (d_to - d_from) * t_fast;
            *s *= g * d;
        }
        self.gate_gain = g_to;
        self.duck_gain = d_to;
        buf.copy_from_slice(&out);
        self.spare = out;
        gate_target > 0.5
    }
}

fn ramp(buf: &mut [f32], g0: f32, g1: f32) {
    if g0 == 1.0 && g1 == 1.0 {
        return;
    }
    let n = buf.len().max(1) as f32;
    for (i, s) in buf.iter_mut().enumerate() {
        *s *= g0 + (g1 - g0) * (i as f32 / n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_passes_when_off() {
        let mut g = Gate::new(0.01);
        let mut b = vec![0.5; 480];
        for _ in 0..50 {
            b.fill(0.5);
            assert!(g.process(&mut b, -20.0, false, -5.0));
        }
        assert!(b.iter().all(|&s| (s - 0.5).abs() < 1e-6));
    }

    #[test]
    fn gate_closes_after_hold_and_reopens_fast() {
        let mut g = Gate::new(0.01);
        let mut b = vec![0.5; 480];
        for _ in 0..100 {
            b.fill(0.5);
            g.process(&mut b, -20.0, true, -5.0);
        }
        assert!(b.iter().all(|&s| s.abs() < 1e-6), "should be silent after hold");
        b.fill(0.5);
        g.process(&mut b, 20.0, true, -5.0);
        b.fill(0.5);
        g.process(&mut b, 20.0, true, -5.0);
        assert!(b[479] > 0.4, "should reopen within 2 frames, got {}", b[479]);
    }

    #[test]
    fn limiter_never_exceeds_ceiling() {
        let mut l = Limiter::new();
        for f in 0..200 {
            let amp = if f % 20 < 10 { 0.9 } else { 0.05 };
            let mut b: Vec<f32> = (0..480).map(|i| amp * ((i as f32) * 0.1).sin()).collect();
            l.process(&mut b, 3.0);
            let pk = b.iter().fold(0f32, |m, s| m.max(s.abs()));
            assert!(pk <= CEILING + 1e-4, "frame {f}: {pk}");
        }
    }

    #[test]
    fn limiter_is_transparent_at_unity() {
        let mut l = Limiter::new();
        let mut b: Vec<f32> = (0..480).map(|i| 0.3 * ((i as f32) * 0.05).sin()).collect();
        let orig = b.clone();
        l.process(&mut b, 1.0);
        assert!(b.iter().zip(&orig).all(|(a, o)| (a - o).abs() < 1e-6));
    }

    // ---- ClickGuard ------------------------------------------------------------------
    struct Lcg(u32);
    impl Lcg {
        fn next(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (self.0 >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0
        }
    }

    const HOP: usize = 480;

    /// Voice-like signal: 150 Hz harmonics, mostly < 3 kHz.
    fn voice(n0: usize, out: &mut [f32]) {
        for (i, s) in out.iter_mut().enumerate() {
            let t = (n0 + i) as f32 / 48_000.0;
            *s = 0.2 * (2.0 * std::f32::consts::PI * 150.0 * t).sin()
                + 0.1 * (2.0 * std::f32::consts::PI * 450.0 * t).sin()
                + 0.05 * (2.0 * std::f32::consts::PI * 900.0 * t).sin();
        }
    }

    fn add_click(rng: &mut Lcg, out: &mut [f32], at: usize) {
        for i in 0..96 {
            // 2 ms decaying broadband burst
            if at + i < out.len() {
                out[at + i] += 0.6 * rng.next() * (-(i as f32) / 20.0).exp();
            }
        }
    }

    fn energy(b: &[f32]) -> f32 {
        b.iter().map(|x| x * x).sum::<f32>()
    }

    #[test]
    fn typing_alone_never_opens_gate() {
        let mut g = ClickGuard::new(HOP, 48_000.0);
        let mut rng = Lcg(1);
        let mut total = 0.0;
        for f in 0..300 {
            let mut b = vec![0f32; HOP];
            let is_click_frame = f % 12 == 0; // ~8 keys per second
            if is_click_frame {
                add_click(&mut rng, &mut b, 100);
            }
            // The model often reports a high SNR on a click frame itself.
            let lsnr = if is_click_frame { 12.0 } else { -12.0 };
            g.process(&mut b, lsnr, -5.0, 12.0, true);
            total += energy(&b);
        }
        assert!(total < 1e-6, "clicks leaked: {total}");
    }

    #[test]
    fn speech_onset_is_not_cut() {
        let mut g = ClickGuard::new(HOP, 48_000.0);
        let mut ins = Vec::new();
        let mut outs = Vec::new();
        for f in 0..60 {
            let mut b = vec![0f32; HOP];
            let speaking = (20..50).contains(&f);
            if speaking {
                voice(f * HOP, &mut b);
            }
            ins.extend_from_slice(&b);
            g.process(&mut b, if speaking { 15.0 } else { -12.0 }, -5.0, 12.0, true);
            outs.extend_from_slice(&b);
        }
        // Output is delayed by LOOKAHEAD hops; compare aligned.
        let d = LOOKAHEAD * HOP;
        let speech_in = &ins[20 * HOP..50 * HOP];
        let speech_out = &outs[20 * HOP + d..50 * HOP + d];
        let kept = energy(speech_out) / energy(speech_in);
        assert!(kept > 0.97, "speech energy kept {kept}");
        // The very first speech frame must already be (almost) fully open.
        let first_in = &ins[20 * HOP..21 * HOP];
        let first_out = &outs[20 * HOP + d..21 * HOP + d];
        assert!(energy(first_out) / energy(first_in) > 0.9);
    }

    #[test]
    fn clicks_during_speech_are_ducked_but_voice_kept() {
        let mut g = ClickGuard::new(HOP, 48_000.0);
        let mut rng = Lcg(7);
        let (mut ins, mut outs, mut clean) = (Vec::new(), Vec::new(), Vec::new());
        let mut click_frames = Vec::new();
        for f in 0..120 {
            let mut v = vec![0f32; HOP];
            voice(f * HOP, &mut v);
            clean.extend_from_slice(&v);
            let mut b = v.clone();
            if f > 20 && f < 110 && f % 9 == 0 {
                add_click(&mut rng, &mut b, 200);
                click_frames.push(f);
            }
            ins.extend_from_slice(&b);
            g.process(&mut b, 15.0, -5.0, 12.0, true);
            outs.extend_from_slice(&b);
        }
        let d = LOOKAHEAD * HOP;
        let (mut click_in, mut click_out) = (0.0, 0.0);
        for &f in &click_frames {
            let r = f * HOP..(f + 1) * HOP;
            let c = &clean[r.clone()];
            let i = &ins[r.clone()];
            let o = &outs[r.start + d..r.end + d];
            // Click residual = what differs from the clean voice.
            click_in += i.iter().zip(c).map(|(a, b)| (a - b) * (a - b)).sum::<f32>();
            // In ducked frames, the voice is also scaled; measure total frame energy vs input.
            click_out += energy(o).min(energy(i));
            let _ = c;
        }
        let in_total: f32 = click_frames.iter().map(|&f| energy(&ins[f * HOP..(f + 1) * HOP])).sum();
        assert!(click_in > 0.0);
        assert!(click_out / in_total < 0.3, "click frames reduced only to {}", click_out / in_total);
        // Frames without clicks are untouched.
        for f in [40usize, 60, 80] {
            let o = &outs[f * HOP + d..(f + 1) * HOP + d];
            let c = &clean[f * HOP..(f + 1) * HOP];
            let diff: f32 = o.iter().zip(c).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            assert!(diff < 1e-4, "clean voice changed at frame {f} by {diff}");
        }
    }

    #[test]
    fn sustained_sibilant_is_not_ducked() {
        // A long "sss" (broadband noise lasting 150 ms) is speech, not a click.
        let mut g = ClickGuard::new(HOP, 48_000.0);
        let mut rng = Lcg(3);
        let mut ins = Vec::new();
        let mut outs = Vec::new();
        for f in 0..60 {
            let mut b = vec![0f32; HOP];
            voice(f * HOP, &mut b);
            if (30..45).contains(&f) {
                for s in b.iter_mut() {
                    *s += 0.15 * rng.next();
                }
            }
            ins.extend_from_slice(&b);
            g.process(&mut b, 15.0, -5.0, 12.0, true);
            outs.extend_from_slice(&b);
        }
        let d = LOOKAHEAD * HOP;
        let i_e = energy(&ins[31 * HOP..44 * HOP]);
        let o_e = energy(&outs[31 * HOP + d..44 * HOP + d]);
        assert!(o_e / i_e > 0.95, "sibilant ducked: {}", o_e / i_e);
    }
}
