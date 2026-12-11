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
    /// Calls `on_show` whenever another copy of QuietMic is launched (it asks us to show ourselves).
    pub fn listen(&self, on_show: impl Fn() + Send + 'static) {
        if let Ok(l) = self.0.try_clone() {
            std::thread::Builder::new()
                .name("quietmic-instance".into())
                .spawn(move || {
                    for conn in l.incoming() {
                        if conn.is_ok() {
                            on_show();
                        }
                    }
                })
                .ok();
        }
    }
}

/// Second launch: ask the running copy to show its window.
pub fn notify_existing_instance() {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], INSTANCE_PORT));
    let _ = std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(500));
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
