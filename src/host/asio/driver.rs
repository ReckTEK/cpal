//! Hand-written bindings to an ASIO driver's COM-style interface.
//!
//! An ASIO driver is an in-process COM object found through the registry. Everything here is
//! written from the interface's published shape, on x64 Windows, where `thiscall` and `cdecl`
//! both collapse to the one calling convention `extern "system"` names. Nothing is needed at build
//! time: no SDK, no generated bindings.

use std::{
    ffi::{CStr, c_char, c_void},
    ptr::NonNull,
};

use crate::{Error, ErrorKind};

/// A driver's `ASIOBool`: 0 is false, anything else true.
pub type AsioBool = i32;
/// A driver's `ASIOError`.
pub type AsioError = i32;

/// Success.
pub const ASE_OK: AsioError = 0;
/// A future call's way of saying success.
pub const ASE_SUCCESS: AsioError = 0x3f48_47a0;
/// Hardware input or output is not present or available.
pub const ASE_NOT_PRESENT: AsioError = -1000;
/// Hardware is malfunctioning.
pub const ASE_HW_MALFUNCTION: AsioError = -999;
/// An input parameter is invalid.
pub const ASE_INVALID_PARAMETER: AsioError = -998;
/// A call was made in the wrong state.
pub const ASE_INVALID_MODE: AsioError = -997;
/// The sample clock does not advance.
pub const ASE_SP_NOT_ADVANCING: AsioError = -996;
/// No clock source is available.
pub const ASE_NO_CLOCK: AsioError = -995;
/// Not enough memory.
pub const ASE_NO_MEMORY: AsioError = -994;

/// `asioMessage`: is this selector supported? (`value` is the selector).
pub const SELECTOR_SUPPORTED: i32 = 1;
/// `asioMessage`: which engine version is the host?
pub const ENGINE_VERSION: i32 = 2;
/// `asioMessage`: the driver asks for its buffers to be made again, outside the callback.
pub const RESET_REQUEST: i32 = 3;
/// `asioMessage`: the driver wants another buffer size (`value`).
pub const BUFFER_SIZE_CHANGE: i32 = 4;
/// `asioMessage`: the driver lost its timing, for example after a glitch.
pub const RESYNC_REQUEST: i32 = 5;
/// `asioMessage`: the input or output latency changed.
pub const LATENCIES_CHANGED: i32 = 6;
/// `asioMessage`: does the host take `bufferSwitchTimeInfo`?
pub const SUPPORTS_TIME_INFO: i32 = 7;
/// `asioMessage`: does the host take time code?
pub const SUPPORTS_TIME_CODE: i32 = 8;
/// `asioMessage`: the driver missed a deadline.
pub const OVERLOAD: i32 = 15;

/// `TimeInfo::flags`: `system_time` is valid.
pub const TIME_INFO_SYSTEM_TIME_VALID: u32 = 1;
/// `TimeInfo::flags`: `sample_position` is valid.
pub const TIME_INFO_SAMPLE_POSITION_VALID: u32 = 2;

/// A 64-bit value as the driver's two 32-bit halves: `ASIOTimeStamp` and `ASIOSamples`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Int64Parts {
    /// The high half.
    pub hi: u32,
    /// The low half.
    pub lo: u32,
}

impl Int64Parts {
    /// The value.
    pub fn get(self) -> u64 {
        (u64::from(self.hi) << 32) | u64::from(self.lo)
    }

    /// Splits a value.
    pub fn new(value: u64) -> Self {
        Int64Parts {
            hi: (value >> 32) as u32,
            lo: value as u32,
        }
    }
}

/// `ASIOChannelInfo`.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct ChannelInfo {
    /// The channel to ask about.
    pub channel: i32,
    /// Input or output.
    pub is_input: AsioBool,
    /// Filled in: the channel is in use.
    pub is_active: AsioBool,
    /// Filled in: the group the channel belongs to.
    pub channel_group: i32,
    /// Filled in: the sample type, see [`SampleType`].
    pub sample_type: i32,
    /// Filled in: the name, NUL-terminated.
    pub name: [c_char; 32],
}

/// `ASIOBufferInfo`.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct BufferInfo {
    /// Input or output.
    pub is_input: AsioBool,
    /// The channel.
    pub channel: i32,
    /// Filled in by `createBuffers`: the two half buffers.
    pub buffers: [*mut c_void; 2],
}

/// `AsioTimeInfo`. The interface packs its structs to 4 bytes.
#[repr(C, packed(4))]
#[derive(Copy, Clone, Debug)]
pub struct TimeInfo {
    /// Speed relative to nominal.
    pub speed: f64,
    /// System time of the buffer's start, in nanoseconds.
    pub system_time: Int64Parts,
    /// Sample position of the buffer's start.
    pub sample_position: Int64Parts,
    /// The current sample rate.
    pub sample_rate: f64,
    /// What is valid.
    pub flags: u32,
    /// Reserved.
    pub reserved: [c_char; 12],
}

/// `ASIOTimeCode`.
#[repr(C, packed(4))]
#[derive(Copy, Clone, Debug)]
pub struct TimeCode {
    /// Speed relative to nominal.
    pub speed: f64,
    /// The time code position in samples.
    pub samples: Int64Parts,
    /// What is valid.
    pub flags: u32,
    /// Reserved.
    pub future: [c_char; 64],
}

/// `ASIOTime`.
#[repr(C, packed(4))]
#[derive(Copy, Clone, Debug)]
pub struct AsioTime {
    /// Reserved.
    pub reserved: [i32; 4],
    /// Sample position and time.
    pub time_info: TimeInfo,
    /// Time code.
    pub time_code: TimeCode,
}

/// `ASIOCallbacks`: how a driver calls the host. The driver keeps the pointer until `disposeBuffers`.
#[repr(C)]
#[derive(Copy, Clone)]
pub struct Callbacks {
    /// One half buffer is due (`index`), with no time information.
    pub buffer_switch: unsafe extern "system" fn(index: i32, direct: AsioBool),
    /// The hardware's sample rate changed.
    pub sample_rate_did_change: unsafe extern "system" fn(rate: f64),
    /// Everything else, by selector.
    pub asio_message: unsafe extern "system" fn(
        selector: i32,
        value: i32,
        message: *mut c_void,
        option: *mut f64,
    ) -> i32,
    /// One half buffer is due, with time information.
    pub buffer_switch_time_info: unsafe extern "system" fn(
        time: *mut AsioTime,
        index: i32,
        direct: AsioBool,
    ) -> *mut AsioTime,
}

/// The driver's function table: `IUnknown`, then `IASIO`, in order.
#[repr(C)]
pub struct IAsioVtbl {
    /// `IUnknown::QueryInterface`.
    pub query_interface: unsafe extern "system" fn(
        this: *mut IAsio,
        iid: *const c_void,
        out: *mut *mut c_void,
    ) -> i32,
    /// `IUnknown::AddRef`.
    pub add_ref: unsafe extern "system" fn(this: *mut IAsio) -> u32,
    /// `IUnknown::Release`.
    pub release: unsafe extern "system" fn(this: *mut IAsio) -> u32,
    /// `init`: returns true when the driver is ready.
    pub init: unsafe extern "system" fn(this: *mut IAsio, system: *mut c_void) -> AsioBool,
    /// `getDriverName`: at most 32 bytes.
    pub get_driver_name: unsafe extern "system" fn(this: *mut IAsio, name: *mut c_char),
    /// `getDriverVersion`.
    pub get_driver_version: unsafe extern "system" fn(this: *mut IAsio) -> i32,
    /// `getErrorMessage`: at most 124 bytes.
    pub get_error_message: unsafe extern "system" fn(this: *mut IAsio, message: *mut c_char),
    /// `start`.
    pub start: unsafe extern "system" fn(this: *mut IAsio) -> AsioError,
    /// `stop`.
    pub stop: unsafe extern "system" fn(this: *mut IAsio) -> AsioError,
    /// `getChannels`.
    pub get_channels: unsafe extern "system" fn(
        this: *mut IAsio,
        inputs: *mut i32,
        outputs: *mut i32,
    ) -> AsioError,
    /// `getLatencies`.
    pub get_latencies:
        unsafe extern "system" fn(this: *mut IAsio, input: *mut i32, output: *mut i32) -> AsioError,
    /// `getBufferSize`.
    pub get_buffer_size: unsafe extern "system" fn(
        this: *mut IAsio,
        min: *mut i32,
        max: *mut i32,
        preferred: *mut i32,
        granularity: *mut i32,
    ) -> AsioError,
    /// `canSampleRate`.
    pub can_sample_rate: unsafe extern "system" fn(this: *mut IAsio, rate: f64) -> AsioError,
    /// `getSampleRate`.
    pub get_sample_rate: unsafe extern "system" fn(this: *mut IAsio, rate: *mut f64) -> AsioError,
    /// `setSampleRate`.
    pub set_sample_rate: unsafe extern "system" fn(this: *mut IAsio, rate: f64) -> AsioError,
    /// `getClockSources`.
    pub get_clock_sources: unsafe extern "system" fn(
        this: *mut IAsio,
        clocks: *mut c_void,
        count: *mut i32,
    ) -> AsioError,
    /// `setClockSource`.
    pub set_clock_source: unsafe extern "system" fn(this: *mut IAsio, reference: i32) -> AsioError,
    /// `getSamplePosition`.
    pub get_sample_position: unsafe extern "system" fn(
        this: *mut IAsio,
        position: *mut Int64Parts,
        time: *mut Int64Parts,
    ) -> AsioError,
    /// `getChannelInfo`.
    pub get_channel_info:
        unsafe extern "system" fn(this: *mut IAsio, info: *mut ChannelInfo) -> AsioError,
    /// `createBuffers`.
    pub create_buffers: unsafe extern "system" fn(
        this: *mut IAsio,
        infos: *mut BufferInfo,
        channels: i32,
        frames: i32,
        callbacks: *const Callbacks,
    ) -> AsioError,
    /// `disposeBuffers`.
    pub dispose_buffers: unsafe extern "system" fn(this: *mut IAsio) -> AsioError,
    /// `controlPanel`.
    pub control_panel: unsafe extern "system" fn(this: *mut IAsio) -> AsioError,
    /// `future`.
    pub future: unsafe extern "system" fn(
        this: *mut IAsio,
        selector: i32,
        option: *mut c_void,
    ) -> AsioError,
    /// `outputReady`.
    pub output_ready: unsafe extern "system" fn(this: *mut IAsio) -> AsioError,
}

/// A driver object: a pointer to its function table.
#[repr(C)]
pub struct IAsio {
    /// The function table.
    pub vtbl: *const IAsioVtbl,
}

/// The sample layouts this host can read and write, all little-endian.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SampleType {
    /// 16 bits in 2 bytes.
    Int16,
    /// 24 bits in 3 packed bytes.
    Int24,
    /// 32 bits.
    Int32,
    /// 16 bits in the low end of 4 bytes.
    Int32Low16,
    /// 18 bits in the low end of 4 bytes.
    Int32Low18,
    /// 20 bits in the low end of 4 bytes.
    Int32Low20,
    /// 24 bits in the low end of 4 bytes.
    Int32Low24,
    /// IEEE 32-bit float.
    Float32,
    /// IEEE 64-bit float.
    Float64,
}

impl SampleType {
    /// The layout a driver's `ASIOSampleType` value names; `None` for the big-endian and DSD ones.
    pub fn from_raw(value: i32) -> Option<Self> {
        Some(match value {
            16 => SampleType::Int16,
            17 => SampleType::Int24,
            18 => SampleType::Int32,
            19 => SampleType::Float32,
            20 => SampleType::Float64,
            24 => SampleType::Int32Low16,
            25 => SampleType::Int32Low18,
            26 => SampleType::Int32Low20,
            27 => SampleType::Int32Low24,
            _ => return None,
        })
    }

    /// The driver's value for this layout.
    pub fn to_raw(self) -> i32 {
        match self {
            SampleType::Int16 => 16,
            SampleType::Int24 => 17,
            SampleType::Int32 => 18,
            SampleType::Float32 => 19,
            SampleType::Float64 => 20,
            SampleType::Int32Low16 => 24,
            SampleType::Int32Low18 => 25,
            SampleType::Int32Low20 => 26,
            SampleType::Int32Low24 => 27,
        }
    }

    /// Bytes per sample.
    pub fn bytes(self) -> usize {
        match self {
            SampleType::Int16 => 2,
            SampleType::Int24 => 3,
            SampleType::Float64 => 8,
            _ => 4,
        }
    }

    /// Bits of an integer layout that carry signal; `None` for floats.
    fn integer_bits(self) -> Option<u32> {
        match self {
            SampleType::Int16 | SampleType::Int32Low16 => Some(16),
            SampleType::Int32Low18 => Some(18),
            SampleType::Int32Low20 => Some(20),
            SampleType::Int24 | SampleType::Int32Low24 => Some(24),
            SampleType::Int32 => Some(32),
            SampleType::Float32 | SampleType::Float64 => None,
        }
    }
}

/// Reads `frames` samples of one channel into every `stride`th place of `out`, from `offset`.
///
/// # Safety
///
/// `source` must hold `frames` samples of `sample_type`.
pub unsafe fn read_channel(
    sample_type: SampleType,
    source: *const u8,
    frames: usize,
    out: &mut [f32],
    offset: usize,
    stride: usize,
) {
    let bytes = sample_type.bytes();
    for frame in 0..frames {
        // SAFETY: the caller promises `frames` samples, and every read tolerates any alignment.
        let value = unsafe {
            let at = source.add(frame * bytes);
            match sample_type {
                SampleType::Float32 => at.cast::<f32>().read_unaligned(),
                SampleType::Float64 => at.cast::<f64>().read_unaligned() as f32,
                SampleType::Int16 => f32::from(at.cast::<i16>().read_unaligned()) / 32_768.0,
                SampleType::Int24 => {
                    let raw = [*at, *at.add(1), *at.add(2), 0];
                    // Moves the sign into place, then back down with the sign extended.
                    ((i32::from_le_bytes(raw) << 8) >> 8) as f32 / 8_388_608.0
                }
                _ => {
                    let raw = at.cast::<i32>().read_unaligned();
                    let bits = sample_type.integer_bits().unwrap_or(32);
                    (f64::from(raw) / f64::from(1u32 << (bits - 1))) as f32
                }
            }
        };
        out[frame * stride + offset] = value;
    }
}

/// One step of the dither's generator: a value in -0.5..0.5.
fn next_random(state: &mut u32) -> f64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *state = x;
    f64::from(x) / f64::from(u32::MAX) - 0.5
}

/// Writes `frames` samples of one channel from every `stride`th place of `input`, from `offset`.
/// Layouts of 24 bits and fewer get one LSB of triangular dither; every integer is clamped.
///
/// # Safety
///
/// `target` must have room for `frames` samples of `sample_type`.
pub unsafe fn write_channel(
    sample_type: SampleType,
    target: *mut u8,
    frames: usize,
    input: &[f32],
    offset: usize,
    stride: usize,
    dither: &mut u32,
) {
    let bytes = sample_type.bytes();
    for frame in 0..frames {
        let value = input[frame * stride + offset];
        let value = if value.is_finite() { value } else { 0.0 };
        // SAFETY: the caller promises room for `frames` samples, and every write tolerates any
        // alignment.
        unsafe {
            let at = target.add(frame * bytes);
            match sample_type {
                SampleType::Float32 => at.cast::<f32>().write_unaligned(value),
                SampleType::Float64 => at.cast::<f64>().write_unaligned(f64::from(value)),
                _ => {
                    let bits = sample_type.integer_bits().unwrap_or(32);
                    let scale = f64::from(1u32 << (bits - 1));
                    let noise = if bits <= 24 {
                        next_random(dither) + next_random(dither)
                    } else {
                        0.0
                    };
                    let scaled = (f64::from(value) * scale + noise)
                        .round()
                        .clamp(-scale, scale - 1.0) as i32;
                    match sample_type {
                        SampleType::Int16 => at.cast::<i16>().write_unaligned(scaled as i16),
                        SampleType::Int24 => {
                            let raw = scaled.to_le_bytes();
                            *at = raw[0];
                            *at.add(1) = raw[1];
                            *at.add(2) = raw[2];
                        }
                        _ => at.cast::<i32>().write_unaligned(scaled),
                    }
                }
            }
        }
    }
}

/// What `getBufferSize` reports.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct BufferSizes {
    /// The shortest period.
    pub min: u32,
    /// The longest period.
    pub max: u32,
    /// The period the driver prefers.
    pub preferred: u32,
    /// The step between periods: 0 for only the preferred, -1 for powers of two.
    pub granularity: i32,
}

impl BufferSizes {
    /// The usable period nearest to `wanted`, or the preferred period for `None`.
    pub fn choose(&self, wanted: Option<u32>) -> u32 {
        let Some(wanted) = wanted else {
            return self.preferred;
        };
        let wanted = wanted.clamp(self.min, self.max);
        match self.granularity {
            0 => self.preferred,
            -1 => {
                let mut best = self.min.max(1);
                let mut candidate = best;
                while candidate <= self.max {
                    if candidate.abs_diff(wanted) < best.abs_diff(wanted) {
                        best = candidate;
                    }
                    let Some(next) = candidate.checked_mul(2) else {
                        break;
                    };
                    candidate = next;
                }
                best
            }
            step if step > 0 => {
                let step = step as u32;
                let steps = (wanted - self.min + step / 2) / step;
                (self.min + steps * step).min(self.max)
            }
            _ => self.preferred,
        }
    }
}

/// One reference to a driver object. All calls but `outputReady` belong on the thread that made
/// it; see the session.
pub struct Driver {
    object: NonNull<IAsio>,
}

fn check(call: &str, code: AsioError) -> Result<(), Error> {
    if code == ASE_OK || code == ASE_SUCCESS {
        return Ok(());
    }
    let (kind, what) = match code {
        ASE_NOT_PRESENT => (ErrorKind::DeviceNotAvailable, "not present"),
        ASE_HW_MALFUNCTION => (ErrorKind::BackendError, "hardware malfunction"),
        ASE_INVALID_PARAMETER => (ErrorKind::InvalidInput, "invalid parameter"),
        ASE_INVALID_MODE => (ErrorKind::BackendError, "wrong state"),
        ASE_SP_NOT_ADVANCING => (ErrorKind::BackendError, "the sample clock does not advance"),
        ASE_NO_CLOCK => (ErrorKind::UnsupportedConfig, "no clock"),
        ASE_NO_MEMORY => (ErrorKind::ResourceExhausted, "out of memory"),
        _ => (ErrorKind::BackendError, "unknown error"),
    };
    Err(Error::with_message(
        kind,
        format!("ASIO {call}: {what} ({code})"),
    ))
}

impl Driver {
    /// Takes over one reference to a driver object.
    ///
    /// # Safety
    ///
    /// `object` must point to a live object whose function table has the shape of [`IAsioVtbl`],
    /// and the reference must be the caller's to give.
    pub unsafe fn from_raw(object: *mut IAsio) -> Result<Self, Error> {
        NonNull::new(object)
            .map(|object| Driver { object })
            .ok_or_else(|| {
                Error::with_message(ErrorKind::BackendError, "a null ASIO driver object")
            })
    }

    /// The raw object, for the audio thread's `outputReady`.
    pub(crate) fn raw(&self) -> *mut IAsio {
        self.object.as_ptr()
    }

    fn vtbl(&self) -> &IAsioVtbl {
        // SAFETY: `from_raw` was promised a live object with this table.
        unsafe { &*self.object.as_ref().vtbl }
    }

    /// `init`; a refusal comes back with the driver's own message.
    ///
    /// # Safety
    ///
    /// `system` must be what the driver expects: a window handle on Windows.
    pub unsafe fn init(&self, system: *mut c_void) -> Result<(), Error> {
        // SAFETY: a live object, called through its own table, with the caller's handle.
        if unsafe { (self.vtbl().init)(self.raw(), system) } != 0 {
            return Ok(());
        }
        Err(Error::with_message(
            ErrorKind::DeviceBusy,
            format!(
                "the ASIO driver did not start, it may be in use: {}",
                self.error_message()
            ),
        ))
    }

    /// `getErrorMessage`.
    pub fn error_message(&self) -> String {
        let mut text = [0 as c_char; 128];
        // SAFETY: the interface promises at most 124 bytes.
        unsafe { (self.vtbl().get_error_message)(self.raw(), text.as_mut_ptr()) };
        text[127] = 0;
        // SAFETY: the last byte was just made NUL.
        unsafe { CStr::from_ptr(text.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    }

    /// `getDriverName`.
    pub fn name(&self) -> String {
        let mut text = [0 as c_char; 64];
        // SAFETY: the interface promises at most 32 bytes.
        unsafe { (self.vtbl().get_driver_name)(self.raw(), text.as_mut_ptr()) };
        text[63] = 0;
        // SAFETY: the last byte was just made NUL.
        unsafe { CStr::from_ptr(text.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    }

    /// `getChannels`: inputs and outputs.
    pub fn channels(&self) -> Result<(u32, u32), Error> {
        let (mut inputs, mut outputs) = (0, 0);
        // SAFETY: both outputs are live locals.
        let code = unsafe { (self.vtbl().get_channels)(self.raw(), &mut inputs, &mut outputs) };
        check("getChannels", code)?;
        Ok((inputs.max(0) as u32, outputs.max(0) as u32))
    }

    /// `getLatencies`: input and output, in frames.
    pub fn latencies(&self) -> Result<(u32, u32), Error> {
        let (mut input, mut output) = (0, 0);
        // SAFETY: both outputs are live locals.
        let code = unsafe { (self.vtbl().get_latencies)(self.raw(), &mut input, &mut output) };
        check("getLatencies", code)?;
        Ok((input.max(0) as u32, output.max(0) as u32))
    }

    /// `getBufferSize`.
    pub fn buffer_sizes(&self) -> Result<BufferSizes, Error> {
        let (mut min, mut max, mut preferred, mut granularity) = (0, 0, 0, 0);
        // SAFETY: all four outputs are live locals.
        let code = unsafe {
            (self.vtbl().get_buffer_size)(
                self.raw(),
                &mut min,
                &mut max,
                &mut preferred,
                &mut granularity,
            )
        };
        check("getBufferSize", code)?;
        if min <= 0 || max < min || preferred < min || preferred > max {
            return Err(Error::with_message(
                ErrorKind::BackendError,
                format!("the ASIO driver gave buffer sizes {min}, {max}, {preferred}"),
            ));
        }
        Ok(BufferSizes {
            min: min as u32,
            max: max as u32,
            preferred: preferred as u32,
            granularity,
        })
    }

    /// `canSampleRate`.
    pub fn can_sample_rate(&self, rate: f64) -> bool {
        // SAFETY: a live object, called through its own table.
        unsafe { (self.vtbl().can_sample_rate)(self.raw(), rate) == ASE_OK }
    }

    /// `getSampleRate`; 0 for a driver that does not know until it runs.
    pub fn sample_rate(&self) -> f64 {
        let mut rate = 0.0;
        // SAFETY: the output is a live local.
        let code = unsafe { (self.vtbl().get_sample_rate)(self.raw(), &mut rate) };
        if code == ASE_OK && rate.is_finite() && rate > 0.0 {
            rate
        } else {
            0.0
        }
    }

    /// `setSampleRate`.
    pub fn set_sample_rate(&self, rate: f64) -> Result<(), Error> {
        // SAFETY: a live object, called through its own table.
        check("setSampleRate", unsafe {
            (self.vtbl().set_sample_rate)(self.raw(), rate)
        })
    }

    /// `getChannelInfo`.
    pub fn channel_info(&self, channel: u32, is_input: bool) -> Result<ChannelInfo, Error> {
        let mut info = ChannelInfo {
            channel: channel as i32,
            is_input: i32::from(is_input),
            is_active: 0,
            channel_group: 0,
            sample_type: -1,
            name: [0; 32],
        };
        // SAFETY: the output is a live local.
        check("getChannelInfo", unsafe {
            (self.vtbl().get_channel_info)(self.raw(), &mut info)
        })?;
        Ok(info)
    }

    /// `createBuffers`.
    pub fn create_buffers(
        &self,
        infos: &mut [BufferInfo],
        frames: u32,
        callbacks: &'static Callbacks,
    ) -> Result<(), Error> {
        // SAFETY: `infos` is live for the call and the callbacks live forever, which outlasts the
        // driver's use of them.
        check("createBuffers", unsafe {
            (self.vtbl().create_buffers)(
                self.raw(),
                infos.as_mut_ptr(),
                infos.len() as i32,
                frames as i32,
                callbacks,
            )
        })
    }

    /// `disposeBuffers`.
    pub fn dispose_buffers(&self) -> Result<(), Error> {
        // SAFETY: a live object, called through its own table.
        check("disposeBuffers", unsafe {
            (self.vtbl().dispose_buffers)(self.raw())
        })
    }

    /// `start`.
    pub fn start(&self) -> Result<(), Error> {
        // SAFETY: a live object, called through its own table.
        check("start", unsafe { (self.vtbl().start)(self.raw()) })
    }

    /// `stop`.
    pub fn stop(&self) -> Result<(), Error> {
        // SAFETY: a live object, called through its own table.
        check("stop", unsafe { (self.vtbl().stop)(self.raw()) })
    }

    /// `outputReady`: true when the driver takes it, which shortens its output latency by a period.
    pub fn supports_output_ready(&self) -> bool {
        // SAFETY: a live object, called through its own table.
        unsafe { (self.vtbl().output_ready)(self.raw()) == ASE_OK }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        // SAFETY: this reference is ours to give back.
        unsafe { (self.vtbl().release)(self.raw()) };
    }
}

/// Calls `outputReady` from the audio thread.
///
/// # Safety
///
/// `object` must be a live driver object.
pub(crate) unsafe fn output_ready(object: *mut IAsio) {
    // SAFETY: the caller promises a live object.
    unsafe { ((*(*object).vtbl).output_ready)(object) };
}
