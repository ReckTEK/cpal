//! Device hot-plug notifications for WASAPI, through `IMMNotificationClient`.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Mutex,
};

use windows::Win32::{Foundation::PROPERTYKEY, Media::Audio};

use super::device::get_enumerator;
use crate::{
    DeviceChange, DeviceChangeCallback, DeviceId, DeviceWatcher, Error, HostId, host::com,
};

/// Delivers endpoint notifications to the caller's callback.
///
/// Windows calls these methods on threads of its own, so the callback sits behind a mutex. A
/// panic in the callback is caught: letting it unwind into COM would be undefined behaviour.
#[windows::core::implement(Audio::IMMNotificationClient)]
struct DeviceChangeNotifier {
    callback: Mutex<DeviceChangeCallback>,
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
            // cannot be opened, which is a removal to the caller.
            Some(id) => DeviceChange::Removed(id),
            None => DeviceChange::Unknown,
        };
        emit(&self.callback, change);
        Ok(())
    }

    fn OnDeviceAdded(&self, pwstrdeviceid: &windows::core::PCWSTR) -> windows::core::Result<()> {
        let change = device_id(pwstrdeviceid).map_or(DeviceChange::Unknown, DeviceChange::Added);
        emit(&self.callback, change);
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

/// Keeps the notification client registered; dropping it unregisters.
struct Registration {
    enumerator: Audio::IMMDeviceEnumerator,
    client: Audio::IMMNotificationClient,
}

// SAFETY: the enumerator and the client are free-threaded COM objects, and the registration is
// only used to unregister, which Windows allows from any thread.
unsafe impl Send for Registration {}

impl Drop for Registration {
    fn drop(&mut self) {
        // Drop can run on any thread, and unregistering is a COM call.
        com::com_initialized();
        // SAFETY: the client was registered by `watch_devices`. This waits for a notification
        // that is already running, so the watcher must not be dropped from its own callback.
        let _ = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.client)
        };
    }
}

/// Registers `callback` for endpoint notifications.
pub(super) fn watch_devices(callback: DeviceChangeCallback) -> Result<DeviceWatcher, Error> {
    com::com_initialized();
    let enumerator = get_enumerator().map_err(Error::from)?.0.clone();
    let client: Audio::IMMNotificationClient = DeviceChangeNotifier {
        callback: Mutex::new(callback),
    }
    .into();
    // SAFETY: `client` is a live COM object that outlives the registration (the guard owns it).
    unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }.map_err(Error::from)?;
    Ok(DeviceWatcher::new(Box::new(Registration {
        enumerator,
        client,
    })))
}
