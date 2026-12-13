//! Voice-test analysis shown in the app after "🎙 Test your voice": compares the original mic
//! recording with the cleaned output and flags the usual causes of complaints:
//! quieter voice ("far away"), level flutter ("robotic/pumping"), dropouts ("choppy"),
//! and clipping (mic gain too high). Pure and dependency-free, so it is unit-tested.

#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    /// Delay of the cleaned signal vs. the original (ms).
    pub delay_ms: f32,
    /// Level change of the voice (loud speech frames), cleaned vs. original (dB).
    pub level_db: f32,
    /// Frame-to-frame spread of that change in speech (dB). Low = steady.
    pub flutter_db: f32,
    /// Short gaps (≤ 60 ms) where speech was > 20 dB quieter after cleaning.
    pub dropouts: usize,
    /// Share of original samples at full scale (%).
    pub mic_clip_pct: f32,
    /// Seconds of speech found.
    pub speech_secs: f32,
}

const FRAME: usize = 480; // 10 ms at 48 kHz

fn frame_energy(x: &[f32], k: usize) -> f64 {
    x[k * FRAME..(k + 1) * FRAME].iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>()
}

/// Finds the delay (in samples, 0..max_lag) that best aligns `clean` with `raw`.
fn find_delay(raw: &[f32], clean: &[f32], max_lag: usize) -> usize {
    let n = raw.len().min(clean.len()).saturating_sub(max_lag).min(48_000 * 4);
    if n < FRAME * 10 {
        return 0;
    }
    let mut best = (0usize, f64::MIN);
    let mut lag = 0;
    while lag < max_lag {
        let c: f64 = (0..n).step_by(2).map(|i| raw[i] as f64 * clean[i + lag] as f64).sum();
        if c > best.1 {
            best = (lag, c);
        }
        lag += 24;
    }
    // refine around the coarse peak
    let (lo, hi) = (best.0.saturating_sub(24), (best.0 + 24).min(max_lag));
    for lag in lo..=hi {
        let c: f64 = (0..n).step_by(2).map(|i| raw[i] as f64 * clean[i + lag] as f64).sum();
        if c > best.1 {
            best = (lag, c);
        }
    }
    best.0
}

/// Both signals are mono at 48 kHz. Returns None if there's too little speech to judge.
pub fn analyze(raw: &[f32], clean: &[f32]) -> Option<Analysis> {
    let d = find_delay(raw, clean, 9_600); // up to 200 ms
    let clean = &clean[d.min(clean.len())..];
    let frames = raw.len().min(clean.len()) / FRAME;
    if frames < 50 {
        return None;
    }
    let re: Vec<f64> = (0..frames).map(|k| frame_energy(raw, k)).collect();
    let ce: Vec<f64> = (0..frames).map(|k| frame_energy(clean, k)).collect();
    // Speech = frames within 25 dB of the loudest 5 % (robust to the noise floor).
    let mut sorted = re.clone();
    sorted.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
    let loud = sorted[(frames / 20).min(frames - 1)].max(1e-12);
    let speech: Vec<bool> = re.iter().map(|&e| e > loud * 10f64.powf(-2.5)).collect();
    // Loud speech for level/flutter = top 30 % of speech frames.
    let mut sp: Vec<usize> = (0..frames).filter(|&k| speech[k]).collect();
    if sp.len() < 20 {
        return None;
    }
    sp.sort_by(|&a, &b| re[b].partial_cmp(&re[a]).unwrap_or(std::cmp::Ordering::Equal));
    let top = &sp[..(sp.len() * 3 / 10).max(10)];
    let (rs, cs): (f64, f64) = top.iter().fold((0.0, 0.0), |(a, b), &k| (a + re[k], b + ce[k]));
    let level_db = (10.0 * (cs.max(1e-20) / rs.max(1e-20)).log10()) as f32;
    let gains: Vec<f64> = top.iter().map(|&k| 10.0 * (ce[k].max(1e-20) / re[k].max(1e-20)).log10()).collect();
    let mean = gains.iter().sum::<f64>() / gains.len() as f64;
    let flutter_db = ((gains.iter().map(|g| (g - mean).powi(2)).sum::<f64>() / gains.len() as f64).sqrt()) as f32;
    // Dropouts: short runs (≤ 6 frames) inside speech where the cleaned frame is > 20 dB below
    // the original *and* both neighbours are fine (so word endings/gating don't count).
    let low: Vec<bool> = (0..frames).map(|k| speech[k] && ce[k] < re[k] * 0.01).collect();
    let mut dropouts = 0;
    let mut k = 0;
    while k < frames {
        if low[k] {
            let start = k;
            while k < frames && low[k] {
                k += 1;
            }
            let len = k - start;
            let before_ok = start > 0 && speech[start - 1] && !low[start - 1];
            let after_ok = k < frames && speech[k] && !low[k];
            if len <= 6 && before_ok && after_ok {
                dropouts += 1;
            }
        } else {
            k += 1;
        }
    }
    let clipped = raw.iter().filter(|v| v.abs() >= 0.985).count();
    Some(Analysis {
        delay_ms: d as f32 / 48.0,
        level_db,
        flutter_db,
        dropouts,
        mic_clip_pct: clipped as f32 * 100.0 / raw.len().max(1) as f32,
        speech_secs: sp.len() as f32 / 100.0,
    })
}

impl Analysis {
    /// One line per check: (ok, text).
    pub fn verdicts(&self) -> Vec<(bool, String)> {
        let mut v = Vec::new();
        v.push(if self.level_db > -3.0 {
            (true, format!("Voice level kept ({:+.1} dB)", self.level_db))
        } else {
            (
                false,
                format!("Voice got {:.1} dB quieter — can sound far away. Try the Balanced preset or raise output volume.", -self.level_db),
            )
        });
        v.push(if self.flutter_db < 2.5 {
            (true, format!("Steady level (flutter {:.1} dB)", self.flutter_db))
        } else {
            (false, format!("Level flutters by {:.1} dB — can sound robotic. Try the Natural or Balanced preset.", self.flutter_db))
        });
        v.push(if self.dropouts == 0 {
            (true, "No dropouts".to_string())
        } else {
            (
                false,
                format!("{} short dropout(s) in your speech — check the glitches counter; close heavy apps.", self.dropouts),
            )
        });
        v.push(if self.mic_clip_pct < 0.01 {
            (true, "Mic not clipping".to_string())
        } else {
            (false, format!("Mic clipping ({:.2}% of samples) — lower the mic volume in Windows.", self.mic_clip_pct))
        });
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Speech-like test signal: 150 Hz voice with syllable envelope, 2 s on / 0.3 s pauses.
    fn voice(secs: f32) -> Vec<f32> {
        let n = (secs * 48_000.0) as usize;
        (0..n)
            .map(|i| {
                let t = i as f32 / 48_000.0;
                let syl = (0.5 + 0.5 * (2.0 * std::f32::consts::PI * 4.0 * t).sin()).max(0.15);
                let on = if (t % 2.3) < 2.0 { 1.0 } else { 0.0 };
                0.3 * on * syl * ((2.0 * std::f32::consts::PI * 150.0 * t).sin() + 0.3 * (2.0 * std::f32::consts::PI * 450.0 * t).sin())
            })
            .collect()
    }

    fn delayed(x: &[f32], d: usize, gain: f32) -> Vec<f32> {
        let mut y = vec![0.0; d];
        y.extend(x.iter().map(|v| v * gain));
        y.truncate(x.len());
        y
    }

    #[test]
    fn clean_copy_passes_all_checks() {
        let raw = voice(6.0);
        let clean = delayed(&raw, 1_440, 1.0);
        let a = analyze(&raw, &clean).unwrap();
        assert!((a.delay_ms - 30.0).abs() < 0.5, "{a:?}");
        assert!(a.level_db.abs() < 0.2, "{a:?}");
        assert!(a.flutter_db < 0.5, "{a:?}");
        assert_eq!(a.dropouts, 0);
        assert!(a.verdicts().iter().all(|v| v.0), "{:?}", a.verdicts());
    }

    #[test]
    fn quieter_voice_is_flagged() {
        let raw = voice(6.0);
        let clean = delayed(&raw, 3_400, 0.5); // −6 dB, 71 ms (keyboard mode delay)
        let a = analyze(&raw, &clean).unwrap();
        assert!((a.level_db + 6.0).abs() < 0.3, "{a:?}");
        assert!(!a.verdicts()[0].0);
    }

    #[test]
    fn flutter_and_dropouts_are_flagged() {
        let raw = voice(6.0);
        let mut clean = delayed(&raw, 1_440, 1.0);
        // pumping gain: alternate 0 dB / −10 dB every 50 ms
        for (i, v) in clean.iter_mut().enumerate() {
            if (i / 2_400) % 2 == 1 {
                *v *= 0.316;
            }
        }
        // three 20 ms gaps inside speech
        for s in [30_000usize, 80_000, 130_000] {
            for v in &mut clean[s..s + 960] {
                *v = 0.0;
            }
        }
        let a = analyze(&raw, &clean).unwrap();
        assert!(a.flutter_db > 2.5, "{a:?}");
        assert!(a.dropouts >= 2, "{a:?}");
        let v = a.verdicts();
        assert!(!v[1].0 && !v[2].0, "{v:?}");
    }

    #[test]
    fn clipping_is_flagged() {
        let mut raw = voice(6.0);
        for v in raw.iter_mut() {
            *v = (*v * 4.0).clamp(-1.0, 1.0);
        }
        let clean = delayed(&raw, 1_440, 0.9);
        let a = analyze(&raw, &clean).unwrap();
        assert!(a.mic_clip_pct > 1.0, "{a:?}");
        assert!(!a.verdicts()[3].0);
    }

    #[test]
    fn silence_gives_no_verdict() {
        let raw = vec![0.0f32; 48_000 * 6];
        assert!(analyze(&raw, &raw).is_none());
    }
}
