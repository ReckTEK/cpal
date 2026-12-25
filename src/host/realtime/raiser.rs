//! Sees to the priority of one sound thread.

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use super::{current_thread, is_real_time, raise};
use crate::{
    Error, ErrorKind,
    host::{ErrorCallbackArc, emit_error},
};

/// How long the library of a sound server that raises its own threads may still be at work on it.
#[cfg(any(feature = "jack", feature = "pipewire"))]
pub(crate) const LIBRARY_RAISES: Duration = Duration::from_millis(250);

/// What the sound thread and the thread that speaks for it share.
#[derive(Default)]
struct Asked {
    /// The sound thread's number; 0 until it has called.
    thread: AtomicI32,
    /// Set once, by whichever comes first: the stream's end, or the news that the request failed.
    over: AtomicBool,
}

/// Raises one sound thread from a thread of its own, since a sound thread may not wait for an answer. A refusal goes to the
/// error callback as [`ErrorKind::RealtimeDenied`], with the reasons.
pub(crate) struct Raiser {
    asked: Arc<Asked>,
    worker: Option<JoinHandle<()>>,
}

impl Raiser {
    /// Started with the stream. It sleeps until the sound thread names itself, and gives a library that raises the thread
    /// itself `patience` to do so.
    pub(crate) fn new(error_callback: ErrorCallbackArc, patience: Duration) -> Self {
        let asked = Arc::new(Asked::default());
        let seen = asked.clone();
        let tell = error_callback.clone();
        let worker = thread::Builder::new()
            .name("cpal_rt_request".to_owned())
            .spawn(move || work(&seen, patience, &tell))
            .map_err(|e| emit_error(&error_callback, no_worker(&e)))
            .ok();
        Self { asked, worker }
    }

    /// Called on the sound thread, in every callback; the first call names it. Never waits.
    pub(crate) fn request(&self) {
        if self.asked.thread.load(Ordering::Relaxed) != 0 {
            return;
        }
        self.asked.thread.store(current_thread(), Ordering::Release);
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }
}

impl Drop for Raiser {
    fn drop(&mut self) {
        // The worker is telling, or has told: an error callback may be dropping this very stream, so nobody waits for it.
        if self.asked.over.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

fn no_worker(why: &io::Error) -> Error {
    Error::with_message(
        ErrorKind::RealtimeDenied,
        format!("a sound thread has no real-time priority (no thread to ask for it: {why})"),
    )
}

fn work(asked: &Asked, patience: Duration, error_callback: &ErrorCallbackArc) {
    let sound_thread = loop {
        if asked.over.load(Ordering::Acquire) {
            return;
        }
        match asked.thread.load(Ordering::Acquire) {
            0 => thread::park(),
            number => break number,
        }
    };
    let until = Instant::now() + patience;
    while is_real_time(sound_thread) == Some(false) {
        if asked.over.load(Ordering::Acquire) {
            return;
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            if let Err(refusal) = raise(sound_thread)
                && !asked.over.swap(true, Ordering::AcqRel)
            {
                emit_error(error_callback, refusal);
            }
            return;
        }
        thread::park_timeout(left.min(Duration::from_millis(20)));
    }
}
