use std::{
    ffi::OsString,
    fmt,
    hash::Hash,
    mem,
    os::windows::ffi::OsStringExt,
    ptr, slice,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64},
    },
    time::Duration,
};

use crate::{
    BufferSize, COMMON_SAMPLE_RATES, CallbackInfo, Data, DeviceDescription,
    DeviceDescriptionBuilder, DeviceDirection, DeviceId, DeviceType, Error, ErrorKind, FrameCount,
    InterfaceType, SampleFormat, SampleRate, StreamConfig, SupportedBufferSize,
    SupportedStreamConfig, SupportedStreamConfigRange,
    error::ResultExt,
    host::{
        ErrorCallbackArc,
        com::{self, ComString},
    },
    iter::{SupportedInputConfigs, SupportedLoopbackConfigs, SupportedOutputConfigs},
    traits::DeviceTrait,
};

use windows::{
    Win32::{
        Devices::Properties,
        Foundation::{ERROR_TIMEOUT, PROPERTYKEY},
        Media::{Audio, Audio::IAudioRenderClient, KernelStreaming, Multimedia},
        System::{
            Com,
            Com::{STGM_READ, StructuredStorage},
            Threading,
            Variant::{VT_LPWSTR, VT_UI4},
        },
        UI::Shell::PropertiesSystem::IPropertyStore,
    },
    core::{GUID, Interface},
};

use super::stream::{AudioClientFlow, DefaultDeviceMonitor, PlaybackState, Stream, StreamInner};

// PKEY_AudioEndpoint properties not yet in windows-rs

/// PKEY_AudioEndpoint_FormFactor (PID 0) - VT_UI4 containing EndpointFormFactor enum
const PKEY_AUDIOENDPOINT_FORMFACTOR: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x1da5d803_d492_4edd_8c23_e0c0ffee7f0e),
    pid: 0,
};

/// PKEY_AudioEndpoint_JackSubType (PID 8) - VT_LPWSTR containing KS node type GUID
const PKEY_AUDIOENDPOINT_JACKSUBTYPE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x1da5d803_d492_4edd_8c23_e0c0ffee7f0e),
    pid: 8,
};

const LOW_LATENCY_FLAGS: u32 = Audio::AUDCLNT_STREAMFLAGS_EVENTCALLBACK;

const DEFAULT_FLAGS: u32 = LOW_LATENCY_FLAGS
    | Audio::AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
    | Audio::AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;

/// Wrapper because of that stupid decision to remove `Send` and `Sync` from raw pointers.
#[derive(Clone)]
struct IAudioClientWrapper(Audio::IAudioClient);
unsafe impl Send for IAudioClientWrapper {}
unsafe impl Sync for IAudioClientWrapper {}

/// Distinguishes how a `Device` was obtained so streams know which activation path to use.
#[derive(Clone, Debug)]
enum DeviceHandle {
    DefaultOutput,
    DefaultInput,
    Specific(Audio::IMMDevice),
}

/// An opaque type that identifies an end point.
#[derive(Clone)]
pub struct Device {
    device: DeviceHandle,
    /// We cache an uninitialized `IAudioClient` so that we can call functions from it without
    /// having to create/destroy audio clients all the time.
    future_audio_client: Arc<Mutex<Option<IAudioClientWrapper>>>, // TODO: add NonZero around the ptr
}

impl DeviceTrait for Device {
    type SupportedInputConfigs = SupportedInputConfigs;
    type SupportedOutputConfigs = SupportedOutputConfigs;
    type SupportedLoopbackConfigs = SupportedLoopbackConfigs;
    type Stream = Stream;

    fn description(&self) -> Result<DeviceDescription, Error> {
        Device::description(self)
    }

    fn id(&self) -> Result<DeviceId, Error> {
        Self::id(self)
    }

    fn supports_input(&self) -> bool {
        self.data_flow() == Audio::eCapture
    }

    fn supports_output(&self) -> bool {
        self.data_flow() == Audio::eRender
    }

    fn supports_loopback(&self) -> bool {
        self.data_flow() == Audio::eRender
    }

    fn supported_input_configs(&self) -> Result<Self::SupportedInputConfigs, Error> {
        Self::supported_input_configs(self)
    }

    fn supported_output_configs(&self) -> Result<Self::SupportedOutputConfigs, Error> {
        Self::supported_output_configs(self)
    }

    fn supported_loopback_configs(&self) -> Result<Self::SupportedLoopbackConfigs, Error> {
        Self::supported_loopback_configs(self)
    }

    fn default_input_config(&self) -> Result<SupportedStreamConfig, Error> {
        Self::default_input_config(self)
    }

    fn default_output_config(&self) -> Result<SupportedStreamConfig, Error> {
        Self::default_output_config(self)
    }

    fn default_loopback_config(&self) -> Result<SupportedStreamConfig, Error> {
        Self::default_loopback_config(self)
    }

    fn build_input_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        timeout: Option<Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&Data, &CallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        let stream_inner =
            self.build_input_stream_raw_inner(config, sample_format, timeout, false)?;
        let error_callback: ErrorCallbackArc = Arc::new(Mutex::new(error_callback));
        // A low-latency stream sits on the endpoint itself and does not move with the default.
        let monitor = if stream_inner.low_latency {
            None
        } else {
            self.default_device_monitor()?
        };
        let stream = Stream::new_input(stream_inner, data_callback, error_callback, monitor)?;
        stream.signal_ready();
        Ok(stream)
    }

    fn build_output_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        timeout: Option<Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&mut Data, &CallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        // Keep `playback` monotonic: an underrun can saturate `buffered` to zero, pulling
        // `playback` backward.
        let data_callback = crate::host::monotonic_output_callback(data_callback);
        let stream_inner = self.build_output_stream_raw_inner(config, sample_format, timeout)?;
        let error_callback: ErrorCallbackArc = Arc::new(Mutex::new(error_callback));
        // A low-latency stream sits on the endpoint itself and does not move with the default.
        let monitor = if stream_inner.low_latency {
            None
        } else {
            self.default_device_monitor()?
        };
        let stream = Stream::new_output(stream_inner, data_callback, error_callback, monitor)?;
        stream.signal_ready();
        Ok(stream)
    }

    fn build_loopback_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        timeout: Option<Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&Data, &CallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        let stream_inner =
            self.build_input_stream_raw_inner(config, sample_format, timeout, true)?;
        let error_callback: ErrorCallbackArc = Arc::new(Mutex::new(error_callback));
        let monitor = self.default_device_monitor()?;
        let stream = Stream::new_input(stream_inner, data_callback, error_callback, monitor)?;
        stream.signal_ready();
        Ok(stream)
    }
}

struct Endpoint {
    endpoint: Audio::IMMEndpoint,
}

// Use RAII to make sure CoTaskMemFree is called when we are responsible for freeing.
struct WaveFormatExPtr(*mut Audio::WAVEFORMATEX);

impl Drop for WaveFormatExPtr {
    fn drop(&mut self) {
        unsafe {
            Com::CoTaskMemFree(Some(self.0 as *mut _));
        }
    }
}

unsafe fn immendpoint_from_immdevice(device: Audio::IMMDevice) -> Audio::IMMEndpoint {
    device
        .cast::<Audio::IMMEndpoint>()
        .expect("could not query IMMDevice interface for IMMEndpoint")
}

unsafe fn data_flow_from_immendpoint(endpoint: &Audio::IMMEndpoint) -> Audio::EDataFlow {
    unsafe { endpoint.GetDataFlow() }.expect("could not get endpoint data_flow")
}

// Given the audio client and format, returns whether the audio engine supports it natively in
// the given share mode without format conversion.
pub unsafe fn is_format_supported(
    client: &Audio::IAudioClient,
    waveformatex_ptr: *const Audio::WAVEFORMATEX,
    share_mode: Audio::AUDCLNT_SHAREMODE,
) -> Result<bool, Error> {
    let mut closest_match: *mut Audio::WAVEFORMATEX = ptr::null_mut();
    let hr =
        unsafe { client.IsFormatSupported(share_mode, waveformatex_ptr, Some(&mut closest_match)) };
    if !closest_match.is_null() {
        let _free = WaveFormatExPtr(closest_match);
    }

    // S_OK (hr.0 == 0): format is natively supported, Initialize will accept it without conversion.
    // S_FALSE (hr.0 == 1): usable when AUTOCONVERTPCM is set.
    Ok(hr.0 == 0)
}

// Get a cpal Format from a WAVEFORMATEX.
unsafe fn format_from_waveformatex_ptr(
    waveformatex_ptr: *const Audio::WAVEFORMATEX,
    audio_client: &Audio::IAudioClient,
) -> Option<SupportedStreamConfig> {
    fn cmp_guid(a: &GUID, b: &GUID) -> bool {
        (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
    }
    let sample_format = match unsafe {
        (
            (*waveformatex_ptr).wBitsPerSample,
            (*waveformatex_ptr).wFormatTag as u32,
        )
    } {
        (8, Audio::WAVE_FORMAT_PCM) => SampleFormat::U8,
        (16, Audio::WAVE_FORMAT_PCM) => SampleFormat::I16,
        (32, Multimedia::WAVE_FORMAT_IEEE_FLOAT) => SampleFormat::F32,
        (64, Multimedia::WAVE_FORMAT_IEEE_FLOAT) => SampleFormat::F64,
        (n_bits, KernelStreaming::WAVE_FORMAT_EXTENSIBLE) => {
            let waveformatextensible_ptr = waveformatex_ptr as *const Audio::WAVEFORMATEXTENSIBLE;
            let sub = unsafe { (*waveformatextensible_ptr).SubFormat };
            let valid_bits = unsafe { (*waveformatextensible_ptr).Samples.wValidBitsPerSample };

            if cmp_guid(&sub, &KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM) {
                match n_bits {
                    8 => SampleFormat::U8,
                    16 => SampleFormat::I16,
                    24 => SampleFormat::I24,
                    32 if valid_bits == 24 => SampleFormat::I24,
                    32 => SampleFormat::I32,
                    64 => SampleFormat::I64,
                    _ => return None,
                }
            } else if cmp_guid(&sub, &Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT) {
                match n_bits {
                    32 => SampleFormat::F32,
                    64 => SampleFormat::F64,
                    _ => return None,
                }
            } else {
                return None;
            }
        }
        // Unknown data format returned by GetMixFormat.
        _ => return None,
    };

    let sample_rate = unsafe { (*waveformatex_ptr).nSamplesPerSec };

    // GetBufferSizeLimits is only used for Hardware-Offloaded Audio
    // Processing, which was added in Windows 8, which places hardware
    // limits on the size of the audio buffer. If the sound system
    // *isn't* using offloaded audio, we're using a software audio
    // processing stack and have pretty much free rein to set buffer
    // size.
    //
    // In software audio stacks GetBufferSizeLimits returns
    // AUDCLNT_E_OFFLOAD_MODE_ONLY.
    //
    // https://docs.microsoft.com/en-us/windows-hardware/drivers/audio/hardware-offloaded-audio-processing
    let (mut min_buffer_duration, mut max_buffer_duration) = (0, 0);
    let buffer_size_is_limited = audio_client
        .cast::<Audio::IAudioClient2>()
        .and_then(|audio_client| unsafe {
            audio_client.GetBufferSizeLimits(
                waveformatex_ptr,
                true,
                &mut min_buffer_duration,
                &mut max_buffer_duration,
            )
        })
        .is_ok();
    let buffer_size = if buffer_size_is_limited {
        SupportedBufferSize::Range {
            min: buffer_duration_to_frames(min_buffer_duration, sample_rate),
            max: buffer_duration_to_frames(max_buffer_duration, sample_rate),
        }
    } else {
        // Software audio stack: no hardware buffer constraint to report.
        SupportedBufferSize::Unknown
    };

    let format = SupportedStreamConfig {
        channels: unsafe { (*waveformatex_ptr).nChannels } as _,
        sample_rate,
        buffer_size,
        sample_format,
    };
    Some(format)
}

unsafe impl Send for Device {}
unsafe impl Sync for Device {}

/// Maps PKEY_AudioEndpoint_JackSubType GUID to InterfaceType.
///
/// The JackSubType property contains a KS node type GUID string from Ksmedia.h
/// that specifies the physical connector type.
fn jacksubtype_to_interface_type(guid_str: &str) -> Option<InterfaceType> {
    let guid_upper = guid_str.to_uppercase();
    let typ = match guid_upper.as_str() {
        "{D9E55EA0-0C89-4692-84FF-EB3C4B0D172F}" => InterfaceType::Hdmi,
        "{E47E4031-3EA6-418D-8F9B-B73843CCB2AD}" => InterfaceType::DisplayPort,
        "{DFF21CE1-F70F-11D0-B917-00A0C9223196}" => InterfaceType::Spdif,
        _ => return None,
    };

    Some(typ)
}

/// Maps WASAPI FormFactor values to DeviceType and optionally InterfaceType.
fn form_factor_to_types(form_factor: u32) -> (DeviceType, Option<InterfaceType>) {
    match form_factor {
        0 => (DeviceType::Unknown, Some(InterfaceType::Network)), // RemoteNetworkDevice
        1 => (DeviceType::Speaker, None),                         // Speakers
        2 => (DeviceType::Unknown, Some(InterfaceType::Line)),    // LineLevel
        3 => (DeviceType::Headphones, None),                      // Headphones
        4 => (DeviceType::Microphone, None),                      // Microphone
        5 => (DeviceType::Headset, None),                         // Headset
        6 => (DeviceType::Handset, None),                         // Handset
        7 => (DeviceType::Unknown, None),                         // UnknownDigitalPassthrough
        8 => (DeviceType::Unknown, Some(InterfaceType::Spdif)),   // SPDIF
        9 => (DeviceType::Unknown, Some(InterfaceType::Hdmi)),    // DigitalAudioDisplayDevice
        _ => (DeviceType::Unknown, None), // UnknownFormFactor or future values
    }
}

/// Maps WASAPI EnumeratorName to InterfaceType.
fn enumerator_to_interface_type(enumerator: &str) -> Option<InterfaceType> {
    let typ = match enumerator.to_uppercase().as_str() {
        "HDAUDIO" => InterfaceType::BuiltIn,
        "USB" => InterfaceType::Usb,
        "BTHENUM" => InterfaceType::Bluetooth,
        "MMDEVAPI" | "SW" => InterfaceType::Virtual,
        _ => return None,
    };
    Some(typ)
}

/// Activates an `IAudioClient` via `ActivateAudioInterfaceAsync` synchronously.
///
/// Used for virtual default-device GUIDs (`DEVINTERFACE_AUDIO_RENDER`/`DEVINTERFACE_AUDIO_CAPTURE`)
/// so that the Windows audio engine automatically reroutes the stream when the system default
/// device changes.
unsafe fn activate_audio_interface_sync(
    device_interface_path: windows::core::PWSTR,
    activation_timeout: Option<Duration>,
) -> windows::core::Result<Audio::IAudioClient> {
    use windows::core::IUnknown;

    #[windows::core::implement(Audio::IActivateAudioInterfaceCompletionHandler)]
    struct CompletionHandler(std::sync::mpsc::Sender<windows::core::Result<IUnknown>>);

    fn retrieve_result(
        operation: &Audio::IActivateAudioInterfaceAsyncOperation,
    ) -> windows::core::Result<IUnknown> {
        let mut result = windows::core::HRESULT::default();
        let mut interface: Option<IUnknown> = None;
        unsafe {
            operation.GetActivateResult(&mut result, &mut interface)?;
        }
        result.ok()?;
        interface.ok_or_else(|| {
            windows::core::Error::new(
                Audio::AUDCLNT_E_DEVICE_INVALIDATED,
                "audio interface not available after activation",
            )
        })
    }

    impl Audio::IActivateAudioInterfaceCompletionHandler_Impl for CompletionHandler_Impl {
        fn ActivateCompleted(
            &self,
            operation: windows::core::Ref<'_, Audio::IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            let result = operation.ok().and_then(retrieve_result);
            let _ = self.0.send(result);
            Ok(())
        }
    }

    let (tx, rx) = std::sync::mpsc::channel();
    let handler: Audio::IActivateAudioInterfaceCompletionHandler = CompletionHandler(tx).into();
    unsafe {
        Audio::ActivateAudioInterfaceAsync(
            device_interface_path,
            &Audio::IAudioClient::IID,
            None,
            &handler,
        )?;
    }
    // If a timeout was given use it; otherwise block until Windows calls ActivateCompleted.
    // `handler` holds the sender and remains live on the stack, so `recv` cannot fail.
    let result = if let Some(dur) = activation_timeout {
        rx.recv_timeout(dur).map_err(|_| {
            windows::core::Error::new(
                ERROR_TIMEOUT.to_hresult(),
                "timeout waiting for audio interface activation",
            )
        })?
    } else {
        rx.recv().expect("activation channel closed; this is a bug")
    };
    result?.cast()
}

impl Device {
    pub fn description(&self) -> Result<DeviceDescription, Error> {
        let device = self.immdevice().ok_or_else(|| {
            Error::with_message(ErrorKind::DeviceNotAvailable, "Default device not found")
        })?;
        unsafe {
            // Open the device's property store.
            let property_store = device
                .OpenPropertyStore(STGM_READ)
                .expect("could not open property store");

            // Query all available properties
            let friendly_name = get_property_string(
                &property_store,
                &Properties::DEVPKEY_Device_FriendlyName as *const _ as *const _,
            );

            let device_desc = get_property_string(
                &property_store,
                &Properties::DEVPKEY_Device_DeviceDesc as *const _ as *const _,
            );

            let interface_name = get_property_string(
                &property_store,
                &Properties::DEVPKEY_DeviceInterface_FriendlyName as *const _ as *const _,
            );

            let enumerator_name = get_property_string(
                &property_store,
                &Properties::DEVPKEY_Device_EnumeratorName as *const _ as *const _,
            );

            let form_factor = get_property_u32(
                &property_store,
                &PKEY_AUDIOENDPOINT_FORMFACTOR as *const _ as *const _,
            );

            let jack_subtype = get_property_string(
                &property_store,
                &PKEY_AUDIOENDPOINT_JACKSUBTYPE as *const _ as *const _,
            );

            // Prefer FriendlyName for name (e.g., "Speakers (XYZ Audio Adapter)"), fall back to DeviceDesc
            let name = friendly_name.or(device_desc).ok_or_else(|| {
                Error::with_message(
                    ErrorKind::DeviceNotAvailable,
                    "Failed to retrieve device name",
                )
            })?;

            // Get direction from data flow (eCapture = Input, eRender = Output)
            let direction = self.data_flow().into();

            // Determine device_type and initial interface_type from FormFactor
            let (device_type, mut interface_type) = form_factor
                .map(form_factor_to_types)
                .unwrap_or((DeviceType::Unknown, None));

            // Override interface_type from EnumeratorName if available
            if let Some(ref enumerator) = enumerator_name {
                if let Some(itype) = enumerator_to_interface_type(enumerator) {
                    interface_type = Some(itype);
                }
            }

            // JackSubType has highest priority for interface_type
            if let Some(ref jack_guid) = jack_subtype {
                if let Some(itype) = jacksubtype_to_interface_type(jack_guid) {
                    interface_type = Some(itype);
                }
            }

            let mut builder = DeviceDescriptionBuilder::new(name)
                .direction(direction)
                .device_type(device_type);

            if let Some(itype) = interface_type {
                builder = builder.interface_type(itype);
            }

            // Add interface name to driver field if available
            if let Some(iface_name) = interface_name {
                builder = builder.driver(iface_name);
            }

            Ok(builder.build())
        }
    }

    fn id(&self) -> Result<DeviceId, Error> {
        let device = self.immdevice().ok_or_else(|| {
            Error::with_message(ErrorKind::DeviceNotAvailable, "Default device not found")
        })?;
        unsafe {
            match device.GetId().map(ComString) {
                Ok(pwstr) => match pwstr.0.to_string() {
                    Ok(id_str) => Ok(DeviceId::new(crate::platform::HostId::Wasapi, id_str)),
                    Err(e) => Err(Error::with_message(
                        ErrorKind::BackendError,
                        format!("Failed to convert device ID to string: {e}"),
                    )),
                },
                Err(e) => Err(Error::from(e)),
            }
        }
    }

    fn from_immdevice(device: Audio::IMMDevice) -> Self {
        Device {
            device: DeviceHandle::Specific(device),
            future_audio_client: Arc::new(Mutex::new(None)),
        }
    }

    fn default_output() -> Self {
        Device {
            device: DeviceHandle::DefaultOutput,
            future_audio_client: Arc::new(Mutex::new(None)),
        }
    }

    fn default_input() -> Self {
        Device {
            device: DeviceHandle::DefaultInput,
            future_audio_client: Arc::new(Mutex::new(None)),
        }
    }

    /// Returns the underlying `IMMDevice`, resolving the current one for default devices.
    pub fn immdevice(&self) -> Option<Audio::IMMDevice> {
        match &self.device {
            DeviceHandle::DefaultOutput => current_default_endpoint(Audio::eRender),
            DeviceHandle::DefaultInput => current_default_endpoint(Audio::eCapture),
            DeviceHandle::Specific(device) => Some(device.clone()),
        }
    }

    /// Creates a `DefaultDeviceMonitor` for default-device streams, or `None` for specific devices.
    fn default_device_monitor(&self) -> Result<Option<DefaultDeviceMonitor>, Error> {
        let flow = match &self.device {
            DeviceHandle::DefaultOutput => Audio::eRender,
            DeviceHandle::DefaultInput => Audio::eCapture,
            DeviceHandle::Specific(_) => return Ok(None),
        };
        let enumerator = get_enumerator()
            .context("Failed to get device enumerator")?
            .0
            .clone();
        DefaultDeviceMonitor::new(enumerator, flow).map(Some)
    }

    /// Ensures that `future_audio_client` contains a `Some` and returns a locked mutex to it.
    fn ensure_future_audio_client(
        &self,
        activation_timeout: Option<Duration>,
    ) -> Result<MutexGuard<'_, Option<IAudioClientWrapper>>, Error> {
        let mut lock = self.future_audio_client.lock().map_err(|_| {
            Error::with_message(ErrorKind::StreamInvalidated, "Stream lock poisoned")
        })?;
        if lock.is_some() {
            return Ok(lock);
        }

        let audio_client: Audio::IAudioClient = unsafe {
            match &self.device {
                DeviceHandle::DefaultOutput => {
                    let path = Com::StringFromIID(&Audio::DEVINTERFACE_AUDIO_RENDER)
                        .map_err(Error::from)?;
                    let _guard = ComString(path);
                    activate_audio_interface_sync(path, activation_timeout).map_err(Error::from)?
                }
                DeviceHandle::DefaultInput => {
                    let path = Com::StringFromIID(&Audio::DEVINTERFACE_AUDIO_CAPTURE)
                        .map_err(Error::from)?;
                    let _guard = ComString(path);
                    activate_audio_interface_sync(path, activation_timeout).map_err(Error::from)?
                }
                DeviceHandle::Specific(device) => {
                    // can fail if the device has been disconnected since we enumerated it, or if
                    // the device doesn't support playback for some reason
                    device
                        .Activate(Com::CLSCTX_ALL, None)
                        .map_err(Error::from)?
                }
            }
        };

        *lock = Some(IAudioClientWrapper(audio_client));
        Ok(lock)
    }

    /// Returns an uninitialized `IAudioClient`.
    pub(crate) fn build_audioclient(
        &self,
        activation_timeout: Option<Duration>,
    ) -> Result<Audio::IAudioClient, Error> {
        let mut lock = self.ensure_future_audio_client(activation_timeout)?;
        // ensure_future_audio_client always sets the Option to Some before returning Ok.
        Ok(lock.take().unwrap().0)
    }

    // There is no way to query the list of all formats supported by the audio processor.
    // Shared-mode AUTOCONVERTPCM lets the audio engine convert common client formats to the
    // mix format, so use the mix channel count and common sample rates instead.
    //
    // When calling `IsFormatSupported` with the shared-mode audio engine, only the default
    // number of channels seems to be supported. Any, more or less returns an invalid
    // parameter error. Thus, we just assume that the default number of channels is the only
    // number supported.
    fn supported_formats(&self) -> Result<SupportedInputConfigs, Error> {
        // initializing COM because we call `CoTaskMemFree` to release the format.
        com::com_initialized();

        // Retrieve the `IAudioClient`.
        let lock = self
            .ensure_future_audio_client(None)
            .context("Failed to get audio client")?;
        // ensure_future_audio_client always sets the Option to Some before returning Ok.
        let client = &lock.as_ref().unwrap().0;

        unsafe {
            // Retrieve the pointer to the default WAVEFORMATEX.
            let default_waveformatex_ptr = client
                .GetMixFormat()
                .map(WaveFormatExPtr)
                .context("Failed to get mix format")?;

            // If the default format can't succeed we have no hope of finding other formats.
            if !is_format_supported(
                client,
                default_waveformatex_ptr.0,
                Audio::AUDCLNT_SHAREMODE_SHARED,
            )? {
                return Err(Error::with_message(
                    ErrorKind::UnsupportedConfig,
                    "Could not determine support for default audio format",
                ));
            }

            let format = match format_from_waveformatex_ptr(default_waveformatex_ptr.0, client) {
                Some(fmt) => fmt,
                None => {
                    return Err(Error::with_message(
                        ErrorKind::UnsupportedConfig,
                        "Default audio format could not be mapped to a supported configuration",
                    ));
                }
            };

            // All streams use AUTOCONVERTPCM, so restrict converted rates to those supported by the MFT Resampler:
            let mut sample_rates: Vec<SampleRate> = COMMON_SAMPLE_RATES
                .iter()
                .copied()
                .filter(|&r| (CONVERTED_MIN_SAMPLE_RATE..=CONVERTED_MAX_SAMPLE_RATE).contains(&r))
                .collect();
            if !sample_rates.contains(&format.sample_rate) {
                sample_rates.push(format.sample_rate);
            }

            let mut default_period_hns: i64 = 0;
            let device_period_hns = if client
                .GetDevicePeriod(Some(&mut default_period_hns), None)
                .is_ok()
                && default_period_hns > 0
            {
                Some(default_period_hns)
            } else {
                None
            };

            // IAudioClient3 can run a software-stack stream at any period from the engine's
            // shortest to its longest, but only at the mix format's own sample rate.
            let engine_range = match format.buffer_size {
                SupportedBufferSize::Unknown => engine_periods(client, default_waveformatex_ptr.0)
                    .map(|p| SupportedBufferSize::Range {
                        min: p.min,
                        max: p.max,
                    }),
                _ => None,
            };

            let mut supported_formats = Vec::new();
            for sample_rate in sample_rates {
                let buffer_size = match format.buffer_size {
                    // Software stack at the mix rate: the engine's true period range.
                    SupportedBufferSize::Unknown
                        if sample_rate == format.sample_rate && engine_range.is_some() =>
                    {
                        engine_range.unwrap_or_default()
                    }
                    // Software stacks: substitute the device period expressed in frames
                    // at this sample rate.
                    SupportedBufferSize::Unknown => device_period_hns
                        .map(|p_hns| {
                            let frames = buffer_duration_to_frames(p_hns, sample_rate);
                            SupportedBufferSize::Range {
                                min: frames,
                                max: frames,
                            }
                        })
                        .unwrap_or(SupportedBufferSize::Unknown),
                    // Hardware stacks: report the hardware buffer size limits as-is.
                    other => other,
                };

                for sample_format in WAVEFORMATEXTENSIBLE_SAMPLE_FORMATS {
                    if config_to_waveformatextensible(
                        StreamConfig {
                            channels: format.channels,
                            sample_rate,
                            buffer_size: BufferSize::Default,
                        },
                        sample_format,
                        None,
                    )
                    .is_some()
                    {
                        supported_formats.push(SupportedStreamConfigRange {
                            channels: format.channels,
                            min_sample_rate: sample_rate,
                            max_sample_rate: sample_rate,
                            buffer_size,
                            sample_format,
                        });
                    }
                }
            }
            Ok(supported_formats.into_iter())
        }
    }

    pub fn supported_input_configs(&self) -> Result<SupportedInputConfigs, Error> {
        if self.data_flow() != Audio::eCapture {
            return Err(Error::with_message(
                ErrorKind::UnsupportedOperation,
                "device does not support input",
            ));
        }
        self.supported_formats()
    }

    pub fn supported_output_configs(&self) -> Result<SupportedOutputConfigs, Error> {
        if self.data_flow() != Audio::eRender {
            return Err(Error::with_message(
                ErrorKind::UnsupportedOperation,
                "device does not support output",
            ));
        }

        self.supported_formats()
    }

    pub fn supported_loopback_configs(&self) -> Result<SupportedLoopbackConfigs, Error> {
        if self.data_flow() != Audio::eRender {
            return Err(Error::with_message(
                ErrorKind::UnsupportedOperation,
                "loopback does not exist for input devices",
            ));
        }

        self.supported_formats()
    }

    // We always create voices in shared mode, therefore all samples go through an audio
    // processor to mix them together.
    //
    // One format is guaranteed to be supported, the one returned by `GetMixFormat`.
    fn default_format(&self) -> Result<SupportedStreamConfig, Error> {
        // initializing COM because we call `CoTaskMemFree`
        com::com_initialized();

        let lock = self
            .ensure_future_audio_client(None)
            .context("Failed to get audio client")?;
        // ensure_future_audio_client always sets the Option to Some before returning Ok.
        let client = &lock.as_ref().unwrap().0;

        unsafe {
            let format_ptr = client
                .GetMixFormat()
                .map(WaveFormatExPtr)
                .context("Failed to get mix format")?;

            let mut config =
                format_from_waveformatex_ptr(format_ptr.0, client).ok_or_else(|| {
                    Error::with_message(
                        ErrorKind::UnsupportedConfig,
                        "Device audio format could not be mapped to a supported format",
                    )
                })?;

            if config.buffer_size == SupportedBufferSize::Unknown {
                let mut default_period_hns: i64 = 0;
                if let Some(periods) = engine_periods(client, format_ptr.0) {
                    config.buffer_size = SupportedBufferSize::Range {
                        min: periods.min,
                        max: periods.max,
                    };
                } else if client
                    .GetDevicePeriod(Some(&mut default_period_hns), None)
                    .is_ok()
                    && default_period_hns > 0
                {
                    let frames = buffer_duration_to_frames(default_period_hns, config.sample_rate);
                    config.buffer_size = SupportedBufferSize::Range {
                        min: frames,
                        max: frames,
                    };
                }
            }
            Ok(config)
        }
    }

    pub(crate) fn data_flow(&self) -> Audio::EDataFlow {
        match &self.device {
            DeviceHandle::DefaultOutput => Audio::eRender,
            DeviceHandle::DefaultInput => Audio::eCapture,
            DeviceHandle::Specific(device) => {
                let endpoint = Endpoint::from(device.clone());
                endpoint.data_flow()
            }
        }
    }

    pub fn default_input_config(&self) -> Result<SupportedStreamConfig, Error> {
        if self.data_flow() == Audio::eCapture {
            self.default_format()
        } else {
            Err(Error::with_message(
                ErrorKind::UnsupportedOperation,
                "Device does not support input",
            ))
        }
    }

    pub fn default_output_config(&self) -> Result<SupportedStreamConfig, Error> {
        let data_flow = self.data_flow();
        if data_flow == Audio::eRender {
            self.default_format()
        } else {
            Err(Error::with_message(
                ErrorKind::UnsupportedOperation,
                "Device does not support output",
            ))
        }
    }

    pub fn default_loopback_config(&self) -> Result<SupportedStreamConfig, Error> {
        if self.data_flow() == Audio::eRender {
            // I think this should work for loopback aswell, will remove this comment after testing
            self.default_format()
        } else {
            Err(Error::with_message(
                ErrorKind::UnsupportedOperation,
                "Device does not support loopback as it is an input device",
            ))
        }
    }

    pub(crate) fn build_input_stream_raw_inner(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        activation_timeout: Option<Duration>,
        loopback: bool,
    ) -> Result<StreamInner, Error> {
        crate::validate_stream_config(&config)?;
        unsafe {
            // Making sure that COM is initialized.
            // It's not actually sure that this is required, but when in doubt do it.
            com::com_initialized();

            // Obtaining a `IAudioClient`.
            let mut audio_client = self
                .build_audioclient(activation_timeout)
                .context("Failed to build audio client")?;

            // No further range validation: IAudioClient::Initialize accepts any positive duration
            // in shared mode. The callback period is always GetDevicePeriod() regardless of what
            // is requested here; the value only affects ring-buffer latency, unless the stream
            // starts through IAudioClient3 below, which sets the period itself.
            let buffer_duration = buffer_size_to_duration(&config.buffer_size, config.sample_rate);

            let mut stream_flags = DEFAULT_FLAGS;

            if loopback {
                stream_flags |= Audio::AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            let mut low_latency_period = None;

            // Computing the format and initializing the device.
            let waveformatex = {
                let format_attempt = config_to_waveformatextensible(config, sample_format, None)
                    .ok_or_else(|| {
                        Error::with_message(
                            ErrorKind::UnsupportedConfig,
                            "Stream configuration could not be converted to a compatible format",
                        )
                    })?;

                // A fixed buffer size asks for a real period: IAudioClient3 can give it, at the
                // mix format's rate and without the auto-convert flags, which it rejects. Loopback
                // is left on the classic path.
                if !loopback && self.data_flow() == Audio::eCapture {
                    if let BufferSize::Fixed(frames) = config.buffer_size {
                        if let Some((client, period)) = self.low_latency_client(
                            LOW_LATENCY_FLAGS,
                            frames,
                            &format_attempt.Format,
                        ) {
                            audio_client = client;
                            low_latency_period = Some(period);
                        }
                    }
                }

                // Finally, initializing the audio client
                if low_latency_period.is_none() {
                    audio_client
                        .Initialize(
                            Audio::AUDCLNT_SHAREMODE_SHARED,
                            stream_flags,
                            buffer_duration,
                            0,
                            &format_attempt.Format,
                            None,
                        )
                        .context("Failed to initialize audio client")?;
                }

                format_attempt.Format
            };

            // obtaining the size of the samples buffer in number of frames
            let max_frames_in_buffer = audio_client
                .GetBufferSize()
                .context("Failed to get buffer size")?;

            let period_frames = low_latency_period.unwrap_or_else(|| {
                shared_mode_period_frames(&audio_client, config.sample_rate, max_frames_in_buffer)
            });

            // Creating the event that will be signalled whenever we need to submit some samples.
            let event =
                Threading::CreateEventA(None, false, false, windows::core::PCSTR(ptr::null()))
                    .context("Failed to create event")?;

            audio_client
                .SetEventHandle(event)
                .context("Failed to set event handle")?;

            // Building a `IAudioCaptureClient` that will be used to read captured samples.
            let capture_client = audio_client
                .GetService::<Audio::IAudioCaptureClient>()
                .context("Failed to get capture client")?;

            // Once we built the `StreamInner`, we add a command that will be picked up by the
            // `run()` method and added to the `RunContext`.
            let client_flow = AudioClientFlow::Capture { capture_client };

            let audio_clock = audio_client
                .GetService::<Audio::IAudioClock>()
                .context("Failed to get audio clock")?;

            let stream_latency = {
                let hns = audio_client
                    .GetStreamLatency()
                    .context("Failed to get stream latency")?;
                Duration::from_nanos(hns.max(0) as u64 * 100)
            };

            Ok(StreamInner {
                audio_client,
                audio_clock,
                client_flow,
                event,
                playback_state: PlaybackState::default(),
                max_frames_in_buffer,
                period_frames,
                bytes_per_frame: waveformatex.nBlockAlign,
                config,
                sample_format,
                stream_latency,
                low_latency: low_latency_period.is_some(),
                exclusive: false,
                packed24: false,
                live_period: Arc::new(AtomicU32::new(period_frames)),
                skip_callback: Arc::new(AtomicBool::new(false)),
                fill_usec: Arc::new(AtomicU64::new(0)),
            })
        }
    }

    pub(crate) fn build_output_stream_raw_inner(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        activation_timeout: Option<Duration>,
    ) -> Result<StreamInner, Error> {
        crate::validate_stream_config(&config)?;
        unsafe {
            // Making sure that COM is initialized.
            // It's not actually sure that this is required, but when in doubt do it.
            com::com_initialized();

            // Obtaining a `IAudioClient`.
            let mut audio_client = self
                .build_audioclient(activation_timeout)
                .context("Failed to build audio client")?;

            // No further range validation: IAudioClient::Initialize accepts any positive duration
            // in shared mode. The callback period is always GetDevicePeriod() regardless of what
            // is requested here; the value only affects ring-buffer latency, unless the stream
            // starts through IAudioClient3 below, which sets the period itself.
            let buffer_duration = buffer_size_to_duration(&config.buffer_size, config.sample_rate);
            let mut low_latency_period = None;

            // Computing the format and initializing the device.
            let waveformatex = {
                let format_attempt = config_to_waveformatextensible(config, sample_format, None)
                    .ok_or_else(|| {
                        Error::with_message(
                            ErrorKind::UnsupportedConfig,
                            "Stream configuration could not be converted to a compatible format",
                        )
                    })?;

                // A fixed buffer size asks for a real period: IAudioClient3 can give it, at the
                // mix format's rate and without the auto-convert flags, which it rejects. The
                // classic path below always runs at the engine's default period.
                if self.data_flow() == Audio::eRender {
                    if let BufferSize::Fixed(frames) = config.buffer_size {
                        if let Some((client, period)) = self.low_latency_client(
                            LOW_LATENCY_FLAGS,
                            frames,
                            &format_attempt.Format,
                        ) {
                            audio_client = client;
                            low_latency_period = Some(period);
                        }
                    }
                }

                // Finally, initializing the audio client
                if low_latency_period.is_none() {
                    audio_client
                        .Initialize(
                            Audio::AUDCLNT_SHAREMODE_SHARED,
                            DEFAULT_FLAGS,
                            buffer_duration,
                            0,
                            &format_attempt.Format,
                            None,
                        )
                        .context("Failed to initialize audio client")?;
                }

                format_attempt.Format
            };

            // Creating the event that will be signalled whenever we need to submit some samples.
            let event =
                Threading::CreateEventA(None, false, false, windows::core::PCSTR(ptr::null()))
                    .context("Failed to create event")?;

            audio_client
                .SetEventHandle(event)
                .context("Failed to set event handle")?;

            // obtaining the size of the samples buffer in number of frames
            let max_frames_in_buffer = audio_client
                .GetBufferSize()
                .context("Failed to get buffer size")?;

            let period_frames = low_latency_period.unwrap_or_else(|| {
                shared_mode_period_frames(&audio_client, config.sample_rate, max_frames_in_buffer)
            });

            // Building a `IAudioRenderClient` that will be used to fill the samples buffer.
            let render_client = audio_client
                .GetService::<IAudioRenderClient>()
                .context("Failed to get render client")?;

            // Once we built the `StreamInner`, we add a command that will be picked up by the
            // `run()` method and added to the `RunContext`.
            let client_flow = AudioClientFlow::Render { render_client };

            let audio_clock = audio_client
                .GetService::<Audio::IAudioClock>()
                .context("Failed to get audio clock")?;

            let stream_latency = {
                let hns = audio_client
                    .GetStreamLatency()
                    .context("Failed to get stream latency")?;
                Duration::from_nanos(hns.max(0) as u64 * 100)
            };

            Ok(StreamInner {
                audio_client,
                audio_clock,
                client_flow,
                event,
                playback_state: PlaybackState::default(),
                max_frames_in_buffer,
                period_frames,
                bytes_per_frame: waveformatex.nBlockAlign,
                config,
                sample_format,
                stream_latency,
                low_latency: low_latency_period.is_some(),
                exclusive: false,
                packed24: false,
                live_period: Arc::new(AtomicU32::new(period_frames)),
                skip_callback: Arc::new(AtomicBool::new(false)),
                fill_usec: Arc::new(AtomicU64::new(0)),
            })
        }
    }
}

/// Compares the endpoint IDs of two `IMMDevice` objects.
///
/// # Safety
///
/// Both devices must be valid, live `IMMDevice` COM objects.
unsafe fn endpoint_ids_equal(a: &Audio::IMMDevice, b: &Audio::IMMDevice) -> bool {
    let id_a = unsafe { a.GetId() }.expect("cpal: GetId failure");
    let id_b = unsafe { b.GetId() }.expect("cpal: GetId failure");
    let _ga = ComString(id_a);
    let _gb = ComString(id_b);
    let mut off = 0isize;
    loop {
        let wa = unsafe { *id_a.0.offset(off) };
        let wb = unsafe { *id_b.0.offset(off) };
        if wa != wb {
            return false;
        }
        if wa == 0 {
            return true;
        }
        off += 1;
    }
}

/// Hashes the endpoint ID of an `IMMDevice` into `state` without allocating.
///
/// # Safety
/// `device` must be a valid, live `IMMDevice` COM object.
unsafe fn hash_endpoint_id<H: std::hash::Hasher>(device: &Audio::IMMDevice, state: &mut H) {
    let id = unsafe { device.GetId() }.expect("cpal: GetId failure");
    let _g = ComString(id);
    let mut off = 0isize;
    loop {
        let w = unsafe { *id.0.offset(off) };
        if w == 0 {
            break;
        }
        w.hash(state);
        off += 1;
    }
}

// Equality and hashing use stable identifiers only.
impl PartialEq for Device {
    fn eq(&self, other: &Device) -> bool {
        match (&self.device, &other.device) {
            (DeviceHandle::DefaultOutput, DeviceHandle::DefaultOutput)
            | (DeviceHandle::DefaultInput, DeviceHandle::DefaultInput) => true,
            (DeviceHandle::Specific(a), DeviceHandle::Specific(b)) => {
                // SAFETY: both IMMDevice handles are valid for the lifetime of their Device.
                unsafe { endpoint_ids_equal(a, b) }
            }
            _ => false,
        }
    }
}

impl Eq for Device {}

impl std::hash::Hash for Device {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        match &self.device {
            DeviceHandle::DefaultOutput | DeviceHandle::DefaultInput => {
                mem::discriminant(&self.device).hash(state);
            }
            DeviceHandle::Specific(device) => {
                // SAFETY: the IMMDevice handle is valid for the Device's lifetime.
                unsafe { hash_endpoint_id(device, state) }
            }
        }
    }
}

impl fmt::Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let desc = self.description().map_err(|_| fmt::Error)?;
        f.write_str(desc.name())
    }
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Device")
            .field("device", &self.device)
            .field("description", &self.description())
            .finish()
    }
}

impl From<Audio::IMMDevice> for Endpoint {
    fn from(device: Audio::IMMDevice) -> Self {
        unsafe {
            let endpoint = immendpoint_from_immdevice(device);
            Endpoint { endpoint }
        }
    }
}

impl Endpoint {
    fn data_flow(&self) -> Audio::EDataFlow {
        unsafe { data_flow_from_immendpoint(&self.endpoint) }
    }
}

static ENUMERATOR: OnceLock<Result<Enumerator, windows::core::Error>> = OnceLock::new();

/// Returns the current default audio endpoint for `flow`, or `None` if none exists.
///
/// Shared by [`Device::immdevice`] and the stream-side `get_current_default` helper to
/// avoid duplicating the `GetDefaultAudioEndpoint` call.
pub(super) fn current_default_endpoint(flow: Audio::EDataFlow) -> Option<Audio::IMMDevice> {
    // Ensure COM is initialised on this thread — callers include notification callbacks on
    // threads that may not have called CoInitialize themselves.
    com::com_initialized();
    // SAFETY: `get_enumerator()` is a thread-safe singleton initialised at first use.
    unsafe {
        get_enumerator()
            .ok()?
            .0
            .GetDefaultAudioEndpoint(flow, Audio::eConsole)
            .ok()
    }
}

pub(super) fn get_enumerator() -> Result<&'static Enumerator, windows::core::Error> {
    ENUMERATOR
        .get_or_init(|| {
            // COM initialization is thread local, but we only need to have COM initialized in the
            // thread we create the objects in
            com::com_initialized();

            // SAFETY: `MMDeviceEnumerator` is a well-known in-process COM class; the returned
            // interface pointer is only read through the safe `IMMDeviceEnumerator` wrapper.
            unsafe {
                Com::CoCreateInstance::<_, Audio::IMMDeviceEnumerator>(
                    &Audio::MMDeviceEnumerator,
                    None,
                    Com::CLSCTX_ALL,
                )
            }
            .map(Enumerator)
        })
        .as_ref()
        .map_err(Clone::clone)
}

// Helper function to query a DWORD property from a WASAPI device property store
unsafe fn get_property_u32(
    property_store: &IPropertyStore,
    property_key: *const PROPERTYKEY,
) -> Option<u32> {
    let mut property_value = unsafe { property_store.GetValue(property_key) }.ok()?;
    let prop_variant = unsafe { &property_value.Anonymous.Anonymous };

    // Check if it's a UI4 (unsigned 32-bit integer)
    if prop_variant.vt != VT_UI4 {
        return None;
    }

    let value = unsafe { *(&prop_variant.Anonymous as *const _ as *const u32) };

    // Clean up the property
    unsafe { StructuredStorage::PropVariantClear(&mut property_value) }.ok();

    Some(value)
}

// Helper function to query a string property from a WASAPI device property store
unsafe fn get_property_string(
    property_store: &IPropertyStore,
    property_key: *const PROPERTYKEY,
) -> Option<String> {
    let mut property_value = unsafe { property_store.GetValue(property_key) }.ok()?;
    let prop_variant = unsafe { &property_value.Anonymous.Anonymous };

    // Read the string from the union data field, expecting a *const u16.
    if prop_variant.vt != VT_LPWSTR {
        return None;
    }
    let ptr_utf16 = unsafe { *(&prop_variant.Anonymous as *const _ as *const *const u16) };

    // Find the length of the null-terminated string with a safety limit
    const MAX_STRING_LEN: usize = 32768; // 32K characters should be more than enough
    let mut len = 0;
    while len < MAX_STRING_LEN && unsafe { *ptr_utf16.add(len) } != 0 {
        len += 1;
    }

    // If we hit the limit, the string is likely malformed (not null-terminated)
    if len >= MAX_STRING_LEN {
        return None;
    }

    // Create the utf16 slice and convert it into a string.
    let string_slice = unsafe { slice::from_raw_parts(ptr_utf16, len) };
    let os_string: OsString = OsStringExt::from_wide(string_slice);
    let result = match os_string.into_string() {
        Ok(string) => Some(string),
        Err(os_string) => Some(os_string.to_string_lossy().into()),
    };

    // Clean up the property.
    unsafe { StructuredStorage::PropVariantClear(&mut property_value) }.ok();

    result
}

/// Send/Sync wrapper around `IMMDeviceEnumerator`.
pub(super) struct Enumerator(pub(super) Audio::IMMDeviceEnumerator);

unsafe impl Send for Enumerator {}
unsafe impl Sync for Enumerator {}

/// WASAPI implementation for `Devices`.
pub struct Devices {
    collection: Audio::IMMDeviceCollection,
    total_count: u32,
    next_item: u32,
}

impl Devices {
    pub fn new() -> Result<Self, Error> {
        unsafe {
            // can fail because of wrong parameters (should never happen) or out of memory
            let collection = get_enumerator()
                .context("Failed to get device enumerator")?
                .0
                .EnumAudioEndpoints(Audio::eAll, Audio::DEVICE_STATE_ACTIVE)
                .context("Failed to enumerate audio endpoints")?;

            let count = collection
                .GetCount()
                .context("Failed to get device count")?;

            Ok(Self {
                collection,
                total_count: count,
                next_item: 0,
            })
        }
    }
}

unsafe impl Send for Devices {}
unsafe impl Sync for Devices {}

impl Iterator for Devices {
    type Item = Device;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next_item >= self.total_count {
            return None;
        }

        unsafe {
            let device = self.collection.Item(self.next_item).unwrap();
            self.next_item += 1;
            Some(Self::Item::from_immdevice(device))
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let num = self.total_count - self.next_item;
        let num = num as usize;
        (num, Some(num))
    }
}

pub fn default_input_device() -> Option<Device> {
    // Detect if a default input device exists before creating a `Device` for it.
    current_default_endpoint(Audio::eCapture).map(|_| Device::default_input())
}

pub fn default_output_device() -> Option<Device> {
    // Detect if a default output device exists before creating a `Device` for it.
    current_default_endpoint(Audio::eRender).map(|_| Device::default_output())
}

impl From<Audio::EDataFlow> for DeviceDirection {
    fn from(data_flow: Audio::EDataFlow) -> Self {
        if data_flow == Audio::eCapture {
            DeviceDirection::Input
        } else if data_flow == Audio::eRender {
            DeviceDirection::Output
        } else {
            DeviceDirection::Unknown
        }
    }
}

// Sample rate range supported by the Media Foundation Resampler MFT used by AUTOCONVERTPCM.
const CONVERTED_MIN_SAMPLE_RATE: SampleRate = 8_000;
const CONVERTED_MAX_SAMPLE_RATE: SampleRate = 384_000;

// Formats encodable as WAVEFORMATEXTENSIBLE. U8/I16 map to WAVE_FORMAT_PCM; the rest use
// WAVE_FORMAT_EXTENSIBLE. Unsigned formats wider than 8 bits are omitted: KSDATAFORMAT_SUBTYPE_PCM
// is always signed for 16-bit and wider, so submitting unsigned data would produce a DC offset.
const WAVEFORMATEXTENSIBLE_SAMPLE_FORMATS: [SampleFormat; 5] = [
    SampleFormat::U8,
    SampleFormat::I16,
    SampleFormat::I24,
    SampleFormat::I32,
    SampleFormat::F32,
];

// Turns a `Format` into a `WAVEFORMATEXTENSIBLE`.
//
// Returns `None` if the WAVEFORMATEXTENSIBLE does not support the given format.
fn config_to_waveformatextensible(
    config: StreamConfig,
    sample_format: SampleFormat,
    channel_mask: Option<u32>,
) -> Option<Audio::WAVEFORMATEXTENSIBLE> {
    let format_tag = match sample_format {
        SampleFormat::U8 | SampleFormat::I16 => Audio::WAVE_FORMAT_PCM,

        SampleFormat::I24
        | SampleFormat::I32
        | SampleFormat::I64
        | SampleFormat::F32
        | SampleFormat::F64 => KernelStreaming::WAVE_FORMAT_EXTENSIBLE,

        _ => return None,
    };
    let channels = config.channels;
    let sample_rate = config.sample_rate;
    let sample_bytes = sample_format.sample_size() as u16;
    let avg_bytes_per_sec = u32::from(channels) * sample_rate * u32::from(sample_bytes);
    let block_align = channels * sample_bytes;
    // wBitsPerSample is the container word size; wValidBitsPerSample is the actual bit depth.
    // For I24 the container is 32 bits (sample_size() == 4) but only 24 bits are significant.
    let container_bits = 8 * sample_bytes;
    let valid_bits = sample_format.bits_per_sample() as u16;

    let cb_size = if format_tag == Audio::WAVE_FORMAT_PCM {
        0
    } else {
        let extensible_size = mem::size_of::<Audio::WAVEFORMATEXTENSIBLE>();
        let ex_size = mem::size_of::<Audio::WAVEFORMATEX>();
        (extensible_size - ex_size) as u16
    };

    let waveformatex = Audio::WAVEFORMATEX {
        wFormatTag: format_tag as u16,
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: avg_bytes_per_sec,
        nBlockAlign: block_align,
        wBitsPerSample: container_bits,
        cbSize: cb_size,
    };

    // By default CPAL does not care about speaker positions, so pass audio right through.
    // Exclusive mode negotiation supplies its own mask instead.
    let channel_mask = channel_mask.unwrap_or(KernelStreaming::KSAUDIO_SPEAKER_DIRECTOUT);

    let sub_format = match sample_format {
        SampleFormat::U8
        | SampleFormat::I16
        | SampleFormat::I24
        | SampleFormat::I32
        | SampleFormat::I64 => KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM,

        SampleFormat::F32 | SampleFormat::F64 => Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        _ => return None,
    };

    let waveformatextensible = Audio::WAVEFORMATEXTENSIBLE {
        Format: waveformatex,
        Samples: Audio::WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: valid_bits,
        },
        dwChannelMask: channel_mask,
        SubFormat: sub_format,
    };

    Some(waveformatextensible)
}

/// The periods the shared-mode engine can run a stream at, as `IAudioClient3` reports them for
/// the mix format. All values are in frames at the mix format's sample rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EnginePeriods {
    /// Every usable period is a multiple of this.
    fundamental: FrameCount,
    /// The shortest usable period.
    min: FrameCount,
    /// The longest usable period.
    max: FrameCount,
}

/// Asks the shared-mode engine which periods it can run at for `mix_format`, which must be the
/// format `GetMixFormat` returned: the call fails for any other sample rate.
///
/// Returns `None` when the client has no `IAudioClient3` (before Windows 10) or the engine
/// reports nothing usable, in which case only the classic path is available.
///
/// # Safety
///
/// `mix_format` must point to a valid `WAVEFORMATEX`.
unsafe fn engine_periods(
    client: &Audio::IAudioClient,
    mix_format: *const Audio::WAVEFORMATEX,
) -> Option<EnginePeriods> {
    let client3 = client.cast::<Audio::IAudioClient3>().ok()?;
    let (mut default, mut fundamental, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
    // SAFETY: the caller guarantees `mix_format`, and the four outputs are live locals.
    unsafe {
        client3.GetSharedModeEnginePeriod(
            mix_format,
            &mut default,
            &mut fundamental,
            &mut min,
            &mut max,
        )
    }
    .ok()?;
    (fundamental > 0 && min > 0 && min <= max).then_some(EnginePeriods {
        fundamental,
        min,
        max,
    })
}

/// The period closest to `requested` that the engine allows: a multiple of the fundamental
/// period, within `min..=max`.
fn nearest_engine_period(requested: FrameCount, periods: &EnginePeriods) -> FrameCount {
    let step = periods.fundamental.max(1);
    let multiples = requested.saturating_add(step / 2) / step;
    multiples
        .max(1)
        .saturating_mul(step)
        .clamp(periods.min, periods.max)
}

/// The period the engine is running at right now, which can be shorter than the one this stream
/// asked for when another client asked for less.
///
/// # Safety
///
/// `client` must be an initialized shared-mode client.
pub(super) unsafe fn current_engine_period(client: &Audio::IAudioClient3) -> Option<FrameCount> {
    let mut format: *mut Audio::WAVEFORMATEX = ptr::null_mut();
    let mut period = 0u32;
    // SAFETY: both outputs are live locals; the format the call allocates is freed below.
    unsafe { client.GetCurrentSharedModeEnginePeriod(&mut format, &mut period) }.ok()?;
    if !format.is_null() {
        drop(WaveFormatExPtr(format));
    }
    (period > 0).then_some(period)
}

/// Initializes `client` through `IAudioClient3::InitializeSharedAudioStream` at the engine period
/// nearest to `requested`, when the stream can use it: the sample rate is the mix format's and
/// the request is not longer than the engine's longest period.
///
/// `flags` must not contain `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM` or
/// `AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY`: this call rejects both (0x88890021), and the
/// engine cannot convert rates here, so a stream at another rate takes the classic path.
///
/// # Safety
///
/// `client` must be an activated, not yet initialized client. After `None` it must not be used:
/// a refused client is not safe to initialize again.
unsafe fn initialize_low_latency(
    client: &Audio::IAudioClient,
    flags: u32,
    requested: FrameCount,
    format: &Audio::WAVEFORMATEX,
) -> Option<FrameCount> {
    // SAFETY: GetMixFormat returns a CoTaskMem allocation that the wrapper frees.
    let mix = unsafe { client.GetMixFormat() }.map(WaveFormatExPtr).ok()?;
    // SAFETY: the pointer is the live allocation held by `mix`.
    if unsafe { (*mix.0).nSamplesPerSec } != format.nSamplesPerSec {
        return None;
    }
    // SAFETY: `mix.0` is the mix format.
    let periods = unsafe { engine_periods(client, mix.0) }?;
    // A request longer than the engine's longest period gains nothing here: the classic path
    // runs at the engine's default period and honours the larger buffer.
    if requested > periods.max {
        return None;
    }
    let client3 = client.cast::<Audio::IAudioClient3>().ok()?;
    let period = nearest_engine_period(requested, &periods);
    // SAFETY: `format` is a valid format and no session GUID is passed.
    unsafe { client3.InitializeSharedAudioStream(flags, period, format, None) }.ok()?;
    // SAFETY: the client is now initialized.
    Some(unsafe { current_engine_period(&client3) }.unwrap_or(period))
}

/// A speaker mask for a channel count: the usual layouts, and direct channels for anything else.
fn speaker_mask(channels: u16) -> u32 {
    match channels {
        1 => 0x4,   // front center
        2 => 0x3,   // front left, right
        4 => 0x33,  // front and back
        6 => 0x3F,  // 5.1 with back speakers
        8 => 0x63F, // 7.1 with side speakers
        _ => KernelStreaming::KSAUDIO_SPEAKER_DIRECTOUT,
    }
}

/// The format of an exclusive stream as the driver is asked for it: always the extensible form.
fn exclusive_wave_format(
    rate: SampleRate,
    channels: u16,
    format: SampleFormat,
) -> Option<Audio::WAVEFORMATEXTENSIBLE> {
    let config = StreamConfig {
        channels,
        sample_rate: rate,
        buffer_size: BufferSize::Default,
    };
    let mut wave = config_to_waveformatextensible(config, format, Some(speaker_mask(channels)))?;
    wave.Format.wFormatTag = KernelStreaming::WAVE_FORMAT_EXTENSIBLE as u16;
    wave.Format.cbSize = (mem::size_of::<Audio::WAVEFORMATEXTENSIBLE>()
        - mem::size_of::<Audio::WAVEFORMATEX>()) as u16;
    Some(wave)
}

/// The packed 24-bit form, for hardware that takes nothing else at that depth.
fn packed24_wave_format(rate: SampleRate, channels: u16) -> Audio::WAVEFORMATEXTENSIBLE {
    let block = channels * 3;
    Audio::WAVEFORMATEXTENSIBLE {
        Format: Audio::WAVEFORMATEX {
            wFormatTag: KernelStreaming::WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: channels,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * u32::from(block),
            nBlockAlign: block,
            wBitsPerSample: 24,
            cbSize: (mem::size_of::<Audio::WAVEFORMATEXTENSIBLE>()
                - mem::size_of::<Audio::WAVEFORMATEX>()) as u16,
        },
        Samples: Audio::WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 24,
        },
        dwChannelMask: speaker_mask(channels),
        SubFormat: KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM,
    }
}

/// Walks the sensible formats for an exclusive stream, asking `is_supported` for each, and returns
/// the first it accepts: the channels and rate asked for, then the device's own channels, then the
/// common rates, each at 32-bit float, 32-bit, 24-in-32 and 16-bit integer.
pub fn negotiate_exclusive_format(
    want_rate: SampleRate,
    want_channels: u16,
    device_channels: u16,
    mut is_supported: impl FnMut(SampleRate, u16, SampleFormat) -> bool,
) -> Option<(SampleRate, u16, SampleFormat)> {
    const RATES: [SampleRate; 6] = [48_000, 44_100, 96_000, 88_200, 192_000, 176_400];
    const FORMATS: [SampleFormat; 4] = [
        SampleFormat::F32,
        SampleFormat::I32,
        SampleFormat::I24,
        SampleFormat::I16,
    ];
    let mut channels = vec![want_channels];
    if !channels.contains(&device_channels) {
        channels.push(device_channels);
    }
    let mut rates = vec![want_rate];
    rates.extend(RATES.iter().copied().filter(|rate| *rate != want_rate));
    for rate in rates {
        for &count in &channels {
            for format in FORMATS {
                if is_supported(rate, count, format) {
                    return Some((rate, count, format));
                }
            }
        }
    }
    None
}

/// An `Initialize` failure of an exclusive stream, as an error that says what to do.
fn exclusive_error(error: windows::core::Error) -> Error {
    let code = error.code();
    if code == Audio::AUDCLNT_E_DEVICE_IN_USE {
        Error::with_message(
            ErrorKind::DeviceBusy,
            "another program holds this device, in exclusive mode or playing through the shared engine",
        )
    } else if code == Audio::AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED {
        Error::with_message(
            ErrorKind::PermissionDenied,
            "exclusive control of this device is turned off in its Windows sound settings",
        )
    } else {
        Error::from(error)
    }
}

/// The 100 ns duration Windows wants for a buffer of `frames`, rounded the documented way.
fn aligned_period(frames: FrameCount, rate: SampleRate) -> i64 {
    (10_000_000.0 * f64::from(frames) / f64::from(rate.max(1)) + 0.5) as i64
}

impl Device {
    /// A client on the endpoint itself, running at a low-latency period. The virtual default
    /// interface moves between devices and cannot convert a rate on this path, so a low-latency
    /// stream never uses it: it stays on its endpoint and the caller follows the default.
    fn low_latency_client(
        &self,
        flags: u32,
        frames: FrameCount,
        format: &Audio::WAVEFORMATEX,
    ) -> Option<(Audio::IAudioClient, FrameCount)> {
        let endpoint = self.immdevice()?;
        // SAFETY: a plain activation of a live endpoint.
        let client: Audio::IAudioClient =
            unsafe { endpoint.Activate(Com::CLSCTX_ALL, None) }.ok()?;
        // SAFETY: the client is activated and not initialized.
        let period = unsafe { initialize_low_latency(&client, flags, frames, format) }?;
        Some((client, period))
    }

    /// Opens the endpoint in exclusive mode: negotiates a format with `IsFormatSupported`, and
    /// starts event-driven, re-initializing as documented when Windows says the buffer size is not
    /// aligned. The stream is on the endpoint itself and does not move with the default.
    fn build_exclusive_inner(
        &self,
        config: StreamConfig,
        is_output: bool,
    ) -> Result<(StreamInner, SampleRate, u16, SampleFormat), Error> {
        com::com_initialized();
        let endpoint = self.immdevice().ok_or_else(|| {
            Error::with_message(ErrorKind::DeviceNotAvailable, "Default device not found")
        })?;
        // SAFETY: a plain activation of a live endpoint.
        let activate = || -> Result<Audio::IAudioClient, Error> {
            unsafe { endpoint.Activate(Com::CLSCTX_ALL, None) }.map_err(Error::from)
        };
        let mut client = activate()?;
        // SAFETY: GetMixFormat returns a CoTaskMem allocation that the wrapper frees.
        let device_channels = unsafe { client.GetMixFormat() }
            .map(WaveFormatExPtr)
            .map(|mix| unsafe { (*mix.0).nChannels })
            .unwrap_or(config.channels);
        // Anything but a plain "not that format" means the device is the trouble, and asking about
        // more formats would only hide it.
        let mut failure: Option<windows::core::Error> = None;
        let mut asks = |wave: &Audio::WAVEFORMATEXTENSIBLE| -> bool {
            if failure.is_some() {
                return false;
            }
            // SAFETY: `wave` is a valid format, live for the call.
            let answer = unsafe {
                client.IsFormatSupported(Audio::AUDCLNT_SHAREMODE_EXCLUSIVE, &wave.Format, None)
            };
            if answer.0 == 0 {
                return true;
            }
            // S_FALSE and a refused format are answers; some drivers refuse with E_INVALIDARG.
            let refused = answer.0 == 1
                || answer == Audio::AUDCLNT_E_UNSUPPORTED_FORMAT
                || answer == windows::Win32::Foundation::E_INVALIDARG;
            if !refused {
                failure = Some(answer.into());
            }
            false
        };
        let mut packed24 = false;
        let negotiated = negotiate_exclusive_format(
            config.sample_rate,
            config.channels,
            device_channels,
            |rate, channels, format| {
                if exclusive_wave_format(rate, channels, format).is_some_and(|wave| asks(&wave)) {
                    packed24 = false;
                    return true;
                }
                if format == SampleFormat::I24 && asks(&packed24_wave_format(rate, channels)) {
                    packed24 = true;
                    return true;
                }
                false
            },
        );
        if let Some(error) = failure {
            return Err(exclusive_error(error));
        }
        let (rate, channels, format) = negotiated.ok_or_else(|| {
            Error::with_message(
                ErrorKind::UnsupportedConfig,
                "the device accepts no common format in exclusive mode",
            )
        })?;
        let wave = if packed24 {
            packed24_wave_format(rate, channels)
        } else {
            exclusive_wave_format(rate, channels, format).ok_or_else(|| {
                Error::with_message(ErrorKind::UnsupportedConfig, "no format for this stream")
            })?
        };

        let mut default_period = 0i64;
        let mut minimum_period = 0i64;
        // SAFETY: both outputs are live locals.
        unsafe { client.GetDevicePeriod(Some(&mut default_period), Some(&mut minimum_period)) }
            .map_err(Error::from)?;
        let period = match config.buffer_size {
            BufferSize::Fixed(frames) => aligned_period(frames, rate).max(minimum_period),
            BufferSize::Default => default_period,
        };
        let flags = Audio::AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        // SAFETY: the client is activated and `wave` is valid for the call.
        let first = unsafe {
            client.Initialize(
                Audio::AUDCLNT_SHAREMODE_EXCLUSIVE,
                flags,
                period,
                period,
                &wave.Format,
                None,
            )
        };
        if let Err(error) = first {
            if error.code() != Audio::AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                return Err(exclusive_error(error));
            }
            // The documented way: the failed client says the size it wants, and a new client asks
            // for exactly that duration.
            // SAFETY: GetBufferSize works after this failure, by its documentation.
            let frames = unsafe { client.GetBufferSize() }.map_err(Error::from)?;
            let aligned = aligned_period(frames, rate);
            client = activate()?;
            // SAFETY: as for the first attempt.
            unsafe {
                client.Initialize(
                    Audio::AUDCLNT_SHAREMODE_EXCLUSIVE,
                    flags,
                    aligned,
                    aligned,
                    &wave.Format,
                    None,
                )
            }
            .map_err(exclusive_error)?;
        }

        // SAFETY: the client is initialized from here on; each call has its documented arguments.
        unsafe {
            let max_frames_in_buffer = client.GetBufferSize().map_err(Error::from)?;
            let event =
                Threading::CreateEventA(None, false, false, windows::core::PCSTR(ptr::null()))
                    .map_err(Error::from)?;
            client.SetEventHandle(event).map_err(Error::from)?;
            let client_flow = if is_output {
                AudioClientFlow::Render {
                    render_client: client
                        .GetService::<IAudioRenderClient>()
                        .map_err(Error::from)?,
                }
            } else {
                AudioClientFlow::Capture {
                    capture_client: client
                        .GetService::<Audio::IAudioCaptureClient>()
                        .map_err(Error::from)?,
                }
            };
            let audio_clock = client
                .GetService::<Audio::IAudioClock>()
                .map_err(Error::from)?;
            let stream_latency = Duration::from_nanos(
                client.GetStreamLatency().map_err(Error::from)?.max(0) as u64 * 100,
            );
            let inner = StreamInner {
                audio_client: client,
                audio_clock,
                client_flow,
                event,
                playback_state: PlaybackState::default(),
                max_frames_in_buffer,
                period_frames: max_frames_in_buffer,
                bytes_per_frame: wave.Format.nBlockAlign,
                config: StreamConfig {
                    channels,
                    sample_rate: rate,
                    buffer_size: BufferSize::Fixed(max_frames_in_buffer),
                },
                sample_format: format,
                stream_latency,
                low_latency: false,
                exclusive: true,
                packed24,
                live_period: Arc::new(AtomicU32::new(max_frames_in_buffer)),
                skip_callback: Arc::new(AtomicBool::new(false)),
                fill_usec: Arc::new(AtomicU64::new(0)),
            };
            Ok((inner, rate, channels, format))
        }
    }

    /// Takes the device for this stream alone. The format comes back with the stream: it can differ
    /// from the request, and the callback's data is in that format.
    pub fn build_exclusive_output_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        data_callback: D,
        error_callback: E,
    ) -> Result<(Stream, StreamConfig, SampleFormat), Error>
    where
        D: FnMut(&mut Data, &CallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        crate::validate_stream_config(&config)?;
        let (inner, _, _, format) = self.build_exclusive_inner(config, true)?;
        let opened = inner.config;
        let error_callback: ErrorCallbackArc = Arc::new(Mutex::new(error_callback));
        let data_callback = crate::host::monotonic_output_callback(data_callback);
        let stream = Stream::new_output(inner, data_callback, error_callback, None)?;
        stream.signal_ready();
        Ok((stream, opened, format))
    }

    /// Takes the device's input for this stream alone; see
    /// [`Device::build_exclusive_output_stream_raw`].
    pub fn build_exclusive_input_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        data_callback: D,
        error_callback: E,
    ) -> Result<(Stream, StreamConfig, SampleFormat), Error>
    where
        D: FnMut(&Data, &CallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        crate::validate_stream_config(&config)?;
        let (inner, _, _, format) = self.build_exclusive_inner(config, false)?;
        let opened = inner.config;
        let error_callback: ErrorCallbackArc = Arc::new(Mutex::new(error_callback));
        let stream = Stream::new_input(inner, data_callback, error_callback, None)?;
        stream.signal_ready();
        Ok((stream, opened, format))
    }
}

/// Get the default device period in frames for a shared-mode stream.
fn shared_mode_period_frames(
    audio_client: &Audio::IAudioClient,
    sample_rate: SampleRate,
    max_frames_in_buffer: FrameCount,
) -> FrameCount {
    let mut default_period = 0i64;
    if unsafe { audio_client.GetDevicePeriod(Some(&mut default_period), None) }.is_ok()
        && default_period > 0
    {
        buffer_duration_to_frames(default_period, sample_rate)
    } else {
        max_frames_in_buffer
    }
}

fn buffer_size_to_duration(buffer_size: &BufferSize, sample_rate: SampleRate) -> i64 {
    match buffer_size {
        // Round: a frame count and its 100ns duration are not exact multiples, so truncating here
        // and again on the way back drops common sizes (512, 1024, ...) by one frame.
        BufferSize::Fixed(frames) => {
            let rate = sample_rate as i64;
            (*frames as i64 * (1_000_000_000 / 100) + rate / 2) / rate
        }
        BufferSize::Default => 0,
    }
}

fn buffer_duration_to_frames(buffer_duration: i64, sample_rate: SampleRate) -> FrameCount {
    ((buffer_duration * sample_rate as i64 * 100 + 500_000_000) / 1_000_000_000) as FrameCount
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIODS: EnginePeriods = EnginePeriods {
        fundamental: 32,
        min: 128,
        max: 480,
    };

    #[test]
    fn nearest_engine_period_uses_multiples_within_range() {
        assert_eq!(nearest_engine_period(128, &PERIODS), 128);
        assert_eq!(nearest_engine_period(64, &PERIODS), 128);
        assert_eq!(nearest_engine_period(1, &PERIODS), 128);
        assert_eq!(nearest_engine_period(240, &PERIODS), 256);
        assert_eq!(nearest_engine_period(250, &PERIODS), 256);
        assert_eq!(nearest_engine_period(480, &PERIODS), 480);
        assert_eq!(nearest_engine_period(100_000, &PERIODS), 480);
    }

    #[test]
    fn nearest_engine_period_with_a_single_period() {
        let only = EnginePeriods {
            fundamental: 480,
            min: 480,
            max: 480,
        };
        assert_eq!(nearest_engine_period(128, &only), 480);
        assert_eq!(nearest_engine_period(480, &only), 480);
    }
}
