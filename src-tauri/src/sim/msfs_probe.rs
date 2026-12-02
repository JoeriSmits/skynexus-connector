//! Is there anything for `SimConnect_Open` to connect to (Windows only)?
//!
//! Each `SimConnect_Open` that fails leaves event handles behind in this
//! process (SimConnect.dll never closes the events of its pipe transport: two
//! per try, two tries per call), and the connector looks for MSFS every 5 s
//! for as long as it runs. So without MSFS's pipe it is not called, unless
//! SimConnect is set up to go elsewhere: a `SimConnect.cfg` or TCP ports in
//! the registry, in the places SimConnect itself looks.

use std::ffi::{c_void, OsString};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr;

const PIPE: &str = r"\\.\pipe\Microsoft Flight Simulator\SimConnect";
const PORTS_KEY: &str = r"SOFTWARE\Microsoft\Microsoft Games\KittyHawk";
const PORT_VALUES: [&str; 2] = ["SimConnect_Port_IPv4", "SimConnect_Port_IPv6"];

const ERROR_FILE_NOT_FOUND: u32 = 2;
const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
const RRF_RT_ANY: u32 = 0xffff;
const CSIDL_PERSONAL: i32 = 0x05;
const CSIDL_COMMON_DOCUMENTS: i32 = 0x2e;
const MAX_PATH: usize = 260;

#[link(name = "kernel32")]
extern "system" {
    fn WaitNamedPipeW(name: *const u16, timeout_ms: u32) -> i32;
    fn GetLastError() -> u32;
}

#[link(name = "advapi32")]
extern "system" {
    fn RegGetValueW(
        key: isize,
        sub_key: *const u16,
        value: *const u16,
        flags: u32,
        kind: *mut u32,
        data: *mut c_void,
        len: *mut u32,
    ) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn SHGetFolderPathW(window: isize, csidl: i32, token: isize, flags: u32, path: *mut u16) -> i32;
}

/// False only when the pipe is certainly absent and nothing points elsewhere.
pub fn may_connect() -> bool {
    !pipe_absent() || configured_elsewhere()
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn pipe_absent() -> bool {
    let name = wide(PIPE);
    // SAFETY: a NUL-terminated name. It opens nothing and waits 1 ms at most.
    unsafe { WaitNamedPipeW(name.as_ptr(), 1) == 0 && GetLastError() == ERROR_FILE_NOT_FOUND }
}

fn configured_elsewhere() -> bool {
    let folders = [
        std::env::current_dir().ok(),
        folder(CSIDL_PERSONAL),
        folder(CSIDL_COMMON_DOCUMENTS),
    ];
    let cfg = folders
        .into_iter()
        .flatten()
        .any(|dir| dir.join("SimConnect.cfg").exists());
    cfg || PORT_VALUES.iter().any(|v| has_port(v))
}

fn folder(csidl: i32) -> Option<PathBuf> {
    let mut buf = [0u16; MAX_PATH];
    // SAFETY: a buffer of MAX_PATH, as the function requires.
    let hr = unsafe { SHGetFolderPathW(0, csidl, 0, 0, buf.as_mut_ptr()) };
    let len = buf.iter().position(|&c| c == 0)?;
    (hr == 0 && len > 0).then(|| OsString::from_wide(&buf[..len]).into())
}

fn has_port(value: &str) -> bool {
    let (key, value) = (wide(PORTS_KEY), wide(value));
    let (kind, data, len) = (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
    // SAFETY: NUL-terminated names; asks only whether the value exists.
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_ANY,
            kind,
            data,
            len,
        ) == 0
    }
}
