//! Windows-only helpers using only std (no extra crates): run at startup, single instance,
//! and higher thread priority for the audio-processing thread.

use std::net::TcpListener;

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const APP: &str = "QuietMic";

#[cfg(windows)]
fn quiet_cmd(program: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    let mut c = std::process::Command::new(program);
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flash
    c
}

/// Register or unregister QuietMic to start when the user logs in.
#[cfg(windows)]
pub fn set_run_at_login(on: bool) -> Result<(), String> {
    let status = if on {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let value = format!("\"{}\" --minimized", exe.display());
        quiet_cmd("reg")
            .args(["add", RUN_KEY, "/v", APP, "/t", "REG_SZ", "/d", &value, "/f"])
            .status()
    } else {
        quiet_cmd("reg").args(["delete", RUN_KEY, "/v", APP, "/f"]).status()
    };
    match status {
        Ok(s) if s.success() || !on => Ok(()),
        Ok(s) => Err(format!("reg.exe failed ({s})")),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(not(windows))]
pub fn set_run_at_login(_on: bool) -> Result<(), String> {
    Err("only supported on Windows".into())
}

/// Holds a localhost port for the app's lifetime so a second copy can detect the first.
pub struct InstanceLock(TcpListener);

const INSTANCE_PORT: u16 = 47_391;

pub fn single_instance() -> Option<InstanceLock> {
    TcpListener::bind(("127.0.0.1", INSTANCE_PORT)).ok().map(InstanceLock)
}

impl InstanceLock {
    /// Handles later launches of QuietMic. The newcomer sends its build ID: the same build →
    /// `on_show` (bring our window up); a different build (an update) → we reply QUIT and call
    /// `on_quit`, so the new version takes over instead of the old one staying up.
    pub fn listen(&self, my_build: String, on_show: impl Fn() + Send + 'static, on_quit: impl Fn() + Send + 'static) {
        use std::io::{BufRead, BufReader, Write};
        if let Ok(l) = self.0.try_clone() {
            std::thread::Builder::new()
                .name("quietmic-instance".into())
                .spawn(move || {
                    for conn in l.incoming() {
                        let Ok(mut c) = conn else { continue };
                        let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut line = String::new();
                        let _ = BufReader::new(&c).read_line(&mut line);
                        let theirs = line.trim();
                        if theirs.is_empty() || theirs == my_build {
                            let _ = c.write_all(b"SHOW\n");
                            on_show();
                        } else {
                            log(&format!("newer launch ({theirs}) is taking over from {my_build}"));
                            let _ = c.write_all(b"QUIT\n");
                            let _ = c.flush();
                            on_quit();
                        }
                    }
                })
                .ok();
        }
    }
}

/// Second launch: tell the running copy our build. Returns the lock if the running copy was a
/// different build and handed over (we start normally); None means "it shows itself, exit".
pub fn handover_from_existing_instance(my_build: &str) -> Option<InstanceLock> {
    use std::io::{BufRead, BufReader, Write};
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], INSTANCE_PORT));
    let Ok(mut c) = std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(800)) else {
        return single_instance();
    };
    let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(3)));
    let _ = c.write_all(format!("{my_build}\n").as_bytes());
    let mut reply = String::new();
    let _ = BufReader::new(&c).read_line(&mut reply);
    if reply.trim() != "QUIT" {
        return None;
    }
    drop(c);
    // Wait for the old copy to exit and free the port.
    for _ in 0..50 {
        if let Some(l) = single_instance() {
            return Some(l);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    None
}

#[cfg(windows)]
mod win {
    #[link(name = "kernel32")]
    extern "system" {
        pub fn GetCurrentThread() -> isize;
        pub fn SetThreadPriority(thread: isize, priority: i32) -> i32;
    }
    #[link(name = "winmm")]
    extern "system" {
        pub fn timeBeginPeriod(ms: u32) -> u32;
    }
    pub const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;
}

/// Raise the calling thread's priority so games / browsers can't starve the noise suppression.
pub fn boost_current_thread() {
    #[cfg(windows)]
    unsafe {
        win::SetThreadPriority(win::GetCurrentThread(), win::THREAD_PRIORITY_TIME_CRITICAL);
        win::timeBeginPeriod(1);
    }
}

/// Folder for settings and the log file.
pub fn app_dir() -> Option<std::path::PathBuf> {
    dirs::config_dir().map(|d| d.join("QuietMic"))
}

fn utc_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // civil-from-days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Appends a line to %APPDATA%\QuietMic\quietmic.log (kept under ~1 MB).
pub fn log(msg: &str) {
    use std::io::Write;
    let Some(dir) = app_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("quietmic.log");
    if std::fs::metadata(&path).map(|m| m.len() > 1_000_000).unwrap_or(false) {
        let _ = std::fs::rename(&path, dir.join("quietmic.old.log"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{} {}", utc_stamp(), msg);
    }
}

/// Logs panics (the release build aborts on panic, so this is the only trace).
pub fn install_panic_log() {
    std::panic::set_hook(Box::new(|info| {
        log(&format!("PANIC: {info}"));
        // A freshly auto-installed version that crashes puts the previous one back.
        crate::updater::rollback_if_fresh_update("crash");
    }));
}

/// Opens a folder in Explorer.
pub fn open_folder(path: &std::path::Path) {
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(not(windows))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    #[test]
    fn stamp_format() {
        let s = super::utc_stamp();
        assert_eq!(s.len(), 23, "{s}");
        assert!(s.starts_with("20"));
    }
}

/// QuietMic icon as RGBA pixels (`size`×`size`): teal disc (grey when off) with a white mic.
/// Used for the window, taskbar and tray.
pub fn icon_rgba(on: bool, size: usize) -> Vec<u8> {
    let n = size;
    let sc = n as f32 / 32.0;
    let mut px = vec![0u8; n * n * 4];
    let (r, g, b) = if on { (32u8, 178u8, 150u8) } else { (120u8, 120u8, 120u8) };
    for y in 0..n {
        for x in 0..n {
            // work in 32-unit coordinates
            let (fx, fy) = ((x as f32 + 0.5) / sc - 16.0, (y as f32 + 0.5) / sc - 16.0);
            let d = (fx * fx + fy * fy).sqrt();
            let a = ((15.5 - d) * sc).clamp(0.0, 1.0);
            if a <= 0.0 {
                continue;
            }
            let i = (y * n + x) * 4;
            let capsule = fx.abs() <= 4.0
                && (-9.0..=3.0).contains(&fy)
                && !(fy < -5.0 && (fx * fx + (fy + 5.0) * (fy + 5.0)) > 16.0)
                && !(fy > -1.0 && (fx * fx + (fy + 1.0) * (fy + 1.0)) > 16.0);
            let stand = (fx.abs() <= 1.0 && (4.0..=9.0).contains(&fy)) || (fx.abs() <= 5.0 && (9.0..=10.5).contains(&fy));
            let (cr, cg, cb) = if capsule || stand { (255, 255, 255) } else { (r, g, b) };
            px[i] = cr;
            px[i + 1] = cg;
            px[i + 2] = cb;
            px[i + 3] = (a * 255.0) as u8;
        }
    }
    px
}
