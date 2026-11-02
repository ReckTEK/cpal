use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(polling_watcher)");
    // The hosts with no change notification of their own: ALSA, on these systems, always.
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if matches!(os.as_str(), "linux" | "dragonfly" | "freebsd" | "netbsd") {
        println!("cargo:rustc-cfg=polling_watcher");
    }
}
