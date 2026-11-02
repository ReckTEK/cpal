//! Device notifications for PipeWire: one connection, with listeners on the registry for nodes
//! coming and going and on the `default` metadata for the default sink and source.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use pipewire::{
    self as pw,
    context::ContextRc,
    core::PW_ID_CORE,
    main_loop::MainLoopRc,
    metadata::{Metadata, MetadataListener},
    types::ObjectType,
};

use super::{
    stream::PwInitGuard,
    utils::{METADATA_NAME, audio, default},
};
use crate::{
    DeviceChange, DeviceChangeCallback, DeviceId, DeviceWatcher, Error, ErrorKind, HostId,
};

/// How long to wait before trying a server that is not there.
const RETRY: Duration = Duration::from_secs(1);
/// How often the default devices are read afresh.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

/// The default devices as last told. The first value of each is what was already there.
#[derive(Default)]
struct DefaultValues {
    sink: RefCell<Option<String>>,
    source: RefCell<Option<String>>,
}

/// Binds the default metadata, in place of any binding before, and reports what differs from what is known.
fn bind_default(
    registry: &pw::registry::RegistryRc,
    global: &pw::registry::GlobalObject<pw::properties::PropertiesBox>,
    values: &Rc<DefaultValues>,
    callback: &Rc<RefCell<DeviceChangeCallback>>,
    slot: &Rc<RefCell<Option<(Metadata, MetadataListener)>>>,
) {
    let Ok(metadata) = registry.bind::<Metadata, _>(global) else {
        return;
    };
    let values = values.clone();
    let callback = callback.clone();
    let listener = metadata
        .add_listener_local()
        .property(move |_subject, key, _kind, value| {
            let (last, change) = match key {
                Some(default::SINK) => (&values.sink, DeviceChange::DefaultOutputChanged),
                Some(default::SOURCE) => (&values.source, DeviceChange::DefaultInputChanged),
                _ => return 0,
            };
            // A value that goes away is a binding's first word on nothing, not a change of device.
            let Some(value) = value else {
                return 0;
            };
            let mut last = last.borrow_mut();
            let changed = last.as_deref().is_some_and(|old| old != value);
            *last = Some(value.to_owned());
            drop(last);
            if changed {
                (*callback.borrow_mut())(change);
            }
            0
        })
        .register();
    *slot.borrow_mut() = Some((metadata, listener));
}

/// Ends the watcher's thread.
struct WatcherThread {
    stop_flag: Arc<AtomicBool>,
    stop: pw::channel::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for WatcherThread {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

fn is_device_class(class: &str) -> bool {
    matches!(
        class,
        audio::SINK
            | audio::SOURCE
            | audio::DUPLEX
            | audio::SINK_INTERNAL
            | audio::SOURCE_INTERNAL
            | audio::SOURCE_VIRTUAL
            | audio::DUPLEX_INTERNAL
    )
}

/// How one connection ended.
enum Ended {
    /// The watcher was dropped.
    Stopped,
    /// The connection failed or could not be made.
    Lost,
}

/// Runs one connection until it ends.
fn run_connection(
    callback: &Rc<RefCell<DeviceChangeCallback>>,
    known: &Rc<RefCell<HashMap<u32, DeviceId>>>,
    stop_receiver: &mut Option<pw::channel::Receiver<()>>,
    stop_flag: &Arc<AtomicBool>,
    reconnected: bool,
) -> Ended {
    let Ok(mainloop) = MainLoopRc::new(None) else {
        return Ended::Lost;
    };
    let Ok(context) = ContextRc::new(&mainloop, None) else {
        return Ended::Lost;
    };
    let Ok(core) = context.connect_rc(None) else {
        return Ended::Lost;
    };
    let Ok(registry) = core.get_registry_rc() else {
        return Ended::Lost;
    };

    let stopped = Rc::new(Cell::new(false));
    let settled = Rc::new(Cell::new(false));

    let receiver = stop_receiver.take();
    let (stop_attached, keeper) = match receiver {
        Some(receiver) => {
            let quit = mainloop.clone();
            let stopped = stopped.clone();
            let attached = receiver.attach(mainloop.loop_(), move |()| {
                stopped.set(true);
                quit.quit();
            });
            (true, Some(attached))
        }
        None => (false, None),
    };
    if !stop_attached {
        return Ended::Stopped;
    }

    let Ok(first_sync) = core.sync(0) else {
        *stop_receiver = keeper.map(|k| k.deattach());
        return Ended::Lost;
    };

    // What the graph held when this connection began, to compare with what the last one knew.
    let seen_at_start: Rc<RefCell<HashMap<u32, DeviceId>>> = Rc::new(RefCell::new(HashMap::new()));

    let _core_listener = core
        .add_listener_local()
        .done({
            let settled = settled.clone();
            let known = known.clone();
            let seen = seen_at_start.clone();
            let callback = callback.clone();
            move |id, seq| {
                if id != PW_ID_CORE || seq != first_sync || settled.get() {
                    return;
                }
                settled.set(true);
                // Set the list right. A server that came back gets `Unknown` as well, from the
                // caller of this function, so nothing is missed even if the two lists match.
                let mut known = known.borrow_mut();
                let mut callback = callback.borrow_mut();
                let seen = seen.borrow();
                if reconnected {
                    for device in known.values() {
                        if !seen.values().any(|d| d == device) {
                            (*callback)(DeviceChange::Removed(device.clone()));
                        }
                    }
                    for device in seen.values() {
                        if !known.values().any(|d| d == device) {
                            (*callback)(DeviceChange::Added(device.clone()));
                        }
                    }
                    (*callback)(DeviceChange::Unknown);
                }
                known.clone_from(&seen);
            }
        })
        .error({
            let quit = mainloop.clone();
            move |id, _seq, _result, _message| {
                // Errors on the core itself mean the connection is finished.
                if id == PW_ID_CORE {
                    quit.quit();
                }
            }
        })
        .register();

    // The bound metadata and its listener have to outlive the callback that made them.
    let default_metadata = Rc::new(RefCell::new(None));
    let default_global = Rc::new(RefCell::new(None));
    let default_values = Rc::new(DefaultValues::default());
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let settled = settled.clone();
            let known = known.clone();
            let seen = seen_at_start.clone();
            let callback = callback.clone();
            let registry = registry.clone();
            let default_metadata = default_metadata.clone();
            let default_global = default_global.clone();
            let values = default_values.clone();
            move |global| match global.type_ {
                ObjectType::Node => {
                    let Some(props) = global.props else {
                        return;
                    };
                    let is_device = props
                        .get(*pw::keys::MEDIA_CLASS)
                        .is_some_and(is_device_class);
                    if !is_device {
                        return;
                    }
                    let Some(name) = props.get(*pw::keys::NODE_NAME) else {
                        return;
                    };
                    let device = DeviceId::new(HostId::PipeWire, name);
                    if settled.get() {
                        known.borrow_mut().insert(global.id, device.clone());
                        (*callback.borrow_mut())(DeviceChange::Added(device));
                    } else {
                        seen.borrow_mut().insert(global.id, device);
                    }
                }
                ObjectType::Metadata => {
                    let is_default = global
                        .props
                        .is_some_and(|props| props.get(METADATA_NAME) == Some(default::NAME));
                    if !is_default {
                        return;
                    }
                    let owned = global.to_owned();
                    bind_default(&registry, &owned, &values, &callback, &default_metadata);
                    *default_global.borrow_mut() = Some(owned);
                }
                _ => {}
            }
        })
        .global_remove({
            let known = known.clone();
            let callback = callback.clone();
            move |id| {
                if let Some(device) = known.borrow_mut().remove(&id) {
                    (*callback.borrow_mut())(DeviceChange::Removed(device));
                }
            }
        })
        .register();

    // A listener can stop hearing changes to the metadata while the server is very busy (seen on PipeWire 1.0: its updates never come, for good), while a new binding is always
    // told what is there. So the binding is made again now and then, and only a value that differs counts as a change.
    let _look_again = {
        let registry = registry.clone();
        let callback = callback.clone();
        let values = default_values.clone();
        let default_metadata = default_metadata.clone();
        let default_global = default_global.clone();
        let timer = mainloop.loop_().add_timer(move |_| {
            if let Some(global) = default_global.borrow().as_ref() {
                bind_default(&registry, global, &values, &callback, &default_metadata);
            }
        });
        let _ = timer
            .update_timer(Some(LOOK_AGAIN), Some(LOOK_AGAIN))
            .into_result();
        timer
    };

    if !stop_flag.load(Ordering::Acquire) {
        mainloop.run();
    }

    *stop_receiver = keeper.map(|k| k.deattach());
    if stopped.get() || stop_flag.load(Ordering::Acquire) {
        Ended::Stopped
    } else {
        Ended::Lost
    }
}

/// Starts the listeners on a thread of their own.
pub(super) fn watch_devices(callback: DeviceChangeCallback) -> Result<DeviceWatcher, Error> {
    let (stop_tx, stop_rx) = pw::channel::channel::<()>();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let flag = stop_flag.clone();
    let thread = thread::Builder::new()
        .name("cpal_pipewire_watch".to_owned())
        .spawn(move || {
            let _pw = PwInitGuard::new();
            let callback = Rc::new(RefCell::new(callback));
            let known = Rc::new(RefCell::new(HashMap::new()));
            let mut receiver = Some(stop_rx);
            let mut reconnected = false;
            while !flag.load(Ordering::Acquire) {
                match run_connection(&callback, &known, &mut receiver, &flag, reconnected) {
                    Ended::Stopped => break,
                    Ended::Lost => {
                        // True even when the first connection never came up: a server that
                        // arrives later is news.
                        reconnected = true;
                        thread::park_timeout(RETRY);
                    }
                }
            }
        })
        .map_err(|e| {
            Error::with_message(
                ErrorKind::ResourceExhausted,
                format!("Failed to create the PipeWire device watcher thread: {e}"),
            )
        })?;
    Ok(DeviceWatcher::new(Box::new(WatcherThread {
        stop_flag,
        stop: stop_tx,
        thread: Some(thread),
    })))
}
