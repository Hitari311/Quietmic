//! Real-time pipeline:
//!   real mic --(cpal)--> ring --> [resample to 48k] --> DeepFilterNet3 (10 ms hops)
//!   --> voice gate --> volume + limiter --> [resample] --> ring --(cpal)--> virtual cable
//!                                                    \--> optional monitor (headphones)
//! Discord / Zoom / OBS then use "CABLE Output" as their microphone.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig};
use df::tract::{DfParams, DfTract, RuntimeParams};
use ndarray::{ArrayView2, ArrayViewMut2};
use rtrb::{Consumer, Producer, RingBuffer};

use crate::dsp::{ChannelMixer, ClickGuard, Gate, Limiter, PreDeclick};
use crate::resample::{DriftControl, Resampler};

const MODEL_SR: u32 = 48_000;
/// Audio kept queued for each output device; drift control holds the buffer here.
const TARGET_QUEUE_MS: f64 = 30.0;

/// DeepFilterNet runtime settings used everywhere (app and evaluation).
///
/// The library default skips the deep-filtering stage for frames it judges 20–30 dB "clean"
/// while still applying its band gains, which on their own turn the voice body down. In a
/// normal room (a little PC/fan noise) that made the voice ~5 dB quieter and flutter by ~5 dB
/// frame to frame — "my voice sounds far away". Running both stages up to the same threshold
/// fixes it (CI: voice level −5.0 → −0.1 dB, flutter 4.5 → 0.2 dB) with the same noise removal.
/// `quietmic.exe --self-test`: load the model and clean one second of a noisy tone, exactly as
/// the shipped exe would. CI runs it on the release build before publishing an update, so a
/// build that can't start the engine never reaches the auto-updater.
pub fn self_test() -> Result<String> {
    let t0 = Instant::now();
    let mut df = DfTract::new(DfParams::default(), &model_params(100.0)).context("loading DeepFilterNet3 model")?;
    let hop = df.hop_size;
    let mut seed = 1u32;
    let mut energy_in = 0f64;
    let mut energy_out = 0f64;
    for f in 0..(MODEL_SR as usize / hop) {
        let frame: Vec<f32> = (0..hop)
            .map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let n = (seed >> 9) as f32 / (1u32 << 23) as f32 - 0.5;
                let t = (f * hop + i) as f32 / MODEL_SR as f32;
                0.2 * (2.0 * std::f32::consts::PI * 220.0 * t).sin() + 0.05 * n
            })
            .collect();
        let mut out = vec![0f32; hop];
        let input = ndarray::ArrayView2::from_shape((1, hop), &frame[..])?;
        let output = ndarray::ArrayViewMut2::from_shape((1, hop), &mut out[..])?;
        df.process(input, output)?;
        anyhow::ensure!(out.iter().all(|x| x.is_finite()), "model produced NaN/inf");
        energy_in += frame.iter().map(|&x| (x * x) as f64).sum::<f64>();
        energy_out += out.iter().map(|&x| (x * x) as f64).sum::<f64>();
    }
    anyhow::ensure!(energy_out > energy_in * 1e-4, "model output is silent");
    Ok(format!("self-test ok: model loaded and ran 1 s of audio in {:.0} ms", t0.elapsed().as_secs_f64() * 1000.0))
}

pub fn model_params(atten_db: f32) -> RuntimeParams {
    let mut rp = RuntimeParams::default_with_ch(1).with_atten_lim(atten_db);
    // Frames the model rates below −5 dB local SNR are treated as pure noise. CI: up to 6 dB more
    // noise removed in pauses (white 20 dB: −26.5 → −32.9 dB) with the voice, including soft
    // syllables and word endings, unchanged to within 0.1 dB.
    rp.min_db_thresh = -5.0;
    rp.max_db_erb_thresh = 30.0;
    rp.max_db_df_thresh = 30.0;
    rp
}

/// Microseconds since the first call (a monotonic clock shared by all threads).
fn clock_us() -> u64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
}

fn st(a: &AtomicU32, v: f32) {
    a.store(v.to_bits(), Ordering::Relaxed)
}
fn ld(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}

/// Calls a generic stream builder with the Rust sample type matching a device's format
/// (all formats cpal can report: 8/16/32/64-bit integers, signed/unsigned, and floats).
macro_rules! with_sample_type {
    ($fmt:expr, $f:ident ( $($arg:expr),* )) => {
        match $fmt {
            SampleFormat::F32 => $f::<f32>($($arg),*),
            SampleFormat::F64 => $f::<f64>($($arg),*),
            SampleFormat::I8 => $f::<i8>($($arg),*),
            SampleFormat::I16 => $f::<i16>($($arg),*),
            SampleFormat::I32 => $f::<i32>($($arg),*),
            SampleFormat::I64 => $f::<i64>($($arg),*),
            SampleFormat::U8 => $f::<u8>($($arg),*),
            SampleFormat::U16 => $f::<u16>($($arg),*),
            SampleFormat::U32 => $f::<u32>($($arg),*),
            SampleFormat::U64 => $f::<u64>($($arg),*),
            f => Err(anyhow!("unsupported sample format {f:?}")),
        }
    };
}

/// State shared between the GUI and the audio threads. Lock-free except `status`.
pub struct Shared {
    pub enabled: AtomicBool,
    /// Mic muted: silence is sent to the cable (hotkey Ctrl+Alt+M).
    pub muted: AtomicBool,
    atten_db: AtomicU32,
    pub gate: AtomicBool,
    pub keyboard_mode: AtomicBool,
    click_duck_db: AtomicU32,
    click_onset: AtomicU32,
    gate_thresh_db: AtomicU32,
    volume: AtomicU32,
    in_peak: AtomicU32,
    out_peak: AtomicU32,
    lsnr: AtomicU32,
    load: AtomicU32,
    gate_open: AtomicBool,
    pub underruns: AtomicU64,
    /// Audio thrown away because the queue grew far too large (should stay 0).
    pub drops: AtomicU64,
    /// Current cable buffer target (ms) — adapts to the device and to glitches.
    buffer_ms: AtomicU32,
    /// Largest request the cable's audio callback has made (samples).
    out_cb_max: AtomicU32,
    /// Largest chunk the mic has delivered at once (frames at the mic's rate). Bluetooth mics
    /// deliver 30–60 ms at a time; the cable buffer must cover the wait between chunks.
    in_cb_max: AtomicU32,
    /// Longest time between two cable callbacks (µs). A busy Windows audio engine sometimes calls
    /// late and then catches up; the buffer covers that lateness before it causes a glitch.
    out_gap_max: AtomicU32,
    /// When the cable last took audio (µs on `clock_us`), so the DSP thread can tell how much of
    /// the queue the device has "used up" since — the queue is drained in chunks, and steering
    /// on the raw sawtooth made the drift correction wobble.
    out_last_cb_us: AtomicU64,
    /// Same for the headphone monitor: (last callback µs, its size in samples).
    mon_last_cb_us: AtomicU64,
    mon_cb: AtomicU32,
    /// Counts mic callbacks (the host's watchdog notices if the mic silently stops, e.g.
    /// after sleep/resume or a USB hiccup).
    pub mic_callbacks: AtomicU64,
    /// Set when the buffer target jumps up: the output pauses once to fill to the new level
    /// immediately (instead of a slow, glitch-prone fill via drift control).
    reprime: AtomicBool,
    /// 10 ms frames where the raw mic hit full scale (distortion before any processing).
    pub clipped_frames: AtomicU64,
    pub model_ready: AtomicBool,
    /// Set by audio error callbacks (device unplugged, format changed...). GUI restarts the engine.
    pub device_error: AtomicBool,
    /// The headphone monitor's device failed (e.g. unplugged). Only the monitor is dropped:
    /// the voice keeps flowing to the cable.
    pub monitor_lost: AtomicBool,
    pub status: Mutex<String>,
    /// True while an engine is running (set by the audio host thread).
    pub running: AtomicBool,
    /// True while the host is waiting to retry a failed start.
    pub retrying: AtomicBool,
    info: Mutex<String>,
    /// Why the cable buffer is the size it is (for "Copy diagnostics").
    buffer_why: Mutex<String>,
    error: Mutex<Option<String>>,
    rec_left: AtomicU32,
    rec_total: AtomicU32,
    rec_raw: Mutex<Vec<f32>>,
    rec_clean: Mutex<Vec<f32>>,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        let s = Self {
            enabled: AtomicBool::new(true),
            muted: AtomicBool::new(false),
            atten_db: AtomicU32::new(0),
            gate: AtomicBool::new(false),
            keyboard_mode: AtomicBool::new(true),
            click_duck_db: AtomicU32::new(0),
            click_onset: AtomicU32::new(0),
            gate_thresh_db: AtomicU32::new(0),
            volume: AtomicU32::new(0),
            in_peak: AtomicU32::new(0),
            out_peak: AtomicU32::new(0),
            lsnr: AtomicU32::new(0),
            load: AtomicU32::new(0),
            gate_open: AtomicBool::new(true),
            underruns: AtomicU64::new(0),
            drops: AtomicU64::new(0),
            buffer_ms: AtomicU32::new(0),
            out_cb_max: AtomicU32::new(0),
            in_cb_max: AtomicU32::new(0),
            out_gap_max: AtomicU32::new(0),
            out_last_cb_us: AtomicU64::new(0),
            mon_last_cb_us: AtomicU64::new(0),
            mon_cb: AtomicU32::new(0),
            mic_callbacks: AtomicU64::new(0),
            reprime: AtomicBool::new(false),
            clipped_frames: AtomicU64::new(0),
            model_ready: AtomicBool::new(false),
            device_error: AtomicBool::new(false),
            monitor_lost: AtomicBool::new(false),
            status: Mutex::new(String::from("Stopped")),
            running: AtomicBool::new(false),
            retrying: AtomicBool::new(false),
            info: Mutex::new(String::new()),
            buffer_why: Mutex::new(String::new()),
            error: Mutex::new(None),
            rec_left: AtomicU32::new(0),
            rec_total: AtomicU32::new(1),
            rec_raw: Mutex::new(Vec::new()),
            rec_clean: Mutex::new(Vec::new()),
        };
        st(&s.atten_db, 100.0);
        st(&s.gate_thresh_db, 0.0);
        st(&s.volume, 1.0);
        st(&s.buffer_ms, TARGET_QUEUE_MS as f32);
        st(&s.click_duck_db, 30.0);
        st(&s.click_onset, crate::dsp::onset_from_sensitivity(0.0));
        Arc::new(s)
    }
    pub fn set_atten_db(&self, v: f32) {
        st(&self.atten_db, v)
    }
    pub fn set_gate_thresh_db(&self, v: f32) {
        st(&self.gate_thresh_db, v)
    }
    pub fn set_click_duck_db(&self, v: f32) {
        st(&self.click_duck_db, v)
    }
    /// Click sensitivity: 0 (few) ..= 1 (many) mapped to an onset sharpness.
    pub fn set_click_sensitivity(&self, x: f32) {
        st(&self.click_onset, crate::dsp::onset_from_sensitivity(x))
    }
    pub fn set_volume(&self, v: f32) {
        st(&self.volume, v)
    }
    pub fn in_peak(&self) -> f32 {
        ld(&self.in_peak)
    }
    pub fn out_peak(&self) -> f32 {
        ld(&self.out_peak)
    }
    pub fn lsnr(&self) -> f32 {
        ld(&self.lsnr)
    }
    pub fn gate_open(&self) -> bool {
        self.gate_open.load(Ordering::Relaxed)
    }
    /// Processing time / real time (0.1 = uses 10% of one core).
    pub fn load(&self) -> f32 {
        ld(&self.load)
    }
    pub fn set_status(&self, s: impl Into<String>) {
        if let Ok(mut g) = self.status.lock() {
            *g = s.into();
        }
    }
    pub fn status(&self) -> String {
        self.status.lock().map(|g| g.clone()).unwrap_or_default()
    }
    pub fn info(&self) -> String {
        self.info.lock().map(|g| g.clone()).unwrap_or_default()
    }
    pub fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|g| g.clone())
    }
    fn set_error(&self, e: Option<String>) {
        if let Ok(mut g) = self.error.lock() {
            *g = e;
        }
    }
    /// Start recording `secs` of mic input and cleaned output (48 kHz) for the voice test.
    pub fn start_recording(&self, secs: f32) {
        if let Ok(mut v) = self.rec_raw.lock() {
            v.clear();
        }
        if let Ok(mut v) = self.rec_clean.lock() {
            v.clear();
        }
        let frames = (secs * 100.0) as u32;
        self.rec_total.store(frames.max(1), Ordering::Relaxed);
        self.rec_left.store(frames, Ordering::Relaxed);
    }
    /// Some(0..1) while recording.
    pub fn recording_progress(&self) -> Option<f32> {
        let left = self.rec_left.load(Ordering::Relaxed);
        (left > 0).then(|| 1.0 - left as f32 / self.rec_total.load(Ordering::Relaxed) as f32)
    }
    pub fn has_recording(&self) -> bool {
        self.rec_left.load(Ordering::Relaxed) == 0 && self.rec_clean.lock().map(|v| !v.is_empty()).unwrap_or(false)
    }
    /// (original, cleaned) at 48 kHz, empty if nothing recorded.
    pub fn recording(&self) -> (Vec<f32>, Vec<f32>) {
        let a = self.rec_raw.lock().map(|v| v.clone()).unwrap_or_default();
        let b = self.rec_clean.lock().map(|v| v.clone()).unwrap_or_default();
        (a, b)
    }
    pub fn buffer_ms(&self) -> f32 {
        ld(&self.buffer_ms)
    }
    pub fn buffer_why(&self) -> String {
        self.buffer_why.lock().map(|g| g.clone()).unwrap_or_default()
    }
    /// Audible glitches since start (buffer ran dry or overflowed).
    pub fn glitches(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed) + self.drops.load(Ordering::Relaxed)
    }
    fn reset_meters(&self) {
        st(&self.in_peak, 0.0);
        st(&self.out_peak, 0.0);
        st(&self.lsnr, 0.0);
        st(&self.load, 0.0);
    }
}

pub fn input_names() -> Vec<String> {
    cpal::default_host()
        .input_devices()
        .map(|it| it.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

pub fn output_names() -> Vec<String> {
    cpal::default_host()
        .output_devices()
        .map(|it| it.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

pub fn default_output_name() -> Option<String> {
    cpal::default_host().default_output_device().and_then(|d| d.name().ok())
}

pub fn is_virtual_cable(name: &str) -> bool {
    let n = name.to_lowercase();
    n.contains("cable") || n.contains("voicemeeter") || n.contains("virtual")
}

/// Best guess for the virtual cable's playback side.
pub fn guess_cable_output() -> Option<String> {
    let names = output_names();
    let pick = |pat: &str| names.iter().find(|n| n.to_lowercase().contains(pat)).cloned();
    pick("cable input").or_else(|| pick("voicemeeter input")).or_else(|| pick("cable"))
}

fn find_device(inputs: bool, name: Option<&str>) -> Result<Device> {
    let host = cpal::default_host();
    if let Some(name) = name {
        let mut devs: Box<dyn Iterator<Item = Device>> = if inputs {
            Box::new(host.input_devices()?)
        } else {
            Box::new(host.output_devices()?)
        };
        if let Some(d) = devs.find(|d| d.name().map(|n| n == name).unwrap_or(false)) {
            return Ok(d);
        }
        return Err(anyhow!("device \"{name}\" is not connected"));
    }
    let d = if inputs { host.default_input_device() } else { host.default_output_device() };
    d.ok_or_else(|| anyhow!("no {} device found", if inputs { "input" } else { "output" }))
}

pub struct Engine {
    running: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    _in_stream: Stream,
    _out_stream: Stream,
    _mon_stream: Option<Stream>,
    pub info: String,
    /// Names of the devices actually opened (to notice Windows default-device changes).
    pub in_name: String,
    pub mon_name: Option<String>,
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(h) = self.worker.take() {
            h.thread().unpark();
            let _ = h.join();
        }
    }
}

struct OutSide {
    dev: Device,
    sup: cpal::SupportedStreamConfig,
    cfg: StreamConfig,
}

fn open_out(name: Option<&str>) -> Result<OutSide> {
    let dev = find_device(false, name)?;
    let sup = dev.default_output_config().context("output config")?;
    let cfg = sup.config();
    Ok(OutSide { dev, sup, cfg })
}

impl Engine {
    /// `monitor`: Some(device name or "" for system default) to also play the cleaned voice there.
    pub fn start(
        input: Option<&str>,
        output: Option<&str>,
        monitor: Option<&str>,
        shared: Arc<Shared>,
    ) -> Result<Self> {
        shared.device_error.store(false, Ordering::Relaxed);
        shared.monitor_lost.store(false, Ordering::Relaxed);
        shared.reset_meters();
        shared.out_cb_max.store(0, Ordering::Relaxed);
        shared.in_cb_max.store(0, Ordering::Relaxed);
        shared.out_gap_max.store(0, Ordering::Relaxed);
        shared.reprime.store(false, Ordering::Relaxed);
        if let Ok(mut g) = shared.buffer_why.lock() {
            g.clear();
        }

        let in_dev = find_device(true, input).context("opening microphone")?;
        let out = open_out(output).context("opening output device")?;
        let in_name = in_dev.name().unwrap_or_default();
        let out_name = out.dev.name().unwrap_or_default();
        // Never record from the cable we write to (e.g. Windows' default mic set to
        // "CABLE Output" so Discord picks it up): that is a feedback loop (echo → howl).
        {
            let n = in_name.to_lowercase();
            if n.contains("cable output") || n.contains("voicemeeter out") || (is_virtual_cable(&n) && is_virtual_cable(&out_name)) {
                return Err(anyhow!(
                    "the microphone is the virtual cable (\"{in_name}\"), which would loop your voice back. Choose your real microphone in QuietMic (or set it as the Windows default recording device)."
                ));
            }
        }

        let in_sup = in_dev.default_input_config().context("mic config")?;
        let in_cfg: StreamConfig = in_sup.config();
        let in_rate = in_cfg.sample_rate.0;
        let out_rate = out.cfg.sample_rate.0;

        // Monitoring is optional: if the headphones are missing, keep the mic working without it.
        let mut mon_warning: Option<String> = None;
        let mon = match monitor {
            Some(m) => match open_out(if m.is_empty() { None } else { Some(m) }) {
                Ok(o) if o.dev.name().ok().as_deref() == Some(out_name.as_str()) => {
                    None // monitoring into the cable itself would double the signal
                }
                Ok(o) => Some(o),
                Err(e) => {
                    mon_warning = Some(format!("\n\"Hear myself\" is off: {e:#}"));
                    None
                }
            },
            None => None,
        };

        // 1 s of headroom each way; actual latency is kept small by the output side.
        let (in_prod, in_cons) = RingBuffer::<f32>::new(in_rate as usize);
        let (out_prod, out_cons) = RingBuffer::<f32>::new(out_rate as usize);
        let (mon_prod, mon_cons, mon_rate) = match &mon {
            Some(m) => {
                let r = m.cfg.sample_rate.0;
                let (p, c) = RingBuffer::<f32>::new(r as usize);
                (Some(p), Some(c), r)
            }
            None => (None, None, MODEL_SR),
        };

        let running = Arc::new(AtomicBool::new(true));
        shared.model_ready.store(false, Ordering::Relaxed);
        shared.set_status("Loading DeepFilterNet3…");

        let worker = {
            let running = running.clone();
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("quietmic-dsp".into())
                .spawn(move || {
                    crate::platform::boost_current_thread();
                    let r = dsp_loop(in_cons, out_prod, mon_prod, in_rate, out_rate, mon_rate, &running, &shared);
                    if let Err(e) = r {
                        shared.set_status(format!("Error: {e:#}"));
                    }
                })?
        };
        let dsp_thread = worker.thread().clone();

        // From here on, if anything fails the `running` flag must be cleared so the worker exits.
        let built = (|| -> Result<(Stream, Stream, Option<Stream>)> {
            let in_stream = with_sample_type!(
                in_sup.sample_format(),
                build_input(&in_dev, &in_cfg, in_prod, dsp_thread, shared.clone())
            )?;
            let out_stream = build_output_any(&out, out_cons, true, shared.clone())?;
            let mon_stream = match (&mon, mon_cons) {
                (Some(m), Some(c)) => build_output_any(m, c, false, shared.clone()).ok(),
                _ => None,
            };
            in_stream.play()?;
            out_stream.play()?;
            if let Some(m) = &mon_stream {
                let _ = m.play();
            }
            Ok((in_stream, out_stream, mon_stream))
        })();

        let (in_stream, out_stream, mon_stream) = match built {
            Ok(s) => s,
            Err(e) => {
                running.store(false, Ordering::Relaxed);
                worker.thread().unpark();
                let _ = worker.join();
                return Err(e);
            }
        };

        let mut info = format!(
            "{} ({} Hz, {} ch)  →  {} ({} Hz, {} ch)",
            in_name, in_rate, in_cfg.channels, out_name, out_rate, out.cfg.channels
        );
        if let Some(m) = &mon {
            info.push_str(&format!("\nmonitor → {}", m.dev.name().unwrap_or_default()));
        }
        if let Some(w) = mon_warning {
            info.push_str(&w);
        }
        let mon_name = mon.as_ref().and_then(|m| m.dev.name().ok());
        Ok(Self {
            in_name,
            mon_name,
            running,
            worker: Some(worker),
            _in_stream: in_stream,
            _out_stream: out_stream,
            _mon_stream: mon_stream,
            info,
        })
    }

    /// True if a device chosen as "system default" is no longer the Windows default.
    fn default_changed(&self, cfg: &RunConfig) -> bool {
        let host = cpal::default_host();
        if cfg.input.is_none() {
            if let Some(n) = host.default_input_device().and_then(|d| d.name().ok()) {
                if n != self.in_name {
                    return true;
                }
            }
        }
        if cfg.monitor.as_deref() == Some("") {
            if let Some(n) = host.default_output_device().and_then(|d| d.name().ok()) {
                if Some(&n) != self.mon_name.as_ref() && !is_virtual_cable(&n) {
                    return true;
                }
            }
        }
        false
    }

    /// False once the DSP thread has exited (model failed to load, etc.).
    /// Stop the headphone monitor only (its device went away). Forgetting its name makes
    /// `default_changed` reattach it as soon as Windows has default speakers again.
    pub fn drop_monitor(&mut self) {
        self._mon_stream = None;
        self.mon_name = None;
    }

    pub fn is_alive(&self) -> bool {
        self.worker.as_ref().map(|w| !w.is_finished()).unwrap_or(false)
    }
}

fn build_input<T>(
    dev: &Device,
    cfg: &StreamConfig,
    mut prod: Producer<f32>,
    dsp: Thread,
    shared: Arc<Shared>,
) -> Result<Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let ch = (cfg.channels as usize).max(1);
    let err_shared = shared.clone();
    // Multi-channel mics → mono (live channels averaged, dead ones left out; see ChannelMixer).
    let mut mixer = ChannelMixer::new(ch);
    let used = mixer.channels();
    let mut fbuf = [0f32; ChannelMixer::MAX_CH];
    let alive = shared.clone();
    let stream = dev.build_input_stream(
        cfg,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            if ch > 1 {
                mixer.begin_block();
                for frame in data.chunks_exact(ch) {
                    for (b, &x) in fbuf.iter_mut().zip(frame.iter().take(used)) {
                        *b = f32::from_sample(x);
                    }
                    mixer.accumulate(&fbuf[..used]);
                }
                mixer.end_block();
            }
            // chunks_exact skips a (malformed) partial frame at the end of a buffer.
            for frame in data.chunks_exact(ch) {
                let v = if ch > 1 {
                    for (b, &x) in fbuf.iter_mut().zip(frame.iter().take(used)) {
                        *b = f32::from_sample(x);
                    }
                    mixer.mix(&fbuf[..used])
                } else {
                    f32::from_sample(frame[0])
                };
                if prod.push(v).is_err() {
                    break; // DSP thread stalled; drop rather than block the audio thread
                }
            }
            alive.in_cb_max.fetch_max((data.len() / ch) as u32, Ordering::Relaxed);
            dsp.unpark(); // wake the DSP thread immediately (no 15 ms Windows sleep granularity)
            alive.mic_callbacks.fetch_add(1, Ordering::Relaxed);
        },
        move |e| {
            err_shared.set_status(format!("Mic error: {e}"));
            err_shared.device_error.store(true, Ordering::Relaxed);
        },
        None,
    )?;
    Ok(stream)
}

/// The output device callback's logic (shared by the real device stream and the tests).
pub(crate) struct OutputState {
    primed: bool,
    /// Samples left in the fade-in after (re)starting.
    fade_in: usize,
    /// After an emergency trim: the audio that would have played next, crossfaded into the
    /// audio after the cut (fixed size: no allocation in the device callback).
    xf: [f32; 128],
    xf_len: usize,
    xf_pos: usize,
    last_cb: Option<Instant>,
}

impl Default for OutputState {
    fn default() -> Self {
        Self { primed: false, fade_in: 0, xf: [0.0; 128], xf_len: 0, xf_pos: 0, last_cb: None }
    }
}

impl OutputState {
    /// Fills `out` (mono) from the queue. Counts underruns/drops on the main output.
    ///
    /// Starting, pausing to refill (re-prime) and running dry all happen inside 2 ms fades: a
    /// hard cut from voice to silence is what makes a glitch sound like a crackle.
    pub(crate) fn fill(&mut self, cons: &mut Consumer<f32>, out: &mut [f32], rate: usize, main: bool, shared: &Shared) {
        let needed = out.len();
        let ramp = (rate / 500).max(8);
        let mut stop_now = false;
        if main {
            shared.out_cb_max.fetch_max(needed as u32, Ordering::Relaxed);
            let now = Instant::now();
            if let Some(t) = self.last_cb {
                let us = now.duration_since(t).as_micros().min(u32::MAX as u128) as u32;
                shared.out_gap_max.fetch_max(us, Ordering::Relaxed);
            }
            self.last_cb = Some(now);
            shared.out_last_cb_us.store(clock_us(), Ordering::Relaxed);
            if shared.reprime.swap(false, Ordering::Relaxed) && self.primed {
                stop_now = true;
            }
        } else {
            shared.mon_last_cb_us.store(clock_us(), Ordering::Relaxed);
            shared.mon_cb.store(needed as u32, Ordering::Relaxed);
        }
        let queued = cons.slots();
        // Start (or restart after running dry) only once ~3/4 of the target is queued, and at
        // least one full request, so a device that asks for big chunks never starves.
        let target = ld(&shared.buffer_ms).max(10.0) as usize;
        let prebuffer = (target * 3 / 4 * rate / 1000).max(needed);
        let max_queue = (target * 4).max(200) * rate / 1000;
        if queued > max_queue + needed {
            // Emergency only (e.g. after a long stall): drop back to the normal level, with a
            // short crossfade over the cut.
            let drop_n = queued - max_queue / 6;
            self.xf_len = 0;
            self.xf_pos = 0;
            if self.primed {
                let k = ramp.min(self.xf.len()).min(drop_n);
                for slot in self.xf.iter_mut().take(k) {
                    *slot = cons.pop().unwrap_or(0.0);
                }
                self.xf_len = k;
            }
            if let Ok(c) = cons.read_chunk(drop_n - self.xf_len) {
                c.commit_all();
            }
            if main {
                shared.drops.fetch_add(1, Ordering::Relaxed);
            }
        }
        if !self.primed && cons.slots() >= prebuffer {
            self.primed = true;
            self.fade_in = ramp;
        }
        // Where this callback has to stop playing: (fade start, stop index).
        let mut stop: Option<(usize, usize)> = None;
        if self.primed {
            let avail = cons.slots();
            if stop_now {
                // Pause to refill: fade out on audio we have; the rest stays queued.
                let len = ramp.min(avail).min(needed);
                stop = Some((0, len));
            } else if avail < needed {
                // Running dry: fade out over the last of the audio.
                let len = ramp.min(avail);
                stop = Some((avail - len, avail));
                if main {
                    shared.underruns.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        for (i, o) in out.iter_mut().enumerate() {
            if !self.primed {
                *o = 0.0;
                continue;
            }
            if let Some((_, end)) = stop {
                if i >= end {
                    self.primed = false;
                    *o = 0.0;
                    continue;
                }
            }
            let mut s = cons.pop().unwrap_or(0.0);
            if let Some((from, end)) = stop {
                if i >= from {
                    s *= (end - i - 1) as f32 / (end - from) as f32;
                }
            }
            if self.xf_pos < self.xf_len {
                let g = (self.xf_pos + 1) as f32 / (self.xf_len + 1) as f32;
                s = s * g + self.xf[self.xf_pos] * (1.0 - g);
                self.xf_pos += 1;
            }
            if self.fade_in > 0 {
                s *= 1.0 - self.fade_in as f32 / ramp as f32;
                self.fade_in -= 1;
            }
            *o = s;
        }
        if let Some((_, end)) = stop {
            if end >= needed {
                self.primed = false;
            }
        }
    }
}

fn build_output_any(o: &OutSide, cons: Consumer<f32>, main: bool, shared: Arc<Shared>) -> Result<Stream> {
    let rate = o.cfg.sample_rate.0 as usize;
    // The queue is held near the (adaptive) buffer target by drift control in the DSP thread; no
    // audio is ever cut for that. Only after a real stall do we drop audio.
    with_sample_type!(o.sup.sample_format(), build_output(&o.dev, &o.cfg, cons, rate, main, shared))
}

fn build_output<T>(
    dev: &Device,
    cfg: &StreamConfig,
    mut cons: Consumer<f32>,
    rate: usize,
    main: bool,
    shared: Arc<Shared>,
) -> Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let ch = (cfg.channels as usize).max(1);
    let err_shared = shared.clone();
    let mut state = OutputState::default();
    let mut mono: Vec<f32> = Vec::with_capacity(8192);
    let stream = dev.build_output_stream(
        cfg,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            let frames = data.len() / ch;
            mono.resize(frames, 0.0);
            state.fill(&mut cons, &mut mono, rate, main, &shared);
            for (frame, &s) in data.chunks_mut(ch).zip(mono.iter()) {
                let v = T::from_sample(s);
                for x in frame.iter_mut() {
                    *x = v;
                }
            }
        },
        move |e| {
            if main {
                err_shared.set_status(format!("Output error: {e}"));
                err_shared.device_error.store(true, Ordering::Relaxed);
            } else {
                err_shared.monitor_lost.store(true, Ordering::Relaxed);
            }
        },
        None,
    )?;
    Ok(stream)
}

fn push_all(p: &mut Producer<f32>, buf: &[f32]) {
    let n = p.slots().min(buf.len());
    if n == 0 {
        return;
    }
    if let Ok(mut chunk) = p.write_chunk(n) {
        let (a, b) = chunk.as_mut_slices();
        let la = a.len();
        a.copy_from_slice(&buf[..la]);
        b.copy_from_slice(&buf[la..n]);
        chunk.commit_all();
    }
}

#[allow(clippy::too_many_arguments)]
fn dsp_loop(
    mut in_cons: Consumer<f32>,
    mut out_prod: Producer<f32>,
    mut mon_prod: Option<Producer<f32>>,
    in_rate: u32,
    out_rate: u32,
    mon_rate: u32,
    running: &AtomicBool,
    shared: &Shared,
) -> Result<()> {
    let mut atten = ld(&shared.atten_db);
    let rp = model_params(atten);
    let mut df = DfTract::new(DfParams::default(), &rp).context("loading DeepFilterNet3 model")?;
    let hop = df.hop_size;
    let frame_secs = hop as f32 / MODEL_SR as f32;

    let mut rs_in = Resampler::new(in_rate, MODEL_SR);
    let mut rs_out = Resampler::new(MODEL_SR, out_rate);
    let mut rs_mon = Resampler::new(MODEL_SR, mon_rate);
    // The mic and the cable have independent clocks: nudge the output ratio instead of
    // dropping/inserting audio, which is what made voices sound "robotic".
    let mut drift_out = DriftControl::new(TARGET_QUEUE_MS, out_rate);
    let mut drift_mon = DriftControl::new(TARGET_QUEUE_MS, mon_rate);
    // Adaptive buffer: sized to the cable's callback size, grown on every glitch, slowly shrunk
    // back after a quiet minute (like a call app's jitter buffer).
    let mut extra_ms = 0.0f64;
    let mut seen_underruns = shared.underruns.load(Ordering::Relaxed);
    let mut last_glitch_note: Option<Instant> = None;
    // Start from the base buffer size: the output callbacks size their pre-buffer from this,
    // and a value left over from the previous session (e.g. 105 ms for a Bluetooth mic, or 0
    // before the first one) made them wait far too long — or far too little — to start.
    st(&shared.buffer_ms, TARGET_QUEUE_MS as f32);
    let loop_start = Instant::now();
    let mut seen_drops = shared.drops.load(Ordering::Relaxed);
    let mut last_drift = Instant::now();
    let mut calm_since = Instant::now();
    let mut last_target = TARGET_QUEUE_MS;
    // Callback size = the largest request of the last ~30 s (6 windows of 5 s), so one odd
    // oversized request doesn't keep the delay high forever.
    let mut cb_windows: std::collections::VecDeque<u32> = std::collections::VecDeque::with_capacity(7);
    let mut cb_window_start = Instant::now();
    let mut in_windows: std::collections::VecDeque<u32> = std::collections::VecDeque::with_capacity(7);
    let mut gap_windows: std::collections::VecDeque<u32> = std::collections::VecDeque::with_capacity(7);
    // Ring capacities as created in Engine::start (1 s each).
    let out_cap = out_rate as usize;
    let mon_cap = mon_rate as usize;
    let mut raw: Vec<f32> = Vec::with_capacity(8192);
    let mut pending: Vec<f32> = Vec::with_capacity(8192);
    let mut enhanced = vec![0f32; hop];
    let mut out_buf: Vec<f32> = Vec::with_capacity(8192);
    let mut mon_buf: Vec<f32> = Vec::with_capacity(8192);

    let mut gate = Gate::new(frame_secs);
    let mut guard = ClickGuard::new(hop, MODEL_SR as f32);
    let mut pre = PreDeclick::new(MODEL_SR as f32);
    let mut declicked = vec![0f32; hop];
    let mut bypass_line: std::collections::VecDeque<f32> = std::iter::repeat(0.0).take(crate::dsp::DF_DELAY).collect();
    let mut bypass = vec![0f32; hop];
    let mut mix = if shared.enabled.load(Ordering::Relaxed) { 1.0f32 } else { 0.0 };
    let mut kb_was = shared.keyboard_mode.load(Ordering::Relaxed);
    // Keyboard mode adds delay (declicker + look-ahead), so switching it moves the audio in
    // time. Switch inside a short fade instead of letting the jump click: fade out over one
    // frame in the old mode, switch, stay silent until the jump has passed through the model
    // and the new mode's delay lines have filled (40–80 ms), fade in.
    let mut kb_switch_to: Option<bool> = None;
    let mut sw_hold = 0usize;
    let mut sw_gain = 1.0f32;
    let mut limiter = Limiter::new();
    let mut mute_gain = 1.0f32;
    let mut load_avg = 0.0f32;

    // Throw away whatever piled up while the model was loading.
    let backlog = in_cons.slots();
    if let Ok(c) = in_cons.read_chunk(backlog) {
        c.commit_all();
    }

    shared.model_ready.store(true, Ordering::Relaxed);
    shared.set_status("Running");

    while running.load(Ordering::Relaxed) {
        let n = in_cons.slots();
        if n == 0 {
            // Woken by the mic callback; timeout is only a safety net.
            std::thread::park_timeout(Duration::from_millis(20));
            continue;
        }
        if let Ok(chunk) = in_cons.read_chunk(n) {
            let (a, b) = chunk.as_slices();
            raw.extend_from_slice(a);
            raw.extend_from_slice(b);
            chunk.commit_all();
        }
        // A glitching driver can deliver NaN/inf; one would poison the model's memory for good.
        for v in raw.iter_mut() {
            if !v.is_finite() {
                *v = 0.0;
            }
        }
        rs_in.process(&raw, &mut pending);
        raw.clear();

        let mut start = 0;
        while pending.len() - start >= hop {
            let frame = &pending[start..start + hop];
            start += hop;

            let want = ld(&shared.atten_db);
            if (want - atten).abs() > 0.01 {
                df.set_atten_lim(want);
                atten = want;
            }
            let enabled = shared.enabled.load(Ordering::Relaxed);

            let in_pk = frame.iter().fold(0f32, |m, s| m.max(s.abs()));
            if in_pk >= 0.985 {
                shared.clipped_frames.fetch_add(1, Ordering::Relaxed);
            }
            // Keyboard mode = remove clicks before the model + look-ahead voice gate after it.
            // Its delay stays in place even while suppression is off, so toggling never jumps.
            let kb_req = shared.keyboard_mode.load(Ordering::Relaxed);
            if kb_req != kb_was && kb_switch_to.is_none() && sw_hold == 0 {
                kb_switch_to = Some(kb_req);
            }
            let kb = kb_was; // this frame still uses the current mode
            let t0 = Instant::now();
            let model_in: &[f32] = if kb {
                // Always active: CI showed gating it on detected speech lets word-initial clicks through.
                pre.process(frame, &mut declicked, ld(&shared.click_onset), ld(&shared.click_duck_db), enabled);
                &declicked
            } else {
                frame
            };
            // Always run the model so its internal state stays warm: toggling ON is instant.
            let noisy = ArrayView2::from_shape((1, hop), model_in)?;
            let enh = ArrayViewMut2::from_shape((1, hop), &mut enhanced[..])?;
            let mut lsnr = df.process(noisy, enh)?;
            if !lsnr.is_finite() || enhanced.iter().any(|v| !v.is_finite()) {
                // Never happens with sane input, but if the model's state ever breaks, start it
                // fresh instead of sending noise/NaN to the call until QuietMic is restarted.
                crate::platform::log("model produced invalid output; restarting it");
                df = DfTract::new(DfParams::default(), &model_params(atten)).context("reloading DeepFilterNet3 model")?;
                enhanced.iter_mut().for_each(|v| *v = 0.0);
                lsnr = -15.0;
            }
            // Bypass = the model's input delayed by the model's own delay, so ON/OFF line up in
            // time; switching crossfades over one 10 ms frame (no stutter on the hotkey).
            bypass_line.extend(model_in.iter().copied());
            for (b, v) in bypass.iter_mut().zip(bypass_line.drain(..hop)) {
                *b = v;
            }
            let mix_target = if enabled { 1.0 } else { 0.0 };
            if mix != mix_target || mix_target == 0.0 {
                let n = hop as f32;
                for (i, (e, b)) in enhanced.iter_mut().zip(bypass.iter()).enumerate() {
                    let m = mix + (mix_target - mix) * (i as f32 / n);
                    *e = *e * m + *b * (1.0 - m);
                }
                mix = mix_target;
            }
            let load = t0.elapsed().as_secs_f32() / frame_secs;
            load_avg = load_avg * 0.95 + load * 0.05;

            // Optional gate: fully mutes when the model hears no speech (Krisp-like dead air).
            let thresh = ld(&shared.gate_thresh_db);
            let open = if kb {
                // While suppression is off the gate is held open (lsnr = +99) but its delay is kept.
                guard.process(&mut enhanced, frame, if enabled { lsnr } else { 99.0 }, thresh, 0.0, ld(&shared.click_onset))
            } else {
                let gate_on = enabled && shared.gate.load(Ordering::Relaxed);
                gate.process(&mut enhanced, lsnr, gate_on, thresh)
            };
            limiter.process(&mut enhanced, ld(&shared.volume));
            if let Some(new_kb) = kb_switch_to.take() {
                let n = enhanced.len() as f32;
                for (i, s) in enhanced.iter_mut().enumerate() {
                    *s *= sw_gain * (1.0 - i as f32 / n);
                }
                guard.reset();
                pre = PreDeclick::new(MODEL_SR as f32);
                kb_was = new_kb;
                // The jump in time reaches the output only after the model's own delay (plus, when
                // switching on, the declicker and look-ahead filling up): stay silent until then.
                let extra = if new_kb { crate::dsp::PRE_DELAY + crate::dsp::keyboard_delay(hop) } else { 0 };
                sw_hold = (crate::dsp::DF_DELAY + extra).div_ceil(hop) + 1;
                sw_gain = 0.0;
            } else if sw_hold > 0 {
                enhanced.iter_mut().for_each(|s| *s = 0.0);
                sw_hold -= 1;
            } else if sw_gain < 1.0 {
                let n = enhanced.len() as f32;
                for (i, s) in enhanced.iter_mut().enumerate() {
                    *s *= i as f32 / n;
                }
                sw_gain = 1.0;
            }
            // Mute with a short fade so it doesn't click.
            let mute_target = if shared.muted.load(Ordering::Relaxed) { 0.0 } else { 1.0 };
            if mute_gain != mute_target || mute_target == 0.0 {
                let n = enhanced.len() as f32;
                for (i, s) in enhanced.iter_mut().enumerate() {
                    let g = mute_gain + (mute_target - mute_gain) * (i as f32 / n);
                    *s *= g;
                }
                mute_gain = mute_target;
            }
            if shared.rec_left.load(Ordering::Relaxed) > 0 {
                if let (Ok(mut a), Ok(mut b)) = (shared.rec_raw.try_lock(), shared.rec_clean.try_lock()) {
                    a.extend_from_slice(frame);
                    b.extend_from_slice(&enhanced);
                }
                shared.rec_left.fetch_sub(1, Ordering::Relaxed);
            }

            let out_pk = enhanced.iter().fold(0f32, |m, s| m.max(s.abs()));
            st(&shared.in_peak, in_pk);
            st(&shared.out_peak, out_pk);
            st(&shared.lsnr, lsnr);
            st(&shared.load, load_avg);
            shared.gate_open.store(open, Ordering::Relaxed);

            rs_out.process(&enhanced, &mut out_buf);
            if mon_prod.is_some() {
                rs_mon.process(&enhanced, &mut mon_buf);
            }
        }
        pending.drain(..start);

        // --- adaptive buffer target
        if cb_window_start.elapsed() >= Duration::from_secs(5) {
            cb_windows.push_back(shared.out_cb_max.swap(0, Ordering::Relaxed));
            in_windows.push_back(shared.in_cb_max.swap(0, Ordering::Relaxed));
            if in_windows.len() > 6 {
                in_windows.pop_front();
            }
            gap_windows.push_back(shared.out_gap_max.swap(0, Ordering::Relaxed));
            if gap_windows.len() > 6 {
                gap_windows.pop_front();
            }
            if cb_windows.len() > 6 {
                cb_windows.pop_front();
            }
            cb_window_start = Instant::now();
        }
        let cb_samples = cb_windows.iter().copied().chain([shared.out_cb_max.load(Ordering::Relaxed)]).max().unwrap_or(0);
        let cb_ms = cb_samples as f64 * 1000.0 / out_rate as f64;
        let in_samples = in_windows.iter().copied().chain([shared.in_cb_max.load(Ordering::Relaxed)]).max().unwrap_or(0);
        let in_ms = in_samples as f64 * 1000.0 / in_rate as f64;
        let gap_us = gap_windows.iter().copied().chain([shared.out_gap_max.load(Ordering::Relaxed)]).max().unwrap_or(0);
        // Lateness beyond normal scheduling noise (3 ms), capped (a sleep/resume isn't jitter).
        let late_ms = (gap_us as f64 / 1000.0 - cb_ms - 3.0).clamp(0.0, 100.0);
        let d = shared.drops.load(Ordering::Relaxed);
        if d != seen_drops {
            seen_drops = d;
            drift_out.reset_integral();
            drift_mon.reset_integral();
        }
        let u = shared.underruns.load(Ordering::Relaxed);
        if u > seen_underruns {
            seen_underruns = u;
            // Context for the log (rate-limited): when in the session, how big the buffer was,
            // and what the cable/mic were doing — so a report says *why* it glitched.
            if last_glitch_note.map_or(true, |t: Instant| t.elapsed() >= Duration::from_secs(10)) {
                last_glitch_note = Some(Instant::now());
                crate::platform::log(&format!(
                    "glitch {:.1} s after start: buffer target {last_target:.0} ms, queued {:.0} ms; cable {cb_ms:.0} ms/call (up to {late_ms:.0} ms late), mic {in_ms:.0} ms/chunk; DSP load {:.0}%",
                    loop_start.elapsed().as_secs_f32(),
                    (out_cap - out_prod.slots()) as f64 * 1000.0 / out_rate as f64,
                    load_avg * 100.0
                ));
            }
            extra_ms = (extra_ms + 15.0).min(150.0);
            calm_since = Instant::now();
        } else if extra_ms > 0.0 && calm_since.elapsed() >= Duration::from_secs(60) {
            extra_ms = (extra_ms - 5.0).max(0.0);
            calm_since = Instant::now();
        }
        // Also cover the gap between the mic's chunks (normal mics: 10 ms, Bluetooth: up to 60).
        // (Offline simulation: a 60 ms-chunk Bluetooth mic needs ~105 ms; normal mics stay at 30.)
        let in_need = in_ms + cb_ms + 10.0 + (in_ms - 10.0).max(0.0) * 0.5;
        let target = TARGET_QUEUE_MS.max(cb_ms * 1.5 + 10.0 + late_ms).max(in_need) + extra_ms;
        if (target - last_target).abs() >= 1.0 {
            if target > last_target + 10.0 && u == seen_underruns && extra_ms == 0.0 {
                // Size-driven jump (not a glitch): fill up right away with one short pause.
                shared.reprime.store(true, Ordering::Relaxed);
            }
            if target > last_target + 4.0 {
                crate::platform::log(&format!(
                    "cable buffer → {target:.0} ms (cable asks for {cb_ms:.0} ms at a time, mic delivers {in_ms:.0} ms at a time, cable up to {late_ms:.0} ms late; +{extra_ms:.0} ms after glitches)"
                ));
            }
            if let Ok(mut g) = shared.buffer_why.try_lock() {
                *g = format!("cable calls every {cb_ms:.0} ms (up to {late_ms:.0} ms late), mic delivers {in_ms:.0} ms at a time, +{extra_ms:.0} ms after glitches");
            }
            drift_out.set_target(target, out_rate);
            drift_mon.set_target(target, mon_rate);
            st(&shared.buffer_ms, target as f32);
            last_target = target;
        }

        push_all(&mut out_prod, &out_buf);
        out_buf.clear();
        let now = Instant::now();
        let dt = now.duration_since(last_drift).as_secs_f64();
        last_drift = now;
        // The queue as if the device drained it smoothly: minus what it has played since its last
        // callback (capped: if callbacks stop, don't extrapolate).
        let since = clock_us().saturating_sub(shared.out_last_cb_us.load(Ordering::Relaxed)) as f64 / 1e6;
        let played = (since.min(cb_ms * 2.0 / 1000.0) * out_rate as f64) as usize;
        // (+ half a callback, so the average level — and the delay — stay where they were.)
        let queued = (out_cap - out_prod.slots() + cb_samples as usize / 2).saturating_sub(played);
        rs_out.set_scale(drift_out.update_dt(queued, dt));
        if let Some(p) = mon_prod.as_mut() {
            push_all(p, &mon_buf);
            mon_buf.clear();
            let mcb = shared.mon_cb.load(Ordering::Relaxed) as f64;
            let since = clock_us().saturating_sub(shared.mon_last_cb_us.load(Ordering::Relaxed)) as f64 / 1e6;
            let played = (since * mon_rate as f64).min(mcb * 2.0) as usize;
            let level = (mon_cap - p.slots() + mcb as usize / 2).saturating_sub(played);
            rs_mon.set_scale(drift_mon.update_dt(level, dt));
        }
    }
    shared.set_status("Stopped");
    Ok(())
}


/// A voice-test clip being played. Drop it to stop; `finished()` turns true at the end.
pub struct ClipPlayer {
    _stream: Stream,
    done: Arc<AtomicBool>,
}

impl ClipPlayer {
    pub fn finished(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }
}

/// Plays a 48 kHz clip once on an output device (None = system default).
pub fn play_clip(device: Option<&str>, clip_48k: &[f32]) -> Result<ClipPlayer> {
    let o = open_out(device).context("opening playback device")?;
    let mut rs = Resampler::new(MODEL_SR, o.cfg.sample_rate.0);
    let mut data = Vec::with_capacity(clip_48k.len() * 2);
    rs.process(clip_48k, &mut data);
    let data = Arc::new(data);
    let done = Arc::new(AtomicBool::new(false));
    let stream = with_sample_type!(o.sup.sample_format(), clip_stream(&o, data, done.clone()))?;
    stream.play()?;
    Ok(ClipPlayer { _stream: stream, done })
}

fn clip_stream<T>(o: &OutSide, data: Arc<Vec<f32>>, done: Arc<AtomicBool>) -> Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let ch = (o.cfg.channels as usize).max(1);
    let mut pos = 0usize;
    let stream = o.dev.build_output_stream(
        &o.cfg,
        move |out: &mut [T], _: &cpal::OutputCallbackInfo| {
            for frame in out.chunks_mut(ch) {
                let s = data.get(pos).copied().unwrap_or(0.0);
                pos += 1;
                if pos >= data.len() {
                    done.store(true, Ordering::Relaxed);
                }
                let v = T::from_sample(s);
                for x in frame.iter_mut() {
                    *x = v;
                }
            }
        },
        |_e| {},
        None,
    )?;
    Ok(stream)
}

/// Short two-tone cue for mute (falling) / unmute (rising), like Discord's, played on the
/// default speakers/headphones from a short-lived thread (works while the window is hidden).
pub fn play_mute_cue(muted: bool) {
    std::thread::spawn(move || {
        let (f1, f2) = if muted { (660.0f32, 440.0) } else { (440.0, 660.0) };
        let mut clip = Vec::with_capacity(9_600);
        for (k, f) in [f1, f2].into_iter().enumerate() {
            for i in 0..3_840 {
                // 80 ms tone with 5 ms fades
                let fade = (i.min(3_839 - i) as f32 / 240.0).min(1.0);
                clip.push(0.18 * fade * (2.0 * std::f32::consts::PI * f * i as f32 / 48_000.0).sin());
            }
            if k == 0 {
                clip.extend(std::iter::repeat(0.0).take(960));
            }
        }
        // Never into the virtual cable: if the Windows default output is the cable, stay silent.
        if default_output_name().map_or(true, |n| is_virtual_cable(&n)) {
            return;
        }
        if let Ok(p) = play_clip(None, &clip) {
            let t0 = Instant::now();
            while !p.finished() && t0.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_millis(80)); // let the device buffer drain
        }
    });
}

/// Writes a mono 16-bit PCM WAV (no extra crates).
pub fn write_wav16(path: &std::path::Path, samples: &[f32], rate: u32) -> std::io::Result<()> {
    let mut b: Vec<u8> = Vec::with_capacity(44 + samples.len() * 2);
    let data_len = (samples.len() * 2) as u32;
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes()); // PCM
    b.extend_from_slice(&1u16.to_le_bytes()); // mono
    b.extend_from_slice(&rate.to_le_bytes());
    b.extend_from_slice(&(rate * 2).to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for &s in samples {
        b.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    std::fs::write(path, b)
}

/// Approximate end-to-end delay added by QuietMic (ms), excluding the devices' own buffers.
pub fn latency_ms(keyboard_mode: bool, buffer_ms: f32) -> f32 {
    let model = crate::dsp::DF_DELAY as f32 / 48.0;
    let kb = if keyboard_mode {
        (crate::dsp::keyboard_delay(480) + crate::dsp::PRE_DELAY) as f32 / 48.0
    } else {
        0.0
    };
    // + the mic driver's chunk and collecting a full model frame (~15 ms together), + ~10 ms in
    // the cable's own output buffer. (Offline simulation measured the data path within a few ms
    // of this, with and without keyboard mode.)
    model + kb + buffer_ms + 25.0
}


/// Mic watchdog decision logic (pure, unit-tested): notices when the mic stops delivering
/// audio without any error (sleep/resume, USB hiccup, Windows privacy block).
pub(crate) struct MicWatchdog {
    seen: Option<(u64, Instant)>,
    pub strikes: u32,
}

#[derive(Debug, PartialEq)]
pub(crate) enum WatchdogVerdict {
    Ok,
    /// Silent for 3 s: reconnect. `hint` = many strikes in a row (probably blocked by Windows).
    Stalled { first: bool, hint: bool },
}

impl MicWatchdog {
    pub(crate) fn new() -> Self {
        Self { seen: None, strikes: 0 }
    }

    /// `active` = an engine is running with the model loaded; `count` = mic callbacks so far.
    pub(crate) fn tick(&mut self, active: bool, count: u64, now: Instant) -> WatchdogVerdict {
        if !active {
            self.seen = None;
            return WatchdogVerdict::Ok;
        }
        match self.seen {
            Some((c, _)) if c != count => {
                self.strikes = 0; // audio is flowing
                self.seen = Some((count, now));
            }
            None => self.seen = Some((count, now)),
            Some((_, since)) if now.duration_since(since) >= Duration::from_secs(3) => {
                self.strikes += 1;
                self.seen = None;
                return WatchdogVerdict::Stalled { first: self.strikes == 1, hint: self.strikes >= 3 };
            }
            _ => {}
        }
        WatchdogVerdict::Ok
    }
}

/// What the audio host should run.
#[derive(Clone, PartialEq)]
pub struct RunConfig {
    pub input: Option<String>,
    pub output: Option<String>,
    /// Some("") = monitor on default speakers.
    pub monitor: Option<String>,
}

enum HostCmd {
    Run(RunConfig),
    Stop,
}

/// Owns the audio engine on its own thread, so starting, stopping and auto-reconnecting keep
/// working while the window is hidden in the tray (when the UI isn't redrawing).
pub struct AudioHost {
    tx: std::sync::mpsc::Sender<HostCmd>,
}

impl AudioHost {
    pub fn spawn(shared: Arc<Shared>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<HostCmd>();
        std::thread::Builder::new()
            .name("quietmic-host".into())
            .spawn(move || host_loop(rx, shared))
            .expect("spawn audio host");
        Self { tx }
    }
    pub fn run(&self, cfg: RunConfig) {
        let _ = self.tx.send(HostCmd::Run(cfg));
    }
    pub fn stop(&self) {
        let _ = self.tx.send(HostCmd::Stop);
    }
}

fn host_loop(rx: std::sync::mpsc::Receiver<HostCmd>, shared: Arc<Shared>) {
    use std::sync::mpsc::RecvTimeoutError;
    let mut engine: Option<Engine> = None;
    let mut cfg: Option<RunConfig> = None;
    let mut retry_at: Option<Instant> = None;
    let mut tick: u32 = 0;
    let mut watchdog = MicWatchdog::new();
    let mut logged_glitches = 0u64;
    // Option instead of `now - 10 min`: that subtraction can panic right after Windows boots.
    let mut last_glitch_log: Option<Instant> = None;
    let mut last_load_log: Option<Instant> = None;

    let last_fail: std::cell::RefCell<String> = std::cell::RefCell::new(String::new());
    // Failed starts in a row: retry quickly at first (a USB mic re-appears within a second or
    // two after a hiccup), then every 3 s.
    let fails: std::cell::Cell<u32> = std::cell::Cell::new(0);
    let try_start = |cfg: &RunConfig, engine: &mut Option<Engine>, retry_at: &mut Option<Instant>| {
        *engine = None;
        match Engine::start(cfg.input.as_deref(), cfg.output.as_deref(), cfg.monitor.as_deref(), shared.clone()) {
            Ok(e) => {
                last_fail.borrow_mut().clear();
                fails.set(0);
                crate::platform::log(&format!("started: {}", e.info.replace('\n', " | ")));
                if let Ok(mut g) = shared.info.lock() {
                    *g = e.info.clone();
                }
                shared.set_error(None);
                *engine = Some(e);
                *retry_at = None;
            }
            Err(e) => {
                // Only log when the reason changes.
                let msg = format!("{e:#}");
                if *last_fail.borrow() != msg {
                    crate::platform::log(&format!("start failed (retrying): {msg}"));
                    *last_fail.borrow_mut() = msg;
                }
                shared.set_error(Some(format!("{e:#}")));
                shared.set_status("Waiting for device…");
                let n = fails.get();
                fails.set(n + 1);
                let wait = [0.5, 1.0, 2.0].get(n as usize).copied().unwrap_or(3.0);
                *retry_at = Some(Instant::now() + Duration::from_secs_f32(wait));
            }
        }
    };

    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(HostCmd::Run(c)) => {
                cfg = Some(c.clone());
                try_start(&c, &mut engine, &mut retry_at);
            }
            Ok(HostCmd::Stop) => {
                crate::platform::log(&format!("stopped by user; glitches {}", shared.glitches()));
                cfg = None;
                engine = None;
                retry_at = None;
                shared.set_error(None);
                shared.set_status("Stopped");
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // Supervise: recover from unplugged/changed devices and failed starts (e.g. at login,
        // when audio devices appear a few seconds after the app).
        if let Some(c) = &cfg {
            let dead = match &engine {
                Some(e) => !e.is_alive() || shared.device_error.load(Ordering::Relaxed),
                None => false,
            };
            tick = tick.wrapping_add(1);
            // Every ~2 s: follow Windows default-device changes for "System default" choices.
            if !dead && tick % 8 == 0 && engine.as_ref().map_or(false, |e| e.default_changed(c)) {
                crate::platform::log("Windows default device changed: switching");
                let c = c.clone();
                try_start(&c, &mut engine, &mut retry_at);
            }
            if shared.monitor_lost.swap(false, Ordering::Relaxed) {
                if let Some(e) = engine.as_mut() {
                    crate::platform::log("headphone monitor device failed; voice keeps going to the cable");
                    e.drop_monitor();
                }
            }
            // Watchdog: the mic silently stopped (no callbacks for 3 s) → reconnect.
            let mut dead = dead;
            let active = engine.is_some() && shared.model_ready.load(Ordering::Relaxed);
            if let WatchdogVerdict::Stalled { first, hint } =
                watchdog.tick(active, shared.mic_callbacks.load(Ordering::Relaxed), Instant::now())
            {
                if first {
                    crate::platform::log("mic delivered no audio for 3 s (sleep/resume or USB hiccup?): reconnecting");
                }
                if hint {
                    if watchdog.strikes == 3 {
                        crate::platform::log("mic still silent after 3 reconnects: Windows may be blocking microphone access");
                    }
                    shared.set_status(
                        "Microphone sends no audio. Check Windows Settings → Privacy & security → Microphone (allow desktop apps), or pick another mic",
                    );
                } else {
                    shared.set_status("Microphone stopped responding");
                }
                dead = true;
            }
            if dead {
                let st = shared.status();
                crate::platform::log(&format!(
                    "engine stopped ({st}); glitches so far {}; reconnecting",
                    shared.glitches()
                ));
                engine = None; // (its DSP thread says "Stopped" on the way out)
                shared.set_status("Reconnecting…");
                shared.set_error(Some(format!("{st} — reconnecting…")));
                retry_at = Some(Instant::now() + Duration::from_millis(500));
            }
            if engine.is_none() && retry_at.map_or(false, |t| Instant::now() >= t) {
                let c = c.clone();
                try_start(&c, &mut engine, &mut retry_at);
            }
        }
        // Diagnostics for the log: audio glitches and CPU overload (rate-limited).
        let g = shared.glitches();
        if g > logged_glitches && last_glitch_log.map_or(true, |t| t.elapsed() >= Duration::from_secs(10)) {
            crate::platform::log(&format!(
                "audio glitches: {g} total (+{}) — underruns {}, drops {}",
                g - logged_glitches,
                shared.underruns.load(Ordering::Relaxed),
                shared.drops.load(Ordering::Relaxed)
            ));
            logged_glitches = g;
            last_glitch_log = Some(Instant::now());
        }
        if engine.is_some() && shared.load() > 0.8 && last_load_log.map_or(true, |t| t.elapsed() >= Duration::from_secs(300)) {
            crate::platform::log(&format!("CPU overload: processing uses {:.0}% of real time", shared.load() * 100.0));
            last_load_log = Some(Instant::now());
        }
        shared.running.store(engine.is_some(), Ordering::Relaxed);
        shared.retrying.store(engine.is_none() && retry_at.is_some(), Ordering::Relaxed);
        if engine.is_none() {
            if let Ok(mut g) = shared.info.lock() {
                g.clear();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests that run the AI model / real-time timing take turns: run in parallel they compete
    /// for the CI machine's few cores and the timing test sees real (load-induced) glitches.
    static HEAVY: Mutex<()> = Mutex::new(());
    fn heavy() -> std::sync::MutexGuard<'static, ()> {
        HEAVY.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn dsp_loop_end_to_end() {
        e2e(44_100);
    }

    /// Bluetooth headset mics often run at 16 kHz (exercises the band-limited resampler).
    #[test]
    fn dsp_loop_end_to_end_bluetooth_16k() {
        e2e(16_000);
    }

    /// Runs the real DSP thread (model included) on 3 s of audio at `rate` while toggling
    /// noise suppression, keyboard mode and mute, and checks the output stream is sane.
/// Every setting the window or hotkeys can change, changed while "talking": the output must
    /// never jump (each change glides, fades or crossfades).
    #[test]
    #[allow(unexpected_cfgs)]
    fn every_control_change_is_click_free() {
        let _turn = heavy();
        let rate = 48_000usize;
        let shared = Shared::new();
        let (mut in_p, in_c) = RingBuffer::<f32>::new(rate);
        let (out_p, mut out_c) = RingBuffer::<f32>::new(48_000);
        let running = Arc::new(AtomicBool::new(true));
        let worker = {
            let (shared, running) = (shared.clone(), running.clone());
            std::thread::spawn(move || dsp_loop(in_c, out_p, None, rate as u32, 48_000, 48_000, &running, &shared))
        };
        let t0 = Instant::now();
        while !shared.model_ready.load(Ordering::Relaxed) {
            assert!(t0.elapsed() < Duration::from_secs(60), "model never loaded");
            std::thread::sleep(Duration::from_millis(10));
        }
        type Change = (f32, &'static str, fn(&Shared));
        let changes: [Change; 14] = [
            (0.30, "volume up", |s| s.set_volume(2.0)),
            (0.45, "volume down", |s| s.set_volume(0.5)),
            (0.60, "volume back", |s| s.set_volume(1.0)),
            (0.75, "strength", |s| s.set_atten_db(20.0)),
            (0.90, "click duck", |s| s.set_click_duck_db(10.0)),
            (1.05, "click sensitivity", |s| s.set_click_sensitivity(1.0)),
            (1.20, "keyboard mode off", |s| s.keyboard_mode.store(false, Ordering::Relaxed)),
            (1.40, "voice gate on", |s| s.gate.store(true, Ordering::Relaxed)),
            (1.60, "gate threshold up", |s| s.set_gate_thresh_db(35.0)),
            (1.80, "gate threshold down", |s| s.set_gate_thresh_db(0.0)),
            (2.00, "voice gate off", |s| s.gate.store(false, Ordering::Relaxed)),
            (2.20, "keyboard mode on", |s| s.keyboard_mode.store(true, Ordering::Relaxed)),
            (2.45, "suppression off", |s| s.enabled.store(false, Ordering::Relaxed)),
            (2.65, "suppression on", |s| s.enabled.store(true, Ordering::Relaxed)),
        ];
        let total = rate * 3;
        let mut seed = 7u32;
        let mut out = Vec::new();
        let mut fed = 0usize;
        let mut next = 0;
        while fed < total {
            while next < changes.len() && fed as f32 >= changes[next].0 * rate as f32 {
                (changes[next].2)(&shared);
                next += 1;
            }
            for _ in 0..rate / 100 {
                let t = fed as f32 / rate as f32;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = ((seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.004;
                let voice = 0.3 * (2.0 * std::f32::consts::PI * 180.0 * t).sin();
                while in_p.push(voice + noise).is_err() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                fed += 1;
            }
            while in_p.slots() < rate {
                std::thread::sleep(Duration::from_micros(100));
            }
            while let Ok(s) = out_c.pop() {
                out.push(s);
            }
        }
        std::thread::sleep(Duration::from_millis(300));
        while let Ok(s) = out_c.pop() {
            out.push(s);
        }
        running.store(false, Ordering::Relaxed);
        worker.join().unwrap().unwrap();
        // A 180 Hz sine at amplitude 0.6 (volume 2) moves at most ~0.014 per sample. With the
        // offline stand-in model (a pure delay, tools/local-check) that's the bar; the real
        // model reshapes this synthetic "voice" frame by frame, so CI uses a looser bar that
        // still catches real clicks (the keyboard-mode switch used to jump by 0.4).
        let limit = if cfg!(quietmic_offline) { 0.05 } else { 0.2 };
        let (at, step) = out.windows(2).map(|w| (w[1] - w[0]).abs()).enumerate().fold((0, 0f32), |a, (i, d)| if d > a.1 { (i, d) } else { a });
        let near = changes.iter().min_by_key(|c| ((c.0 * 48_000.0) as i64 - at as i64).abs()).map_or("", |c| c.1);
        assert!(step < limit, "jump of {step:.3} at {:.3} s (nearest change: {near})", at as f32 / 48_000.0);
    }

#[test]
    fn garbage_from_the_mic_driver_never_reaches_the_call() {
        let _turn = heavy();
        let shared = Shared::new();
        let (mut in_p, in_c) = RingBuffer::<f32>::new(48_000);
        let (out_p, mut out_c) = RingBuffer::<f32>::new(48_000);
        let running = Arc::new(AtomicBool::new(true));
        let worker = {
            let (shared, running) = (shared.clone(), running.clone());
            std::thread::spawn(move || dsp_loop(in_c, out_p, None, 48_000, 48_000, 48_000, &running, &shared))
        };
        while !shared.model_ready.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut out = Vec::new();
        for k in 0..150usize {
            for i in 0..480usize {
                let t = (k * 480 + i) as f32 / 48_000.0;
                let mut v = 0.3 * (2.0 * std::f32::consts::PI * 200.0 * t).sin();
                if (50..52).contains(&k) && i % 7 == 0 {
                    v = if i % 2 == 0 { f32::NAN } else { f32::INFINITY };
                }
                while in_p.push(v).is_err() {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            while in_p.slots() < 48_000 {
                std::thread::sleep(Duration::from_micros(100));
            }
            while let Ok(s) = out_c.pop() {
                out.push(s);
            }
        }
        running.store(false, Ordering::Relaxed);
        worker.join().unwrap().unwrap();
        assert!(out.iter().all(|v| v.is_finite() && v.abs() <= 1.0), "invalid samples reached the output");
        // Whatever the model makes of this test tone before the garbage, it must make the same of
        // it afterwards (the real model treats a pure tone partly as noise, so compare levels).
        let pk = |x: &[f32]| x.iter().fold(0f32, |m, v| m.max(v.abs()));
        let before = pk(&out[12_000..21_600]);
        let tail = pk(&out[out.len() - 9_600..]);
        assert!(tail >= before * 0.5 && (before > 0.0 || tail == 0.0), "voice must keep coming through after the garbage (before {before}, after {tail})");
    }

        fn e2e(rate: usize) {
        let _turn = heavy();
        let shared = Shared::new();
        let (mut in_p, in_c) = RingBuffer::<f32>::new(rate);
        let (out_p, mut out_c) = RingBuffer::<f32>::new(48_000);
        let running = Arc::new(AtomicBool::new(true));
        let worker = {
            let (shared, running) = (shared.clone(), running.clone());
            std::thread::spawn(move || dsp_loop(in_c, out_p, None, rate as u32, 48_000, 48_000, &running, &shared))
        };
        let t0 = Instant::now();
        while !shared.model_ready.load(Ordering::Relaxed) {
            assert!(t0.elapsed() < Duration::from_secs(60), "model never loaded");
            std::thread::sleep(Duration::from_millis(10));
        }

        let total = rate * 3;
        let mut seed = 1u32;
        let mut out = Vec::new();
        let mut fed = 0usize;
        while fed < total {
            // toggle things at fixed points
            match fed {
                f if f == rate / 2 => shared.enabled.store(false, Ordering::Relaxed),
                f if f == rate => shared.enabled.store(true, Ordering::Relaxed),
                f if f == rate * 3 / 2 => shared.keyboard_mode.store(false, Ordering::Relaxed),
                f if f == rate * 2 => shared.muted.store(true, Ordering::Relaxed),
                f if f == rate * 5 / 2 => shared.muted.store(false, Ordering::Relaxed),
                f if f == rate * 11 / 4 => shared.keyboard_mode.store(true, Ordering::Relaxed),
                _ => {}
            }
            for _ in 0..rate / 100 {
                let t = fed as f32 / rate as f32;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = ((seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.02;
                let voice = 0.3 * (2.0 * std::f32::consts::PI * 220.0 * t).sin() * (0.6 + 0.4 * (6.0 * t).sin());
                while in_p.push(voice + noise).is_err() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                fed += 1;
            }
            // Wait until the DSP thread has taken this chunk, so the toggles above line up with
            // the audio actually being processed.
            while in_p.slots() < rate {
                std::thread::sleep(Duration::from_micros(100));
            }
            while let Ok(s) = out_c.pop() {
                out.push(s);
            }
        }
        std::thread::sleep(Duration::from_millis(300));
        while let Ok(s) = out_c.pop() {
            out.push(s);
        }
        running.store(false, Ordering::Relaxed);
        worker.join().unwrap().unwrap();

        assert!(out.iter().all(|s| s.is_finite()), "non-finite output");
        assert!(out.iter().all(|s| s.abs() <= 1.0), "output exceeds full scale");
        let expected = 48_000.0 * 3.0;
        let ratio = out.len() as f32 / expected;
        // The test drains the output instantly (no queue ever builds), so drift control stretches
        // by its maximum (3.5 %); anything beyond that would mean lost or duplicated audio.
        assert!((0.96..=1.036).contains(&ratio), "got {} samples, expected ~{expected}", out.len());
        // No sudden jumps (cut/inserted audio) anywhere, including across all the toggles.
        let max_step = out.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0f32, f32::max);
        assert!(max_step < 0.2, "discontinuity of {max_step}");
        // Mute section is silent (after its fade and the pipeline delay).
        let m0 = (2.0 * 48_000.0) as usize + 48_000 / 5;
        let m1 = (2.5 * 48_000.0) as usize;
        let muted_peak = out[m0..m1].iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!(muted_peak < 1e-3, "mute leaked {muted_peak}");
    }
    fn queue(n: usize) -> (Producer<f32>, Consumer<f32>) {
        let (mut p, c) = RingBuffer::<f32>::new(48_000);
        for i in 0..n {
            p.push(i as f32 * 1e-4).unwrap();
        }
        (p, c)
    }

    #[test]
    fn output_waits_for_prebuffer_then_plays() {
        let shared = Shared::new(); // buffer target 30 ms → prebuffer ~22 ms
        let mut st = OutputState::default();
        let (_p, mut c) = queue(480); // only 10 ms queued
        let mut out = vec![1f32; 480];
        st.fill(&mut c, &mut out, 48_000, true, &shared);
        assert!(out.iter().all(|&v| v == 0.0), "must output silence until primed");
        assert_eq!(c.slots(), 480, "must not consume while priming");
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 0, "priming is not a glitch");
        let (_p, mut c) = queue(2_000);
        st.fill(&mut c, &mut out, 48_000, true, &shared);
        assert_eq!(out[200], 200e-4, "plays in order once primed (after a 2 ms fade-in)");
        assert!(out[1] < 1e-4 && out[1] >= 0.0, "starts with a fade-in");
        assert_eq!(shared.out_cb_max.load(Ordering::Relaxed), 480, "records callback size");
    }

    #[test]
    fn running_dry_counts_one_glitch_and_reprimes() {
        let shared = Shared::new();
        let mut st = OutputState::default();
        let (mut p, mut c) = queue(1_500);
        let mut out = vec![0f32; 1_000];
        st.fill(&mut c, &mut out, 48_000, true, &shared); // primed, plays 1000
        st.fill(&mut c, &mut out, 48_000, true, &shared); // 500 left → runs dry once
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 1);
        assert!(out[500..].iter().all(|&v| v == 0.0));
        // ...fading out over the last 2 ms instead of cutting off
        assert_eq!(out[399], (1_000 + 399) as f32 * 1e-4);
        assert!(out[499].abs() < 1e-6 && out[450] < out[420] && out[420] < out[402]);
        // a little more arrives — still below prebuffer → silence, no extra glitch count
        for _ in 0..100 {
            p.push(0.5).unwrap();
        }
        st.fill(&mut c, &mut out, 48_000, true, &shared);
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 1);
        assert!(out.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn reprime_pauses_with_a_fade_and_keeps_the_audio() {
        let shared = Shared::new();
        let mut st = OutputState::default();
        let (_p, mut c) = queue(4_000);
        let mut out = vec![0f32; 480];
        st.fill(&mut c, &mut out, 48_000, true, &shared); // primed, plays 480
        shared.reprime.store(true, Ordering::Relaxed);
        st.fill(&mut c, &mut out, 48_000, true, &shared);
        assert!(out[0] > 0.0 && out[95].abs() < 1e-6, "fades out over 2 ms");
        assert!(out[96..].iter().all(|&v| v == 0.0), "then pauses");
        assert_eq!(c.slots(), 4_000 - 480 - 96, "the rest stays queued for after the pause");
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 0, "a planned pause isn't a glitch");
    }

    #[test]
    fn huge_backlog_is_trimmed_as_an_emergency() {
        let shared = Shared::new();
        let mut st = OutputState::default();
        let (_p, mut c) = queue(30_000); // 625 ms queued, far above 4× target
        let mut out = vec![0f32; 480];
        st.fill(&mut c, &mut out, 48_000, true, &shared);
        assert_eq!(shared.drops.load(Ordering::Relaxed), 1);
        assert!(c.slots() < 10_000, "backlog should be cut back, {} left", c.slots());
    }

    #[test]
    fn emergency_trim_crossfades_over_the_cut() {
        let shared = Shared::new();
        let mut st = OutputState::default();
        let (mut p, mut c) = RingBuffer::<f32>::new(96_000);
        let sine = |i: usize| 0.5 * (2.0 * std::f32::consts::PI * 200.0 * i as f32 / 48_000.0).sin();
        let mut n = 0;
        while n < 2_000 {
            p.push(sine(n)).unwrap();
            n += 1;
        }
        let mut out = vec![0f32; 480];
        let mut all = Vec::new();
        st.fill(&mut c, &mut out, 48_000, true, &shared); // primed
        all.extend_from_slice(&out);
        while n < 40_100 {
            p.push(sine(n)).unwrap(); // a stall: ~800 ms pile up (cut lands mid-waveform)
            n += 1;
        }
        st.fill(&mut c, &mut out, 48_000, true, &shared);
        all.extend_from_slice(&out);
        assert_eq!(shared.drops.load(Ordering::Relaxed), 1);
        // 200 Hz at 0.5 moves ≤ 0.013 per sample; a hard cut would jump up to ~1.0.
        let step = all.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0f32, f32::max);
        assert!(step < 0.03, "cut clicked: {step}");
    }

    #[test]
    fn monitor_output_never_counts_glitches() {
        let shared = Shared::new();
        let mut st = OutputState::default();
        let (_p, mut c) = queue(1_100);
        let mut out = vec![0f32; 1_000];
        st.fill(&mut c, &mut out, 48_000, false, &shared);
        st.fill(&mut c, &mut out, 48_000, false, &shared);
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);
        assert_eq!(shared.out_cb_max.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn self_test_passes() {
        let _g = heavy();
        let m = self_test().unwrap();
        assert!(m.starts_with("self-test ok"), "{m}");
    }

    #[test]
    fn watchdog_logic() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut w = MicWatchdog::new();
        // flowing audio never trips it
        for i in 0..100u64 {
            assert_eq!(w.tick(true, i, at(i * 100)), WatchdogVerdict::Ok);
        }
        // inactive (model loading / stopped) never trips it, even with no callbacks
        for i in 0..100u64 {
            assert_eq!(w.tick(false, 0, at(20_000 + i * 100)), WatchdogVerdict::Ok);
        }
        // stall: count stops changing → Stalled after 3 s, first strike
        assert_eq!(w.tick(true, 500, at(40_000)), WatchdogVerdict::Ok);
        assert_eq!(w.tick(true, 500, at(42_900)), WatchdogVerdict::Ok);
        assert_eq!(w.tick(true, 500, at(43_000)), WatchdogVerdict::Stalled { first: true, hint: false });
        // still silent after reconnects → 2nd, then 3rd strike with the privacy hint
        assert_eq!(w.tick(true, 500, at(45_000)), WatchdogVerdict::Ok); // re-arms
        assert_eq!(w.tick(true, 500, at(48_000)), WatchdogVerdict::Stalled { first: false, hint: false });
        w.tick(true, 500, at(50_000));
        assert_eq!(w.tick(true, 500, at(53_000)), WatchdogVerdict::Stalled { first: false, hint: true });
        // audio comes back → strikes reset
        w.tick(true, 500, at(55_000));
        w.tick(true, 600, at(55_100));
        assert_eq!(w.strikes, 0);
    }

    /// The background host must never crash, report failures, keep retrying, and stop cleanly —
    /// whatever devices the machine has (CI machines usually have none).
    #[test]
    fn audio_host_start_retry_stop() {
        let _turn = heavy();
        let shared = Shared::new();
        let host = AudioHost::spawn(shared.clone());
        host.run(RunConfig { input: Some("No Such Mic".into()), output: Some("No Such Cable".into()), monitor: None });
        let t0 = Instant::now();
        loop {
            let err = shared.error();
            if err.is_some() && shared.retrying.load(Ordering::Relaxed) {
                assert!(err.unwrap().contains("not connected") || shared.status().contains("Waiting"));
                break;
            }
            assert!(t0.elapsed() < Duration::from_secs(10), "host never reported the missing device");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!shared.running.load(Ordering::Relaxed));
        host.stop();
        let t0 = Instant::now();
        while shared.retrying.load(Ordering::Relaxed) || shared.error().is_some() {
            assert!(t0.elapsed() < Duration::from_secs(5), "stop did not stop retrying");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(shared.status(), "Stopped");
    }

    /// One minute through the real pipeline (44.1 kHz mic → sinc resampler → model → keyboard
    /// mode → 48 kHz): nothing may drift or accumulate over a long call.
    #[test]
    fn one_minute_stays_stable() {
        let _turn = heavy();
        let shared = Shared::new();
        let (mut in_p, in_c) = RingBuffer::<f32>::new(44_100);
        let (out_p, mut out_c) = RingBuffer::<f32>::new(48_000);
        let running = Arc::new(AtomicBool::new(true));
        let worker = {
            let (shared, running) = (shared.clone(), running.clone());
            std::thread::spawn(move || dsp_loop(in_c, out_p, None, 44_100, 48_000, 48_000, &running, &shared))
        };
        while !shared.model_ready.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let secs = 60usize;
        let mut out_n = 0usize;
        let mut bad = 0usize;
        let mut seed = 7u32;
        for chunk in 0..secs * 100 {
            for i in 0..441 {
                let t = (chunk * 441 + i) as f32 / 44_100.0;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = ((seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.02;
                let v = 0.3 * (2.0 * std::f32::consts::PI * 180.0 * t).sin() * (0.5 + 0.5 * (3.0 * t).sin()) + noise;
                while in_p.push(v).is_err() {
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
            worker.thread().unpark();
            while in_p.slots() < 44_100 {
                std::thread::sleep(Duration::from_micros(100));
            }
            while let Ok(s) = out_c.pop() {
                out_n += 1;
                if !s.is_finite() || s.abs() > 1.0 {
                    bad += 1;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
        while out_c.pop().is_ok() {
            out_n += 1;
        }
        running.store(false, Ordering::Relaxed);
        worker.thread().unpark();
        worker.join().unwrap().unwrap();
        let ratio = out_n as f64 / (48_000.0 * secs as f64);
        println!("one minute: {out_n} samples out (ratio {ratio:.5}), bad {bad}, CPU {:.0}%", shared.load() * 100.0);
        assert_eq!(bad, 0);
        // drift control may stretch by up to 3.5 % when the consumer never builds a queue (here it
        // drains instantly), so allow that, but nothing beyond.
        assert!((0.995..=1.036).contains(&ratio), "output/input ratio {ratio}");
    }

    /// Real-time simulation of the "robotic voice on Telegram" case: a virtual cable that asks for
    /// audio in big 2048-sample (43 ms) chunks. With a fixed 30 ms buffer that starves on every
    /// request; the adaptive buffer must settle and then stay glitch-free.
    #[test]
    fn big_cable_callbacks_do_not_glitch() {
        let _turn = heavy();
        crate::platform::boost_current_thread(); // 1 ms timer resolution on Windows
        let shared = Shared::new();
        let (mut in_p, in_c) = RingBuffer::<f32>::new(48_000);
        let (out_p, mut out_c) = RingBuffer::<f32>::new(48_000);
        let running = Arc::new(AtomicBool::new(true));
        let worker = {
            let (shared, running) = (shared.clone(), running.clone());
            std::thread::spawn(move || dsp_loop(in_c, out_p, None, 48_000, 48_000, 48_000, &running, &shared))
        };
        let t0 = Instant::now();
        while !shared.model_ready.load(Ordering::Relaxed) {
            assert!(t0.elapsed() < Duration::from_secs(60), "model never loaded");
            std::thread::sleep(Duration::from_millis(10));
        }
        let wait_until = |t: Instant| {
            while Instant::now() < t {
                std::thread::sleep(Duration::from_micros(500));
            }
        };
        let start = Instant::now();
        let device = {
            let (shared, running) = (shared.clone(), running.clone());
            std::thread::spawn(move || {
                crate::platform::boost_current_thread();
                let mut st = OutputState::default();
                let mut buf = vec![0f32; 2048];
                let mut n = 0u64;
                while running.load(Ordering::Relaxed) {
                    n += 1;
                    let due = start + Duration::from_secs_f64(n as f64 * 2048.0 / 48_000.0);
                    while Instant::now() < due {
                        std::thread::sleep(Duration::from_micros(500));
                    }
                    st.fill(&mut out_c, &mut buf, 48_000, true, &shared);
                }
            })
        };
        let secs = 8usize;
        let mut settled_at = None;
        for chunk in 0..secs * 100 {
            wait_until(start + Duration::from_millis(chunk as u64 * 10));
            for i in 0..480 {
                let t = (chunk * 480 + i) as f32 / 48_000.0;
                let v = 0.3 * (2.0 * std::f32::consts::PI * 220.0 * t).sin();
                let _ = in_p.push(v);
            }
            worker.thread().unpark();
            if chunk == 400 {
                settled_at = Some(shared.underruns.load(Ordering::Relaxed));
            }
        }
        running.store(false, Ordering::Relaxed);
        worker.thread().unpark();
        worker.join().unwrap().unwrap();
        device.join().unwrap();
        let total = shared.underruns.load(Ordering::Relaxed);
        let late = total - settled_at.unwrap();
        println!(
            "underruns: {total} total, {late} after settling; buffer adapted to {:.0} ms; drops {}",
            shared.buffer_ms(),
            shared.drops.load(Ordering::Relaxed)
        );
        assert!(shared.buffer_ms() > 43.0, "buffer did not adapt: {}", shared.buffer_ms());
        assert!(late <= 1, "{late} glitches after the buffer settled");
    }
}
