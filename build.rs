fn main() {
    // Rebuild when the commit changes so the build ID shown in the app is never stale.
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/quietmic.ico");
    // Windows: embed the app icon and product info into quietmic.exe (Explorer, taskbar,
    // shortcuts). A failure here only costs the icon, never the build.
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/quietmic.ico");
        res.set("FileDescription", "QuietMic - AI noise suppression");
        res.set("ProductName", "QuietMic");
        if let Err(e) = res.compile() {
            println!("cargo:warning=icon not embedded: {e}");
        }
    }
}
