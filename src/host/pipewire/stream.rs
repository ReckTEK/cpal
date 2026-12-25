use std::{
    any::Any,
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::JoinHandle,
    time::Instant,
};

use pipewire::{
    self as pw,
    context::ContextRc,
    core::{CoreRc, Listener as CoreListener, PW_ID_CORE},
    main_loop::MainLoopRc,
    metadata::{Metadata, MetadataListener},
    node::Node,
    properties::PropertiesBox,
    registry::{Listener as RegistryListener, RegistryRc},
    spa::{
        param::{
            ParamType,
            audio::{AudioFormat, AudioInfoRaw},
            format::{MediaSubtype, MediaType},
            format_utils,
        },
        pod::{Object, Pod, Value, serialize::PodSerializer},
        utils::{Direction, SpaTypes},
    },
    stream::{StreamFlags, StreamListener, StreamRc, StreamState, Time},
    types::ObjectType,
};

use super::utils::{ANSWER_TIMEOUT, METADATA_NAME, SMART_FILTER, audio, default};
#[cfg(all(target_os = "linux", feature = "realtime"))]
use crate::host::realtime::{LIBRARY_RAISES, Raiser};
use crate::{
    CallbackInfo, ChannelCount, Data, Error, ErrorKind, FrameCount, SampleFormat, SampleRate,
    StreamConfig, StreamInstant, StreamTimestamp,
    host::{
        ErrorCallbackArc, Notify, emit_error, equilibrium::fill_equilibrium, frames_to_duration,
        latch::Latch, try_emit_error,
    },
    traits::StreamTrait,
};

/// Counts the number of live [`PwInitGuard`] instances across all threads.
static PW_INIT_COUNT: Mutex<usize> = Mutex::new(0);

/// RAII guard that keeps the PipeWire library initialised for its lifetime.
pub(crate) struct PwInitGuard;

/// Runs `f` while nothing in this process can be in `pw_init` or `pw_deinit`.
///
/// `pipewire-jack`'s libjack calls `pw_init` in a library constructor, so loading it holds the
/// loader's lock and then wants PipeWire's. `pw_init` itself holds PipeWire's and then loads plugins,
/// which wants the loader's. Two threads doing one each deadlock for good. Everything that may load
/// libjack goes through here, and every `pw_init` and `pw_deinit` of ours holds the same lock.
pub fn with_init_lock<R>(f: impl FnOnce() -> R) -> R {
    let _count = PW_INIT_COUNT.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

impl PwInitGuard {
    pub(crate) fn new() -> Self {
        let mut count = PW_INIT_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        if *count == 0 {
            // pw::init() uses a OnceCell, preventing re-init after deinit.
            unsafe { pw::sys::pw_init(std::ptr::null_mut(), std::ptr::null_mut()) }
        }
        *count += 1;
        Self
    }
}

impl Drop for PwInitGuard {
    fn drop(&mut self) {
        let mut count = PW_INIT_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            // Safety: the mutex ensures no other PwInitGuard exists at this
            // point. Every scope that creates PipeWire objects holds a guard
            // declared before those objects, so all PipeWire objects have
            // already been dropped before this decrement reached zero.
            unsafe { pw::deinit() }
        }
    }
}

pub(super) enum StreamCommand {
    Toggle(bool),
    Drain,
    Stop,
}

pub struct Stream {
    handle: Option<JoinHandle<()>>,
    controller: pw::channel::Sender<StreamCommand>,
    last_quantum: Arc<AtomicU32>,
    start: Instant,
    latch: Latch,
    is_output: bool,
    draining: Arc<AtomicBool>,
    drained: Option<Arc<Notify>>,
}

impl Stream {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        handle: JoinHandle<()>,
        controller: pw::channel::Sender<StreamCommand>,
        last_quantum: Arc<AtomicU32>,
        start: Instant,
        latch: Latch,
        is_output: bool,
        draining: Arc<AtomicBool>,
        drained: Option<Arc<Notify>>,
    ) -> Self {
        Self {
            handle: Some(handle),
            controller,
            last_quantum,
            start,
            latch,
            is_output,
            draining,
            drained,
        }
    }

    /// Releases the latch so the worker thread can begin processing audio callbacks.
    pub fn signal_ready(&self) {
        self.latch.release();
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Unblock the worker in case the stream is dropped before signal_ready() was called.
        self.signal_ready();
        let _ = self.controller.send(StreamCommand::Stop);
        if let Some(handle) = self.handle.take() {
            // Prevent self-join: Stop was sent; the handle detaches and the thread exits after
            // the current callback returns.
            if handle.thread().id() != std::thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

impl StreamTrait for Stream {
    fn start(&self) -> Result<(), Error> {
        self.draining.store(false, Ordering::Relaxed);
        self.controller
            .send(StreamCommand::Toggle(true))
            .map_err(|_| {
                Error::with_message(
                    ErrorKind::StreamInvalidated,
                    "stream command channel closed",
                )
            })?;
        Ok(())
    }
    fn pause(&self) -> Result<(), Error> {
        self.controller
            .send(StreamCommand::Toggle(false))
            .map_err(|_| {
                Error::with_message(
                    ErrorKind::StreamInvalidated,
                    "stream command channel closed",
                )
            })?;
        Ok(())
    }

    fn stop(&self, timeout: Option<std::time::Duration>) -> Result<(), Error> {
        self.draining.store(true, Ordering::Relaxed);
        let do_drain = self.is_output && timeout != Some(std::time::Duration::ZERO);
        if do_drain {
            if let Some(drained) = &self.drained {
                let (mutex, _) = drained.as_ref();
                *mutex.lock().unwrap_or_else(|e| e.into_inner()) = false;
            }
            self.controller.send(StreamCommand::Drain).map_err(|_| {
                Error::with_message(
                    ErrorKind::StreamInvalidated,
                    "stream command channel closed",
                )
            })?;
            if let Some(drained) = &self.drained {
                let (mutex, cvar) = drained.as_ref();
                let guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
                match timeout {
                    None => {
                        let _guard = cvar.wait_while(guard, |done| !*done).map_err(|_| {
                            Error::with_message(
                                ErrorKind::StreamInvalidated,
                                "Drain condvar poisoned",
                            )
                        })?;
                    }
                    Some(t) => {
                        let _guard =
                            cvar.wait_timeout_while(guard, t, |done| !*done)
                                .map_err(|_| {
                                    Error::with_message(
                                        ErrorKind::StreamInvalidated,
                                        "Drain condvar poisoned",
                                    )
                                })?;
                    }
                }
            }
        }
        self.controller
            .send(StreamCommand::Toggle(false))
            .map_err(|_| {
                Error::with_message(
                    ErrorKind::StreamInvalidated,
                    "stream command channel closed",
                )
            })?;
        Ok(())
    }

    fn now(&self) -> StreamInstant {
        monotonic_stream_instant().unwrap_or_else(|| stream_instant_from_start(self.start))
    }

    fn buffer_size(&self) -> Result<FrameCount, Error> {
        Ok(self.last_quantum.load(Ordering::Relaxed) as _)
    }
}

pub(crate) const SUPPORTED_FORMATS: &[SampleFormat] = &[
    SampleFormat::I8,
    SampleFormat::U8,
    SampleFormat::I16,
    SampleFormat::U16,
    SampleFormat::I24,
    SampleFormat::U24,
    SampleFormat::I32,
    SampleFormat::U32,
    // I64/U64 are excluded: libspa has no mapping for them yet.
    // SampleFormat::I64,
    // SampleFormat::U64,
    SampleFormat::F32,
    SampleFormat::F64,
];

impl From<SampleFormat> for AudioFormat {
    fn from(value: SampleFormat) -> Self {
        match value {
            SampleFormat::I8 => Self::S8,
            SampleFormat::U8 => Self::U8,

            #[cfg(target_endian = "little")]
            SampleFormat::I16 => Self::S16LE,
            #[cfg(target_endian = "big")]
            SampleFormat::I16 => Self::S16BE,
            #[cfg(target_endian = "little")]
            SampleFormat::U16 => Self::U16LE,
            #[cfg(target_endian = "big")]
            SampleFormat::U16 => Self::U16BE,

            #[cfg(target_endian = "little")]
            SampleFormat::I24 => Self::S24_32LE,
            #[cfg(target_endian = "big")]
            SampleFormat::I24 => Self::S24_32BE,
            #[cfg(target_endian = "little")]
            SampleFormat::U24 => Self::U24_32LE,
            #[cfg(target_endian = "big")]
            SampleFormat::U24 => Self::U24_32BE,
            #[cfg(target_endian = "little")]
            SampleFormat::I32 => Self::S32LE,
            #[cfg(target_endian = "big")]
            SampleFormat::I32 => Self::S32BE,
            #[cfg(target_endian = "little")]
            SampleFormat::U32 => Self::U32LE,
            #[cfg(target_endian = "big")]
            SampleFormat::U32 => Self::U32BE,
            #[cfg(target_endian = "little")]
            SampleFormat::F32 => Self::F32LE,
            #[cfg(target_endian = "big")]
            SampleFormat::F32 => Self::F32BE,
            #[cfg(target_endian = "little")]
            SampleFormat::F64 => Self::F64LE,
            #[cfg(target_endian = "big")]
            SampleFormat::F64 => Self::F64BE,
            // NOTE: Seems PipeWire does support U64 and I64, but libspa doesn't yet.
            // TODO: Maybe add the support in the future
            _ => Self::Unknown,
        }
    }
}

/// Tells from the driver's clock when the graph went round without a stream. Each cycle moves that clock on by the cycle's
/// own length, so a step longer than the last cycle means cycles in between that never reached the stream: a dropout.
#[derive(Clone, Debug, Default)]
pub struct CycleWatch {
    /// Where the clock stood at the last callback, and the length of that cycle.
    last: Option<(u64, u64)>,
}

impl CycleWatch {
    /// One callback at `ticks` on the driver's clock, in a cycle of `length` ticks. True when cycles went by since the
    /// last one.
    pub fn missed(&mut self, ticks: u64, length: u64) -> bool {
        let Some((then, its_length)) = self.last else {
            self.last = Some((ticks, length));
            return false;
        };
        if ticks == then {
            // Asked twice in one cycle: together they are its length.
            self.last = Some((then, its_length + length));
            return false;
        }
        self.last = Some((ticks, length));
        // Half a cycle of room, for a stream at another rate, whose cycles differ by a frame or two. A clock that went
        // back is another clock.
        ticks > then && its_length > 0 && ticks - then > its_length + its_length / 2
    }

    /// The stream was stopped: the clock goes on without it, and that is no dropout.
    pub fn restart(&mut self) {
        self.last = None;
    }
}

/// What the main loop tells the sound thread.
#[derive(Default)]
struct Signals {
    /// The format is agreed on, and it is the one asked for.
    agreed: AtomicBool,
    /// The stream has stopped or started since the last callback.
    interrupted: AtomicBool,
}

/// What the sound thread works with.
///
/// PipeWire calls `process` on a real-time thread of its own and everything else on the main loop, both at once. So each
/// has a listener to itself, and nobody but `process` touches what is in here.
pub struct SoundSide<D> {
    data_callback: D,
    error_callback: ErrorCallbackArc,
    sample_format: SampleFormat,
    channels: ChannelCount,
    rate: SampleRate,
    last_quantum: Arc<AtomicU32>,
    start: Instant,
    draining: Arc<AtomicBool>,
    pending_device_changed: Arc<AtomicBool>,
    signals: Arc<Signals>,
    cycles: CycleWatch,
    #[cfg(all(target_os = "linux", feature = "realtime"))]
    raiser: Raiser,
}

impl<D> SoundSide<D> {
    /// The part of every callback that comes first. False while there is no format to work with.
    fn begin(&mut self) -> bool {
        #[cfg(all(target_os = "linux", feature = "realtime"))]
        self.raiser.request();

        if self.pending_device_changed.load(Ordering::Relaxed)
            && try_emit_error(
                &self.error_callback,
                Error::with_message(ErrorKind::DeviceChanged, "Default device changed"),
            )
            .is_ok()
        {
            self.pending_device_changed.store(false, Ordering::Relaxed);
        }
        self.signals.agreed.load(Ordering::Acquire)
    }

    /// Whether the graph went round without this stream before this callback, which is for `frames` frames.
    fn missed_cycles(&mut self, time: Option<&Time>, frames: usize) -> bool {
        if self.signals.interrupted.swap(false, Ordering::Relaxed) {
            self.cycles.restart();
        }
        let Some(time) = time else {
            return false;
        };
        // Ticks are frames of the driver's clock, which may run at another rate.
        let length = frames as u64 * u64::from(time.rate().denom) / u64::from(self.rate.max(1));
        self.cycles.missed(time.ticks(), length)
    }
}

/// Marks what goes to the sound thread, and has the compiler check that it may.
fn for_the_sound_thread<T: Send>(side: T) -> T {
    side
}

/// What the main loop's callbacks work with.
pub struct ControlSide {
    error_callback: ErrorCallbackArc,
    sample_format: SampleFormat,
    channels: ChannelCount,
    rate: SampleRate,
    format: AudioInfoRaw,
    is_default_device: bool,
    has_connected: bool,
    invalidated: Arc<AtomicBool>,
    signals: Arc<Signals>,
}

impl ControlSide {
    /// Ends the stream with an error, unless it has ended already.
    fn fail(&self, stream: &pw::stream::Stream, kind: ErrorKind, message: String) {
        if self.invalidated.swap(true, Ordering::Relaxed) {
            return;
        }
        emit_error(&self.error_callback, Error::with_message(kind, message));
        if let Err(e) = stream.set_active(false) {
            emit_error(
                &self.error_callback,
                Error::with_message(
                    ErrorKind::StreamInvalidated,
                    format!("Failed to stop stream: {e}"),
                ),
            );
        }
    }

    fn param_changed(&mut self, stream: &pw::stream::Stream, id: u32, param: Option<&Pod>) {
        let Some(param) = param else {
            return;
        };
        if id != ParamType::Format.as_raw() {
            return;
        }
        let Ok((media_type, media_subtype)) = format_utils::parse_format(param) else {
            return;
        };
        // only accept raw audio
        if media_type != MediaType::Audio || media_subtype != MediaSubtype::Raw {
            return;
        }
        // The format can come out other than what was asked for, so it is checked before anything uses it.
        if let Err(e) = self.format.parse(param) {
            self.signals.agreed.store(false, Ordering::Release);
            self.fail(
                stream,
                ErrorKind::StreamInvalidated,
                format!("Failed to parse negotiated audio format: {e}"),
            );
            return;
        }
        let (channels, rate) = (u32::from(self.channels), self.rate);
        let (got_channels, got_rate) = (self.format.channels(), self.format.rate());
        let same_format = self.format.format() == AudioFormat::from(self.sample_format);
        let agreed = got_channels == channels && got_rate == rate && same_format;
        self.signals.agreed.store(agreed, Ordering::Release);
        if !agreed {
            let fmt_note = if same_format {
                ""
            } else {
                "; sample format differs"
            };
            self.fail(
                stream,
                ErrorKind::UnsupportedConfig,
                format!(
                    "Negotiated format mismatch: expected {channels} channels at {rate} Hz, got {got_channels} channels at {got_rate} Hz{fmt_note}"
                ),
            );
        }
    }

    fn state_changed(&mut self, new: StreamState) {
        self.signals.interrupted.store(true, Ordering::Relaxed);
        match new {
            StreamState::Streaming => self.has_connected = true,
            StreamState::Unconnected => {
                // Let the metadata monitor fire for default-device streams
                if self.has_connected
                    && !self.is_default_device
                    && !self.invalidated.swap(true, Ordering::Relaxed)
                {
                    emit_error(
                        &self.error_callback,
                        Error::with_message(ErrorKind::DeviceNotAvailable, "Device disconnected"),
                    );
                }
            }
            StreamState::Error(e) => {
                if !self.invalidated.swap(true, Ordering::Relaxed) {
                    emit_error(
                        &self.error_callback,
                        Error::with_message(ErrorKind::StreamInvalidated, e),
                    );
                }
            }
            StreamState::Paused | StreamState::Connecting => {}
        }
    }
}

/// Returns a hardware timestamp for the current graph cycle, or `None` if
/// the driver has not started yet or the rate is unavailable.
fn pw_stream_time(stream: &pw::stream::Stream) -> Option<Time> {
    let t = stream.time().ok()?;
    if t.now() <= 0 || t.rate().denom == 0 {
        return None;
    }
    debug_assert_eq!(t.rate().num, 1, "unexpected pw_time rate.num");
    Some(t)
}

impl<D> SoundSide<D>
where
    D: FnMut(&Data, &CallbackInfo) + Send + 'static,
{
    fn publish_data_in(&mut self, stream: &pw::stream::Stream, frames: usize, data: &Data) {
        self.last_quantum.store(frames as u32, Ordering::Relaxed);
        let time = pw_stream_time(stream);
        let xrun = self.missed_cycles(time.as_ref(), frames);

        if !self.draining.load(Ordering::Relaxed) {
            let (callback, capture) = match time {
                Some(t) => {
                    // `pw_stream_time` guarantees `now > 0` and `denom != 0`.
                    let now = t.now() as u64;
                    let delay_ns =
                        (t.delay() * 1_000_000_000 / t.rate().denom as i64).max(0) as u64;
                    (
                        StreamInstant::from_nanos(now),
                        StreamInstant::from_nanos(now.saturating_sub(delay_ns)),
                    )
                }
                None => {
                    let cb = monotonic_stream_instant()
                        .unwrap_or_else(|| stream_instant_from_start(self.start));
                    let capture = cb
                        .checked_sub(frames_to_duration(frames as FrameCount, self.rate))
                        .unwrap_or(StreamInstant::ZERO);
                    (cb, capture)
                }
            };
            let timestamp = StreamTimestamp {
                callback,
                device: capture,
            };
            (self.data_callback)(data, &CallbackInfo { timestamp, xrun });
        }
    }
}

impl<D> SoundSide<D>
where
    D: FnMut(&mut Data, &CallbackInfo) + Send + 'static,
{
    fn publish_data_out(&mut self, stream: &pw::stream::Stream, frames: usize, data: &mut Data) {
        self.last_quantum.store(frames as u32, Ordering::Relaxed);
        let time = pw_stream_time(stream);
        let xrun = self.missed_cycles(time.as_ref(), frames);

        if !self.draining.load(Ordering::Relaxed) {
            let (callback, playback) = match time {
                Some(t) => {
                    // `pw_stream_time` guarantees `now > 0` and `denom != 0`.
                    let now = t.now() as u64;
                    let delay_ns =
                        (t.delay() * 1_000_000_000 / t.rate().denom as i64).max(0) as u64;
                    (
                        StreamInstant::from_nanos(now),
                        StreamInstant::from_nanos(now.saturating_add(delay_ns)),
                    )
                }
                None => {
                    let cb = monotonic_stream_instant()
                        .unwrap_or_else(|| stream_instant_from_start(self.start));
                    let pl = cb + frames_to_duration(frames as FrameCount, self.rate);
                    (cb, pl)
                }
            };
            let timestamp = StreamTimestamp {
                callback,
                device: playback,
            };
            (self.data_callback)(data, &CallbackInfo { timestamp, xrun });
        }
    }
}

/// Both listeners of a stream. The sound thread's is added first: PipeWire takes `process` from the first that has one.
pub struct Listeners<D> {
    _sound: StreamListener<SoundSide<D>>,
    _control: StreamListener<ControlSide>,
}

pub struct StreamData<D> {
    pub mainloop: MainLoopRc,
    pub listener: Listeners<D>,
    pub stream: StreamRc,
    pub context: ContextRc,
    pub core: CoreRc,
    pub core_monitor: CoreListener,
    pub error_callback: ErrorCallbackArc,
    pub pending_device_changed: Arc<AtomicBool>,
    pub invalidated: Arc<AtomicBool>,
}

/// Fallback timestamp using elapsed time since stream creation.
fn stream_instant_from_start(start: Instant) -> StreamInstant {
    let elapsed = start.elapsed();
    StreamInstant::new(elapsed.as_secs(), elapsed.subsec_nanos())
}

/// Read `clock_gettime` and return it as a [`StreamInstant`].
///
/// This is the same clock source used by `pw_stream_get_time_n`, so values returned
/// here are directly comparable with the `callback`/`capture`/`playback` instants
/// delivered to the data callback.
fn monotonic_stream_instant() -> Option<StreamInstant> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc == 0 {
        Some(StreamInstant::new(ts.tv_sec as u64, ts.tv_nsec as u32))
    } else {
        None
    }
}

fn remote_props() -> Option<PropertiesBox> {
    let socket = super::utils::find_socket_path()?;
    let mut props = PropertiesBox::new();
    props.insert(*pw::keys::REMOTE_NAME, socket.to_string_lossy().as_ref());
    Some(props)
}

/// Waits until the server has done everything asked of it so far. False when the connection is gone, or the server takes too long.
fn round_trip(mainloop: &MainLoopRc, core: &CoreRc) -> bool {
    let Ok(asked) = core.sync(0) else {
        return false;
    };
    let answered = Rc::new(Cell::new(false));
    let _listener = core
        .add_listener_local()
        .done({
            let (answered, quit) = (answered.clone(), mainloop.clone());
            move |id, seq| {
                if id == PW_ID_CORE && seq == asked {
                    answered.set(true);
                    quit.quit();
                }
            }
        })
        .error({
            let quit = mainloop.clone();
            move |id, _seq, _result, _message| {
                if id == PW_ID_CORE {
                    quit.quit();
                }
            }
        })
        .register();
    let limit = mainloop.loop_().add_timer({
        let quit = mainloop.clone();
        move |_| quit.quit()
    });
    let _ = limit.update_timer(Some(ANSWER_TIMEOUT), None).into_result();
    mainloop.run();
    answered.get()
}

/// The serial of the node that `key` of the default metadata names now, for a stream to name as its target.
///
/// `None` when there is none, or nothing that keeps a default. And `None` when a filter is there for every stream, such as an equaliser in front of the default sink:
/// the session manager puts it before those alone that name no target, and a stream that plays into it does not move with the default.
fn serial_of_default(mainloop: &MainLoopRc, core: &CoreRc, key: &'static str) -> Option<u32> {
    let registry = core.get_registry_rc().ok()?;
    let serials: Rc<RefCell<HashMap<String, u32>>> = Rc::default();
    let name: Rc<RefCell<Option<String>>> = Rc::default();
    let has_filter = Rc::new(Cell::new(false));
    // What is listened to until the server has answered. A listener goes before what it listens to.
    let kept: Rc<RefCell<Vec<Box<dyn Any>>>> = Rc::default();
    let _listener = registry
        .add_listener_local()
        .global({
            let (serials, name) = (serials.clone(), name.clone());
            let (has_filter, kept) = (has_filter.clone(), kept.clone());
            let registry = registry.clone();
            move |global| {
                let Some(props) = global.props else {
                    return;
                };
                let class = props.get(*pw::keys::MEDIA_CLASS);
                match global.type_ {
                    ObjectType::Node if matches!(class, Some(audio::SINK | audio::DUPLEX)) => {
                        let serial = props
                            .get(*pw::keys::OBJECT_SERIAL)
                            .and_then(|serial| serial.parse().ok());
                        if let (Some(sink), Some(serial)) =
                            (props.get(*pw::keys::NODE_NAME), serial)
                        {
                            serials.borrow_mut().insert(sink.to_owned(), serial);
                        }
                        let Ok(sink) = registry.bind::<Node, _>(global) else {
                            return;
                        };
                        let has_filter = has_filter.clone();
                        let listener = sink
                            .add_listener_local()
                            .info(move |info| {
                                let smart = info.props().and_then(|props| props.get(SMART_FILTER));
                                if matches!(smart, Some("true" | "1")) {
                                    has_filter.set(true);
                                }
                            })
                            .register();
                        kept.borrow_mut().push(Box::new((listener, sink)));
                    }
                    ObjectType::Metadata if props.get(METADATA_NAME) == Some(default::NAME) => {
                        let Ok(metadata) = registry.bind::<Metadata, _>(global) else {
                            return;
                        };
                        let name = name.clone();
                        let listener = metadata
                            .add_listener_local()
                            .property(move |_subject, prop_key, _type, value| {
                                if prop_key == Some(key) {
                                    *name.borrow_mut() = value.and_then(default::node_name);
                                }
                                0
                            })
                            .register();
                        kept.borrow_mut().push(Box::new((listener, metadata)));
                    }
                    _ => {}
                }
            }
        })
        .register();
    // First comes everything there is, and then what the sinks and the metadata say.
    let answered = round_trip(mainloop, core) && round_trip(mainloop, core);
    if !answered || has_filter.get() {
        return None;
    }
    let name = name.borrow();
    serials.borrow().get(name.as_deref()?).copied()
}

/// Holds the metadata proxy and its listener alive for the duration of the stream, so that
/// default-device changes are delivered via `error_callback`.
struct MetadataObjects {
    _listener: MetadataListener,
    _metadata: Metadata,
}

/// Subscribes to the `"default"` metadata object and fires `error_callback` with
/// [`ErrorKind::DeviceChanged`] whenever `key` changes.
///
/// The watch lasts as long as the returned listener is held.
pub(super) fn watch_default_device(
    registry: &RegistryRc,
    key: &'static str,
    error_callback: ErrorCallbackArc,
    invalidated: Arc<AtomicBool>,
    pending_device_changed: Arc<AtomicBool>,
) -> RegistryListener {
    // Both of these stay alive through the closure that captures them.
    let meta_objects: Rc<RefCell<Option<MetadataObjects>>> = Rc::new(RefCell::new(None));
    let registry_ref = registry.clone();

    registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != ObjectType::Metadata {
                return;
            }
            if !global.props.is_some_and(|props| {
                props
                    .get(super::utils::METADATA_NAME)
                    .is_some_and(|v| v == super::utils::default::NAME)
            }) {
                return;
            }
            let metadata: Metadata = match registry_ref.bind(global) {
                Ok(m) => m,
                Err(e) => {
                    emit_error(
                        &error_callback,
                        Error::with_message(
                            ErrorKind::BackendError,
                            format!("Failed to bind metadata object; device change notifications may be incomplete: {e}"),
                        ),
                    );
                    return;
                }
            };
            let error_callback_cb = error_callback.clone();
            let invalidated_cb = invalidated.clone();
            let pending_device_changed_cb = pending_device_changed.clone();

            let last_value: RefCell<Option<Option<String>>> = RefCell::new(None);
            let listener = metadata
                .add_listener_local()
                .property(move |_subject, prop_key, _type, value| {
                    if prop_key == Some(key) {
                        let prev = last_value.borrow_mut().replace(value.map(str::to_owned));
                        if let Some(old) = prev {
                            if old.as_deref() != value {
                                if value.is_some() {
                                    if try_emit_error(
                                        &error_callback_cb,
                                        Error::with_message(
                                            ErrorKind::DeviceChanged,
                                            "default device changed",
                                        ),
                                    )
                                    .is_err()
                                    {
                                        pending_device_changed_cb
                                            .store(true, Ordering::Relaxed);
                                    }
                                } else if !invalidated_cb.swap(true, Ordering::Relaxed) {
                                    emit_error(
                                        &error_callback_cb,
                                        Error::with_message(
                                            ErrorKind::DeviceNotAvailable,
                                            "default device removed",
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    0
                })
                .register();
            *meta_objects.borrow_mut() = Some(MetadataObjects {
                _listener: listener,
                _metadata: metadata,
            });
        })
        .register()
}

/// Watches the registry for the node going away, and fires `error_callback` with
/// [`ErrorKind::DeviceNotAvailable`] when it does.
///
/// The watch lasts as long as the returned listener is held.
pub(super) fn watch_target_node(
    registry: &RegistryRc,
    object_serial: u32,
    error_callback: ErrorCallbackArc,
    invalidated: Arc<AtomicBool>,
) -> RegistryListener {
    // Removals are reported by global id, while a device is pinned by serial, so learn the
    // mapping from the announcement of the node itself.
    let node_id = Rc::new(Cell::new(None));
    let node_id_global = node_id.clone();

    registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != ObjectType::Node {
                return;
            }
            let is_target = global.props.is_some_and(|props| {
                props
                    .get(*pw::keys::OBJECT_SERIAL)
                    .and_then(|serial| serial.parse::<u32>().ok())
                    == Some(object_serial)
            });
            if is_target {
                node_id_global.set(Some(global.id));
            }
        })
        .global_remove(move |id| {
            if node_id.get() == Some(id) && !invalidated.swap(true, Ordering::Relaxed) {
                emit_error(
                    &error_callback,
                    Error::with_message(ErrorKind::DeviceNotAvailable, "Device disconnected"),
                );
            }
        })
        .register()
}

pub struct ConnectParams {
    pub config: StreamConfig,
    pub properties: PropertiesBox,
    pub sample_format: SampleFormat,
    pub last_quantum: Arc<AtomicU32>,
    pub start: Instant,
    pub connect_automatically: bool,
    pub draining: Arc<AtomicBool>,
    pub drained: Option<Arc<Notify>>,
    pub is_default_device: bool,
}

pub fn connect_output<D, E>(
    params: ConnectParams,
    data_callback: D,
    error_callback: E,
) -> Result<StreamData<D>, pw::Error>
where
    D: FnMut(&mut Data, &CallbackInfo) + Send + 'static,
    E: FnMut(Error) + Send + 'static,
{
    let ConnectParams {
        config,
        mut properties,
        sample_format,
        last_quantum,
        start,
        connect_automatically,
        draining,
        drained,
        is_default_device,
    } = params;

    let mainloop = MainLoopRc::new(None)?;
    let context = ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(remote_props())?;

    // The sink that is the default now is named as the target. Without one, WirePlumber 0.5 links the stream to a new default as well, at once and at full level, while
    // it still plays on the old one, whatever it says of being moved. With one, it stays where it is until its owner has faded it out.
    if is_default_device && connect_automatically {
        if let Some(serial) = serial_of_default(&mainloop, &core, default::SINK) {
            properties.insert(*pw::keys::TARGET_OBJECT, serial.to_string());
        }
    }

    let error_callback: ErrorCallbackArc = Arc::new(Mutex::new(error_callback));
    let invalidated = Arc::new(AtomicBool::new(false));

    let pending_device_changed = Arc::new(AtomicBool::new(false));

    let core_monitor = {
        let invalidated_core = invalidated.clone();
        let error_callback_core = error_callback.clone();
        core.add_listener_local()
            .error(move |id, _seq, _res, message| {
                if id == PW_ID_CORE && !invalidated_core.swap(true, Ordering::Relaxed) {
                    emit_error(
                        &error_callback_core,
                        Error::with_message(
                            ErrorKind::StreamInvalidated,
                            format!("PipeWire server error: {message}"),
                        ),
                    );
                }
            })
            .register()
    };

    let error_callback_out = error_callback.clone();
    let signals = Arc::new(Signals::default());
    let sound = for_the_sound_thread(SoundSide {
        data_callback,
        error_callback: error_callback.clone(),
        sample_format,
        channels: config.channels,
        rate: config.sample_rate,
        last_quantum,
        start,
        draining,
        pending_device_changed: pending_device_changed.clone(),
        signals: signals.clone(),
        cycles: CycleWatch::default(),
        #[cfg(all(target_os = "linux", feature = "realtime"))]
        raiser: Raiser::new(error_callback.clone(), LIBRARY_RAISES),
    });
    let control = ControlSide {
        error_callback,
        sample_format,
        channels: config.channels,
        rate: config.sample_rate,
        format: Default::default(),
        is_default_device,
        has_connected: false,
        invalidated: invalidated.clone(),
        signals,
    };
    let channels = config.channels as _;
    let rate = config.sample_rate as _;
    let stream = StreamRc::new(
        core.clone(),
        &format!("cpal_pw_out_{}", std::process::id()),
        properties,
    )?;

    let sound_listener = stream
        .add_local_listener_with_user_data(sound)
        .process(|stream, sound| {
            if !sound.begin() {
                return; // format not yet negotiated by param_changed
            }
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            // Read the requested frame count before mutably borrowing datas_mut(); fall back
            // to the last negotiated quantum when a cycle outside the driver's schedule reports 0.
            let requested = match buffer.requested() as usize {
                0 => sound.last_quantum.load(Ordering::Relaxed) as usize,
                requested => requested,
            };
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let buf_data = &mut datas[0];

            let n_channels = usize::from(sound.channels);
            let stride = sound.sample_format.sample_size() * n_channels;
            // frames = samples / channels or frames = data_len / stride
            // Honor the frame count PipeWire requests this cycle, capped by the
            // mapped buffer capacity to guard against any mismatch.
            let frames = requested.min(buf_data.as_raw().maxsize as usize / stride);
            let Some(samples) = buf_data.data() else {
                return;
            };

            // samples = frames * channels or samples = data_len / sample_size
            let n_samples = frames * n_channels;

            // Pre-fill only the active region with equilibrium before handing it to the
            // callback.
            let active = &mut samples[..frames * stride];
            fill_equilibrium(active, sound.sample_format);

            let data = active.as_mut_ptr() as *mut ();
            let mut data = unsafe { Data::from_parts(data, n_samples, sound.sample_format) };
            sound.publish_data_out(stream, frames, &mut data);
            let chunk = buf_data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = stride as i32;
            *chunk.size_mut() = (frames * stride) as u32;
        })
        .register()?;
    let control_listener = stream
        .add_local_listener_with_user_data(control)
        .param_changed(|stream, control, id, param| control.param_changed(stream, id, param))
        .state_changed(|_stream, control, _old, new| control.state_changed(new))
        .drained(move |_stream, _control| {
            if let Some(drained) = &drained {
                let (mutex, cvar) = drained.as_ref();
                *mutex.lock().unwrap_or_else(|e| e.into_inner()) = true;
                cvar.notify_one();
            }
        })
        .register()?;
    let listener = Listeners {
        _sound: sound_listener,
        _control: control_listener,
    };
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(sample_format.into());
    audio_info.set_rate(rate);
    audio_info.set_channels(channels);

    let obj = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    let values: Vec<u8> =
        PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
            .unwrap()
            .0
            .into_inner();

    let mut params = [Pod::from_bytes(&values).unwrap()];

    // RT_PROCESS: `process` runs on PipeWire's data thread, which PipeWire raises to real-time priority, and in the same
    // cycle that asks for it. Without the flag it runs on this main loop's thread, at ordinary priority and a cycle late.
    let mut flags = StreamFlags::MAP_BUFFERS | StreamFlags::INACTIVE | StreamFlags::RT_PROCESS;
    if connect_automatically {
        flags |= StreamFlags::AUTOCONNECT;
    }
    if !is_default_device {
        flags |= StreamFlags::DONT_RECONNECT;
    }

    stream.connect(Direction::Output, None, flags, &mut params)?;

    Ok(StreamData {
        mainloop,
        listener,
        stream,
        context,
        core,
        core_monitor,
        error_callback: error_callback_out,
        pending_device_changed,
        invalidated,
    })
}

pub fn connect_input<D, E>(
    params: ConnectParams,
    data_callback: D,
    error_callback: E,
) -> Result<StreamData<D>, pw::Error>
where
    D: FnMut(&Data, &CallbackInfo) + Send + 'static,
    E: FnMut(Error) + Send + 'static,
{
    let ConnectParams {
        config,
        properties,
        sample_format,
        last_quantum,
        start,
        connect_automatically,
        draining,
        drained: _,
        is_default_device,
    } = params;

    let mainloop = MainLoopRc::new(None)?;
    let context = ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(remote_props())?;

    let error_callback: ErrorCallbackArc = Arc::new(Mutex::new(error_callback));
    let invalidated = Arc::new(AtomicBool::new(false));

    let pending_device_changed = Arc::new(AtomicBool::new(false));

    let core_monitor = {
        let invalidated_core = invalidated.clone();
        let error_callback_core = error_callback.clone();
        core.add_listener_local()
            .error(move |id, _seq, _res, message| {
                if id == PW_ID_CORE && !invalidated_core.swap(true, Ordering::Relaxed) {
                    emit_error(
                        &error_callback_core,
                        Error::with_message(
                            ErrorKind::StreamInvalidated,
                            format!("PipeWire server error: {message}"),
                        ),
                    );
                }
            })
            .register()
    };

    let error_callback_out = error_callback.clone();
    let signals = Arc::new(Signals::default());
    let sound = for_the_sound_thread(SoundSide {
        data_callback,
        error_callback: error_callback.clone(),
        sample_format,
        channels: config.channels,
        rate: config.sample_rate,
        last_quantum,
        start,
        draining,
        pending_device_changed: pending_device_changed.clone(),
        signals: signals.clone(),
        cycles: CycleWatch::default(),
        #[cfg(all(target_os = "linux", feature = "realtime"))]
        raiser: Raiser::new(error_callback.clone(), LIBRARY_RAISES),
    });
    let control = ControlSide {
        error_callback,
        sample_format,
        channels: config.channels,
        rate: config.sample_rate,
        format: Default::default(),
        is_default_device,
        has_connected: false,
        invalidated: invalidated.clone(),
        signals,
    };
    let channels = config.channels as _;
    let rate = config.sample_rate as _;
    let stream = StreamRc::new(
        core.clone(),
        &format!("cpal_pw_in_{}", std::process::id()),
        properties,
    )?;

    let sound_listener = stream
        .add_local_listener_with_user_data(sound)
        .process(|stream, sound| {
            if !sound.begin() {
                return; // format not yet negotiated by param_changed
            }
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let data = &mut datas[0];
            let n_channels = usize::from(sound.channels);
            let stride = sound.sample_format.sample_size() * n_channels;
            let offset = data.chunk().offset() as usize;
            let size = data.chunk().size() as usize;

            let Some(samples) = data.data() else {
                return;
            };
            // offset/size semantics: spa/buffer/buffer.h.
            let maxsize = samples.len();
            if maxsize == 0 {
                return;
            }
            let offset = offset % maxsize;
            let frames = size.min(maxsize - offset) / stride;
            let valid = &mut samples[offset..offset + frames * stride];

            let ptr = valid.as_mut_ptr() as *mut ();
            let n_samples = frames * n_channels;
            let data = unsafe { Data::from_parts(ptr, n_samples, sound.sample_format) };
            sound.publish_data_in(stream, frames, &data);
        })
        .register()?;
    let control_listener = stream
        .add_local_listener_with_user_data(control)
        .param_changed(|stream, control, id, param| control.param_changed(stream, id, param))
        .state_changed(|_stream, control, _old, new| control.state_changed(new))
        .register()?;
    let listener = Listeners {
        _sound: sound_listener,
        _control: control_listener,
    };
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(sample_format.into());
    audio_info.set_rate(rate);
    audio_info.set_channels(channels);

    let obj = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    let values: Vec<u8> =
        PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
            .unwrap()
            .0
            .into_inner();

    let mut params = [Pod::from_bytes(&values).unwrap()];

    // RT_PROCESS: `process` runs on PipeWire's data thread, which PipeWire raises to real-time priority, and in the same
    // cycle that asks for it. Without the flag it runs on this main loop's thread, at ordinary priority and a cycle late.
    let mut flags = StreamFlags::MAP_BUFFERS | StreamFlags::INACTIVE | StreamFlags::RT_PROCESS;
    if connect_automatically {
        flags |= StreamFlags::AUTOCONNECT;
    }
    if !is_default_device {
        flags |= StreamFlags::DONT_RECONNECT;
    }

    stream.connect(Direction::Input, None, flags, &mut params)?;

    Ok(StreamData {
        mainloop,
        listener,
        stream,
        context,
        core,
        core_monitor,
        error_callback: error_callback_out,
        pending_device_changed,
        invalidated,
    })
}
