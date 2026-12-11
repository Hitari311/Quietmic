//! Small post-processing blocks after DeepFilterNet. Dependency-free and unit-tested.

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
}
