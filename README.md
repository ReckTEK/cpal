# CPAL - Cross-Platform Audio Library

[![Actions Status](https://github.com/RustAudio/cpal/actions/workflows/platforms.yml/badge.svg)](https://github.com/RustAudio/cpal/actions/workflows/platforms.yml) [![Crates.io](https://img.shields.io/crates/v/cpal.svg)](https://crates.io/crates/cpal) [![docs.rs](https://docs.rs/cpal/badge.svg)](https://docs.rs/cpal/)

Low-level library for audio input and output, written in Rust.

For higher-level audio playback and capture, consider [Rodio](https://github.com/RustAudio/rodio) or similar libraries.

## Supported Functionality

- Enumerate audio hosts, devices, and their supported stream configurations.
- Look up devices by stable ID or by default input/output role.
- Inspect device metadata: name, manufacturer, type, and bus type.
- Build input, output, duplex, and loopback streams with compile-time or runtime sample formats.
- Play, pause, and query the buffer size and clock of a stream.

## Supported Platforms

| Platform | Default Backend | Optional Backends |
| -------- | --------------- | ----------------- |
| Android | AAudio | - |
| FreeBSD | OSS | JACK, PipeWire, PulseAudio |
| BSD | ALSA | JACK, PipeWire, PulseAudio |
| iOS | CoreAudio | - |
| Linux | ALSA | JACK, PipeWire, PulseAudio |
| macOS | CoreAudio | JACK |
| tvOS | CoreAudio | - |
| visionOS | CoreAudio | - |
| WebAssembly | Web Audio API | Audio Worklet |
| Windows | WASAPI | ASIO, JACK |

## Linux Build Dependencies

On Linux, building cpal requires the ALSA development files: `libasound2-dev` on Debian and Ubuntu, `alsa-lib-devel` on Fedora.

ALSA is needed even when using JACK, PipeWire, or PulseAudio.

The optional `realtime-dbus` feature additionally requires `libdbus-1-dev` (Debian/Ubuntu) or `dbus-devel` (Fedora). See [ALSA Real-Time Priority Promotion](#alsa-real-time-priority-promotion).

## Minimum Supported Versions

The minimum Rust version (MSRV) and minimum operating system / runtime version both depend on which audio backend and features you're using, as each platform has different dependencies:

| Backend | Platforms | MSRV | Minimum OS / runtime |
| ------- | --------- | ---- | -------------------- |
| AAudio | Android | 1.85 | Android 8.0 (API 26) |
| ALSA | Linux, BSD | 1.85 | — |
| CoreAudio | macOS | 1.85 | macOS 14.2 (loopback recording requires 14.6+) |
| CoreAudio | iOS | 1.85 | — |
| CoreAudio | tvOS | nightly | — |
| CoreAudio | visionOS | 1.85 | — |
| JACK | Linux, BSD, macOS, Windows | 1.88 | — |
| OSS | FreeBSD | 1.85 | FreeBSD 8.0 |
| PipeWire | Linux, BSD | 1.85 | PipeWire 0.3.53 |
| PulseAudio | Linux, BSD | 1.88 | — |
| WASAPI / ASIO | Windows | 1.85 | Windows 10 |
| New WASAPI (`-F wasapi-winrt`) | Windows | 1.95 | Windows 10 |
| New ASIO (`-F asio-new`) | Windows | 1.100 | Windows 10 |
| WASM (`wasm32-unknown-unknown`) | WebAssembly | 1.85 | — |
| WASM (`wasm32-unknown-emscripten`) | WebAssembly | 1.85 | Emscripten 6.0.3, wasm-bindgen 0.2.127 |
| WASM (`audioworklet`) | WebAssembly | nightly | — |

The `audioworklet` backend additionally requires `-Zbuild-std` with atomics support enabled.

## Optional Features

| Feature | Platform | Description |
| ------- | -------- | ----------- |
| `asio` | Windows | ASIO backend for low-latency audio, bypassing the Windows audio stack, x64. The ReckTEK fork binds the driver interface by hand: drivers are found in the registry at run time, and nothing is needed at build time. |
| `asio-new` | Windows | Experimental pure-Rust ASIO implementation with multi-driver support and no external build requirements. |
| `audioworklet` | WebAssembly (`wasm32-unknown-unknown`) | Audio Worklet backend for lower-latency web audio than the default Web Audio API, running audio on a dedicated thread. Requires atomics support (`RUSTFLAGS="-C target-feature=+atomics,+bulk-memory,+mutable-globals"`) and `Cross-Origin` headers for `SharedArrayBuffer`. See the `audioworklet` example. |
| `custom` | All | User-defined backend implementations for audio systems not natively supported by CPAL. See `examples/custom.rs`. |
| `jack` | Linux, BSD, macOS, Windows | JACK Audio Connection Kit backend for pro-audio routing and inter-application connectivity. Requires `libjack-jackd2-dev` (Debian/Ubuntu) or `jack-devel` (Fedora). |
| `pipewire` | Linux, BSD | PipeWire media server backend. Requires `libpipewire-0.3-dev` (Debian/Ubuntu) or `pipewire-devel` (Fedora). |
| `pulseaudio` | Linux, BSD | PulseAudio sound server backend. Requires `libpulse-dev` (Debian/Ubuntu) or `pulseaudio-libs-devel` (Fedora). |
| `realtime` | Android, Linux, Windows | Raises the audio callback thread to real-time or high-priority scheduling for lower latency. On Linux it asks the kernel, then `rtkit`, then the desktop portal, and needs no library and no configuration on a desktop. |
| `realtime-dbus` | Linux | Not needed in this fork, whose `realtime` asks `rtkit` itself. Implies `realtime` on all platforms. Requires `libdbus-1-dev` on Linux. |
| `wasapi-winrt` | Windows | Rewrite of the WASAPI host, intended to replace the current one soon. |
| `wasm-bindgen` | WebAssembly (`wasm32-unknown-emscripten`, `wasm32-unknown-unknown`) | Web Audio API backend for browser-based audio; required for any WebAssembly audio support. See the `webaudio` example. |

See the [beep example](examples/beep.rs) for selecting the backend at runtime.

## Compiling for Android

Package and build with [`cargo-apk`](https://github.com/rust-mobile/cargo-apk); see `examples/android` for a working `Cargo.toml` and entry point.

CPAL embedded via JNI, `flutter_rust_bridge`, or another harness outside `cargo-apk` needs the AAudio backend's `JavaVM`/`Activity` context set manually. Set it before any CPAL call, from`JNI_OnLoad` or equivalent, to prevent a panic:

```rust
ndk_context::initialize_android_context(vm_ptr, activity_ptr);
```

## Compiling for WebAssembly

If you are interested in using CPAL with WebAssembly, please see [this guide](https://github.com/RustAudio/cpal/wiki/Setting-up-a-new-CPAL-WASM-project) in our Wiki which walks through setting up a new project from scratch. Some of the examples in this repository also provide working configurations that you can use as reference.

## Troubleshooting

### No Default Device Available

If you receive errors about no default input or output device:

- **Linux/PipeWire:** Check that PipeWire is running: `pw-cli info`
- **Linux/PulseAudio:** Check that PulseAudio is running: `pulseaudio --check`
- **macOS:** Check System Preferences > Sound for available devices
- **Mobile (iOS/Android):** Ensure your app has microphone/audio permissions
- **Windows:** Verify your audio device is enabled in Sound Settings

## ALSA, PipeWire, and PulseAudio

When PipeWire or PulseAudio is running, it holds the ALSA `default` device exclusively. A second stream attempting to open it via the ALSA host will fail with a `DeviceBusy` error. To route audio through the sound server via ALSA, use the bridge devices `pipewire` or `pulse` instead of `default`. Better yet, use the `pipewire` or `pulseaudio` cpal features for native integration.

On targets without a sound server, address devices directly as `hw:` or `plughw:`.

### Buffer Size Issues

`BufferSize::Default` uses the system-configured device default, which on **ALSA** can range from a PipeWire quantum (typically 1024 frames) to `u32::MAX` on misconfigured or exotic hardware. A very deep buffer causes samples to be consumed far faster than audible playback, making audio appear to fast-forward ahead of actual output.

Configure the system and/or request a fixed size in your application:

| System | File | Setting |
| ------ | ---- | ------- |
| ALSA | `~/.asoundrc` or `/etc/asound.conf` | `buffer_size`, `periods` * `period_size` |
| PipeWire | `~/.config/pipewire/pipewire.conf.d/` | `default.clock.quantum` |
| PulseAudio | `~/.config/pulse/daemon.conf` | `default-fragments` * `default-fragment-size-msec` |

```rust
config.buffer_size = cpal::BufferSize::Fixed(1024);
```

Query `device.default_output_config()?.buffer_size()` for valid ranges. Smaller buffers reduce latency but increase CPU load and the risk of glitches.

### PipeWire Audio Glitches

If a stream's sample rate does not match PipeWire's clock rate, PipeWire resamples it. On the ALSA, JACK, and PulseAudio compatibility layers it provides, that can cause audible glitches or underruns, especially at small buffer sizes, without an xrun being reported.

The native `pipewire` cpal feature is less susceptible to it, but if you must use a PipeWire bridge, then match the stream's sample rate to PipeWire's clock rate, or remove the mismatched rate from `default.clock.allowed-rates`. Larger, power-of-two buffer sizes tend to help as well.

### ALSA Real-Time Priority Promotion

RT promotion is only attempted for a whitelist of PCM types: direct hardware PCMs (`hw:`) and pure format-conversion plugins (linear, A-law, mu-law, ADPCM, float, IEC 958).

`RealtimeDenied` is emitted on the error callback when the device is not eligible, or when the kernel, `rtkit` and the desktop portal all refuse; its message has their answers. While RT priority is desirable for low latency, the stream will continue to play at the default scheduling priority.

On Linux, `realtime` asks the kernel first, which agrees for `CAP_SYS_NICE`, root, or an `rtprio` limit granted in `limits.conf` (e.g. `@audio - rtprio 95`) or systemd's `LimitRTPRIO`, and then `rtkit`, which most desktops have. Either way the kernel then ends a process whose real-time thread computes for 200 ms without a sleep.

Independently of RT scheduling, some systems need the user added to the `audio` group for ALSA device access via `udev` (`usermod -aG audio "$USER"`, then re-login).

### Build Errors

If you are unable to build the library:

- Verify you have installed the required development libraries, as documented above

## Duplex Devices

cpal doesn't compose devices itself; it needs a device that already claims both capture and playback.

On ALSA, that needs no extra setup if capture and playback are on the same `hw:`/`plughw:` device (most built-in and USB audio). If they are on separate cards, combine them into one named PCM with ALSA's `asym` plugin in `~/.asoundrc` or `/etc/asound.conf`, then address that name as the device.

On JACK, any client can register both input and output ports, so `default_duplex_device` needs no additional server-side setup beyond a running `jackd`.

## Examples

CPAL comes with several examples in `examples/`.

Run an example with:

```sh
cargo run --example beep
```

For platform-specific features, enable the relevant features:

```sh
cargo run --example beep --features asio        # Windows ASIO backend
cargo run --example beep --features jack        # JACK backend
cargo run --example beep --features pipewire    # PipeWire backend
cargo run --example beep --features pulseaudio  # PulseAudio backend
```

## Contributing

Contributions are welcome! Please see [CONTRIBUTING.md](CONTRIBUTING.md) for guidelines.

## Resources

- **Documentation:** [docs.rs/cpal](https://docs.rs/cpal)
- **Examples:** [examples/](examples/) directory in this repository
- **Higher-level playback and capture:** [Rodio](https://github.com/RustAudio/rodio) or similar libraries
- **Discord:** Join the [#cpal channel](https://discord.gg/vPmmSgJSPV) for questions and discussion
- **GitHub:** [Report issues](https://github.com/RustAudio/cpal/issues) and [view source code](https://github.com/RustAudio/cpal)
- **RustAudio:** Part of the [RustAudio organization](https://github.com/RustAudio)

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE) for details.
