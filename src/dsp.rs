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

/// Output volume with a smooth peak limiter so boosted/loud voices never clip in Discord.
/// Gain changes sample-by-sample: it ramps down over ~1 ms *before* a peak (look-ahead inside
/// the frame) and recovers over ~0.3 s, so there are no 10 ms gain steps ("zipper" crackle).
pub struct Limiter {
    gain: f32,
    req: Vec<f32>,
    /// Volume used at the end of the last frame: changes glide across one frame instead of
    /// stepping (dragging the volume slider while talking used to crackle).
    vol: f32,
    vols: Vec<f32>,
}

pub const CEILING: f32 = 0.89; // about -1 dBFS
const ATTACK_STEP: f32 = 1.0 / 48.0; // full gain swing in 1 ms
const RELEASE: f32 = 1.0 / (0.3 * 48_000.0);

impl Limiter {
    pub fn new() -> Self {
        Self { gain: 1.0, req: Vec::new(), vol: f32::NAN, vols: Vec::new() }
    }

    pub fn process(&mut self, buf: &mut [f32], volume: f32) {
        let v0 = if self.vol.is_finite() { self.vol } else { volume };
        self.vol = volume;
        if (v0 - volume).abs() > 1e-6 {
            let n = buf.len() as f32;
            self.vols.clear();
            self.vols.extend((1..=buf.len()).map(|i| v0 + (volume - v0) * (i as f32 / n)));
            let vols = std::mem::take(&mut self.vols);
            self.process_with(buf, |i| vols[i]);
            self.vols = vols;
            return;
        }
        // Fast path: nothing near the ceiling and gain fully recovered.
        let pk = buf.iter().fold(0f32, |m, s| m.max(s.abs())) * volume;
        if pk <= CEILING && self.gain >= 1.0 {
            if volume != 1.0 {
                for s in buf.iter_mut() {
                    *s *= volume;
                }
            }
            return;
        }
        self.process_with(buf, |_| volume);
    }

    /// Limiter with a per-sample volume.
    fn process_with(&mut self, buf: &mut [f32], volume: impl Fn(usize) -> f32) {
        // Required gain per sample, then a backward pass so the gain starts falling ahead of
        // each peak instead of jumping at it.
        self.req.clear();
        self.req.extend(buf.iter().enumerate().map(|(i, &x)| {
            let a = x.abs() * volume(i);
            if a > CEILING { CEILING / a } else { 1.0 }
        }));
        for i in (0..self.req.len().saturating_sub(1)).rev() {
            let next = self.req[i + 1] + ATTACK_STEP;
            if next < self.req[i] {
                self.req[i] = next;
            }
        }
        let mut g = self.gain;
        for (i, (s, &r)) in buf.iter_mut().zip(self.req.iter()).enumerate() {
            if r < g {
                g = r; // already ramped by the backward pass (or a peak right at the frame start)
            } else {
                g = (g + RELEASE).min(r).min(1.0);
            }
            *s = (*s * volume(i) * g).clamp(-1.0, 1.0);
        }
        self.gain = g;
    }
}

impl Default for Limiter {
    fn default() -> Self {
        Self::new()
    }
}

/// Turns a multi-channel mic into mono. Some USB/laptop mics are "stereo" with only one live
/// channel; real stereo mics (e.g. a QuadCast in stereo mode) have voice on both. Channels
/// within 12 dB of the loudest are averaged, quieter ones (dead or hiss-only) are left out, and
/// any change glides over ~10 ms. (It used to hard-switch to the louder channel, which could
/// click when a voice moved between the two sides of a stereo mic.)
pub struct ChannelMixer {
    energy: Vec<f32>,
    /// Energy of the plain average of the live channels: if it is far below the loudest
    /// channel, the channels cancel (one is phase-inverted) and only the loudest is used.
    avg_energy: f32,
    live: Vec<bool>,
    target: Vec<f32>,
    w: Vec<f32>,
}

impl ChannelMixer {
    pub const MAX_CH: usize = 16;
    const GLIDE: f32 = 0.002; // per sample at 48 kHz ≈ 10 ms

    pub fn new(channels: usize) -> Self {
        let n = channels.clamp(1, Self::MAX_CH);
        let mut w = vec![0.0; n];
        w[0] = 1.0;
        Self { energy: vec![0.0; n], avg_energy: 0.0, live: (0..n).map(|c| c == 0).collect(), target: w.clone(), w }
    }

    pub fn channels(&self) -> usize {
        self.w.len()
    }

    /// Call once per device buffer before `accumulate`.
    pub fn begin_block(&mut self) {
        for e in self.energy.iter_mut() {
            *e *= 0.95;
        }
        self.avg_energy *= 0.95;
    }

    pub fn accumulate(&mut self, frame: &[f32]) {
        let (mut sum, mut n) = (0.0, 0);
        for ((e, &v), &l) in self.energy.iter_mut().zip(frame).zip(&self.live) {
            *e += v * v;
            if l {
                sum += v;
                n += 1;
            }
        }
        if n > 0 {
            let a = sum / n as f32;
            self.avg_energy += a * a;
        }
    }

    /// Decide which channels are live (with hysteresis) after a buffer's `accumulate` calls.
    pub fn end_block(&mut self) {
        let max = self.energy.iter().copied().fold(0f32, f32::max);
        if max < 1e-9 {
            return; // silence: keep the current choice
        }
        for (l, &e) in self.live.iter_mut().zip(&self.energy) {
            *l = if *l { e > max * 0.016 } else { e > max * 0.063 }; // drop at -18 dB, join at -12 dB
        }
        let live_max = self.energy.iter().zip(&self.live).filter(|(_, &l)| l).map(|(&e, _)| e).fold(0f32, f32::max);
        let several = self.live.iter().filter(|&&l| l).count() > 1;
        let cancels = several && self.avg_energy < live_max * 0.25;
        let loudest = self.energy.iter().enumerate().fold(0, |b, (c, &e)| if e > self.energy[b] { c } else { b });
        let n = self.live.iter().filter(|&&l| l).count().max(1) as f32;
        for (c, (t, &l)) in self.target.iter_mut().zip(&self.live).enumerate() {
            *t = if cancels {
                if c == loudest { 1.0 } else { 0.0 }
            } else if l {
                1.0 / n
            } else {
                0.0
            };
        }
    }

    pub fn mix(&mut self, frame: &[f32]) -> f32 {
        let mut y = 0.0;
        for ((w, &t), &v) in self.w.iter_mut().zip(&self.target).zip(frame) {
            *w += (t - *w) * Self::GLIDE;
            y += *w * v;
        }
        y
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
    #[inline]
    pub(crate) fn tick(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2 - self.a1 * self.y1 - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
    pub(crate) fn energy(&mut self, buf: &[f32]) -> f32 {
        let mut e = 0.0;
        for &x in buf {
            let y = self.tick(x);
            e += y * y;
        }
        e / buf.len().max(1) as f32
    }
}

/// Linear-phase FIR low-pass (windowed sinc). Its delay is exactly `FIR_DELAY` samples at every
/// frequency, so mixing it with the equally delayed original never causes phase smearing.
struct FirLowPass {
    taps: Vec<f32>,
    hist: Vec<f32>,
    idx: usize,
}

pub const FIR_DELAY: usize = 47;

impl FirLowPass {
    fn new(fc: f32, sr: f32) -> Self {
        let n = 2 * FIR_DELAY + 1;
        let mut taps: Vec<f32> = (0..n)
            .map(|i| {
                let m = i as f32 - FIR_DELAY as f32;
                let x = 2.0 * fc / sr;
                let sinc = if m == 0.0 { x } else { (std::f32::consts::PI * x * m).sin() / (std::f32::consts::PI * m) };
                let w = 0.42 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (n - 1) as f32).cos()
                    + 0.08 * (4.0 * std::f32::consts::PI * i as f32 / (n - 1) as f32).cos();
                sinc * w
            })
            .collect();
        let sum: f32 = taps.iter().sum();
        for t in taps.iter_mut() {
            *t /= sum;
        }
        Self { taps, hist: vec![0.0; n], idx: 0 }
    }

    /// Pushes a sample; returns (input delayed by FIR_DELAY, low-passed) — the low-pass is only
    /// computed when `need_lp` (saves CPU when no click is near).
    #[inline]
    fn tick(&mut self, x: f32, need_lp: bool) -> (f32, f32) {
        let n = self.hist.len();
        self.hist[self.idx] = x;
        self.idx = (self.idx + 1) % n;
        // oldest sample is at self.idx; delayed-by-FIR_DELAY sample is the middle one
        let delayed = self.hist[(self.idx + FIR_DELAY) % n];
        if !need_lp {
            return (delayed, delayed);
        }
        let mut acc = 0.0;
        for (k, &t) in self.taps.iter().enumerate() {
            acc += t * self.hist[(self.idx + k) % n];
        }
        (delayed, acc)
    }
}

/// Tunable click-detector parameters (defaults chosen from the CI grid search).
#[derive(Clone, Copy, Debug)]
pub struct DetParams {
    /// 1 ms high-band energy must exceed `ratio` × the 200 ms median…
    pub ratio: f32,
    /// …and `onset` × the loudest of the previous 4 ms (clicks start instantly; speech ramps).
    /// (At runtime the user's sensitivity setting is passed to `feed` instead.)
    #[allow(dead_code)]
    pub onset: f32,
    /// High-pass cutoff of the detection band.
    pub fc: f32,
    /// Must decay below `decay` × its peak within 10 ms.
    pub decay: f32,
}

impl Default for DetParams {
    fn default() -> Self {
        // CI grid search: ~74% of clicks found, ~0.3 false hits/s in a quiet room.
        Self { ratio: 6.0, onset: DEFAULT_ONSET, fc: 6000.0, decay: 0.3 }
    }
}

/// Finds key/mouse clicks in the *raw* mic signal at 1 ms resolution.
/// A click = high-band energy of a 1 ms block jumps far above the recent median AND falls back
/// within 10 ms (so sustained sibilants like "sss" are not clicks).
pub(crate) struct ClickDetector {
    hp: HighPass,
    p: DetParams,
    block: usize,
    hist: VecDeque<f32>,
    recent: [f32; 4],
    scratch: Vec<f32>,
    baseline: f32,
    pending: Option<(i64, f32, u32)>,
    pos: i64,
    last_click: i64,
    confirm: u32,
}

const BLOCK: usize = 48; // 1 ms at 48 kHz
const HIST_BLOCKS: usize = 200; // 200 ms of context for the median
const CONFIRM_BLOCKS: u32 = 10; // must decay within 10 ms

impl ClickDetector {
    pub(crate) fn new(sr: f32, p: DetParams) -> Self {
        Self {
            hp: HighPass::new(p.fc, sr),
            p,
            block: BLOCK,
            hist: VecDeque::with_capacity(HIST_BLOCKS + 1),
            recent: [0.0; 4],
            scratch: Vec::with_capacity(HIST_BLOCKS),
            baseline: 0.0,
            pending: None,
            pos: 0,
            last_click: i64::MIN / 2,
            confirm: CONFIRM_BLOCKS,
        }
    }

    /// Feeds raw input; pushes confirmed click positions (raw sample index) into `out`.
    /// `onset` overrides the onset sharpness (the user's sensitivity setting).
    pub(crate) fn feed(&mut self, raw: &[f32], onset: f32, out: &mut VecDeque<i64>) {
        // Median of the recent past, refreshed once per call (every 10 ms).
        if self.hist.len() >= 20 {
            self.scratch.clear();
            self.scratch.extend(self.hist.iter().copied());
            let mid = self.scratch.len() / 2;
            self.scratch.select_nth_unstable_by(mid, |a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            self.baseline = self.scratch[mid];
        }
        for blk in raw.chunks(self.block) {
            let e = self.hp.energy(blk);
            let at = self.pos;
            self.pos += blk.len() as i64;
            let prev_max = self.recent.iter().copied().fold(0f32, f32::max);
            if let Some((p, peak, seen)) = self.pending {
                if e < peak * self.p.decay {
                    if p - self.last_click > 480 {
                        out.push_back(p);
                    }
                    self.last_click = p;
                    self.pending = None;
                } else if seen >= self.confirm {
                    self.pending = None; // sustained: a consonant, not a click
                } else {
                    self.pending = Some((p, peak.max(e), seen + 1));
                }
            } else if self.hist.len() >= 20
                && e > 1e-9
                && e > self.baseline.max(1e-10) * self.p.ratio
                && e > prev_max * onset
            {
                self.pending = Some((at, e, 0));
            }
            self.recent.rotate_left(1);
            self.recent[3] = e;
            self.hist.push_back(e);
            if self.hist.len() > HIST_BLOCKS {
                self.hist.pop_front();
            }
        }
    }
}


/// Delay the pre-declicker adds before the model (10 ms).
pub const PRE_DELAY: usize = 480;
/// Frequencies above this are removed around a click.
/// Full-band dip applied over a click (keeps the click's low "thock" from reaching the model).
pub const PRE_LF_FLOOR_DB: f32 = 0.0;
pub const PRE_CUTOFF: f32 = 1000.0; // CI: same in-speech result as 2 kHz, much better in pauses
const PRE_CONFIRM_BLOCKS: u32 = 7;
const PRE_BEFORE: i64 = 48; // 1 ms before the click onset
const PRE_AFTER: i64 = 336; // 7 ms after
const PRE_RAMP: i64 = 24;

/// Removes key/mouse clicks from the raw mic *before* DeepFilterNet hears them.
/// (When the model hears a click in the middle of a word it briefly mangles the voice around it,
/// which is much more audible than the click; removing the click first prevents that.)
/// Clicks are detected at 1 ms resolution, confirmed within 7 ms, and their band above 1 kHz
/// is cross-faded out with a linear-phase filter. Adds `PRE_DELAY` samples of latency.
pub struct PreDeclick {
    det: ClickDetector,
    clicks: VecDeque<i64>,
    line: VecDeque<f32>,
    fir: FirLowPass,
    out_pos: i64,
    pub detected: u64,
    /// Extra full-band attenuation in the click window (dB), for the low "thock".
    pub lf_floor_db: f32,
}

impl PreDeclick {
    pub fn new(sr: f32) -> Self {
        Self::with_cutoff(sr, PRE_CUTOFF)
    }

    pub fn with_cutoff(sr: f32, cutoff: f32) -> Self {
        let mut det = ClickDetector::new(sr, DetParams::default());
        det.confirm = PRE_CONFIRM_BLOCKS;
        let mut line = VecDeque::with_capacity(PRE_DELAY);
        line.extend(std::iter::repeat(0.0).take(PRE_DELAY - FIR_DELAY));
        Self { det, clicks: VecDeque::new(), line, fir: FirLowPass::new(cutoff, sr), out_pos: -(PRE_DELAY as i64), detected: 0, lf_floor_db: PRE_LF_FLOOR_DB }
    }

    /// `out` receives `input` delayed by `PRE_DELAY` samples with clicks removed.
    /// Replace the detector settings (used by the evaluation to compare variants).
    #[cfg(test)]
    pub fn set_detector(&mut self, p: DetParams, sr: f32) {
        self.det = ClickDetector::new(sr, p);
        self.det.confirm = PRE_CONFIRM_BLOCKS;
    }

    /// `floor_db`: how much of the click band is removed (e.g. 30).
    /// `active`: false = detect but pass audio through untouched (e.g. while nobody is talking,
    /// where the model already removes clicks very well on its own).
    pub fn process(&mut self, input: &[f32], out: &mut [f32], onset: f32, floor_db: f32, active: bool) {
        let before = self.clicks.len();
        self.det.feed(input, onset, &mut self.clicks);
        self.detected += (self.clicks.len() - before) as u64;
        let floor = if active { 10f32.powf(-floor_db.max(0.0) / 20.0) } else { 1.0 };
        let lf = if active { 10f32.powf(-self.lf_floor_db.max(0.0) / 20.0) } else { 1.0 };
        for (x, o) in input.iter().zip(out.iter_mut()) {
            self.line.push_back(*x);
            let y0 = self.line.pop_front().unwrap_or(0.0);
            let t = self.out_pos;
            while let Some(&c) = self.clicks.front() {
                if c + PRE_AFTER + PRE_RAMP < t {
                    self.clicks.pop_front();
                } else {
                    break;
                }
            }
            let mut w = 0f32;
            for &c in self.clicks.iter() {
                if c - PRE_BEFORE - PRE_RAMP > t {
                    break;
                }
                let d = t - c;
                let wi = if d < -PRE_BEFORE {
                    1.0 - (-PRE_BEFORE - d) as f32 / PRE_RAMP as f32
                } else if d <= PRE_AFTER {
                    1.0
                } else {
                    1.0 - (d - PRE_AFTER) as f32 / PRE_RAMP as f32
                };
                w = w.max(wi.clamp(0.0, 1.0));
            }
            let k = (1.0 - floor) * w;
            let (dry, low) = self.fir.tick(y0, k > 0.0);
            *o = (dry + (low - dry) * k) * (1.0 - (1.0 - lf) * w);
            self.out_pos += 1;
        }
    }
}

/// "Keyboard mode": a look-ahead voice gate + click remover.
///
/// * Delays audio by `LOOKAHEAD` frames (20 ms) so decisions can use the future.
/// * The gate only opens for *sustained* speech (≥ 2 consecutive speech frames). A key or mouse
///   click is 2–10 ms long, so it can never open the gate on its own; because we look ahead,
///   the start of real words is not cut off.
/// * Clicks found in the raw mic (see `ClickDetector`) have the band above ~2 kHz of the cleaned
///   output turned down by `duck_db` for ~20 ms around them. The voice "body" is untouched.
pub struct ClickGuard {
    hop: usize,
    audio: VecDeque<Vec<f32>>,
    lsnrs: VecDeque<f32>,
    det: ClickDetector,
    clicks: VecDeque<i64>,
    /// Samples between a sound entering the model and leaving it (DeepFilterNet3: 30 ms).
    model_delay: i64,
    /// Index (in the model-output stream) of the first sample of the frame we emit next.
    out_pos: i64,
    split: FirLowPass,
    gate_gain: f32,
    hold: u32,
    hold_frames: u32,
    spare: Vec<f32>,
    pub clicks_removed: u64,
    pub clicks_detected: u64,
    /// Look-ahead in frames (default `LOOKAHEAD`) and frames of sustained speech needed to open.
    lookahead: usize,
    min_run: usize,
}

/// CI: 20 ms performs identically to 30 ms (typing blocked, no word onsets cut), 10 ms less delay.
pub const LOOKAHEAD: usize = 2;
/// Total delay keyboard mode adds, in samples (look-ahead + linear-phase filter).
pub fn keyboard_delay(hop: usize) -> usize {
    LOOKAHEAD * hop + FIR_DELAY
}
const MIN_RUN: usize = 2;
/// Model delay of DeepFilterNet3 in the real-time runtime, measured in CI.
pub const DF_DELAY: usize = 1440;
const PRE: i64 = 240; // duck from 5 ms before the click...
const POST: i64 = 720; // ...to 15 ms after (the model smears clicks over its 20 ms window)
const RAMP: i64 = 96;
/// Default onset sharpness: a click's 1 ms energy must be 10× the loudest of the previous 4 ms.
pub const DEFAULT_ONSET: f32 = 10.0;

/// UI sensitivity 0..=1 → onset sharpness 25× (only crisp clicks, ~0 false hits) … 4× (very
/// sensitive). 0.5 gives the default.
pub fn onset_from_sensitivity(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    if x < 0.5 {
        25f32 * (DEFAULT_ONSET / 25.0).powf(x / 0.5)
    } else {
        DEFAULT_ONSET * (4f32 / DEFAULT_ONSET).powf((x - 0.5) / 0.5)
    }
}

impl ClickGuard {
    pub fn new(hop: usize, sr: f32) -> Self {
        Self::with_delay(hop, sr, DF_DELAY)
    }

    pub fn with_delay(hop: usize, sr: f32, model_delay: usize) -> Self {
        let frame_secs = hop as f32 / sr;
        let mut g = Self {
            hop,
            audio: VecDeque::with_capacity(LOOKAHEAD + 2),
            lsnrs: VecDeque::with_capacity(LOOKAHEAD + 2),
            det: ClickDetector::new(sr, DetParams::default()),
            clicks: VecDeque::new(),
            model_delay: model_delay as i64,
            out_pos: 0,
            split: FirLowPass::new(2000.0, sr),
            gate_gain: 0.0,
            hold: 0,
            hold_frames: (0.35 / frame_secs).round() as u32,
            spare: vec![0.0; hop],
            clicks_removed: 0,
            clicks_detected: 0,
            lookahead: LOOKAHEAD,
            min_run: MIN_RUN,
        };
        g.reset();
        g
    }

    /// Evaluation: try a different look-ahead / minimum speech run (frames).
    #[cfg(test)]
    pub fn set_timing(&mut self, lookahead: usize, min_run: usize) {
        self.lookahead = lookahead;
        self.min_run = min_run;
        self.reset();
    }

    pub fn reset(&mut self) {
        self.audio.clear();
        self.lsnrs.clear();
        for _ in 0..self.lookahead {
            self.audio.push_back(vec![0.0; self.hop]);
            self.lsnrs.push_back(-15.0);
        }
        self.out_pos = -((self.lookahead * self.hop) as i64);
        self.det.pos = 0;
        self.det.pending = None;
        self.clicks.clear();
        self.gate_gain = 0.0;
        self.hold = 0;
    }

    /// Processes one hop. `buf` holds the model output and is replaced by the frame from
    /// `LOOKAHEAD` hops ago. `raw` is the matching mic input (before the model).
    pub fn process(
        &mut self,
        buf: &mut [f32],
        raw: &[f32],
        lsnr: f32,
        thresh_db: f32,
        duck_db: f32,
        click_onset: f32,
    ) -> bool {
        // 1) click detection on the raw mic; positions mapped into model-output time.
        let before = self.clicks.len();
        if duck_db > 0.0 {
            self.det.feed(raw, click_onset, &mut self.clicks);
        }
        for c in self.clicks.iter_mut().skip(before) {
            *c += self.model_delay;
        }
        self.clicks_detected += (self.clicks.len() - before) as u64;

        // 2) queue the model output (look-ahead)
        let mut incoming = std::mem::take(&mut self.spare);
        incoming.clear();
        incoming.extend_from_slice(buf);
        self.audio.push_back(incoming);
        self.lsnrs.push_back(lsnr);

        // 3) gate decision for the oldest frame using all look-ahead frames
        let speechy: Vec<bool> = self.lsnrs.iter().map(|&l| l > thresh_db).collect();
        let m = self.min_run;
        let sustained = (0..=speechy.len().saturating_sub(m)).any(|j| speechy[j..j + m].iter().all(|&b| b));
        // Hysteresis: once open, faint voice (6 dB below the opening threshold) keeps it open, so
        // soft syllables and trailing words are never chopped mid-sentence.
        let sustaining = self.hold > 0 && self.lsnrs.iter().take(2).any(|&l| l > thresh_db - 6.0);
        if sustained || sustaining {
            self.hold = self.hold_frames;
        } else {
            self.hold = self.hold.saturating_sub(1);
        }
        let gate_target = if self.hold > 0 { 1.0 } else { 0.0 };
        let g_from = self.gate_gain;
        let g_to = if gate_target > g_from { 1.0 } else { g_from + (gate_target - g_from) * 0.2 };
        let g_to = if g_to < 1e-3 { 0.0 } else { g_to };

        // 4) emit the oldest frame with gate + click-band ducking
        let mut out = self.audio.pop_front().unwrap_or_else(|| vec![0.0; self.hop]);
        self.lsnrs.pop_front();
        let start = self.out_pos;
        let n = out.len();
        let fast = (n / 5).max(1); // ~2 ms
        let floor = 10f32.powf(-duck_db.max(0.0) / 20.0);
        while let Some(&c) = self.clicks.front() {
            if c + POST + RAMP + (FIR_DELAY as i64) < start {
                self.clicks.pop_front();
                self.clicks_removed += 1;
            } else {
                break;
            }
        }
        for (i, s) in out.iter_mut().enumerate() {
            // `dry` below is delayed by FIR_DELAY, so evaluate the window at that time.
            let t = start + i as i64 - FIR_DELAY as i64;
            // Click window weight (0..1), max over nearby clicks.
            let mut w = 0f32;
            for &c in self.clicks.iter() {
                if c - PRE - RAMP > t {
                    break;
                }
                let d = t - c;
                let wi = if d < -PRE {
                    1.0 - (-PRE - d) as f32 / RAMP as f32
                } else if d <= POST {
                    1.0
                } else {
                    1.0 - (d - POST) as f32 / RAMP as f32
                };
                w = w.max(wi.clamp(0.0, 1.0));
            }
            // Cross-fade to a linear-phase low-passed copy: removes the click band, keeps the voice body.
            let k = (1.0 - floor) * w;
            let (dry, low) = self.split.tick(*s, k > 0.0);
            let y = dry + (low - dry) * k;
            let tg = if g_to >= g_from {
                g_from + (g_to - g_from) * (i as f32 / fast as f32).min(1.0)
            } else {
                g_from + (g_to - g_from) * (i as f32 / n as f32)
            };
            *s = y * tg;
        }
        self.out_pos += n as i64;
        self.gate_gain = g_to;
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

    fn run_mixer(mx: &mut ChannelMixer, frames: &[[f32; 2]]) -> Vec<f32> {
        let mut out = Vec::new();
        for block in frames.chunks(480) {
            mx.begin_block();
            for f in block {
                mx.accumulate(f);
            }
            mx.end_block();
            out.extend(block.iter().map(|f| mx.mix(f)));
        }
        out
    }

    fn sine(i: usize, hz: f32, a: f32) -> f32 {
        a * (2.0 * std::f32::consts::PI * hz * i as f32 / 48_000.0).sin()
    }

    #[test]
    fn mixer_follows_the_live_channel_of_a_fake_stereo_mic() {
        // Only the RIGHT channel carries the voice; the left is dead.
        let frames: Vec<[f32; 2]> = (0..48_000).map(|i| [0.0, sine(i, 200.0, 0.3)]).collect();
        let mut mx = ChannelMixer::new(2);
        let out = run_mixer(&mut mx, &frames);
        let tail_err = out[24_000..].iter().zip(&frames[24_000..]).map(|(o, f)| (o - f[1]).abs()).fold(0f32, f32::max);
        assert!(tail_err < 1e-3, "should end up on the live channel, err {tail_err}");
    }

    #[test]
    fn mixer_averages_a_real_stereo_mic_and_moves_smoothly() {
        // Voice on both channels; halfway it moves fully to the right (e.g. turning your head).
        let frames: Vec<[f32; 2]> = (0..96_000)
            .map(|i| {
                let v = sine(i, 180.0, 0.3);
                if i < 48_000 { [v, 0.9 * v] } else { [0.0005 * v, v] }
            })
            .collect();
        let mut mx = ChannelMixer::new(2);
        let out = run_mixer(&mut mx, &frames);
        let mid = &out[30_000..47_000];
        let pk = mid.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!((pk - 0.285).abs() < 0.01, "both live → average, got peak {pk}");
        // No clicks anywhere: a 180 Hz sine at 0.3 moves at most ~0.007 per sample.
        let step = out.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0f32, f32::max);
        assert!(step < 0.02, "channel change clicked: {step}");
        let tail = &out[80_000..];
        let pk = tail.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!((pk - 0.3).abs() < 0.01, "ends on the live channel, peak {pk}");
    }

    #[test]
    fn mixer_never_cancels_a_phase_inverted_channel() {
        let frames: Vec<[f32; 2]> = (0..48_000).map(|i| [sine(i, 200.0, 0.3), -sine(i, 200.0, 0.3)]).collect();
        let mut mx = ChannelMixer::new(2);
        let out = run_mixer(&mut mx, &frames);
        let pk = out[24_000..].iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!((pk - 0.3).abs() < 0.01, "voice must survive, peak {pk}");
        let step = out.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0f32, f32::max);
        assert!(step < 0.02, "{step}");
    }

    #[test]
    fn mixer_mono_and_identical_channels_pass_through() {
        let frames: Vec<[f32; 2]> = (0..9_600).map(|i| [sine(i, 300.0, 0.2); 2]).collect();
        let mut mx = ChannelMixer::new(2);
        let out = run_mixer(&mut mx, &frames);
        let err = out.iter().zip(&frames).map(|(o, f)| (o - f[0]).abs()).fold(0f32, f32::max);
        assert!(err < 1e-5, "identical channels must come out unchanged, err {err}");
        let mut m1 = ChannelMixer::new(1);
        assert_eq!(m1.mix(&[0.25]), 0.25);
    }

    #[test]
    fn volume_changes_glide_without_clicks() {
        let mut lim = Limiter::new();
        let mut out = Vec::new();
        let mut t = 0usize;
        // 220 Hz at -10 dBFS; volume jumps 1 → 2.5 → 0.5 between frames (slider drags).
        for vol in [1.0f32, 1.0, 2.5, 2.5, 0.5, 0.5, 1.0] {
            let mut f: Vec<f32> = (0..480)
                .map(|_| {
                    t += 1;
                    0.3 * (2.0 * std::f32::consts::PI * 220.0 * t as f32 / 48_000.0).sin()
                })
                .collect();
            lim.process(&mut f, vol);
            out.extend(f);
        }
        // A 220 Hz sine at amplitude A moves at most 2*pi*220/48000*A per sample (~0.029*A).
        let max_step = out.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0f32, f32::max);
        assert!(max_step < 0.03 * 0.89 + 0.01, "volume step clicked: {max_step}");
        assert!(out.iter().all(|s| s.abs() <= CEILING + 1e-4));
        // Steady state reaches the requested volume.
        let tail = &out[out.len() - 480..];
        let pk = tail.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!((pk - 0.3).abs() < 0.02, "{pk}");
    }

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
        let mut g = ClickGuard::with_delay(HOP, 48_000.0, 0);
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
            let raw = b.clone();
            g.process(&mut b, &raw, lsnr, -5.0, 12.0, DEFAULT_ONSET);
            total += energy(&b);
        }
        assert!(total < 1e-6, "clicks leaked: {total}");
    }

    #[test]
    fn speech_onset_is_not_cut() {
        let mut g = ClickGuard::with_delay(HOP, 48_000.0, 0);
        let mut ins = Vec::new();
        let mut outs = Vec::new();
        for f in 0..60 {
            let mut b = vec![0f32; HOP];
            let speaking = (20..50).contains(&f);
            if speaking {
                voice(f * HOP, &mut b);
            }
            ins.extend_from_slice(&b);
            let raw = b.clone();
            g.process(&mut b, &raw, if speaking { 15.0 } else { -12.0 }, -5.0, 12.0, DEFAULT_ONSET);
            outs.extend_from_slice(&b);
        }
        // Output is delayed by LOOKAHEAD hops; compare aligned.
        let d = keyboard_delay(HOP);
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
    fn clicks_during_speech_are_removed_but_voice_kept() {
        let mut g = ClickGuard::with_delay(HOP, 48_000.0, 0);
        let mut rng = Lcg(7);
        let (mut outs, mut clean, mut clickbuf) = (Vec::new(), Vec::new(), Vec::new());
        let mut click_frames = Vec::new();
        for f in 0..120 {
            let mut v = vec![0f32; HOP];
            voice(f * HOP, &mut v);
            clean.extend_from_slice(&v);
            let mut b = v.clone();
            let mut c = vec![0f32; HOP];
            if f > 20 && f < 110 && f % 9 == 0 {
                add_click(&mut rng, &mut c, 200);
                click_frames.push(f);
            }
            for (x, y) in b.iter_mut().zip(&c) {
                *x += y;
            }
            clickbuf.extend_from_slice(&c);
            let raw = b.clone();
            g.process(&mut b, &raw, 15.0, -5.0, 12.0, DEFAULT_ONSET);
            outs.extend_from_slice(&b);
        }
        let d = keyboard_delay(HOP);
        let (mut resid, mut ce) = (0f32, 0f32);
        for &f in &click_frames {
            let r = f * HOP..(f + 2) * HOP;
            let o = &outs[r.start + d..r.end + d];
            let c = &clean[r.clone()];
            resid += o.iter().zip(c).map(|(a, b)| (a - b) * (a - b)).sum::<f32>();
            ce += energy(&clickbuf[r]);
        }
        println!("click residual: {:.1} dB", 10.0 * (resid / ce).log10());
        assert!(resid / ce < 0.25, "click residual {:.3} of original", resid / ce);
        // Far from clicks the voice is bit-exact.
        for f in [40usize, 60, 70] {
            let o = &outs[f * HOP + d..(f + 1) * HOP + d];
            let c = &clean[f * HOP..(f + 1) * HOP];
            let diff: f32 = o.iter().zip(c).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            assert!(diff < 1e-4, "clean voice changed at frame {f} by {diff}");
        }
    }

    #[test]
    fn sustained_sibilant_is_not_ducked() {
        // A long "sss" (broadband noise lasting 150 ms) is speech, not a click.
        let mut g = ClickGuard::with_delay(HOP, 48_000.0, 0);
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
            let raw = b.clone();
            g.process(&mut b, &raw, 15.0, -5.0, 12.0, DEFAULT_ONSET);
            outs.extend_from_slice(&b);
        }
        let d = keyboard_delay(HOP);
        let i_e = energy(&ins[31 * HOP..44 * HOP]);
        let o_e = energy(&outs[31 * HOP + d..44 * HOP + d]);
        assert!(o_e / i_e > 0.95, "sibilant ducked: {}", o_e / i_e);
    }

    #[test]
    fn pre_declick_removes_clicks_and_is_transparent_elsewhere() {
        let mut d = PreDeclick::new(48_000.0);
        let mut rng = Lcg(5);
        let (mut ins, mut clean, mut outs) = (Vec::new(), Vec::new(), Vec::new());
        let mut cpos = Vec::new();
        for f in 0..100 {
            let mut v = vec![0f32; HOP];
            voice(f * HOP, &mut v);
            clean.extend_from_slice(&v);
            if f > 20 && f % 10 == 0 {
                add_click(&mut rng, &mut v, 100);
                cpos.push(f * HOP + 100);
            }
            ins.extend_from_slice(&v);
            let mut o = vec![0f32; HOP];
            d.process(&v, &mut o, DEFAULT_ONSET, 30.0, true);
            outs.extend_from_slice(&o);
        }
        assert_eq!(d.detected as usize, cpos.len(), "all clicks found");
        let (mut ce, mut re) = (0f32, 0f32);
        for &p in &cpos {
            let r = p..p + 480;
            ce += ins[r.clone()].iter().zip(&clean[r.clone()]).map(|(a, b)| (a - b) * (a - b)).sum::<f32>();
            re += outs[r.start + PRE_DELAY..r.end + PRE_DELAY].iter().zip(&clean[r]).map(|(a, b)| (a - b) * (a - b)).sum::<f32>();
        }
        println!("pre-declick residual: {:.1} dB", 10.0 * (re / ce).log10());
        assert!(re / ce < 0.15, "residual {}", re / ce);
        // bit-exact (delayed) far from clicks
        let f = 25;
        let diff = outs[f * HOP + PRE_DELAY..(f + 1) * HOP + PRE_DELAY]
            .iter()
            .zip(&ins[f * HOP..(f + 1) * HOP])
            .map(|(a, b)| (a - b).abs())
            .fold(0f32, f32::max);
        assert!(diff < 1e-6, "{diff}");
    }

    #[test]
    fn soft_syllables_do_not_chop_speech() {
        let mut g = ClickGuard::with_delay(HOP, 48_000.0, 0);
        let mut muted_frames = 0;
        for f in 0..200 {
            let mut b = vec![0f32; HOP];
            voice(f * HOP, &mut b);
            // loud speech, with long soft stretches (lsnr between thresh-6 and thresh)
            let lsnr = if f < 20 || (f / 40) % 2 == 0 { 15.0 } else { -8.0 };
            let raw = b.clone();
            g.process(&mut b, &raw, lsnr, -5.0, 0.0, DEFAULT_ONSET);
            if f > 30 && energy(&b) < 0.5 * energy(&raw) {
                muted_frames += 1;
            }
        }
        assert_eq!(muted_frames, 0, "gate chopped soft speech");
    }

    #[test]
    fn limiter_gain_is_smooth() {
        // A loud voice-like signal at +6 dB volume: the gain must not jump between samples.
        let mut l = Limiter::new();
        let mut max_step = 0f32;
        let mut prev_g = 1.0f32;
        for f in 0..300 {
            // smoothly varying loudness, like syllables
            let orig: Vec<f32> = (0..480)
                .map(|i| {
                    let n = (f * 480 + i) as f32;
                    let amp = 0.3 + 0.6 * (n * 0.21 / 480.0).sin().abs();
                    amp * (n * 0.06).sin()
                })
                .collect();
            let mut b = orig.clone();
            l.process(&mut b, 2.0);
            for (o, x) in b.iter().zip(&orig) {
                if x.abs() > 0.05 {
                    let g = o / (x * 2.0);
                    max_step = max_step.max((g - prev_g).abs());
                    prev_g = g;
                }
            }
        }
        assert!(max_step < 0.05, "gain jumped by {max_step} between samples");
    }
}
