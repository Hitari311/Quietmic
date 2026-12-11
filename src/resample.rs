/// Streaming cubic (Catmull-Rom) resampler with an adjustable ratio.
///
/// Used both for real sample-rate conversion (e.g. 44.1 kHz mic → 48 kHz model) and for clock
/// drift compensation: the mic and the virtual cable run on different clocks, so instead of
/// dropping or inserting audio (audible "robotic" glitches) the output ratio is nudged by a
/// fraction of a percent to keep the buffer level steady.
pub struct Resampler {
    base: f64,
    step: f64,
    pos: f64,
    buf: Vec<f32>,
}

impl Resampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        let base = in_rate as f64 / out_rate as f64;
        let mut buf = Vec::with_capacity(4096);
        buf.push(0.0); // one sample of history for the cubic kernel
        Self { base, step: base, pos: 1.0, buf }
    }

    /// Multiply the nominal ratio by `scale` (e.g. 1.001 = consume input 0.1% faster,
    /// producing slightly fewer output samples).
    pub fn set_scale(&mut self, scale: f64) {
        self.step = self.base * scale;
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.buf.extend_from_slice(input);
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
}

/// Keeps an output buffer near a target fill level by nudging a resampler's ratio,
/// instead of dropping or inserting audio.
pub struct DriftControl {
    target: f64,
    smoothed: f64,
    integ: f64,
    rate: f64,
}

impl DriftControl {
    /// `target_ms`: desired queued audio; `rate`: device sample rate.
    pub fn new(target_ms: f64, rate: u32) -> Self {
        let target = target_ms / 1000.0 * rate as f64;
        Self { target, smoothed: target, integ: 0.0, rate: rate as f64 }
    }

    /// Call every ~10 ms with the number of samples currently queued; returns the ratio scale.
    pub fn update(&mut self, queued: usize) -> f64 {
        self.smoothed += (queued as f64 - self.smoothed) * 0.05;
        let err = (self.smoothed - self.target) / self.rate; // seconds
        self.integ = (self.integ + err * 0.01).clamp(-0.002, 0.002);
        // ±0.3 % max (≈ 5 cents of pitch — inaudible)
        (1.0 + err * 0.1 + self.integ).clamp(0.997, 1.003)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_is_right() {
        let mut r = Resampler::new(44_100, 48_000);
        let mut out = Vec::new();
        for _ in 0..100 {
            r.process(&[0.5; 441], &mut out);
        }
        let expected = 44_100.0 * 48_000.0 / 44_100.0;
        assert!((out.len() as f64 - expected).abs() < 5.0, "{}", out.len());
        assert!(out[10..].iter().all(|&s| (s - 0.5).abs() < 1e-5));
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
}
