//! Device hot-plug notifications for WASAPI, through `IMMNotificationClient`.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Mutex, mpsc},
    thread,
};

use windows::Win32::{Foundation::PROPERTYKEY, Media::Audio, System::Com};

use crate::{
    DeviceChange, DeviceChangeCallback, DeviceId, DeviceWatcher, Error, ErrorKind, HostId,
};

/// Delivers endpoint notifications to the caller's callback.
///
/// Windows calls these methods on threads of its own, so the callback sits behind a mutex. A
/// panic in the callback is caught: letting it unwind into COM would be undefined behaviour.
#[windows::core::implement(Audio::IMMNotificationClient)]
struct DeviceChangeNotifier {
    callback: Mutex<DeviceChangeCallback>,
    enumerator: Audio::IMMDeviceEnumerator,
}

fn emit(callback: &Mutex<DeviceChangeCallback>, change: DeviceChange) {
    let mut callback = callback.lock().unwrap_or_else(|e| e.into_inner());
    let _ = catch_unwind(AssertUnwindSafe(|| (*callback)(change)));
}

/// The id string Windows passes to a notification, as cpal's `DeviceId`.
fn device_id(id: &windows::core::PCWSTR) -> Option<DeviceId> {
    if id.is_null() {
        return None;
    }
    // SAFETY: Windows passes a NUL-terminated endpoint id that stays valid for the call.
    let id = unsafe { id.to_string() }.ok()?;
    Some(DeviceId::new(HostId::Wasapi, id))
}

impl Audio::IMMNotificationClient_Impl for DeviceChangeNotifier_Impl {
    fn OnDeviceStateChanged(
        &self,
        pwstrdeviceid: &windows::core::PCWSTR,
        dwnewstate: Audio::DEVICE_STATE,
    ) -> windows::core::Result<()> {
        let change = match device_id(pwstrdeviceid) {
            Some(id) if dwnewstate == Audio::DEVICE_STATE_ACTIVE => DeviceChange::Added(id),
            // Disabled, unplugged and not-present endpoints still exist in Windows' records but
            // cannot be opened, which is a removal to the caller. This can name an endpoint that
            // was never active: these are hints, and the caller keeps its own list.
            Some(id) => DeviceChange::Removed(id),
            None => DeviceChange::Unknown,
        };
        emit(&self.callback, change);
        Ok(())
    }

    fn OnDeviceAdded(&self, pwstrdeviceid: &windows::core::PCWSTR) -> windows::core::Result<()> {
        // A new endpoint is often not usable yet. Its state change reports it when it is.
        // SAFETY: Windows passes a valid id for the call, and the enumerator lives as long as this
        // object.
        let active = unsafe { self.enumerator.GetDevice(*pwstrdeviceid) }
            .and_then(|device| unsafe { device.GetState() })
            .is_ok_and(|state| state == Audio::DEVICE_STATE_ACTIVE);
        if active && let Some(id) = device_id(pwstrdeviceid) {
            emit(&self.callback, DeviceChange::Added(id));
        }
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &windows::core::PCWSTR) -> windows::core::Result<()> {
        let change = device_id(pwstrdeviceid).map_or(DeviceChange::Unknown, DeviceChange::Removed);
        emit(&self.callback, change);
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: Audio::EDataFlow,
        role: Audio::ERole,
        _pwstrdefaultdeviceid: &windows::core::PCWSTR,
    ) -> windows::core::Result<()> {
        // Windows reports one change per role; the console role is the one streams follow.
        if role == Audio::eConsole {
            if flow == Audio::eRender {
                emit(&self.callback, DeviceChange::DefaultOutputChanged);
            } else if flow == Audio::eCapture {
                emit(&self.callback, DeviceChange::DefaultInputChanged);
            }
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &windows::core::PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

/// Stops the watcher's thread, which unregisters. Must not be dropped from its own callback.
struct WatcherThread {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for WatcherThread {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Registers `callback` for endpoint notifications, on a thread that owns its own multithreaded
/// apartment for as long as the watcher lives. Nothing here depends on whichever thread called
/// first staying alive: a host's pool thread can end without taking the registration's objects
/// with it.
pub(super) fn watch_devices(callback: DeviceChangeCallback) -> Result<DeviceWatcher, Error> {
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), Error>>();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let thread = thread::Builder::new()
        .name("cpal_wasapi_watch".to_owned())
        .spawn(move || {
            // SAFETY: paired with `CoUninitialize` below, on this thread.
            let init = unsafe { Com::CoInitializeEx(None, Com::COINIT_MULTITHREADED) };
            let registered = (|| -> Result<_, Error> {
                init.ok().map_err(Error::from)?;
                // SAFETY: a well-known in-process class.
                let enumerator: Audio::IMMDeviceEnumerator = unsafe {
                    Com::CoCreateInstance(&Audio::MMDeviceEnumerator, None, Com::CLSCTX_ALL)
                }
                .map_err(Error::from)?;
                let client: Audio::IMMNotificationClient = DeviceChangeNotifier {
                    callback: Mutex::new(callback),
                    enumerator: enumerator.clone(),
                }
                .into();
                // SAFETY: `client` is a live COM object, kept until it is unregistered below.
                unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }
                    .map_err(Error::from)?;
                Ok((enumerator, client))
            })();
            match registered {
                Ok((enumerator, client)) => {
                    let _ = ready_tx.send(Ok(()));
                    // Ends when the guard drops its sender.
                    let _ = stop_rx.recv();
                    // SAFETY: registered above; this waits for a notification already running.
                    let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&client) };
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                }
            }
            if init.is_ok() {
                // SAFETY: pairs with the successful `CoInitializeEx` above; the COM objects were
                // dropped at the end of the match.
                unsafe { Com::CoUninitialize() };
            }
        })
        .map_err(|e| {
            Error::with_message(
                ErrorKind::ResourceExhausted,
                format!("Failed to create the WASAPI device watcher thread: {e}"),
            )
        })?;
    let guard = WatcherThread {
        stop: Some(stop_tx),
        thread: Some(thread),
    };
    ready_rx.recv().map_err(|_| {
        Error::with_message(ErrorKind::BackendError, "The device watcher thread ended")
    })??;
    Ok(DeviceWatcher::new(Box::new(guard)))
}
