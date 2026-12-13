/// Streaming resampler with an adjustable ratio.
///
/// * Same nominal rate (the usual 48 kHz case, and clock-drift compensation): cubic
///   (Catmull-Rom) interpolation — bit-exact at 1:1, and the ratio only ever moves by < 0.3 %.
/// * Real rate conversion (Bluetooth 16 kHz, 44.1 kHz, 96 kHz…): band-limited windowed-sinc
///   interpolation, so upsampling leaves no mirror images and downsampling doesn't fold
///   ultrasonic noise into the voice band.
///
/// Also used for clock drift compensation: the mic and the virtual cable run on different clocks,
/// so instead of dropping or inserting audio (audible "robotic" glitches) the output ratio is
/// nudged by a fraction of a percent to keep the buffer level steady.
pub struct Resampler {
    base: f64,
    step: f64,
    pos: f64,
    buf: Vec<f32>,
    sinc: Option<SincKernel>,
}

/// Tabulated Blackman-Harris-windowed sinc low-pass kernel.
struct SincKernel {
    /// Half-width of the kernel in input samples (taps on each side).
    half: usize,
    /// Kernel values at t = i / RES for t in [0, half].
    table: Vec<f32>,
}

const RES: usize = 512; // table points per input sample
const ZERO_CROSSINGS: f64 = 16.0; // per side, at the cutoff frequency

impl SincKernel {
    /// `fc`: cutoff in cycles per input sample (< 0.5).
    fn new(fc: f64) -> Self {
        let w = ZERO_CROSSINGS / (2.0 * fc); // support half-width in input samples
        let half = w.ceil() as usize;
        let n = half * RES + 2;
        let table = (0..n)
            .map(|i| {
                let t = i as f64 / RES as f64;
                if t >= w {
                    return 0.0;
                }
                let x = 2.0 * fc * t;
                let sinc = if x == 0.0 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
                // Blackman-Harris over [-w, w]
                let u = (t / w + 1.0) * 0.5; // 0..1, centre at 0.5
                let p = 2.0 * std::f64::consts::PI * u;
                let win = 0.35875 - 0.48829 * p.cos() + 0.14128 * (2.0 * p).cos() - 0.01168 * (3.0 * p).cos();
                (2.0 * fc * sinc * win) as f32
            })
            .collect();
        Self { half, table }
    }

    #[inline]
    fn at(&self, t: f64) -> f32 {
        let x = t.abs() * RES as f64;
        let i = x as usize;
        if i + 1 >= self.table.len() {
            return 0.0;
        }
        let f = (x - i as f64) as f32;
        self.table[i] + (self.table[i + 1] - self.table[i]) * f
    }
}

impl Resampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        let base = in_rate as f64 / out_rate as f64;
        if in_rate == out_rate {
            let mut buf = Vec::with_capacity(4096);
            buf.push(0.0); // one sample of history for the cubic kernel
            return Self { base, step: base, pos: 1.0, buf, sinc: None };
        }
        // Cutoff a little below the lower Nyquist frequency (in input-sample units).
        let fc = 0.5 * (1.0f64).min(1.0 / base) * 0.92;
        let k = SincKernel::new(fc);
        let half = k.half;
        let mut buf = Vec::with_capacity(8192);
        buf.extend(std::iter::repeat(0.0).take(half));
        Self { base, step: base, pos: half as f64, buf, sinc: Some(k) }
    }

    /// Multiply the nominal ratio by `scale` (e.g. 1.001 = consume input 0.1% faster,
    /// producing slightly fewer output samples).
    pub fn set_scale(&mut self, scale: f64) {
        self.step = self.base * scale;
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.buf.extend_from_slice(input);
        match &self.sinc {
            None => self.process_cubic(out),
            Some(_) => self.process_sinc(out),
        }
    }

    fn process_cubic(&mut self, out: &mut Vec<f32>) {
        let b = &self.buf;
        while self.pos + 2.0 < b.len() as f64 {
            let i = self.pos as usize;
            let t = (self.pos - i as f64) as f32;
            let (y0, y1, y2, y3) = (b[i - 1], b[i], b[i + 1], b[i + 2]);
            // Catmull-Rom spline: exact at t = 0, so a 1:1 ratio is bit-transparent.
            let v = y1
                + 0.5
                    * t
                    * (y2 - y0
                        + t * (2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3 + t * (3.0 * (y1 - y2) + y3 - y0)));
            out.push(v);
            self.pos += self.step;
        }
        let keep_from = (self.pos as usize).saturating_sub(1).min(self.buf.len());
        self.buf.drain(..keep_from);
        self.pos -= keep_from as f64;
    }

    fn process_sinc(&mut self, out: &mut Vec<f32>) {
        let Some(k) = &self.sinc else { return };
        let half = k.half;
        let b = &self.buf;
        while self.pos + (half as f64) < b.len() as f64 {
            let i = self.pos as usize;
            let lo = i + 1 - half;
            let hi = i + half;
            let mut acc = 0.0f32;
            for (j, &x) in b[lo..=hi].iter().enumerate() {
                acc += x * k.at(self.pos - (lo + j) as f64);
            }
            out.push(acc);
            self.pos += self.step;
        }
        let keep_from = (self.pos as usize + 1).saturating_sub(half).min(self.buf.len());
        self.buf.drain(..keep_from);
        self.pos -= keep_from as f64;
    }
}

/// Keeps an output buffer near a target fill level by nudging a resampler's ratio,
/// instead of dropping or inserting audio.
pub struct DriftControl {
    target: f64,
    smoothed: f64,
    prev: f64,
    /// Smoothed trend of the queue level (fraction of real time; + = filling).
    slope: f64,
    integ: f64,
    rate: f64,
}

impl DriftControl {
    /// `target_ms`: desired queued audio; `rate`: device sample rate.
    pub fn new(target_ms: f64, rate: u32) -> Self {
        let target = target_ms / 1000.0 * rate as f64;
        Self { target, smoothed: target, prev: target, slope: 0.0, integ: 0.0, rate: rate as f64 }
    }

    /// Change the desired queue level (e.g. when the adaptive buffer grows).
    pub fn set_target(&mut self, target_ms: f64, rate: u32) {
        self.target = target_ms / 1000.0 * rate as f64;
    }

    /// Call every ~10 ms with the number of samples currently queued; returns the ratio scale.
    pub fn update(&mut self, queued: usize) -> f64 {
        self.update_dt(queued, 0.01)
    }

    /// `dt`: seconds since the previous update.
    pub fn update_dt(&mut self, queued: usize, dt: f64) -> f64 {
        let dt = dt.clamp(0.001, 0.2);
        let a = 1.0 - (-dt / 0.2).exp(); // 0.2 s smoothing, whatever the update interval
        self.smoothed += (queued as f64 - self.smoothed) * a;
        let err = (self.smoothed - self.target) / self.rate; // seconds
        // Trend of the level: only used to stop integrating while the level is already heading
        // back to the target (otherwise the integral overshoots and the level swings).
        let inst = ((self.smoothed - self.prev) / self.rate / dt).clamp(-0.05, 0.05);
        self.slope += (inst - self.slope) * (1.0 - (-dt / 0.5).exp());
        self.prev = self.smoothed;
        // Integral term absorbs a constant clock mismatch. Real devices are off by hundredths of
        // a percent; a badly clocked one (offline simulation: 1.5 %) used to exceed the old
        // ±0.8 % range and run dry every few seconds (50 ms gaps). Up to ±3 % now — a pitch change
        // of half a semitone at worst, which only a broken device ever needs. The error fed to
        // the integral is capped so a stall can't wind it up quickly.
        if err * self.slope >= 0.0 {
            self.integ = (self.integ + err.clamp(-0.02, 0.02) * dt).clamp(-0.03, 0.03);
        }
        (1.0 + err * 0.1 + self.integ).clamp(0.965, 1.035)
    }

    /// Forget the learned clock mismatch (after audio was thrown away in an emergency, the
    /// queue level says nothing about the clocks).
    pub fn reset_integral(&mut self) {
        self.integ = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic model of the cable queue, as the engine sees it: we add 480 samples every
    /// 10 ms (scaled), the device takes 480 per callback at its own (drifting) clock, and the
    /// level is read as if the device drained it smoothly (minus what it played since its last
    /// callback, plus half a callback).
    fn queue_model(drift: f64, secs: f64) -> (f64, f64, f64, f64) {
        let rate = 48_000.0;
        let mut dc = DriftControl::new(30.0, 48_000);
        let (mut q, mut scale) = (1440.0f64, 1.0f64);
        let (mut minq, mut maxq, mut smin, mut smax) = (f64::MAX, 0f64, f64::MAX, 0f64);
        let cb_period = 480.0 / (rate * (1.0 + drift));
        let (mut next_cb, mut last_cb, mut k) = (cb_period, 0.0f64, 1u64);
        while (k as f64) * 0.01 < secs {
            let t_dsp = k as f64 * 0.01;
            if next_cb <= t_dsp {
                q -= 480.0;
                last_cb = next_cb;
                next_cb += cb_period;
                if next_cb > 3.0 {
                    minq = minq.min(q);
                }
                continue;
            }
            q += 480.0 / scale;
            maxq = maxq.max(q);
            let level = q + 240.0 - (t_dsp - last_cb).min(0.02) * rate;
            scale = dc.update_dt(level.max(0.0) as usize, 0.01);
            if t_dsp > secs - 10.0 {
                smin = smin.min(scale);
                smax = smax.max(scale);
            }
            k += 1;
        }
        (minq / 48.0, maxq / 48.0, smin, smax)
    }

    #[test]
    fn drift_control_handles_badly_clocked_devices_without_swinging() {
        for drift in [0.015, -0.015, 0.005, -0.005, 0.0003] {
            let (minq, maxq, smin, smax) = queue_model(drift, 30.0);
            assert!(minq > 5.0, "drift {drift}: queue fell to {minq:.1} ms");
            assert!(maxq < 70.0, "drift {drift}: queue rose to {maxq:.1} ms");
            // settled: the correction holds steady (no audible pitch wobble)
            assert!(smax - smin < 0.002, "drift {drift}: ratio wobbles {smin:.4}..{smax:.4}");
            let need = 1.0 / (1.0 + drift);
            let mid = (smin + smax) / 2.0;
            assert!(((1.0 / mid) - (1.0 + drift)).abs() < 0.004 || (mid - need).abs() < 0.004, "drift {drift}: settled at {mid:.4}");
        }
    }

    #[test]
    fn ratio_is_right() {
        let mut r = Resampler::new(44_100, 48_000);
        let mut out = Vec::new();
        for _ in 0..100 {
            r.process(&[0.5; 441], &mut out);
        }
        let expected = 44_100.0 * 48_000.0 / 44_100.0;
        // the band-limited path holds back ~half its kernel (≈0.4 ms) until more input arrives
        assert!((out.len() as f64 - expected).abs() < 60.0, "{}", out.len());
        // (the band-limited path ramps up over its first few dozen samples)
        assert!(out[200..].iter().all(|&s| (s - 0.5).abs() < 1e-4));
    }

    #[test]
    fn unity_ratio_is_bit_exact_after_delay() {
        let mut r = Resampler::new(48_000, 48_000);
        let input: Vec<f32> = (0..4800).map(|i| ((i as f32) * 0.013).sin()).collect();
        let mut out = Vec::new();
        for c in input.chunks(480) {
            r.process(c, &mut out);
        }
        // Output is aligned with the input (the kernel only holds back its last 2 samples).
        let held = input.len() - out.len();
        assert!(held <= 2, "held back {held}");
        for (i, &v) in out.iter().enumerate() {
            assert_eq!(v, input[i], "sample {i}");
        }
    }

    #[test]
    fn sine_survives_resampling_cleanly() {
        let mut r = Resampler::new(44_100, 48_000);
        let f = 1000.0;
        let input: Vec<f32> = (0..44_100).map(|i| (2.0 * std::f32::consts::PI * f * i as f32 / 44_100.0).sin()).collect();
        let mut out = Vec::new();
        for c in input.chunks(441) {
            r.process(c, &mut out);
        }
        // Compare against an ideal 48 kHz sine with the same phase (fit the 1-sample offset).
        let mut best = f32::MAX;
        for off in 0..4 {
            let err: f32 = out[100..40_000]
                .iter()
                .enumerate()
                .map(|(k, &v)| {
                    let t = (k + 100) as f32 / 48_000.0 - off as f32 / 44_100.0;
                    (v - (2.0 * std::f32::consts::PI * f * t).sin()).powi(2)
                })
                .sum::<f32>()
                / 39_900.0;
            best = best.min(err);
        }
        let snr = -10.0 * best.log10();
        assert!(snr > 40.0, "resampling SNR only {snr:.1} dB");
    }

    #[test]
    fn drift_control_tracks_clock_mismatch() {
        // Producer runs 0.05% faster than the consumer; the controller must hold the queue.
        let mut c = DriftControl::new(40.0, 48_000);
        let mut r = Resampler::new(48_000, 48_000);
        let mut queued: f64 = 1920.0;
        let mut out = Vec::new();
        let mut max_dev: f64 = 0.0;
        for step in 0..6000 {
            // 60 s of 10 ms ticks
            let scale = c.update(queued as usize);
            r.set_scale(scale);
            out.clear();
            r.process(&[0.0; 480], &mut out);
            queued += out.len() as f64 * 1.0005 - 480.0;
            if step > 2000 {
                max_dev = max_dev.max((queued - 1920.0).abs());
            }
        }
        assert!(max_dev < 480.0, "queue wandered by {max_dev} samples");
    }
    fn sine(f: f32, rate: u32, n: usize) -> Vec<f32> {
        // f64 phase: in f32 the phase of sample 96 000 is only accurate to ~0.016 rad, which
        // alone makes a -50 dB noise floor.
        (0..n).map(|i| (2.0 * std::f64::consts::PI * f as f64 * i as f64 / rate as f64).sin() as f32).collect()
    }

    fn run(r: &mut Resampler, x: &[f32], chunk: usize) -> Vec<f32> {
        let mut out = Vec::new();
        for c in x.chunks(chunk) {
            r.process(c, &mut out);
        }
        out
    }

    /// Fit amplitude/phase of a sine at frequency f (Hz) and return the residual SNR in dB.
    fn sine_snr(y: &[f32], f: f32, rate: u32) -> f32 {
        let w = 2.0 * std::f64::consts::PI * f as f64 / rate as f64;
        let (mut s, mut c) = (0f64, 0f64);
        for (n, &v) in y.iter().enumerate() {
            s += v as f64 * (w * n as f64).sin();
            c += v as f64 * (w * n as f64).cos();
        }
        let n = y.len() as f64;
        let (a, b) = (2.0 * s / n, 2.0 * c / n);
        let mut err = 0f64;
        let mut sig = 0f64;
        for (i, &v) in y.iter().enumerate() {
            let fit = a * (w * i as f64).sin() + b * (w * i as f64).cos();
            err += (v as f64 - fit).powi(2);
            sig += fit * fit;
        }
        (10.0 * (sig / err.max(1e-30)).log10()) as f32
    }

    #[test]
    fn bluetooth_16k_upsampling_is_clean() {
        // 16 kHz Bluetooth headset mic → 48 kHz. Cubic leaves images of a 6 kHz tone at
        // 10 kHz / 22 kHz; the sinc resampler must keep them > 60 dB down.
        let x = sine(6000.0, 16_000, 16_000);
        let mut r = Resampler::new(16_000, 48_000);
        let y = run(&mut r, &x, 160);
        let y = &y[200..y.len() - 200];
        let snr = sine_snr(y, 6000.0, 48_000);
        assert!(snr > 60.0, "16k→48k SNR only {snr:.1} dB");
        let y2 = run(&mut Resampler::new(16_000, 48_000), &sine(1000.0, 16_000, 16_000), 160);
        let snr2 = sine_snr(&y2[200..y2.len() - 200], 1000.0, 48_000);
        assert!(snr2 > 70.0, "1 kHz SNR only {snr2:.1} dB");
    }

    #[test]
    fn downsampling_rejects_ultrasonic_noise() {
        // 96 kHz mic: a 30 kHz tone must not fold back to 18 kHz at 48 kHz.
        let x = sine(30_000.0, 96_000, 96_000);
        let y = run(&mut Resampler::new(96_000, 48_000), &x, 960);
        let y = &y[400..y.len() - 400];
        let rms = (y.iter().map(|v| v * v).sum::<f32>() / y.len() as f32).sqrt();
        let db = 20.0 * rms.max(1e-12).log10() - 20.0 * (0.5f32).sqrt().log10();
        assert!(db < -60.0, "ultrasonic tone leaked at {db:.1} dB");
        // and passes the voice band cleanly
        let y = run(&mut Resampler::new(96_000, 48_000), &sine(3000.0, 96_000, 96_000), 960);
        let snr = sine_snr(&y[400..y.len() - 400], 3000.0, 48_000);
        assert!(snr > 70.0, "96k→48k SNR only {snr:.1} dB");
    }

    #[test]
    fn sinc_path_handles_drift_scale_and_44k() {
        let x = sine(1000.0, 44_100, 44_100 * 2);
        let mut r = Resampler::new(44_100, 48_000);
        let mut out = Vec::new();
        for (i, c) in x.chunks(441).enumerate() {
            r.set_scale(1.0 + 0.002 * ((i as f64) * 0.1).sin());
            r.process(c, &mut out);
        }
        assert!((out.len() as f64 - 96_000.0).abs() < 400.0, "{}", out.len());
        let max_step = out.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0f32, f32::max);
        // 1 kHz full-scale sine at 48 kHz: max slope ≈ 2π·1000/48000 ≈ 0.131
        assert!(max_step < 0.14, "discontinuity {max_step}");
    }
}
