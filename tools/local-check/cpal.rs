//! Local shim of cpal: compiles like cpal 0.15 for QuietMic's usage; there are no devices.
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
#[derive(Clone)] pub struct Device;
pub struct Host;
pub struct Stream;
pub fn default_host() -> Host { Host }
pub trait FromSample<S> { fn from_sample_(s: S) -> Self; }
pub trait Sample: Copy + Sized + Send + 'static {
    fn from_sample<S>(s: S) -> Self where Self: FromSample<S> { Self::from_sample_(s) }
    fn to_sample<U: FromSample<Self>>(self) -> U { U::from_sample_(self) }
}
pub trait SizedSample: Sample { const FORMAT: SampleFormat; }
macro_rules! samp { ($($t:ty => $f:ident, $scale:expr, $off:expr);*) => { $(
    impl Sample for $t {}
    impl SizedSample for $t { const FORMAT: SampleFormat = SampleFormat::$f; }
    impl FromSample<$t> for f32 { fn from_sample_(s: $t) -> f32 { ((s as f64 - $off) / $scale) as f32 } }
    impl FromSample<f32> for $t { fn from_sample_(s: f32) -> $t { ((s.clamp(-1.0, 1.0) as f64) * $scale + $off) as $t } }
)* } }
samp!(i8 => I8, 128.0, 0.0; i16 => I16, 32768.0, 0.0; i32 => I32, 2147483648.0, 0.0; i64 => I64, 9.223372036854776e18, 0.0;
      u8 => U8, 128.0, 128.0; u16 => U16, 32768.0, 32768.0; u32 => U32, 2147483648.0, 2147483648.0; u64 => U64, 9.223372036854776e18, 9.223372036854776e18; f64 => F64, 1.0, 0.0);
impl Sample for f32 {}
impl SizedSample for f32 { const FORMAT: SampleFormat = SampleFormat::F32; }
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
        fn input_devices(&self) -> Result<Self::Devices, DevicesError> { Ok(Vec::new().into_iter()) }
        fn output_devices(&self) -> Result<Self::Devices, DevicesError> { Ok(Vec::new().into_iter()) }
        fn default_input_device(&self) -> Option<Device> { None }
        fn default_output_device(&self) -> Option<Device> { None }
    }
    impl DeviceTrait for Device {
        fn name(&self) -> Result<String, DeviceNameError> { Err(DeviceNameError) }
        fn default_input_config(&self) -> Result<SupportedStreamConfig, DefaultStreamConfigError> { Err(DefaultStreamConfigError) }
        fn default_output_config(&self) -> Result<SupportedStreamConfig, DefaultStreamConfigError> { Err(DefaultStreamConfigError) }
        fn build_input_stream<T, D, E>(&self, _: &StreamConfig, _: D, _: E, _: Option<Duration>) -> Result<Stream, BuildStreamError>
        where T: SizedSample, D: FnMut(&[T], &InputCallbackInfo) + Send + 'static, E: FnMut(StreamError) + Send + 'static { Err(BuildStreamError) }
        fn build_output_stream<T, D, E>(&self, _: &StreamConfig, _: D, _: E, _: Option<Duration>) -> Result<Stream, BuildStreamError>
        where T: SizedSample, D: FnMut(&mut [T], &OutputCallbackInfo) + Send + 'static, E: FnMut(StreamError) + Send + 'static { Err(BuildStreamError) }
    }
    impl StreamTrait for Stream { fn play(&self) -> Result<(), PlayStreamError> { Ok(()) } fn pause(&self) -> Result<(), PauseStreamError> { Ok(()) } }
}
