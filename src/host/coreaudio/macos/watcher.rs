//! Device hot-plug notifications for CoreAudio, through property listeners on the system object.

use std::{
    sync::mpsc,
    thread::{self, JoinHandle},
};

use objc2_core_audio::{
    AudioObjectID, kAudioHardwarePropertyDefaultInputDevice,
    kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyDevices,
    kAudioObjectSystemObject,
};

use super::{Devices, device_address, spawn_property_listener_thread};
use crate::{
    DeviceChange, DeviceChangeCallback, DeviceId, DeviceWatcher, Error, ErrorKind,
    traits::DeviceTrait,
};

/// What a property listener tells the delivery thread. Listeners must not call back into
/// CoreAudio, so they only post one of these and the delivery thread does the work.
enum Trigger {
    DeviceList,
    DefaultOutput,
    DefaultInput,
    Stop,
}

/// The ids of every device CoreAudio lists right now.
fn device_ids() -> Vec<DeviceId> {
    Devices::new()
        .map(|devices| {
            devices
                .filter_map(|device| DeviceTrait::id(&device).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Owns the listeners and the delivery thread; dropping it stops both.
struct Watching {
    events: mpsc::Sender<Trigger>,
    /// Dropping a sender here removes its property listener.
    listeners: Vec<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Watching {
    fn drop(&mut self) {
        let _ = self.events.send(Trigger::Stop);
        self.listeners.clear();
        if let Some(thread) = self.thread.take() {
            if thread.thread().id() != thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

/// Listens for changes to the device list and the default devices and reports them to `callback`.
pub(super) fn watch_devices(mut callback: DeviceChangeCallback) -> Result<DeviceWatcher, Error> {
    let (events, triggers) = mpsc::channel::<Trigger>();
    let system_object = kAudioObjectSystemObject as AudioObjectID;

    let mut listeners = Vec::with_capacity(3);
    for (selector, make_trigger) in [
        (
            kAudioHardwarePropertyDevices,
            (|| Trigger::DeviceList) as fn() -> Trigger,
        ),
        (
            kAudioHardwarePropertyDefaultOutputDevice,
            (|| Trigger::DefaultOutput) as fn() -> Trigger,
        ),
        (
            kAudioHardwarePropertyDefaultInputDevice,
            (|| Trigger::DefaultInput) as fn() -> Trigger,
        ),
    ] {
        let sender = events.clone();
        listeners.push(spawn_property_listener_thread(
            system_object,
            device_address(selector),
            move || {
                let _ = sender.send(make_trigger());
            },
        )?);
    }

    let thread = thread::Builder::new()
        .name("cpal_coreaudio_watch".to_owned())
        .spawn(move || {
            let mut known = device_ids();
            while let Ok(trigger) = triggers.recv() {
                match trigger {
                    Trigger::Stop => break,
                    Trigger::DefaultOutput => callback(DeviceChange::DefaultOutputChanged),
                    Trigger::DefaultInput => callback(DeviceChange::DefaultInputChanged),
                    Trigger::DeviceList => {
                        let now = device_ids();
                        for id in now.iter().filter(|id| !known.contains(id)) {
                            callback(DeviceChange::Added(id.clone()));
                        }
                        for id in known.iter().filter(|id| !now.contains(id)) {
                            callback(DeviceChange::Removed(id.clone()));
                        }
                        known = now;
                    }
                }
            }
        })
        .map_err(|e| {
            Error::with_message(
                ErrorKind::ResourceExhausted,
                format!("Failed to create the CoreAudio device watcher thread: {e}"),
            )
        })?;

    Ok(DeviceWatcher::new(Box::new(Watching {
        events,
        listeners,
        thread: Some(thread),
    })))
}
