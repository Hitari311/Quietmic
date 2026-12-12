fn main() {
    // Rebuild when the commit changes so the build ID shown in the app is never stale.
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    println!("cargo:rerun-if-changed=build.rs");
}
