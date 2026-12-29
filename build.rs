use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(polling_watcher)");
    // The hosts with no change notification of their own: ALSA, on the systems that have it, always, and PulseAudio.
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let polls = match os.as_str() {
        "linux" | "dragonfly" | "netbsd" => true,
        "freebsd" => env::var_os("CARGO_FEATURE_PULSEAUDIO").is_some(),
        _ => false,
    };
    if polls {
        println!("cargo:rustc-cfg=polling_watcher");
    }
}
