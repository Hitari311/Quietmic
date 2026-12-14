//! Keeps the cable's *recording* side (e.g. "CABLE Output") at 100 % volume.
//!
//! Call apps with automatic gain control (Telegram, Discord, Skype, browsers using WebRTC) can
//! turn the Windows recording volume of the mic they use down when something is loud, and then
//! raise it again only slowly — your voice is far too quiet for minutes, then normal again.
//! QuietMic already sets a steady, finished level, so this guard checks the volume once a
//! second and puts it back to 100 % (and unmutes it), noting what happened in the log and the
//! window.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::platform::log;

static ENABLED: AtomicBool = AtomicBool::new(true);
/// The cable's playback side QuietMic writes to (e.g. "CABLE Input (VB-Audio Virtual Cable)").
static OUTPUT: Mutex<Option<String>> = Mutex::new(None);
/// Times the volume was put back (shown in diagnostics).
static RESTORES: AtomicU32 = AtomicU32::new(0);
/// Last thing the guard did, with when (shown in the window for a minute).
static NOTE: Mutex<Option<(Instant, String)>> = Mutex::new(None);

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

pub fn set_output(name: Option<&str>) {
    if let Ok(mut g) = OUTPUT.lock() {
        *g = name.map(String::from);
    }
}

pub fn restores() -> u32 {
    RESTORES.load(Ordering::Relaxed)
}

/// A recent note for the window (None after a minute).
pub fn recent_note() -> Option<String> {
    let g = NOTE.lock().ok()?;
    let (t, s) = g.as_ref()?;
    (t.elapsed() < Duration::from_secs(60)).then(|| s.clone())
}

fn note(s: String) {
    log(&s);
    if let Ok(mut g) = NOTE.lock() {
        *g = Some((Instant::now(), s));
    }
}

/// The recording endpoint that belongs to the playback endpoint `output`:
/// "CABLE Input (VB-Audio Virtual Cable)" → "CABLE Output (VB-Audio Virtual Cable)".
pub fn recording_side(output: &str) -> Option<String> {
    let lower = output.to_lowercase();
    let i = lower.find("input")?;
    Some(format!("{}Output{}", &output[..i], &output[i + "input".len()..]))
}

/// Chooses the endpoint to guard among the recording devices' names.
pub fn pick<'a>(names: &'a [String], output: Option<&str>) -> Option<&'a String> {
    if let Some(want) = output.and_then(recording_side) {
        let w = want.to_lowercase();
        if let Some(n) = names.iter().find(|n| n.to_lowercase() == w) {
            return Some(n);
        }
        // Windows may shorten or decorate names: match on the part before " (".
        let head = w.split(" (").next().unwrap_or(&w).to_string();
        if let Some(n) = names.iter().find(|n| n.to_lowercase().starts_with(&head)) {
            return Some(n);
        }
    }
    names.iter().find(|n| n.to_lowercase().contains("cable output"))
}

#[cfg(windows)]
pub fn spawn() {
    let _ = std::thread::Builder::new().name("quietmic-cablevol".into()).spawn(win::run);
}

#[cfg(not(windows))]
pub fn spawn() {}

#[cfg(windows)]
mod win {
    use super::*;
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{eCapture, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE};
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ};

    struct Target {
        name: String,
        vol: IAudioEndpointVolume,
    }

    /// All active recording endpoints with their friendly names.
    unsafe fn endpoints() -> windows::core::Result<Vec<(String, windows::Win32::Media::Audio::IMMDevice)>> {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let coll = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
        let mut out = Vec::new();
        for i in 0..coll.GetCount()? {
            let dev = coll.Item(i)?;
            let props = dev.OpenPropertyStore(STGM_READ)?;
            let pv = props.GetValue(&PKEY_Device_FriendlyName)?;
            // VT_LPWSTR
            let name = pv.Anonymous.Anonymous.Anonymous.pwszVal.to_string().unwrap_or_default();
            if !name.is_empty() {
                out.push((name, dev));
            }
        }
        Ok(out)
    }

    unsafe fn find(output: Option<&str>) -> windows::core::Result<Option<Target>> {
        let eps = endpoints()?;
        let names: Vec<String> = eps.iter().map(|(n, _)| n.clone()).collect();
        let Some(want) = pick(&names, output) else { return Ok(None) };
        let dev = &eps.iter().find(|(n, _)| n == want).expect("picked from this list").1;
        let vol: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None)?;
        Ok(Some(Target { name: want.clone(), vol }))
    }

    pub fn run() {
        if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
            log("cable volume guard: COM init failed; not running");
            return;
        }
        let mut target: Option<Target> = None;
        let mut target_for: Option<Option<String>> = None;
        let mut last_scan: Option<Instant> = None;
        let mut fails = 0u32;
        loop {
            std::thread::sleep(Duration::from_secs(1));
            if !ENABLED.load(Ordering::Relaxed) {
                continue;
            }
            let output = OUTPUT.lock().map(|g| g.clone()).unwrap_or(None);
            let rescan = target.is_none() && last_scan.map_or(true, |t| t.elapsed() >= Duration::from_secs(10));
            if rescan || target_for.as_ref() != Some(&output) {
                last_scan = Some(Instant::now());
                target_for = Some(output.clone());
                target = match unsafe { find(output.as_deref()) } {
                    Ok(t) => t,
                    Err(e) => {
                        if fails < 3 {
                            log(&format!("cable volume guard: can't list recording devices: {e}"));
                        }
                        fails += 1;
                        None
                    }
                };
                if let Some(t) = &target {
                    log(&format!("cable volume guard: watching \"{}\"", t.name));
                }
            }
            let Some(t) = &target else { continue };
            let res: windows::core::Result<()> = unsafe {
                (|| {
                    let level = t.vol.GetMasterVolumeLevelScalar()?;
                    if level < 0.99 {
                        t.vol.SetMasterVolumeLevelScalar(1.0, std::ptr::null())?;
                        RESTORES.fetch_add(1, Ordering::Relaxed);
                        note(format!(
                            "\"{}\" was turned down to {:.0}% (usually a call app's automatic gain control) — set back to 100%",
                            t.name,
                            level * 100.0
                        ));
                    }
                    if t.vol.GetMute()?.as_bool() {
                        t.vol.SetMute(false, std::ptr::null())?;
                        RESTORES.fetch_add(1, Ordering::Relaxed);
                        note(format!("\"{}\" was muted in Windows — unmuted it (use QuietMic's mute instead)", t.name));
                    }
                    Ok(())
                })()
            };
            if res.is_err() {
                target = None; // device went away; find it again
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_recording_side_of_the_cable() {
        assert_eq!(recording_side("CABLE Input (VB-Audio Virtual Cable)").as_deref(), Some("CABLE Output (VB-Audio Virtual Cable)"));
        assert_eq!(recording_side("VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)").as_deref(), Some("VoiceMeeter Output (VB-Audio VoiceMeeter VAIO)"));
        assert_eq!(recording_side("Speakers (Realtek)"), None);
        let names: Vec<String> = ["Microphone (HyperX QuadCast S)", "CABLE Output (VB-Audio Virtual Cable)", "CABLE-A Output (VB-Audio Cable A)"].iter().map(|s| s.to_string()).collect();
        assert_eq!(pick(&names, Some("CABLE Input (VB-Audio Virtual Cable)")).map(|s| s.as_str()), Some("CABLE Output (VB-Audio Virtual Cable)"));
        assert_eq!(pick(&names, Some("CABLE-A Input (VB-Audio Cable A)")).map(|s| s.as_str()), Some("CABLE-A Output (VB-Audio Cable A)"));
        assert_eq!(pick(&names, None).map(|s| s.as_str()), Some("CABLE Output (VB-Audio Virtual Cable)"));
        // Never touches a real mic.
        let mics: Vec<String> = vec!["Microphone (HyperX QuadCast S)".into()];
        assert_eq!(pick(&mics, Some("Speakers (Realtek)")), None);
    }
}
