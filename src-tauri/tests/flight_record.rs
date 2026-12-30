//! The real program with `--flight-record`, the real `vendor/SimConnect.dll`
//! and a fake server on SimConnect's local pipe in place of MSFS: what the
//! server sends is in the file, and the program ends when MSFS does.
#![cfg(windows)]

use std::ffi::c_void;
use std::io::Write;
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use skynexus_connector::sim::flight_vars::{FRAME_DATUMS, VARS};

const LIMIT: Duration = Duration::from_secs(30);

#[link(name = "kernel32")]
extern "system" {
    fn CreateNamedPipeW(
        name: *const u16,
        open_mode: u32,
        pipe_mode: u32,
        max_instances: u32,
        out_buffer: u32,
        in_buffer: u32,
        timeout: u32,
        security: *mut c_void,
    ) -> RawHandle;
}

/// The server end. Its buffer takes all the connector asks, unread.
fn fake_msfs() -> Option<std::fs::File> {
    const DUPLEX_FIRST_INSTANCE: u32 = 3 | 0x0008_0000;
    let name: Vec<u16> = "\\\\.\\pipe\\Microsoft Flight Simulator\\SimConnect\0"
        .encode_utf16()
        .collect();
    // SAFETY: a NUL-terminated name; the rest are plain values.
    let h = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            DUPLEX_FIRST_INSTANCE,
            0,
            255,
            1 << 16,
            1 << 20,
            0,
            std::ptr::null_mut(),
        )
    };
    // SAFETY: a valid handle that the file owns from here on.
    (h as isize != -1).then(|| unsafe { std::fs::File::from_raw_handle(h) })
}

fn message(id: u32, fields: &[u32], data: &[u8]) -> Vec<u8> {
    let size = 12 + fields.len() * 4 + data.len();
    let mut msg = Vec::with_capacity(size);
    for v in [size as u32, 5, id].iter().chain(fields) {
        msg.extend(v.to_le_bytes());
    }
    msg.extend(data);
    msg
}

fn object_data(req: u32, values: &[f64]) -> Vec<u8> {
    let data: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    message(8, &[req, 0, req, 0, 1, 1, values.len() as u32], &data)
}

fn frame(agl: f64, knots: f64, vs: f64) -> Vec<u8> {
    let of = |name| match name {
        "PLANE ALT ABOVE GROUND" => agl,
        "GROUND VELOCITY" => knots,
        "VERTICAL SPEED" => vs,
        _ => 0.0,
    };
    object_data(1, &FRAME_DATUMS.map(|d| of(d.name)))
}

#[test]
fn what_msfs_sends_is_in_the_file() {
    let Some(mut msfs) = fake_msfs() else {
        assert!(std::env::var_os("CI").is_none(), "SimConnect's pipe is taken");
        eprintln!("SimConnect's pipe is taken (is MSFS running?); skipped");
        return;
    };
    let dir = std::env::temp_dir().join(format!("snx-flight-record-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("out")).unwrap();
    let exe = dir.join("skynexus-connector.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_skynexus-connector"), &exe).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("vendor/SimConnect.dll"),
        dir.join("SimConnect.dll"),
    )
    .unwrap();
    let mut child = Command::new(&exe)
        .arg("--flight-record")
        .arg(dir.join("out"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();

    let gear = VARS.iter().position(|d| d.name == "GEAR HANDLE POSITION").unwrap() as u32;
    let mut title = b"Test A320".to_vec();
    title.resize(256, 0);
    let messages = [
        // In a flight.
        message(15, &[3, 1, 0], &[0; 260]),
        message(8, &[2, 0, 2, 0, 1, 1, 1], &title),
        object_data(100 + gear, &[1.0]),
        // High, over the runway, and taxiing: only the second is kept.
        frame(3_000.0, 200.0, -700.0),
        frame(20.0, 135.0, -412.5),
        frame(0.0, 10.0, 0.0),
        // The fifth packet is refused, then MSFS closes.
        message(1, &[7, 5, 0], &[]),
        message(3, &[], &[]),
    ];
    // The pipe refuses a write until the program has connected.
    let end = Instant::now() + LIMIT;
    while msfs.write_all(&messages[0]).is_err() {
        assert!(Instant::now() < end, "the program never connected");
        std::thread::sleep(Duration::from_millis(50));
    }
    for m in &messages[1..] {
        msfs.write_all(m).unwrap();
    }
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > end {
            let _ = child.kill();
            panic!("the program did not end with MSFS");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");

    let files: Vec<_> = std::fs::read_dir(dir.join("out")).unwrap().collect();
    assert_eq!(files.len(), 1);
    let text = std::fs::read_to_string(files[0].as_ref().unwrap().path()).unwrap();
    // Without the time in the second field.
    let lines: Vec<String> = text
        .lines()
        .filter(|l| !l.starts_with(['#', 'C']))
        .map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            [&f[..1], &f[2..]].concat().join(" ")
        })
        .collect();
    assert_eq!(lines[..3], ["S 1", "A Test A320", "V GEAR HANDLE POSITION 1"], "{text}");
    assert_eq!(lines[3], "F 0 0 0 0 20 0 135 0 -412.5 0 0 0 0 0 0 0 0 0", "{text}");
    let refused = lines[4].strip_prefix("X 7 ").expect(&text);
    assert!(FRAME_DATUMS.iter().any(|d| d.name == refused), "{text}");
    assert_eq!(lines.len(), 5, "{text}");
    assert!(text.ends_with("# end\n"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}
