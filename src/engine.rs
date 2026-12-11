//! Real-time pipeline:
//!   real mic --(cpal)--> ring --> [resample to 48k] --> DeepFilterNet3 (10 ms hops)
//!   --> optional voice gate --> [resample] --> ring --(cpal)--> virtual cable ("CABLE Input")
//! Discord / Zoom / OBS then use "CABLE Output" as their microphone.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig};
use df::tract::{DfParams, DfTract, RuntimeParams};
use ndarray::{ArrayView2, ArrayViewMut2};
use rtrb::{Consumer, Producer, RingBuffer};

use crate::resample::Resampler;

const MODEL_SR: u32 = 48_000;

fn st(a: &AtomicU32, v: f32) {
    a.store(v.to_bits(), Ordering::Relaxed)
}
fn ld(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}

/// State shared between the GUI and the audio threads. Lock-free except `status`.
pub struct Shared {
    pub enabled: AtomicBool,
    atten_db: AtomicU32,
    pub gate: AtomicBool,
    gate_thresh_db: AtomicU32,
    in_peak: AtomicU32,
    out_peak: AtomicU32,
    lsnr: AtomicU32,
    load: AtomicU32,
    pub underruns: AtomicU64,
    pub model_ready: AtomicBool,
    pub status: Mutex<String>,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        let s = Self {
            enabled: AtomicBool::new(true),
            atten_db: AtomicU32::new(0),
            gate: AtomicBool::new(false),
            gate_thresh_db: AtomicU32::new(0),
            in_peak: AtomicU32::new(0),
            out_peak: AtomicU32::new(0),
            lsnr: AtomicU32::new(0),
            load: AtomicU32::new(0),
            underruns: AtomicU64::new(0),
            model_ready: AtomicBool::new(false),
            status: Mutex::new(String::from("Stopped")),
        };
        st(&s.atten_db, 100.0);
        st(&s.gate_thresh_db, -5.0);
        Arc::new(s)
    }
    pub fn set_atten_db(&self, v: f32) { st(&self.atten_db, v) }
    pub fn set_gate_thresh_db(&self, v: f32) { st(&self.gate_thresh_db, v) }
    pub fn in_peak(&self) -> f32 { ld(&self.in_peak) }
    pub fn out_peak(&self) -> f32 { ld(&self.out_peak) }
    pub fn lsnr(&self) -> f32 { ld(&self.lsnr) }
    /// Processing time / real time (0.1 = uses 10% of one core).
    pub fn load(&self) -> f32 { ld(&self.load) }
    pub fn set_status(&self, s: impl Into<String>) {
        if let Ok(mut g) = self.status.lock() { *g = s.into(); }
    }
    pub fn status(&self) -> String {
        self.status.lock().map(|g| g.clone()).unwrap_or_default()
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
    }
    let d = if inputs { host.default_input_device() } else { host.default_output_device() };
    d.ok_or_else(|| anyhow!("no {} device found", if inputs { "input" } else { "output" }))
}

pub struct Engine {
    running: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    _in_stream: Stream,
    _out_stream: Stream,
    pub info: String,
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Engine {
    pub fn start(input: Option<&str>, output: Option<&str>, shared: Arc<Shared>) -> Result<Self> {
        let in_dev = find_device(true, input).context("opening microphone")?;
        let out_dev = find_device(false, output).context("opening output device")?;
        if in_dev.name().ok() == out_dev.name().ok() {
            return Err(anyhow!("input and output are the same device"));
        }

        let in_sup = in_dev.default_input_config().context("mic config")?;
        let out_sup = out_dev.default_output_config().context("output config")?;
        let in_cfg: StreamConfig = in_sup.config();
        let out_cfg: StreamConfig = out_sup.config();
        let in_rate = in_cfg.sample_rate.0;
        let out_rate = out_cfg.sample_rate.0;

        // 1 s of headroom each way; actual latency is kept small by the output side.
        let (in_prod, in_cons) = RingBuffer::<f32>::new(in_rate as usize);
        let (out_prod, out_cons) = RingBuffer::<f32>::new(out_rate as usize);

        let running = Arc::new(AtomicBool::new(true));
        shared.model_ready.store(false, Ordering::Relaxed);
        shared.set_status("Loading DeepFilterNet3…");

        let worker = {
            let running = running.clone();
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("quietmic-dsp".into())
                .spawn(move || {
                    if let Err(e) = dsp_loop(in_cons, out_prod, in_rate, out_rate, &running, &shared) {
                        shared.set_status(format!("Error: {e:#}"));
                    }
                })?
        };

        let in_stream = match in_sup.sample_format() {
            SampleFormat::F32 => build_input::<f32>(&in_dev, &in_cfg, in_prod, shared.clone()),
            SampleFormat::I16 => build_input::<i16>(&in_dev, &in_cfg, in_prod, shared.clone()),
            SampleFormat::U16 => build_input::<u16>(&in_dev, &in_cfg, in_prod, shared.clone()),
            SampleFormat::I32 => build_input::<i32>(&in_dev, &in_cfg, in_prod, shared.clone()),
            f => Err(anyhow!("unsupported mic sample format {f:?}")),
        }?;
        // Keep at most ~30 ms queued for the output device; never let latency creep up.
        let max_queue = (out_rate as usize * 30) / 1000;
        let prebuffer = (out_rate as usize * 10) / 1000;
        let out_stream = match out_sup.sample_format() {
            SampleFormat::F32 => build_output::<f32>(&out_dev, &out_cfg, out_cons, prebuffer, max_queue, shared.clone()),
            SampleFormat::I16 => build_output::<i16>(&out_dev, &out_cfg, out_cons, prebuffer, max_queue, shared.clone()),
            SampleFormat::U16 => build_output::<u16>(&out_dev, &out_cfg, out_cons, prebuffer, max_queue, shared.clone()),
            SampleFormat::I32 => build_output::<i32>(&out_dev, &out_cfg, out_cons, prebuffer, max_queue, shared.clone()),
            f => Err(anyhow!("unsupported output sample format {f:?}")),
        }?;
        in_stream.play()?;
        out_stream.play()?;

        let info = format!(
            "{} ({} Hz, {} ch)  →  {} ({} Hz, {} ch)",
            in_dev.name().unwrap_or_default(), in_rate, in_cfg.channels,
            out_dev.name().unwrap_or_default(), out_rate, out_cfg.channels
        );
        Ok(Self { running, worker: Some(worker), _in_stream: in_stream, _out_stream: out_stream, info })
    }
}

fn build_input<T>(dev: &Device, cfg: &StreamConfig, mut prod: Producer<f32>, shared: Arc<Shared>) -> Result<Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let ch = cfg.channels as usize;
    let err_shared = shared.clone();
    let stream = dev.build_input_stream(
        cfg,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            // Use the first channel (most mics are mono or duplicate L/R).
            for frame in data.chunks(ch) {
                if prod.push(f32::from_sample(frame[0])).is_err() {
                    break; // DSP thread stalled; drop rather than block the audio thread
                }
            }
        },
        move |e| err_shared.set_status(format!("Mic error: {e}")),
        None,
    )?;
    Ok(stream)
}

fn build_output<T>(
    dev: &Device,
    cfg: &StreamConfig,
    mut cons: Consumer<f32>,
    prebuffer: usize,
    max_queue: usize,
    shared: Arc<Shared>,
) -> Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let ch = cfg.channels as usize;
    let err_shared = shared.clone();
    let mut primed = false;
    let stream = dev.build_output_stream(
        cfg,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            let queued = cons.slots();
            let needed = data.len() / ch;
            if queued > max_queue + needed {
                // Drop the oldest audio so latency stays bounded.
                if let Ok(c) = cons.read_chunk(queued - max_queue) {
                    c.commit_all();
                }
            }
            if !primed && cons.slots() >= prebuffer {
                primed = true;
            }
            for frame in data.chunks_mut(ch) {
                let s = if primed {
                    match cons.pop() {
                        Ok(s) => s,
                        Err(_) => {
                            primed = false;
                            shared.underruns.fetch_add(1, Ordering::Relaxed);
                            0.0
                        }
                    }
                } else {
                    0.0
                };
                let v = T::from_sample(s);
                for x in frame.iter_mut() {
                    *x = v;
                }
            }
        },
        move |e| err_shared.set_status(format!("Output error: {e}")),
        None,
    )?;
    Ok(stream)
}

fn dsp_loop(
    mut in_cons: Consumer<f32>,
    mut out_prod: Producer<f32>,
    in_rate: u32,
    out_rate: u32,
    running: &AtomicBool,
    shared: &Shared,
) -> Result<()> {
    let mut atten = ld(&shared.atten_db);
    let rp = RuntimeParams::default_with_ch(1).with_atten_lim(atten);
    let mut df = DfTract::new(DfParams::default(), &rp).context("loading DeepFilterNet3 model")?;
    let hop = df.hop_size;
    let frame_secs = hop as f32 / MODEL_SR as f32;

    let mut rs_in = Resampler::new(in_rate, MODEL_SR);
    let mut rs_out = Resampler::new(MODEL_SR, out_rate);
    let mut raw: Vec<f32> = Vec::with_capacity(8192);
    let mut pending: Vec<f32> = Vec::with_capacity(8192);
    let mut enhanced = vec![0f32; hop];
    let mut out_buf: Vec<f32> = Vec::with_capacity(8192);

    // Voice gate state
    let mut gain = 1.0f32;
    let mut hold = 0u32;
    let hold_frames = (0.30 / frame_secs) as u32; // keep open 300 ms after speech
    let mut load_avg = 0.0f32;

    shared.model_ready.store(true, Ordering::Relaxed);
    shared.set_status("Running");

    while running.load(Ordering::Relaxed) {
        let n = in_cons.slots();
        if n == 0 {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        if let Ok(chunk) = in_cons.read_chunk(n) {
            let (a, b) = chunk.as_slices();
            raw.extend_from_slice(a);
            raw.extend_from_slice(b);
            chunk.commit_all();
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

            let in_pk = frame.iter().fold(0f32, |m, s| m.max(s.abs()));
            let t0 = Instant::now();
            let mut lsnr = 99.0;
            if shared.enabled.load(Ordering::Relaxed) {
                let noisy = ArrayView2::from_shape((1, hop), frame)?;
                let enh = ArrayViewMut2::from_shape((1, hop), &mut enhanced[..])?;
                lsnr = df.process(noisy, enh)?;
            } else {
                enhanced.copy_from_slice(frame);
            }
            let load = t0.elapsed().as_secs_f32() / frame_secs;
            load_avg = load_avg * 0.95 + load * 0.05;

            // Optional gate: fully mutes when the model sees no speech (Krisp-like dead air).
            let target = if shared.gate.load(Ordering::Relaxed) && shared.enabled.load(Ordering::Relaxed) {
                if lsnr > ld(&shared.gate_thresh_db) {
                    hold = hold_frames;
                } else {
                    hold = hold.saturating_sub(1);
                }
                if hold > 0 { 1.0 } else { 0.0 }
            } else {
                1.0
            };
            let k = if target > gain { 0.7 } else { 0.15 }; // fast open, gentle close
            let g1 = gain + (target - gain) * k;
            for (i, s) in enhanced.iter_mut().enumerate() {
                let g = gain + (g1 - gain) * (i as f32 / hop as f32);
                *s = (*s * g).clamp(-1.0, 1.0);
            }
            gain = g1;

            let out_pk = enhanced.iter().fold(0f32, |m, s| m.max(s.abs()));
            st(&shared.in_peak, in_pk);
            st(&shared.out_peak, out_pk);
            st(&shared.lsnr, lsnr);
            st(&shared.load, load_avg);

            rs_out.process(&enhanced, &mut out_buf);
        }
        pending.drain(..start);

        for &s in &out_buf {
            if out_prod.push(s).is_err() {
                break;
            }
        }
        out_buf.clear();
    }
    shared.set_status("Stopped");
    Ok(())
}
