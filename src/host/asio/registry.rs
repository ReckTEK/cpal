//! Finding ASIO drivers in the registry at run time, and making their objects.

use std::ffi::c_void;

use windows::{
    Win32::{
        Foundation::{ERROR_SUCCESS, HWND},
        System::{
            Com::CLSIDFromString,
            Registry::{
                HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, REG_VALUE_TYPE, RRF_RT_REG_SZ,
                RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
            },
        },
        UI::WindowsAndMessaging::GetDesktopWindow,
    },
    core::{GUID, HSTRING, PCWSTR, PWSTR, w},
};

use super::driver::{Driver, IAsio};
use crate::{Error, ErrorKind};

windows_link::link!("ole32.dll" "system" fn CoCreateInstance(class: *const GUID, outer: *mut c_void, context: u32, interface: *const GUID, object: *mut *mut c_void) -> i32);

const CLSCTX_INPROC_SERVER: u32 = 1;

/// Closes a registry key at the end of a scope.
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key was opened by `RegOpenKeyExW` and is closed once.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn open_asio_key() -> Option<Key> {
    let mut key = HKEY::default();
    // SAFETY: the path is a static wide string and the output is a live local.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\ASIO"),
            None,
            KEY_READ | KEY_WOW64_64KEY,
            &mut key,
        )
    };
    (status == ERROR_SUCCESS).then_some(Key(key))
}

/// The names of the drivers the registry lists, sorted.
pub(crate) fn driver_names() -> Vec<String> {
    let Some(key) = open_asio_key() else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for index in 0.. {
        let mut buffer = [0u16; 256];
        let mut length = buffer.len() as u32;
        // SAFETY: the name buffer and its length are live locals; nothing else is asked for.
        let status = unsafe {
            RegEnumKeyExW(
                key.0,
                index,
                Some(PWSTR(buffer.as_mut_ptr())),
                &mut length,
                None,
                None,
                None,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            break;
        }
        names.push(String::from_utf16_lossy(&buffer[..length as usize]));
    }
    names.sort();
    names
}

/// The class id a driver is registered under.
fn class_of(name: &str) -> Result<GUID, Error> {
    let not_found = || {
        Error::with_message(
            ErrorKind::DeviceNotAvailable,
            format!("no ASIO driver called {name} is registered"),
        )
    };
    let key = open_asio_key().ok_or_else(not_found)?;
    let sub = HSTRING::from(name);
    let mut buffer = [0u16; 64];
    let mut bytes = (buffer.len() * 2) as u32;
    let mut kind = REG_VALUE_TYPE::default();
    // SAFETY: the strings and buffers are live locals, and `bytes` is the buffer's real size.
    let status = unsafe {
        RegGetValueW(
            key.0,
            PCWSTR(sub.as_ptr()),
            w!("CLSID"),
            RRF_RT_REG_SZ,
            Some(&mut kind),
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(not_found());
    }
    // SAFETY: `RRF_RT_REG_SZ` makes the value NUL-terminated.
    unsafe { CLSIDFromString(PCWSTR(buffer.as_ptr())) }.map_err(|e| {
        Error::with_message(
            ErrorKind::BackendError,
            format!("the ASIO driver {name} has a bad class id: {e}"),
        )
    })
}

/// Makes a driver object. By this interface's convention the class id also serves as its
/// interface id. COM must be initialized on this thread, which then owns the driver.
pub(crate) fn create_driver(name: &str) -> Result<Driver, Error> {
    let class = class_of(name)?;
    let mut object: *mut c_void = std::ptr::null_mut();
    // SAFETY: the ids and the output are live locals.
    let result = unsafe {
        CoCreateInstance(
            &class,
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &class,
            &mut object,
        )
    };
    if result < 0 || object.is_null() {
        return Err(Error::with_message(
            ErrorKind::DeviceNotAvailable,
            format!("the ASIO driver {name} could not be loaded (0x{result:08x})"),
        ));
    }
    // SAFETY: the class promises an `IAsio` for this id, and the new reference is ours.
    unsafe { Driver::from_raw(object.cast::<IAsio>()) }
}

/// The window handle `init` wants. Drivers use it only as a parent for their own dialogs.
pub(crate) fn system_handle() -> *mut c_void {
    // SAFETY: takes no arguments and cannot fail.
    let window: HWND = unsafe { GetDesktopWindow() };
    window.0
}
