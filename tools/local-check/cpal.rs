//! Local shim of cpal: compiles like cpal 0.15 for QuietMic's usage. Devices are simulated
//! (see `sim`): tests add fake mics / cables, unplug them, switch the default, stall them; fake
//! streams run on real-time threads and the cable's output is recorded.
use std::fmt;
use std::time::Duration;
macro_rules! err { ($($n:ident),*) => { $( #[derive(Debug)] pub struct $n; impl fmt::Display for $n { fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str(stringify!($n)) } } impl std::error::Error for $n {} )* } }
err!(DevicesError, DeviceNameError, DefaultStreamConfigError, BuildStreamError, PlayStreamError, PauseStreamError, StreamError);
#[derive(Clone, Copy, Debug, PartialEq, Eq)] #[non_exhaustive]
pub enum SampleFormat { I8, I16, I32, I64, U8, U16, U32, U64, F32, F64 }
#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub struct SampleRate(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum BufferSize { Default, Fixed(u32) }
#[derive(Clone, Debug, PartialEq, Eq)] pub struct StreamConfig { pub channels: u16, pub sample_rate: SampleRate, pub buffer_size: BufferSize }
#[derive(Clone, Debug)] pub struct SupportedStreamConfig { cfg: StreamConfig, fmt: SampleFormat }
impl SupportedStreamConfig { pub fn config(&self) -> StreamConfig { self.cfg.clone() } pub fn sample_format(&self) -> SampleFormat { self.fmt } pub fn channels(&self) -> u16 { self.cfg.channels } pub fn sample_rate(&self) -> SampleRate { self.cfg.sample_rate } }
pub struct InputCallbackInfo; pub struct OutputCallbackInfo;
#[derive(Clone)] pub struct Device { name: String }
pub struct Host;
pub struct Stream { stop: std::sync::Arc<std::sync::atomic::AtomicBool>, started: std::sync::atomic::AtomicBool }
impl Drop for Stream { fn drop(&mut self) { self.stop.store(true, std::sync::atomic::Ordering::Relaxed); } }
pub fn default_host() -> Host { Host }
pub trait FromSample<S> { fn from_sample_(s: S) -> Self; }
pub trait Sample: Copy + Sized + Send + 'static {
    fn from_sample<S>(s: S) -> Self where Self: FromSample<S> { Self::from_sample_(s) }
    fn to_sample<U: FromSample<Self>>(self) -> U { U::from_sample_(self) }
}
pub trait SizedSample: Sample { const FORMAT: SampleFormat; fn sim_from_f32(v: f32) -> Self; fn sim_to_f32(self) -> f32; }
macro_rules! samp { ($($t:ty => $f:ident, $scale:expr, $off:expr);*) => { $(
    impl Sample for $t {}
    impl SizedSample for $t { const FORMAT: SampleFormat = SampleFormat::$f; fn sim_from_f32(v: f32) -> Self { <$t as FromSample<f32>>::from_sample_(v) } fn sim_to_f32(self) -> f32 { <f32 as FromSample<$t>>::from_sample_(self) } }
    impl FromSample<$t> for f32 { fn from_sample_(s: $t) -> f32 { ((s as f64 - $off) / $scale) as f32 } }
    impl FromSample<f32> for $t { fn from_sample_(s: f32) -> $t { ((s.clamp(-1.0, 1.0) as f64) * $scale + $off) as $t } }
)* } }
samp!(i8 => I8, 128.0, 0.0; i16 => I16, 32768.0, 0.0; i32 => I32, 2147483648.0, 0.0; i64 => I64, 9.223372036854776e18, 0.0;
      u8 => U8, 128.0, 128.0; u16 => U16, 32768.0, 32768.0; u32 => U32, 2147483648.0, 2147483648.0; u64 => U64, 9.223372036854776e18, 9.223372036854776e18; f64 => F64, 1.0, 0.0);
impl Sample for f32 {}
impl SizedSample for f32 { const FORMAT: SampleFormat = SampleFormat::F32; fn sim_from_f32(v: f32) -> Self { v } fn sim_to_f32(self) -> f32 { self } }
impl FromSample<f32> for f32 { fn from_sample_(s: f32) -> f32 { s } }
pub mod traits {
    use super::*;
    pub trait HostTrait {
        type Devices: Iterator<Item = Device>;
        fn input_devices(&self) -> Result<Self::Devices, DevicesError>;
        fn output_devices(&self) -> Result<Self::Devices, DevicesError>;
        fn default_input_device(&self) -> Option<Device>;
        fn default_output_device(&self) -> Option<Device>;
    }
    pub trait DeviceTrait {
        fn name(&self) -> Result<String, DeviceNameError>;
        fn default_input_config(&self) -> Result<SupportedStreamConfig, DefaultStreamConfigError>;
        fn default_output_config(&self) -> Result<SupportedStreamConfig, DefaultStreamConfigError>;
        fn build_input_stream<T, D, E>(&self, cfg: &StreamConfig, data: D, err: E, timeout: Option<Duration>) -> Result<Stream, BuildStreamError>
        where T: SizedSample, D: FnMut(&[T], &InputCallbackInfo) + Send + 'static, E: FnMut(StreamError) + Send + 'static;
        fn build_output_stream<T, D, E>(&self, cfg: &StreamConfig, data: D, err: E, timeout: Option<Duration>) -> Result<Stream, BuildStreamError>
        where T: SizedSample, D: FnMut(&mut [T], &OutputCallbackInfo) + Send + 'static, E: FnMut(StreamError) + Send + 'static;
    }
    pub trait StreamTrait { fn play(&self) -> Result<(), PlayStreamError>; fn pause(&self) -> Result<(), PauseStreamError>; }
    impl HostTrait for Host {
        type Devices = std::vec::IntoIter<Device>;
        fn input_devices(&self) -> Result<Self::Devices, DevicesError> { Ok(sim::names(true).into_iter().map(|name| Device { name }).collect::<Vec<_>>().into_iter()) }
        fn output_devices(&self) -> Result<Self::Devices, DevicesError> { Ok(sim::names(false).into_iter().map(|name| Device { name }).collect::<Vec<_>>().into_iter()) }
        fn default_input_device(&self) -> Option<Device> { sim::default_name(true).map(|name| Device { name }) }
        fn default_output_device(&self) -> Option<Device> { sim::default_name(false).map(|name| Device { name }) }
    }
    impl DeviceTrait for Device {
        fn name(&self) -> Result<String, DeviceNameError> { if sim::get(&self.name).is_some() { Ok(self.name.clone()) } else { Err(DeviceNameError) } }
        fn default_input_config(&self) -> Result<SupportedStreamConfig, DefaultStreamConfigError> { sim::config(&self.name, true).ok_or(DefaultStreamConfigError) }
        fn default_output_config(&self) -> Result<SupportedStreamConfig, DefaultStreamConfigError> { sim::config(&self.name, false).ok_or(DefaultStreamConfigError) }
        fn build_input_stream<T, D, E>(&self, cfg: &StreamConfig, data: D, err: E, _: Option<Duration>) -> Result<Stream, BuildStreamError>
        where T: SizedSample, D: FnMut(&[T], &InputCallbackInfo) + Send + 'static, E: FnMut(StreamError) + Send + 'static {
            sim::input_stream::<T, D, E>(&self.name, cfg.clone(), data, err).ok_or(BuildStreamError)
        }
        fn build_output_stream<T, D, E>(&self, cfg: &StreamConfig, data: D, err: E, _: Option<Duration>) -> Result<Stream, BuildStreamError>
        where T: SizedSample, D: FnMut(&mut [T], &OutputCallbackInfo) + Send + 'static, E: FnMut(StreamError) + Send + 'static {
            sim::output_stream::<T, D, E>(&self.name, cfg.clone(), data, err).ok_or(BuildStreamError)
        }
    }
    impl StreamTrait for Stream {
        fn play(&self) -> Result<(), PlayStreamError> {
            if !self.started.swap(true, std::sync::atomic::Ordering::Relaxed) {
                sim::start_pending(&self.stop);
            }
            Ok(())
        }
        fn pause(&self) -> Result<(), PauseStreamError> { Ok(()) }
    }
}

/// Simulated audio devices for offline tests.
pub mod sim {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    #[derive(Clone)]
    pub struct Dev {
        pub name: String,
        pub input: bool,
        pub rate: u32,
        pub channels: u16,
        pub format: SampleFormat,
        /// Frames per callback.
        pub frames: usize,
        /// Clock error: 0.001 = this device runs 0.1 % fast.
        pub drift: f64,
        /// Each callback arrives up to this late (random), like a busy Windows audio engine.
        pub jitter: Duration,
        /// Mic signal per channel: (Hz, amplitude); 0 Hz = silent channel.
        pub tone: Vec<(f32, f32)>,
        /// Mic only: silent for this many frames, then the tone starts (latency tests).
        pub silent_frames: u64,
        /// Mic only: stop calling back (without an error) — a silent stall.
        pub stalled: Arc<AtomicBool>,
        /// Bumped on unplug, so its running streams notice.
        pub gen: Arc<AtomicU64>,
    }

    static T0: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());
    /// Longest pause between two delivered mic callbacks, per device name (µs); reset by take.
    static MIC_GAP: Mutex<Vec<(String, u128)>> = Mutex::new(Vec::new());
    pub fn take_mic_gap(name: &str) -> u128 { let mut g = MIC_GAP.lock().unwrap(); let v = g.iter().filter(|(n, _)| n == name).map(|(_, v)| *v).max().unwrap_or(0); g.retain(|(n, _)| n != name); v }
    /// When the named device's stream clock started (its sample 0).
    pub fn t0(name: &str) -> Option<Instant> { T0.lock().unwrap().iter().rev().find(|(n, _)| n == name).map(|(_, t)| *t) }
    struct World { devs: Vec<(String, Dev)>, def_in: Option<String>, def_out: Option<String>, sink: HashMap<String, Vec<f32>>, pending: Vec<(Arc<AtomicBool>, Box<dyn FnOnce(Arc<AtomicBool>) + Send>)> }
    static WORLD: Mutex<Option<World>> = Mutex::new(None);
    /// Tests using the simulated world must hold this (they share global state).
    pub static SERIAL: Mutex<()> = Mutex::new(());

    fn with<R>(f: impl FnOnce(&mut World) -> R) -> R {
        let mut g = WORLD.lock().unwrap_or_else(|e| e.into_inner());
        let w = g.get_or_insert_with(|| World { devs: Vec::new(), def_in: None, def_out: None, sink: HashMap::new(), pending: Vec::new() });
        f(w)
    }

    pub fn reset() { with(|w| { for (_, d) in &w.devs { d.gen.fetch_add(1, Ordering::Relaxed); } *w = World { devs: Vec::new(), def_in: None, def_out: None, sink: HashMap::new(), pending: Vec::new() }; }) }
    pub fn mic(name: &str, rate: u32, channels: u16, tone: Vec<(f32, f32)>) -> Dev {
        Dev { name: name.into(), input: true, rate, channels, format: SampleFormat::F32, frames: rate as usize / 100, drift: 0.0, jitter: Duration::ZERO, silent_frames: 0, tone, stalled: Arc::new(AtomicBool::new(false)), gen: Arc::new(AtomicU64::new(0)) }
    }
    pub fn speaker(name: &str, rate: u32, channels: u16, frames: usize) -> Dev {
        Dev { name: name.into(), input: false, rate, channels, format: SampleFormat::F32, frames, drift: 0.0, jitter: Duration::ZERO, silent_frames: 0, tone: vec![], stalled: Arc::new(AtomicBool::new(false)), gen: Arc::new(AtomicU64::new(0)) }
    }
    impl Dev {
        pub fn format(mut self, f: SampleFormat) -> Self { self.format = f; self }
        pub fn drift(mut self, d: f64) -> Self { self.drift = d; self }
        pub fn silent_for(mut self, frames: u64) -> Self { self.silent_frames = frames; self }
        pub fn jitter(mut self, ms: u64) -> Self { self.jitter = Duration::from_millis(ms); self }
        /// Frames per callback (e.g. a Bluetooth mic delivering 60 ms at a time).
        pub fn frames(mut self, n: usize) -> Self { self.frames = n; self }
        pub fn plug(self) -> Self {
            let name = self.name.clone();
            let d = self.clone();
            with(|w| { w.devs.retain(|(n, _)| *n != name); w.devs.push((name.clone(), d)); if self.input { w.def_in.get_or_insert(name); } else { w.def_out.get_or_insert(name); } });
            self
        }
    }

    pub fn unplug(name: &str) { with(|w| { if let Some((_, d)) = w.devs.iter().find(|(n, _)| n == name) { d.gen.fetch_add(1, Ordering::Relaxed); } w.devs.retain(|(n, _)| n != name); if w.def_in.as_deref() == Some(name) { w.def_in = None; } if w.def_out.as_deref() == Some(name) { w.def_out = None; } }) }
    pub fn set_default(name: &str, input: bool) { with(|w| if input { w.def_in = Some(name.into()) } else { w.def_out = Some(name.into()) }) }
    pub fn stall(name: &str, on: bool) { if let Some(d) = get(name) { d.stalled.store(on, Ordering::Relaxed); } }
    /// Everything the named output device has played (channel 0), and clears it.
    pub fn take_output(name: &str) -> Vec<f32> { with(|w| w.sink.remove(name).unwrap_or_default()) }

    pub fn names(input: bool) -> Vec<String> { with(|w| w.devs.iter().filter(|(_, d)| d.input == input).map(|(n, _)| n.clone()).collect()) }
    pub(crate) fn default_name(input: bool) -> Option<String> { with(|w| if input { w.def_in.clone() } else { w.def_out.clone() }) }
    pub(crate) fn get(name: &str) -> Option<Dev> { with(|w| w.devs.iter().find(|(n, _)| n == name).map(|(_, d)| d.clone())) }
    pub(crate) fn config(name: &str, input: bool) -> Option<SupportedStreamConfig> {
        let d = get(name).filter(|d| d.input == input)?;
        Some(SupportedStreamConfig { cfg: StreamConfig { channels: d.channels, sample_rate: SampleRate(d.rate), buffer_size: BufferSize::Default }, fmt: d.format })
    }

    fn new_stream(job: Box<dyn FnOnce(Arc<AtomicBool>) + Send>) -> Stream {
        let stop = Arc::new(AtomicBool::new(false));
        with(|w| w.pending.push((stop.clone(), job)));
        Stream { stop, started: AtomicBool::new(false) }
    }
    pub(crate) fn start_pending(stop: &Arc<AtomicBool>) {
        let job = with(|w| { let i = w.pending.iter().position(|(s, _)| Arc::ptr_eq(s, stop))?; Some(w.pending.remove(i).1) });
        if let Some(job) = job { let s = stop.clone(); std::thread::spawn(move || job(s)); }
    }

    /// Runs `f` every `period`, on an absolute schedule (no drift), until stopped/unplugged.
    fn clocked(name: &str, period: Duration, jitter: Duration, stop: &AtomicBool, gen: &AtomicU64, mut f: impl FnMut() -> bool) -> bool {
        let mut seed: u32 = 12345;
        let g0 = gen.load(Ordering::Relaxed);
        let t0 = Instant::now();
        T0.lock().unwrap().push((name.to_string(), t0));
        let mut k: u32 = 0;
        loop {
            if stop.load(Ordering::Relaxed) { return false; }
            if gen.load(Ordering::Relaxed) != g0 { return true; } // unplugged
            k += 1;
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let late = jitter.mul_f64((seed >> 8) as f64 / (1u32 << 24) as f64);
            let due = t0 + period * k + late;
            let now = Instant::now();
            if due > now { std::thread::sleep(due - now); }
            // Like a real driver: once the stream is dropped, no more callbacks.
            if stop.load(Ordering::Relaxed) { return false; }
            if !f() { return false; }
        }
    }

    pub(crate) fn input_stream<T, D, E>(name: &str, cfg: StreamConfig, mut data: D, mut err: E) -> Option<Stream>
    where T: SizedSample, D: FnMut(&[T], &InputCallbackInfo) + Send + 'static, E: FnMut(StreamError) + Send + 'static {
        let d = get(name).filter(|d| d.input && T::FORMAT == d.format)?;
        let ch = cfg.channels as usize;
        Some(new_stream(Box::new(move |stop| {
            let period = Duration::from_secs_f64(d.frames as f64 / (d.rate as f64 * (1.0 + d.drift)));
            let mut n: u64 = 0;
            let mut buf: Vec<T> = Vec::with_capacity(d.frames * ch);
            let mut last_call: Option<Instant> = None;
            let unplugged = clocked(&d.name, period, d.jitter, &stop, &d.gen, || {
                if d.stalled.load(Ordering::Relaxed) { return true; }
                buf.clear();
                for _ in 0..d.frames {
                    let t = n as f64 / d.rate as f64; // f64: an f32 clock loses precision within minutes
                    for c in 0..ch {
                        let (hz, a) = d.tone.get(c).copied().unwrap_or((0.0, 0.0));
                        buf.push(T::sim_from_f32(if hz > 0.0 && n >= d.silent_frames { a * ((2.0 * std::f64::consts::PI * hz as f64 * t).sin() as f32) } else { 0.0 }));
                    }
                    n += 1;
                }
                data(&buf, &InputCallbackInfo);
                let now = Instant::now();
                if let Some(l) = last_call { MIC_GAP.lock().unwrap().push((d.name.clone(), (now - l).as_micros())); }
                last_call = Some(now);
                true
            });
            if unplugged { err(StreamError); }
        })))
    }

    pub(crate) fn output_stream<T, D, E>(name: &str, cfg: StreamConfig, mut data: D, mut err: E) -> Option<Stream>
    where T: SizedSample, D: FnMut(&mut [T], &OutputCallbackInfo) + Send + 'static, E: FnMut(StreamError) + Send + 'static {
        let d = get(name).filter(|d| !d.input && T::FORMAT == d.format)?;
        let ch = cfg.channels as usize;
        let name = name.to_string();
        Some(new_stream(Box::new(move |stop| {
            let period = Duration::from_secs_f64(d.frames as f64 / (d.rate as f64 * (1.0 + d.drift)));
            let mut buf: Vec<T> = vec![T::sim_from_f32(0.0); d.frames * ch];
            let mut mono = Vec::with_capacity(d.frames);
            let unplugged = clocked(&d.name, period, d.jitter, &stop, &d.gen, || {
                if d.stalled.load(Ordering::Relaxed) { return true; }
                data(&mut buf, &OutputCallbackInfo);
                mono.clear();
                mono.extend(buf.chunks(ch).map(|f| f[0].sim_to_f32()));
                with(|w| w.sink.entry(name.clone()).or_default().extend_from_slice(&mono));
                true
            });
            if unplugged { err(StreamError); }
        })))
    }
}
