//! One running ASIO driver: its control thread, its buffers and the buffer switch.
//!
//! ASIO's callbacks carry no user pointer, so a process can run one driver at a time. The session
//! claims that place. Every control call goes through one thread, the one that made the driver,
//! because drivers may tie themselves to it; that thread also pumps window messages, which some
//! drivers need. The buffer switch runs on the driver's own thread and only reads what was
//! prepared while the driver was stopped.

use std::{
    cell::UnsafeCell,
    ffi::c_void,
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
};

use super::driver::{
    AsioBool, AsioTime, BUFFER_SIZE_CHANGE, BufferInfo, BufferSizes, Callbacks, Driver,
    ENGINE_VERSION, IAsio, LATENCIES_CHANGED, OVERLOAD, RESET_REQUEST, RESYNC_REQUEST,
    SELECTOR_SUPPORTED, SUPPORTS_TIME_INFO, SampleType, TIME_INFO_SAMPLE_POSITION_VALID,
    output_ready, read_channel, write_channel,
};
use crate::{
    CallbackInfo, Data, Error, ErrorKind, SampleFormat, StreamInstant, StreamTimestamp,
    host::{ErrorCallbackArc, emit_error},
};

/// The callbacks a driver gets. They live forever, which outlasts every driver.
static CALLBACKS: Callbacks = Callbacks {
    buffer_switch,
    sample_rate_did_change,
    asio_message,
    buffer_switch_time_info,
};

/// The running session's shared state, for the callbacks.
static CURRENT: AtomicPtr<Shared> = AtomicPtr::new(ptr::null_mut());
/// Who holds the process's one place.
type Place = Option<(String, Weak<Session>)>;

/// The one session of this process. Never touched by the audio thread. The place stays taken until the
/// control thread has finished and the driver is gone, however long after the last `Arc` that is: a
/// dead `Weak` means closing, not free.
static ACTIVE: Mutex<Place> = Mutex::new(None);
/// Signalled when the place comes free.
static FREED: Condvar = Condvar::new();
/// How long to wait for a closing session before calling the driver busy.
const CLOSING_LIMIT: Duration = Duration::from_secs(10);

/// Takes the lock on the place, waiting out a session that is closing.
fn settled_place() -> Result<MutexGuard<'static, Place>, Error> {
    let deadline = Instant::now() + CLOSING_LIMIT;
    let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    while active
        .as_ref()
        .is_some_and(|(_, session)| session.strong_count() == 0)
    {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::with_message(
                ErrorKind::DeviceBusy,
                "the last ASIO driver is taking too long to close",
            ));
        }
        active = FREED
            .wait_timeout(active, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    Ok(active)
}

/// Gives up the place when the control thread ends, even by a panic.
struct ReleasePlace {
    shared: *const Shared,
    armed: bool,
}

impl Drop for ReleasePlace {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let _ = CURRENT.compare_exchange(
            self.shared.cast_mut(),
            ptr::null_mut(),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        *active = None;
        FREED.notify_all();
    }
}

/// What a session is asked to run at.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionOptions {
    /// The sample rate, or `None` for the driver's current one.
    pub sample_rate: Option<u32>,
    /// The period in frames, or `None` for the driver's preferred one.
    pub period_frames: Option<u32>,
}

/// What a driver reports about itself.
#[derive(Clone, Debug, PartialEq)]
pub struct DriverInfo {
    /// Input channels.
    pub inputs: u32,
    /// Output channels.
    pub outputs: u32,
    /// The current sample rate, 0 when it is not known yet.
    pub sample_rate: f64,
    /// The period range.
    pub buffer_sizes: BufferSizes,
    /// The rates from the common list that the driver accepts.
    pub sample_rates: Vec<u32>,
}

/// What a session really runs at.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct SessionState {
    /// The sample rate.
    pub sample_rate: f64,
    /// Frames per buffer switch.
    pub period_frames: u32,
    /// The driver's input latency in frames.
    pub input_latency: u32,
    /// The driver's output latency in frames.
    pub output_latency: u32,
    /// The driver takes `outputReady`.
    pub output_ready: bool,
}

/// One channel's half buffers.
#[derive(Copy, Clone)]
struct ChannelBuffers {
    halves: [*mut u8; 2],
    sample_type: SampleType,
}

/// Everything about the buffers: changed only while the driver is stopped.
#[derive(Default)]
struct Layout {
    inputs: Vec<ChannelBuffers>,
    outputs: Vec<ChannelBuffers>,
}

type RenderCallback = Box<dyn FnMut(&mut Data, &CallbackInfo) + Send>;
type DeliverCallback = Box<dyn FnMut(&Data, &CallbackInfo) + Send>;

enum StreamCallback {
    Output(RenderCallback),
    Input(DeliverCallback),
}

/// A stream's place in the buffer switch. The audio thread alone touches the cells while it is in
/// the session's slot.
struct Slot {
    channels: usize,
    callback: UnsafeCell<StreamCallback>,
    scratch: UnsafeCell<Vec<f32>>,
    enabled: AtomicBool,
    /// It panicked. The closure's state cannot be trusted, so it is never called again.
    failed: AtomicBool,
    failure_reported: AtomicBool,
}

struct Shared {
    layout: UnsafeCell<Layout>,
    period: AtomicU32,
    /// The bits of an `f64`.
    rate: AtomicU64,
    input_latency: AtomicU32,
    output_latency: AtomicU32,
    driver: AtomicPtr<IAsio>,
    output_ready: AtomicBool,
    input: AtomicPtr<Slot>,
    output: AtomicPtr<Slot>,
    /// Odd while a buffer switch runs.
    switch_sequence: AtomicU64,
    reset_requested: AtomicBool,
    latencies_changed: AtomicBool,
    overloads: AtomicU32,
    rate_changed: AtomicBool,
    next_position: AtomicU64,
    switches: AtomicU64,
    /// The size the driver last asked for, 0 for none.
    period_wanted: AtomicU32,
    dither: UnsafeCell<u32>,
    origin: Instant,
}

// SAFETY: the cells are touched by the control thread only while the driver is stopped, and by the
// driver's thread only while it runs; the raw pointers in `layout` are the driver's own buffers,
// valid until `disposeBuffers`, which also happens only while stopped.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

impl Shared {
    fn state(&self) -> SessionState {
        SessionState {
            sample_rate: f64::from_bits(self.rate.load(Ordering::Acquire)),
            period_frames: self.period.load(Ordering::Acquire),
            input_latency: self.input_latency.load(Ordering::Acquire),
            output_latency: self.output_latency.load(Ordering::Acquire),
            output_ready: self.output_ready.load(Ordering::Acquire),
        }
    }

    fn now(&self) -> StreamInstant {
        let elapsed = self.origin.elapsed();
        StreamInstant::new(elapsed.as_secs(), elapsed.subsec_nanos())
    }

    /// Waits until no buffer switch that began before this call is still running. False when one
    /// still is at the deadline: what it uses must then never be freed.
    ///
    /// The sequence and the slot pointers are all sequentially consistent: this side stores a pointer
    /// and then loads the sequence, the switch adds to the sequence and then loads the pointer, and
    /// anything weaker lets both miss the other.
    fn wait_for_switch_to_end(&self) -> bool {
        let seen = self.switch_sequence.load(Ordering::SeqCst);
        if seen % 2 == 0 {
            return true;
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while self.switch_sequence.load(Ordering::SeqCst) == seen {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        true
    }

    /// One buffer switch: input to its stream, then output from its stream, then `outputReady`.
    fn switch(&self, index: usize, position: Option<u64>) {
        self.switch_sequence.fetch_add(1, Ordering::SeqCst);
        // SAFETY: the layout changes only while the driver is stopped, and it is running.
        let layout = unsafe { &*self.layout.get() };
        let period = self.period.load(Ordering::Relaxed) as usize;
        let state = self.state();
        let rate = state.sample_rate.max(1.0);

        let mut xrun = self.overloads.swap(0, Ordering::AcqRel) > 0;
        if let Some(position) = position {
            let expected = self.next_position.load(Ordering::Relaxed);
            xrun |= self.switches.load(Ordering::Relaxed) > 0 && position != expected;
            self.next_position
                .store(position + period as u64, Ordering::Relaxed);
        }
        self.switches.fetch_add(1, Ordering::Relaxed);

        let now = self.now();
        let frames_time = |frames: u64| Duration::from_secs_f64(frames as f64 / rate);

        let input = self.input.load(Ordering::SeqCst);
        if !input.is_null() {
            // SAFETY: a slot stays alive until `wait_for_switch_to_end` after it left this pointer.
            let slot = unsafe { &*input };
            if slot.enabled.load(Ordering::Acquire) && !slot.failed.load(Ordering::Relaxed) {
                // SAFETY: only this thread touches a slot's cells while it is in place, and the
                // scratch was sized for the period while the driver was stopped.
                let scratch = unsafe { &mut *slot.scratch.get() };
                for (channel, buffers) in layout.inputs.iter().take(slot.channels).enumerate() {
                    // SAFETY: each half holds `period` samples of this type.
                    unsafe {
                        read_channel(
                            buffers.sample_type,
                            buffers.halves[index],
                            period,
                            scratch,
                            channel,
                            slot.channels,
                        );
                    }
                }
                // The driver's figures already hold the block, by the interface's definition.
                let captured = now
                    .checked_sub(frames_time(u64::from(state.input_latency)))
                    .unwrap_or(StreamInstant::ZERO);
                let info = CallbackInfo::new(
                    StreamTimestamp {
                        callback: now,
                        device: captured,
                    },
                    xrun,
                );
                // SAFETY: the pointer and length describe the live scratch, in this format.
                let data = unsafe {
                    Data::from_parts(
                        scratch.as_mut_ptr().cast(),
                        period * slot.channels,
                        SampleFormat::F32,
                    )
                };
                // SAFETY: as for the scratch.
                let callback = unsafe { &mut *slot.callback.get() };
                if let StreamCallback::Input(deliver) = callback {
                    let result = catch_unwind(AssertUnwindSafe(|| deliver(&data, &info)));
                    if result.is_err() {
                        slot.failed.store(true, Ordering::Release);
                    }
                }
            }
        }

        let output = self.output.load(Ordering::SeqCst);
        let mut written = 0;
        if !output.is_null() {
            // SAFETY: as for the input slot.
            let slot = unsafe { &*output };
            if slot.enabled.load(Ordering::Acquire) && !slot.failed.load(Ordering::Relaxed) {
                // SAFETY: as for the input slot.
                let scratch = unsafe { &mut *slot.scratch.get() };
                scratch[..period * slot.channels].fill(0.0);
                let heard = now + frames_time(u64::from(state.output_latency));
                let info = CallbackInfo::new(
                    StreamTimestamp {
                        callback: now,
                        device: heard,
                    },
                    xrun,
                );
                // SAFETY: as for the input data.
                let mut data = unsafe {
                    Data::from_parts(
                        scratch.as_mut_ptr().cast(),
                        period * slot.channels,
                        SampleFormat::F32,
                    )
                };
                // SAFETY: as for the input slot.
                let callback = unsafe { &mut *slot.callback.get() };
                let mut ok = true;
                if let StreamCallback::Output(render) = callback {
                    ok = catch_unwind(AssertUnwindSafe(|| render(&mut data, &info))).is_ok();
                }
                if !ok {
                    slot.failed.store(true, Ordering::Release);
                    scratch[..period * slot.channels].fill(0.0);
                }
                // SAFETY: only this thread uses the dither state.
                let dither = unsafe { &mut *self.dither.get() };
                for (channel, buffers) in layout.outputs.iter().take(slot.channels).enumerate() {
                    // SAFETY: each half has room for `period` samples of this type.
                    unsafe {
                        write_channel(
                            buffers.sample_type,
                            buffers.halves[index],
                            period,
                            scratch,
                            channel,
                            slot.channels,
                            dither,
                        );
                    }
                }
                written = slot.channels;
            }
        }
        // Every channel no stream wrote goes silent: all these layouts have zero as silence.
        for buffers in layout.outputs.iter().skip(written) {
            // SAFETY: each half has room for `period` samples of this type.
            unsafe {
                ptr::write_bytes(
                    buffers.halves[index],
                    0,
                    period * buffers.sample_type.bytes(),
                );
            }
        }
        if state.output_ready {
            // SAFETY: the driver is alive and running, it is the one calling us.
            unsafe { output_ready(self.driver.load(Ordering::Relaxed)) };
        }
        self.switch_sequence.fetch_add(1, Ordering::AcqRel);
    }
}

fn current<'a>() -> Option<&'a Shared> {
    let shared = CURRENT.load(Ordering::Acquire);
    // SAFETY: `CURRENT` is cleared after the driver has stopped and before the state is freed.
    (!shared.is_null()).then(|| unsafe { &*shared })
}

unsafe extern "system" fn buffer_switch(index: i32, _direct: AsioBool) {
    if let Some(shared) = current() {
        shared.switch(usize::from(index != 0), None);
    }
}

unsafe extern "system" fn buffer_switch_time_info(
    time: *mut AsioTime,
    index: i32,
    _direct: AsioBool,
) -> *mut AsioTime {
    if let Some(shared) = current() {
        // SAFETY: the driver passes a live structure, or null.
        let position = unsafe { time.as_ref() }.and_then(|time| {
            let flags = time.time_info.flags;
            let position = time.time_info.sample_position;
            (flags & TIME_INFO_SAMPLE_POSITION_VALID != 0).then(|| position.get())
        });
        shared.switch(usize::from(index != 0), position);
    }
    ptr::null_mut()
}

unsafe extern "system" fn sample_rate_did_change(rate: f64) {
    if let Some(shared) = current() {
        if rate.is_finite() && rate > 0.0 {
            shared.rate.store(rate.to_bits(), Ordering::Release);
            shared.rate_changed.store(true, Ordering::Release);
        }
    }
}

unsafe extern "system" fn asio_message(
    selector: i32,
    value: i32,
    _message: *mut c_void,
    _option: *mut f64,
) -> i32 {
    let shared = current();
    match selector {
        SELECTOR_SUPPORTED => i32::from(matches!(
            value,
            RESET_REQUEST
                | ENGINE_VERSION
                | RESYNC_REQUEST
                | LATENCIES_CHANGED
                | SUPPORTS_TIME_INFO
                | BUFFER_SIZE_CHANGE
                | OVERLOAD
        )),
        ENGINE_VERSION => 2,
        SUPPORTS_TIME_INFO => 1,
        RESET_REQUEST => {
            // Must not be acted on here: the control thread stops and rebuilds.
            if let Some(shared) = shared {
                shared.reset_requested.store(true, Ordering::Release);
            }
            1
        }
        BUFFER_SIZE_CHANGE => {
            // As a reset, at the size the driver names.
            if let Some(shared) = shared {
                shared
                    .period_wanted
                    .store(value.max(0) as u32, Ordering::Release);
                shared.reset_requested.store(true, Ordering::Release);
            }
            1
        }
        RESYNC_REQUEST | OVERLOAD => {
            if let Some(shared) = shared {
                shared.overloads.fetch_add(1, Ordering::AcqRel);
            }
            1
        }
        LATENCIES_CHANGED => {
            if let Some(shared) = shared {
                shared.latencies_changed.store(true, Ordering::Release);
            }
            1
        }
        _ => 0,
    }
}

/// What lives on the control thread.
struct Control {
    driver: Driver,
    shared: Arc<Shared>,
    options: SessionOptions,
    running: bool,
    prepared: bool,
    /// A buffer switch would not end: what it uses, the driver included, stays alive for good.
    stuck: bool,
    errors: Vec<(*const Slot, ErrorCallbackArc)>,
}

impl Drop for Control {
    fn drop(&mut self) {
        self.dispose();
    }
}

/// Calls an error callback. A panic in it stops here, on the control thread.
fn emit(callback: &ErrorCallbackArc, error: Error) {
    let _ = catch_unwind(AssertUnwindSafe(|| emit_error(callback, error)));
}

type Job = Box<dyn FnOnce(&mut Control) + Send>;

/// Reads what a driver offers. Common rates are probed with `canSampleRate`.
fn describe(driver: &Driver) -> Result<DriverInfo, Error> {
    let (inputs, outputs) = driver.channels()?;
    let sample_rates = crate::COMMON_SAMPLE_RATES
        .iter()
        .copied()
        .filter(|rate| driver.can_sample_rate(f64::from(*rate)))
        .collect();
    Ok(DriverInfo {
        inputs,
        outputs,
        sample_rate: driver.sample_rate(),
        buffer_sizes: driver.buffer_sizes()?,
        sample_rates,
    })
}

impl Control {
    /// Sets the rate and makes the buffers for every channel. Streams then use the first channels
    /// they asked for, so adding one never needs the driver's buffers made again.
    fn prepare(&mut self) -> Result<(), Error> {
        let driver = &self.driver;
        if let Some(rate) = self.options.sample_rate {
            let rate = f64::from(rate);
            if driver.sample_rate() != rate {
                if !driver.can_sample_rate(rate) {
                    return Err(Error::with_message(
                        ErrorKind::UnsupportedConfig,
                        format!("the ASIO driver cannot run at {rate} Hz"),
                    ));
                }
                driver.set_sample_rate(rate)?;
            }
        }
        let (inputs, outputs) = driver.channels()?;
        let sizes = driver.buffer_sizes()?;
        let period = sizes.choose(self.options.period_frames);

        let mut infos = Vec::with_capacity((inputs + outputs) as usize);
        let mut types = Vec::with_capacity((inputs + outputs) as usize);
        for (count, is_input) in [(inputs, true), (outputs, false)] {
            for channel in 0..count {
                let info = driver.channel_info(channel, is_input)?;
                let sample_type = SampleType::from_raw(info.sample_type).ok_or_else(|| {
                    Error::with_message(
                        ErrorKind::UnsupportedConfig,
                        format!(
                            "the ASIO driver uses sample type {} on channel {channel}",
                            info.sample_type
                        ),
                    )
                })?;
                types.push(sample_type);
                infos.push(BufferInfo {
                    is_input: i32::from(is_input),
                    channel: channel as i32,
                    buffers: [ptr::null_mut(); 2],
                });
            }
        }
        driver.create_buffers(&mut infos, period, &CALLBACKS)?;
        self.prepared = true;
        if infos.iter().any(|i| i.buffers.iter().any(|b| b.is_null())) {
            return Err(Error::with_message(
                ErrorKind::BackendError,
                "the ASIO driver made buffers with nothing in them",
            ));
        }

        let channel = |index: usize| ChannelBuffers {
            halves: [
                infos[index].buffers[0].cast(),
                infos[index].buffers[1].cast(),
            ],
            sample_type: types[index],
        };
        let layout = Layout {
            inputs: (0..inputs as usize).map(channel).collect(),
            outputs: (inputs as usize..infos.len()).map(channel).collect(),
        };
        // Silence in both halves, so the driver's first play-out is clean.
        for buffers in &layout.outputs {
            for half in buffers.halves {
                // SAFETY: the driver just made this half with room for `period` samples.
                unsafe {
                    ptr::write_bytes(half, 0, period as usize * buffers.sample_type.bytes());
                }
            }
        }
        // SAFETY: the driver is stopped, so no buffer switch reads the layout.
        unsafe { *self.shared.layout.get() = layout };

        let shared = &self.shared;
        let (input_latency, output_latency) = driver.latencies()?;
        shared.period.store(period, Ordering::Release);
        shared
            .rate
            .store(driver.sample_rate().to_bits(), Ordering::Release);
        shared.input_latency.store(input_latency, Ordering::Release);
        shared
            .output_latency
            .store(output_latency, Ordering::Release);
        shared
            .output_ready
            .store(driver.supports_output_ready(), Ordering::Release);
        shared.switches.store(0, Ordering::Release);
        for slot in [
            shared.input.load(Ordering::Acquire),
            shared.output.load(Ordering::Acquire),
        ] {
            // SAFETY: the driver is stopped, so nothing else touches a slot's scratch.
            if let Some(slot) = unsafe { slot.as_ref() } {
                // Zeroed as well: fewer channels now would leave old samples on the last ones.
                unsafe {
                    let scratch = &mut *slot.scratch.get();
                    scratch.clear();
                    scratch.resize(period as usize * slot.channels, 0.0);
                }
            }
        }
        Ok(())
    }

    fn start(&mut self) -> Result<(), Error> {
        if !self.running {
            self.driver.start()?;
            self.running = true;
        }
        Ok(())
    }

    fn stop(&mut self) {
        if self.running {
            let _ = self.driver.stop();
            self.running = false;
            if !self.shared.wait_for_switch_to_end() {
                self.stuck = true;
            }
        }
    }

    fn dispose(&mut self) {
        self.stop();
        if self.prepared && !self.stuck {
            let _ = self.driver.dispose_buffers();
            self.prepared = false;
            // SAFETY: stopped, so no buffer switch reads the layout, and its pointers are now dead.
            unsafe { *self.shared.layout.get() = Layout::default() };
        }
    }

    fn report(&self, kind: ErrorKind, message: String) {
        for (_, callback) in &self.errors {
            emit(callback, Error::with_message(kind, message.clone()));
        }
    }

    /// What the driver asked for, handled away from its callback.
    fn housekeeping(&mut self) {
        let shared = self.shared.clone();
        if shared.reset_requested.swap(false, Ordering::AcqRel) {
            let was_running = self.running;
            self.dispose();
            let wanted = shared.period_wanted.swap(0, Ordering::AcqRel);
            if wanted > 0 {
                self.options.period_frames = Some(wanted);
            }
            let result = self
                .prepare()
                .and_then(|()| if was_running { self.start() } else { Ok(()) });
            match result {
                Ok(()) => self.report(
                    ErrorKind::DeviceChanged,
                    format!(
                        "the ASIO driver asked for a reset; running again with a period of {} frames",
                        shared.period.load(Ordering::Acquire)
                    ),
                ),
                Err(error) => self.report(
                    ErrorKind::StreamInvalidated,
                    format!("the ASIO driver could not be reset: {error}"),
                ),
            }
        }
        if shared.latencies_changed.swap(false, Ordering::AcqRel)
            && let Ok((input, output)) = self.driver.latencies()
        {
            shared.input_latency.store(input, Ordering::Release);
            shared.output_latency.store(output, Ordering::Release);
        }
        if shared.rate_changed.swap(false, Ordering::AcqRel) {
            let rate = f64::from_bits(shared.rate.load(Ordering::Acquire));
            if self
                .options
                .sample_rate
                .is_some_and(|wanted| f64::from(wanted) != rate)
            {
                self.report(
                    ErrorKind::StreamInvalidated,
                    format!("the ASIO driver's sample rate changed to {rate} Hz"),
                );
            }
        }
        for (slot, callback) in &self.errors {
            // SAFETY: a slot is removed from this list before it is freed.
            let slot = unsafe { &**slot };
            if slot.failed.load(Ordering::Acquire)
                && !slot.failure_reported.swap(true, Ordering::AcqRel)
            {
                emit(
                    callback,
                    Error::with_message(ErrorKind::BackendError, "a stream callback panicked"),
                );
            }
        }
    }
}

/// Lets the window messages some drivers rely on through.
fn pump_messages() {
    let mut message = MSG::default();
    // SAFETY: the message is a live local, used only within this loop.
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// The running driver. Dropped with its last stream, which stops the driver, frees the buffers and
/// gives up the process's one place.
pub struct Session {
    shared: Arc<Shared>,
    jobs: Mutex<Option<mpsc::Sender<Job>>>,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
    control_thread: thread::ThreadId,
    options: SessionOptions,
}

impl Session {
    /// Claims the process's one place and starts `make`'s driver on a control thread: it calls
    /// `init`, reads the channels and makes the buffers, but does not start the driver.
    ///
    /// `make` runs on that thread, which then owns the driver. An error of kind `DeviceBusy` means
    /// another driver holds the place.
    pub fn open<F>(name: &str, options: SessionOptions, make: F) -> Result<Arc<Session>, Error>
    where
        F: FnOnce() -> Result<Driver, Error> + Send + 'static,
    {
        let mut active = settled_place()?;
        if let Some((held, _)) = active.as_ref() {
            return Err(Error::with_message(
                ErrorKind::DeviceBusy,
                format!("the ASIO driver {held} is running, and a process can run only one"),
            ));
        }
        let shared = Arc::new(Shared {
            layout: UnsafeCell::new(Layout::default()),
            period: AtomicU32::new(0),
            rate: AtomicU64::new(0),
            input_latency: AtomicU32::new(0),
            output_latency: AtomicU32::new(0),
            driver: AtomicPtr::new(ptr::null_mut()),
            output_ready: AtomicBool::new(false),
            input: AtomicPtr::new(ptr::null_mut()),
            output: AtomicPtr::new(ptr::null_mut()),
            switch_sequence: AtomicU64::new(0),
            reset_requested: AtomicBool::new(false),
            latencies_changed: AtomicBool::new(false),
            overloads: AtomicU32::new(0),
            rate_changed: AtomicBool::new(false),
            next_position: AtomicU64::new(0),
            switches: AtomicU64::new(0),
            period_wanted: AtomicU32::new(0),
            dither: UnsafeCell::new(0x2545_F491),
            origin: Instant::now(),
        });
        // Callbacks can come during `createBuffers`, so the state must be in place before it.
        CURRENT.store(Arc::as_ptr(&shared).cast_mut(), Ordering::Release);

        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), Error>>();
        let shared_thread = shared.clone();
        let thread = thread::Builder::new()
            .name("cpal_asio_control".to_owned())
            .spawn(move || {
                crate::host::com::com_initialized();
                let mut release = ReleasePlace {
                    shared: Arc::as_ptr(&shared_thread),
                    armed: false,
                };
                let prepared = make().and_then(|driver| {
                    // SAFETY: the desktop window is a valid window handle.
                    unsafe { driver.init(super::registry::system_handle()) }?;
                    shared_thread.driver.store(driver.raw(), Ordering::Release);
                    let mut control = Control {
                        driver,
                        shared: shared_thread,
                        options,
                        running: false,
                        prepared: false,
                        stuck: false,
                        errors: Vec::new(),
                    };
                    match control.prepare() {
                        Ok(()) => Ok(control),
                        Err(error) => {
                            control.dispose();
                            Err(error)
                        }
                    }
                });
                let mut control = match prepared {
                    Ok(control) => {
                        release.armed = true;
                        let _ = ready_tx.send(Ok(()));
                        control
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                loop {
                    match jobs_rx.recv_timeout(Duration::from_millis(10)) {
                        Ok(job) => job(&mut control),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    pump_messages();
                    control.housekeeping();
                }
                control.dispose();
                if control.stuck {
                    // A switch is still in the driver and in this state. It will all outlive this.
                    release.armed = false;
                    std::mem::forget(control);
                    std::mem::forget(release);
                } else {
                    drop(control);
                    // `release` runs last: the driver is gone by then.
                }
            })
            .map_err(|e| {
                Error::with_message(
                    ErrorKind::ResourceExhausted,
                    format!("the ASIO control thread could not start: {e}"),
                )
            });
        let failed = |error: Error| {
            CURRENT.store(ptr::null_mut(), Ordering::Release);
            error
        };
        let thread = thread.map_err(failed)?;
        let opened = ready_rx.recv().unwrap_or_else(|_| {
            Err(Error::with_message(
                ErrorKind::BackendError,
                "the ASIO driver panicked while starting",
            ))
        });
        if let Err(error) = opened {
            let _ = thread.join();
            return Err(failed(error));
        }
        let session = Arc::new(Session {
            shared,
            jobs: Mutex::new(Some(jobs_tx)),
            control_thread: thread.thread().id(),
            thread: Mutex::new(Some(thread)),
            options,
        });
        *active = Some((name.to_owned(), Arc::downgrade(&session)));
        Ok(session)
    }

    /// The running session of the named driver, if it is that one.
    pub(crate) fn running(name: &str) -> Option<Arc<Session>> {
        let active = settled_place().ok()?;
        active
            .as_ref()
            .filter(|(held, _)| held == name)
            .and_then(|(_, session)| session.upgrade())
    }

    /// Whether any session runs right now.
    pub(crate) fn any_running() -> bool {
        ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// Loads a driver for a moment to read what it offers. Fails with `DeviceBusy` while a session
    /// runs, since a process can hold only one driver.
    pub(crate) fn probe(name: &str) -> Result<DriverInfo, Error> {
        let active = settled_place()?;
        if active.is_some() {
            return Err(Error::with_message(
                ErrorKind::DeviceBusy,
                "another ASIO driver is running",
            ));
        }
        let name = name.to_owned();
        let probe = thread::Builder::new()
            .name("cpal_asio_probe".to_owned())
            .spawn(move || {
                crate::host::com::com_initialized();
                let driver = super::registry::create_driver(&name)?;
                // SAFETY: the desktop window is a valid window handle.
                unsafe { driver.init(super::registry::system_handle()) }?;
                describe(&driver)
            })
            .map_err(|e| {
                Error::with_message(
                    ErrorKind::ResourceExhausted,
                    format!("the ASIO probe thread could not start: {e}"),
                )
            })?;
        probe.join().unwrap_or_else(|_| {
            Err(Error::with_message(
                ErrorKind::BackendError,
                "an ASIO driver panicked while it was being read",
            ))
        })
    }

    /// What the session runs at right now.
    pub fn state(&self) -> SessionState {
        self.shared.state()
    }

    /// What it was asked for.
    pub(crate) fn options(&self) -> SessionOptions {
        self.options
    }

    /// Buffer switches so far.
    pub fn switches(&self) -> u64 {
        self.shared.switches.load(Ordering::Acquire)
    }

    /// The time base of the callbacks' timestamps.
    pub(crate) fn now(&self) -> StreamInstant {
        self.shared.now()
    }

    fn run<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Control) -> R + Send + 'static,
    ) -> Result<R, Error> {
        let gone = || {
            Error::with_message(
                ErrorKind::StreamInvalidated,
                "the ASIO control thread has ended",
            )
        };
        // An error callback runs on the control thread, which cannot also wait for itself.
        if thread::current().id() == self.control_thread {
            return Err(Error::with_message(
                ErrorKind::DeviceBusy,
                "a stream cannot be changed from its own error callback",
            ));
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        let boxed: Job = Box::new(move |control: &mut Control| {
            let _ = reply_tx.send(job(control));
        });
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .ok_or_else(gone)?
            .send(boxed)
            .map_err(|_| gone())?;
        reply_rx.recv().map_err(|_| gone())
    }

    fn add(
        self: &Arc<Self>,
        channels: usize,
        callback: StreamCallback,
        error: ErrorCallbackArc,
    ) -> Result<SessionStream, Error> {
        let is_output = matches!(callback, StreamCallback::Output(_));
        let slot = Box::into_raw(Box::new(Slot {
            channels,
            callback: UnsafeCell::new(callback),
            scratch: UnsafeCell::new(Vec::new()),
            enabled: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            failure_reported: AtomicBool::new(false),
        }));
        let address = slot as usize;
        let installed = self.run(move |control| {
            let shared = control.shared.clone();
            let place = if is_output {
                &shared.output
            } else {
                &shared.input
            };
            let held = if is_output {
                // SAFETY: the layout changes only on this thread.
                unsafe { (*shared.layout.get()).outputs.len() }
            } else {
                // SAFETY: as above.
                unsafe { (*shared.layout.get()).inputs.len() }
            };
            if channels > held {
                return Err(Error::with_message(
                    ErrorKind::UnsupportedConfig,
                    format!("the ASIO driver has {held} channels, {channels} were asked for"),
                ));
            }
            // Sized here: only this thread rebuilds, so the period cannot change until this returns.
            let period = shared.period.load(Ordering::Acquire) as usize;
            // SAFETY: the slot is not in place yet, so this is the only use of its cell.
            unsafe { *(*(address as *const Slot)).scratch.get() = vec![0.0; period * channels] };
            if place
                .compare_exchange(
                    ptr::null_mut(),
                    address as *mut Slot,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_err()
            {
                return Err(Error::with_message(
                    ErrorKind::DeviceBusy,
                    "this ASIO driver already has a stream in that direction",
                ));
            }
            control.errors.push((address as *const Slot, error));
            Ok(())
        });
        match installed.and_then(|result| result) {
            Ok(()) => Ok(SessionStream {
                session: self.clone(),
                slot: address,
                is_output,
            }),
            Err(error) => {
                // SAFETY: the slot was never put in place, so this is the only pointer to it.
                drop(unsafe { Box::from_raw(slot) });
                Err(error)
            }
        }
    }

    /// Adds the output stream, which gets the first `channels` output channels as interleaved
    /// `f32`. A driver takes one stream per direction.
    pub fn add_output(
        self: &Arc<Self>,
        channels: usize,
        render: impl FnMut(&mut Data, &CallbackInfo) + Send + 'static,
        error: ErrorCallbackArc,
    ) -> Result<SessionStream, Error> {
        self.add(channels, StreamCallback::Output(Box::new(render)), error)
    }

    /// Adds the input stream, which gets the first `channels` input channels as interleaved `f32`.
    /// A driver takes one stream per direction.
    pub fn add_input(
        self: &Arc<Self>,
        channels: usize,
        deliver: impl FnMut(&Data, &CallbackInfo) + Send + 'static,
        error: ErrorCallbackArc,
    ) -> Result<SessionStream, Error> {
        self.add(channels, StreamCallback::Input(Box::new(deliver)), error)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Closing the channel ends the control thread's loop, which stops the driver, and at its end
        // gives up the place. From that thread itself (an error callback that dropped the last
        // stream) there is nothing to wait for.
        self.jobs.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(thread) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take()
            && thread.thread().id() != thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

/// A stream on a session. Dropping the last one lets the driver go.
pub struct SessionStream {
    session: Arc<Session>,
    slot: usize,
    is_output: bool,
}

// SAFETY: `slot` is a Box's address owned by this value, and all shared use is through atomics.
unsafe impl Send for SessionStream {}
// SAFETY: as above.
unsafe impl Sync for SessionStream {}

impl SessionStream {
    fn slot(&self) -> &Slot {
        // SAFETY: the slot lives until this value is dropped.
        unsafe { &*(self.slot as *const Slot) }
    }

    /// Starts the driver if it is not running, and this stream's callbacks.
    pub fn start(&self) -> Result<(), Error> {
        self.session.run(Control::start)??;
        self.slot().enabled.store(true, Ordering::Release);
        Ok(())
    }

    /// Stops this stream's callbacks. Its channels go silent; the driver keeps running.
    pub fn pause(&self) {
        self.slot().enabled.store(false, Ordering::Release);
    }

    /// The session under this stream.
    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }
}

impl Drop for SessionStream {
    fn drop(&mut self) {
        let slot = self.slot;
        let is_output = self.is_output;
        self.slot().enabled.store(false, Ordering::Release);
        let done = self.session.run(move |control| {
            let shared = control.shared.clone();
            let place = if is_output {
                &shared.output
            } else {
                &shared.input
            };
            place.store(ptr::null_mut(), Ordering::SeqCst);
            control
                .errors
                .retain(|(held, _)| *held != slot as *const Slot);
            shared.wait_for_switch_to_end()
        });
        // Anything else: a switch may still be using it, or it is still listed. A small leak is the
        // price of never running freed code.
        if done.is_ok_and(|ended| ended) {
            // SAFETY: the slot left its place and no buffer switch that saw it is still running.
            drop(unsafe { Box::from_raw(slot as *mut Slot) });
        }
    }
}
