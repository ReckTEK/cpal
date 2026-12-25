use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

/// How long the server may take to answer. Everything but the sound is done by its main thread, and a device can hold that up: a server that
/// looks at a USB camera as the session starts has been seen to answer nobody for 4 seconds. A program that takes this for a machine without
/// PipeWire has no sound, or stays on a worse host for as long as it runs.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

pub const METADATA_NAME: &str = "metadata.name";
/// Set on a filter that the session manager puts between streams and their sink.
pub const SMART_FILTER: &str = "filter.smart";

// NOTE: the icon name contains bluetooth and etc, not icon-name, but icon_name
// I have tried to get the information, and get
// "device.icon-name": "audio-card-analog",
// "device.icon_name": "video-display",
// So seems the `icon_name` is usable
pub const DEVICE_ICON_NAME: &str = "device.icon_name";

pub mod clock {
    pub const RATE: &str = "clock.rate";
    pub const ALLOWED_RATES: &str = "clock.allowed-rates";
    pub const QUANTUM: &str = "clock.quantum";
    pub const MIN_QUANTUM: &str = "clock.min-quantum";
    pub const MAX_QUANTUM: &str = "clock.max-quantum";
}

pub mod default {
    pub const NAME: &str = "default";
    pub const SINK: &str = "default.audio.sink";
    pub const SOURCE: &str = "default.audio.source";

    /// The name of the node in a value of the metadata, which reads `{"name":"alsa_output.usb"}`.
    pub fn node_name(value: &str) -> Option<String> {
        let (_, rest) = value.split_once("\"name\"")?;
        let rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ':');
        let mut letters = rest.strip_prefix('"')?.chars();
        let mut name = String::new();
        loop {
            match letters.next()? {
                '"' => return Some(name),
                '\\' => name.push(letters.next()?),
                letter => name.push(letter),
            }
        }
    }
}

pub mod audio {
    pub const SINK: &str = "Audio/Sink";
    pub const SOURCE: &str = "Audio/Source";
    pub const DUPLEX: &str = "Audio/Duplex";
    pub const STREAM_OUTPUT: &str = "Stream/Output/Audio";
    pub const STREAM_INPUT: &str = "Stream/Input/Audio";

    // Hidden from "default device" pickers but still directly connectable.
    pub const SINK_INTERNAL: &str = "Audio/Sink/Internal";
    pub const SOURCE_INTERNAL: &str = "Audio/Source/Internal";
    pub const SOURCE_VIRTUAL: &str = "Audio/Source/Virtual";
    pub const DUPLEX_INTERNAL: &str = "Audio/Duplex/Internal";
}

/// Returns the path of the PipeWire socket, checking the standard locations
/// including the parent of `XDG_RUNTIME_DIR` for Snap sandboxes.
///
/// Mirrors libpipewire's own lookup order (`PIPEWIRE_RUNTIME_DIR` ->
/// `XDG_RUNTIME_DIR` -> `/run/pipewire`) so cpal finds the same socket
/// `pw-cli` and other native clients do, even when neither runtime dir
/// env var is set.
pub fn find_socket_path() -> Option<&'static PathBuf> {
    static SOCKET: OnceLock<Option<PathBuf>> = OnceLock::new();
    SOCKET
        .get_or_init(|| {
            fn socket_in(dir: &Path) -> Option<PathBuf> {
                let p = dir.join("pipewire-0");
                p.exists().then_some(p)
            }

            if let Ok(dir) = std::env::var("PIPEWIRE_RUNTIME_DIR") {
                if let Some(p) = socket_in(Path::new(&dir)) {
                    return Some(p);
                }
            }

            if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
                let path = Path::new(&xdg);
                if let Some(p) = socket_in(path) {
                    return Some(p);
                }
                // Snap sets XDG_RUNTIME_DIR to a snap-specific subdirectory but keeps
                // the PipeWire socket in the parent.
                if let Some(p) = path.parent().and_then(socket_in) {
                    return Some(p);
                }
            }

            socket_in(Path::new("/run/pipewire"))
        })
        .as_ref()
}

#[cfg(test)]
mod test {
    use super::default::node_name;

    #[test]
    fn the_default_metadata_name_a_node() {
        assert_eq!(
            node_name(r#"{"name":"alsa_output.pci-0000_00_1f.3"}"#).as_deref(),
            Some("alsa_output.pci-0000_00_1f.3")
        );
        assert_eq!(
            node_name(r#"{ "name" : "a \"b\" \\ c" }"#).as_deref(),
            Some(r#"a "b" \ c"#)
        );
        // Without a colon, as PipeWire's own notation allows it.
        assert_eq!(node_name(r#"{ "name" "sink" }"#).as_deref(), Some("sink"));
        for nothing in ["", "{}", r#"{"name":}"#, r#"{"name":"cut"#, r#"{"name":3}"#] {
            assert_eq!(node_name(nothing), None, "{nothing}");
        }
    }
}
