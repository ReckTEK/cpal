//! ASIO backend, over hand-written bindings to the driver interface.
//!
//! Available on x64 Windows with the `asio` feature. Drivers are read from the registry at run
//! time and nothing is needed at build time. A process can run one driver; see [`session`].

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{
    BufferSize, CallbackInfo, ChannelCount, Data, DeviceDescription, DeviceDescriptionBuilder,
    DeviceId, Error, ErrorKind, FrameCount, SampleFormat, StreamConfig, StreamInstant,
    SupportedBufferSize, SupportedStreamConfig, SupportedStreamConfigRange,
    host::ErrorCallbackArc,
    iter::{SupportedInputConfigs, SupportedLoopbackConfigs, SupportedOutputConfigs},
    traits::{DeviceTrait, HostTrait, StreamTrait},
};

pub mod driver;
mod registry;
pub mod session;

use session::{DriverInfo, Session, SessionOptions, SessionStream};

/// What each driver reported the last time it could be read: while one driver runs, the others
/// cannot be loaded.
static KNOWN: Mutex<Option<HashMap<String, DriverInfo>>> = Mutex::new(None);

fn remember(name: &str, info: &DriverInfo) {
    KNOWN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(name.to_owned(), info.clone());
}

/// What a driver offers: read once, then remembered. A driver that cannot be read says why.
fn read_driver(name: &str) -> Result<DriverInfo, Error> {
    let known = KNOWN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|known| known.get(name).cloned());
    if let Some(info) = known {
        return Ok(info);
    }
    let info = Session::probe(name)?;
    remember(name, &info);
    Ok(info)
}

/// The host for ASIO.
#[derive(Debug)]
pub struct Host;

impl Host {
    pub fn new() -> Result<Self, Error> {
        Ok(Host)
    }
}

/// The ASIO drivers on this machine.
pub type Devices = std::vec::IntoIter<Device>;

impl HostTrait for Host {
    type Devices = Devices;
    type Device = Device;

    fn is_available() -> bool {
        !registry::driver_names().is_empty()
    }

    /// The registry's names. No driver is loaded until something asks what it can do.
    fn devices(&self) -> Result<Self::Devices, Error> {
        let devices: Vec<Device> = registry::driver_names()
            .into_iter()
            .map(|name| Device { name })
            .collect();
        Ok(devices.into_iter())
    }

    fn default_input_device(&self) -> Option<Self::Device> {
        // ASIO has no default device: the first that has inputs.
        self.devices()
            .ok()?
            .find(|d| d.info().is_ok_and(|info| info.inputs > 0))
    }

    fn default_output_device(&self) -> Option<Self::Device> {
        // ASIO has no default device: the first that has outputs.
        self.devices()
            .ok()?
            .find(|d| d.info().is_ok_and(|info| info.outputs > 0))
    }
}

/// An ASIO driver.
#[derive(Clone, Debug)]
pub struct Device {
    name: String,
}

impl PartialEq for Device {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Eq for Device {}

impl std::hash::Hash for Device {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl std::fmt::Display for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

impl Device {
    fn info(&self) -> Result<DriverInfo, Error> {
        read_driver(&self.name)
    }

    fn configs(&self, info: &DriverInfo, channels: u32) -> Vec<SupportedStreamConfigRange> {
        let sizes = info.buffer_sizes;
        let buffer = SupportedBufferSize::Range {
            min: sizes.min,
            max: sizes.max,
        };
        let mut configs = Vec::new();
        for &rate in &info.sample_rates {
            for count in 1..=channels.min(u32::from(ChannelCount::MAX)) {
                configs.push(SupportedStreamConfigRange::new(
                    count as ChannelCount,
                    rate,
                    rate,
                    buffer,
                    SampleFormat::F32,
                ));
            }
        }
        configs
    }

    fn default_config(
        &self,
        info: &DriverInfo,
        channels: u32,
    ) -> Result<SupportedStreamConfig, Error> {
        if channels == 0 {
            return Err(Error::with_message(
                ErrorKind::UnsupportedOperation,
                "this ASIO driver has no channels in that direction",
            ));
        }
        let rate = if info.sample_rate > 0.0 {
            info.sample_rate as u32
        } else {
            *info.sample_rates.first().ok_or_else(|| {
                Error::with_message(
                    ErrorKind::UnsupportedConfig,
                    "this ASIO driver accepts none of the common sample rates",
                )
            })?
        };
        let sizes = info.buffer_sizes;
        Ok(SupportedStreamConfig::new(
            channels.min(u32::from(ChannelCount::MAX)) as ChannelCount,
            rate,
            SupportedBufferSize::Range {
                min: sizes.min,
                max: sizes.max,
            },
            SampleFormat::F32,
        ))
    }

    /// The driver's running session, or a new one. A second stream must fit what is running.
    fn session_for(&self, config: &StreamConfig) -> Result<Arc<Session>, Error> {
        let options = SessionOptions {
            sample_rate: Some(config.sample_rate),
            period_frames: match config.buffer_size {
                BufferSize::Fixed(frames) => Some(frames),
                BufferSize::Default => None,
            },
        };
        if let Some(session) = Session::running(&self.name) {
            let state = session.state();
            let same_rate = state.sample_rate == f64::from(config.sample_rate);
            let same_period = options.period_frames.is_none_or(|frames| {
                session.options().period_frames == Some(frames) || state.period_frames == frames
            });
            if !same_rate || !same_period {
                return Err(Error::with_message(
                    ErrorKind::DeviceBusy,
                    format!(
                        "the ASIO driver {} already runs at {} Hz with a period of {} frames",
                        self.name, state.sample_rate, state.period_frames
                    ),
                ));
            }
            return Ok(session);
        }
        if Session::any_running() {
            return Err(Error::with_message(
                ErrorKind::DeviceBusy,
                format!(
                    "another ASIO driver is running, so {} cannot start: a process can run only one",
                    self.name
                ),
            ));
        }
        let name = self.name.clone();
        Session::open(&self.name, options, move || registry::create_driver(&name))
    }
}

fn require_f32(sample_format: SampleFormat) -> Result<(), Error> {
    if sample_format == SampleFormat::F32 {
        Ok(())
    } else {
        Err(Error::with_message(
            ErrorKind::UnsupportedConfig,
            "ASIO streams here are f32; the driver's own format is converted to and from it",
        ))
    }
}

impl DeviceTrait for Device {
    type SupportedInputConfigs = SupportedInputConfigs;
    type SupportedOutputConfigs = SupportedOutputConfigs;
    type SupportedLoopbackConfigs = SupportedLoopbackConfigs;
    type Stream = Stream;

    fn description(&self) -> Result<DeviceDescription, Error> {
        // Only from what is already known: a description must not load a driver.
        let known = KNOWN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|known| known.get(&self.name).cloned());
        let builder = DeviceDescriptionBuilder::new(&self.name).driver(&self.name);
        Ok(match known {
            Some(info) => builder
                .direction(crate::device_description::direction_from_counts(
                    Some(info.inputs.min(u32::from(ChannelCount::MAX)) as ChannelCount),
                    Some(info.outputs.min(u32::from(ChannelCount::MAX)) as ChannelCount),
                ))
                .build(),
            None => builder.build(),
        })
    }

    fn id(&self) -> Result<DeviceId, Error> {
        Ok(DeviceId::new(crate::platform::HostId::Asio, &self.name))
    }

    fn supports_input(&self) -> bool {
        self.info()
            .is_ok_and(|info| info.inputs > 0 && !info.sample_rates.is_empty())
    }

    fn supports_output(&self) -> bool {
        self.info()
            .is_ok_and(|info| info.outputs > 0 && !info.sample_rates.is_empty())
    }

    fn supported_input_configs(&self) -> Result<Self::SupportedInputConfigs, Error> {
        let info = self.info()?;
        Ok(self.configs(&info, info.inputs).into_iter())
    }

    fn supported_output_configs(&self) -> Result<Self::SupportedOutputConfigs, Error> {
        let info = self.info()?;
        Ok(self.configs(&info, info.outputs).into_iter())
    }

    fn default_input_config(&self) -> Result<SupportedStreamConfig, Error> {
        let info = self.info()?;
        self.default_config(&info, info.inputs)
    }

    fn default_output_config(&self) -> Result<SupportedStreamConfig, Error> {
        let info = self.info()?;
        self.default_config(&info, info.outputs)
    }

    fn build_input_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        _timeout: Option<Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&Data, &CallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        crate::validate_stream_config(&config)?;
        require_f32(sample_format)?;
        let session = self.session_for(&config)?;
        let error: ErrorCallbackArc = Arc::new(Mutex::new(error_callback));
        let stream = session.add_input(usize::from(config.channels), data_callback, error)?;
        Ok(Stream { stream })
    }

    fn build_output_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        _timeout: Option<Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&mut Data, &CallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        crate::validate_stream_config(&config)?;
        require_f32(sample_format)?;
        let session = self.session_for(&config)?;
        let error: ErrorCallbackArc = Arc::new(Mutex::new(error_callback));
        let stream = session.add_output(usize::from(config.channels), data_callback, error)?;
        Ok(Stream { stream })
    }
}

/// A stream on the running driver.
pub struct Stream {
    stream: SessionStream,
}

impl StreamTrait for Stream {
    fn start(&self) -> Result<(), Error> {
        self.stream.start()
    }

    fn pause(&self) -> Result<(), Error> {
        self.stream.pause();
        Ok(())
    }

    fn stop(&self, _timeout: Option<Duration>) -> Result<(), Error> {
        self.stream.pause();
        Ok(())
    }

    fn now(&self) -> StreamInstant {
        self.stream.session().now()
    }

    fn buffer_size(&self) -> Result<FrameCount, Error> {
        Ok(self.stream.session().state().period_frames)
    }
}
