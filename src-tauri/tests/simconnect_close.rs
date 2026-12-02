//! What happens after a SimConnect connection is closed, with the real
//! `vendor/SimConnect.dll`, the connector's own connect and drop, and a fake
//! server on SimConnect's local pipe in place of MSFS.
//!
//! SimConnect.dll reads and writes that pipe with overlapped I/O whose
//! completions run on the process's thread pool. `SimConnect_Close` does not
//! wait for them, so one may arrive after it returned. Each case below makes
//! that happen in its own way; a crash in one is a failed test, so every case
//! runs in child processes (this same executable, see [`child`]) and only
//! their exit codes, and that they came to their end, are judged here.
#![cfg(windows)]

use std::ffi::c_void;
use std::io::{Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use skynexus_connector::sim::msfs::MsfsSim;
use skynexus_connector::sim::Sim;

/// Names the case a child process runs; unset in a normal test run.
const CASE_ENV: &str = "SNX_SIMCONNECT_CASE";
const ROUNDS_ENV: &str = "SNX_SIMCONNECT_ROUNDS";
/// A child that takes longer than this hangs.
const CHILD_LIMIT: Duration = Duration::from_secs(20);

/// (case, child processes, rounds in each)
const CASES: &[(&str, usize, usize)] = &[
    ("write-ends-late", 5, 3),
    ("read-ends-late", 5, 1),
    ("mute", 4, 12),
    ("mute-busy-pc", 3, 2),
    ("answers", 4, 12),
    ("exit-open", 2, 1),
    ("exit-closed", 2, 1),
    ("exit-answers", 2, 1),
    ("absent", 1, 8),
];

#[test]
fn closing_a_connection_never_crashes() {
    if std::env::var_os(CASE_ENV).is_some() {
        return;
    }
    let Some(probe) = FakeMsfs::new(4096, true) else {
        // Never a silent pass where the result counts.
        assert!(std::env::var_os("CI").is_none(), "SimConnect's pipe is taken");
        say("SimConnect's pipe is taken (is MSFS running?); skipped");
        return;
    };
    drop(probe);
    let dir = child_dir();
    let exe = dir.join("simconnect_close_child.exe");
    std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("vendor/SimConnect.dll"),
        dir.join("SimConnect.dll"),
    )
    .unwrap();
    let mut failed = Vec::new();
    for &(case, children, rounds) in CASES {
        let started = Instant::now();
        let mut results = Vec::new();
        for _ in 0..children {
            let (code, last) = run_child(&exe, case, rounds);
            say(&format!("{case}: exit {code}, {last}"));
            results.push((code, last));
        }
        let done = format!("rounds {rounds} done");
        let fine = |(code, last): &&(String, String)| code == "0x00000000" && last.starts_with(&done);
        let bad = results.len() - results.iter().filter(fine).count();
        say(&format!(
            "{case}: {bad} of {children} processes failed ({:.1} s)",
            started.elapsed().as_secs_f32()
        ));
        if bad > 0 {
            let first = results.iter().find(|r| !fine(r)).unwrap();
            failed.push(format!("{case}: {bad} of {children}, {first:?}"));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failed.is_empty(), "processes that did not end normally: {failed:?}");
}

/// Past the test harness's capture, so a passing run shows the numbers too.
fn say(line: &str) {
    let _ = writeln!(std::io::stderr(), "simconnect_close: {line}");
}

fn child_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("snx-simconnect-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs one case in its own process: its exit code and its last line.
fn run_child(exe: &Path, case: &str, rounds: usize) -> (String, String) {
    let mut child = Command::new(exe)
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(CASE_ENV, case)
        .env(ROUNDS_ENV, rounds.to_string())
        .current_dir(exe.parent().unwrap())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let code = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break format!("{:#010x}", status.code().unwrap_or(-1) as u32);
        }
        if started.elapsed() > CHILD_LIMIT {
            let _ = child.kill();
            break "hung".to_string();
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let mut out = String::new();
    let _ = child.stdout.take().unwrap().read_to_string(&mut out);
    let last = out.lines().rfind(|l| l.contains("round")).unwrap_or("no round").trim();
    (code, last.to_string())
}

/// One case, in a child process of the test above; nothing in a normal run.
#[test]
fn child() {
    let Ok(case) = std::env::var(CASE_ENV) else { return };
    let rounds: usize = std::env::var(ROUNDS_ENV).unwrap().parse().unwrap();
    // SAFETY: plain calls. No crash dialog or report for this process.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
    let mut first = 0;
    for round in 1..=rounds {
        println!("round {round}");
        match case.as_str() {
            "write-ends-late" => write_ends_late(round.is_multiple_of(2)),
            "read-ends-late" => read_ends_late(),
            "mute" => mute(),
            "mute-busy-pc" => mute_busy_pc(),
            "answers" => answers(round),
            "exit-open" => exit_now(false),
            "exit-closed" => exit_now(true),
            "exit-answers" => {
                answers(9);
                println!("rounds 1 done, now exiting");
                std::process::exit(0);
            }
            "absent" => assert!(MsfsSim::connect(1).is_err(), "no server, so no connection"),
            other => panic!("unknown case {other}"),
        }
        std::thread::sleep(Duration::from_millis(20));
        if round == 1 {
            first = handles();
        }
    }
    let last = handles();
    println!("rounds {rounds} done, handles {first} after the first, {last} now");
    // SimConnect.dll itself keeps up to two events per connection, so a few
    // per reconnect are its own; none for a search that finds no MSFS, which
    // the connector does every 5 s.
    let per_round = if case == "absent" { 0 } else { 2 };
    let limit = first + per_round * rounds as u32 + 8;
    assert!(
        last <= limit,
        "{last} handles after {rounds} rounds, at most {limit} expected"
    );
    let name: Vec<u16> = "SimConnect.dll\0".encode_utf16().collect();
    // SAFETY: a NUL-terminated name.
    let loaded = !unsafe { GetModuleHandleW(name.as_ptr()) }.is_null();
    assert!(loaded, "SimConnect.dll was unloaded");
}

/// MSFS does not read what the connector sends, so a write is still pending
/// when the connection is closed; it ends when MSFS closes its side, or reads.
fn write_ends_late(read: bool) {
    let mut msfs = FakeMsfs::new(0, false).expect("pipe");
    let sim = msfs.connect();
    drop(sim);
    if read {
        msfs.read_some();
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(msfs);
    std::thread::sleep(Duration::from_millis(20));
}

/// The pending read ends with the close, but the thread pool is too busy to
/// run its completion until after that (as on a PC that is loading MSFS).
fn read_ends_late() {
    let msfs = FakeMsfs::new(1 << 16, false).expect("pipe");
    let pool = BusyPool::new();
    let sim = msfs.connect();
    drop(sim);
    drop(pool);
    std::thread::sleep(Duration::from_millis(300));
    drop(msfs);
}

/// MSFS took the connection and never answers; nothing is forced.
fn mute() {
    let msfs = FakeMsfs::new(1 << 16, false).expect("pipe");
    let mut sim = msfs.connect();
    let _ = sim.poll();
    drop(sim);
    std::thread::sleep(Duration::from_millis(5));
    drop(msfs);
}

/// The same on a PC that is busy enough to delay the thread pool, as while
/// MSFS loads: every core spins at a raised priority, and only the thread
/// that closes the connection gets through.
fn mute_busy_pc() {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let stop = Arc::new(AtomicBool::new(false));
    let spinners: Vec<_> = (0..cores * 2)
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                // SAFETY: plain call on the current thread.
                unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
                let end = Instant::now() + Duration::from_secs(1);
                while !stop.load(Ordering::Relaxed) && Instant::now() < end {
                    std::hint::spin_loop();
                }
            })
        })
        .collect();
    // SAFETY: plain call on the current thread.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
    mute();
    // SAFETY: as above.
    unsafe { SetThreadPriority(GetCurrentThread(), 0) };
    stop.store(true, Ordering::Relaxed);
    for s in spinners {
        let _ = s.join();
    }
}

/// The process ends with a write still pending, the connection open or just
/// closed (Quit while MSFS does not answer).
fn exit_now(close: bool) {
    let msfs = FakeMsfs::new(0, false).expect("pipe");
    let sim = msfs.connect();
    println!("rounds 1 done, now exiting");
    if close {
        drop(sim);
        std::process::exit(0);
    }
    let _open = std::mem::ManuallyDrop::new(sim);
    std::process::exit(0);
}

/// MSFS answers, sends more, or goes away around the moment of the close
/// (`SimConnect_Close` sleeps 100 ms before it closes the pipe).
fn answers(round: usize) {
    let delay = [0, 50, 90, 95, 98, 99, 100, 101, 102, 105, 110, 150][round % 12];
    let mut msfs = FakeMsfs::new(1 << 16, false).expect("pipe");
    let mut sim = msfs.connect();
    msfs.answer();
    let _ = sim.poll();
    let server = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(delay));
        for _ in 0..20 {
            msfs.answer();
        }
        if round.is_multiple_of(2) {
            drop(msfs);
            return None;
        }
        Some(msfs)
    });
    drop(sim);
    drop(server.join().unwrap());
}

/// The server end of SimConnect's local pipe.
struct FakeMsfs(std::fs::File);

impl FakeMsfs {
    /// `quota`: bytes a client can write before MSFS reads them (0: each
    /// write waits for a read). `only`: fails when the pipe exists already.
    fn new(quota: u32, only: bool) -> Option<Self> {
        let name: Vec<u16> = "\\\\.\\pipe\\Microsoft Flight Simulator\\SimConnect\0"
            .encode_utf16()
            .collect();
        let mode = PIPE_ACCESS_DUPLEX | if only { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
        // SAFETY: a NUL-terminated name; the rest are plain values.
        let h = unsafe { CreateNamedPipeW(name.as_ptr(), mode, 0, 255, 1 << 16, quota, 0, std::ptr::null_mut()) };
        // SAFETY: a valid handle that this value owns from here on.
        (h as isize != -1).then(|| FakeMsfs(unsafe { std::fs::File::from_raw_handle(h) }))
    }

    /// The connector's own connect, and it must have come to this pipe.
    fn connect(&self) -> MsfsSim {
        let sim = MsfsSim::connect(1).expect("connected");
        let mut pid = 0;
        // SAFETY: our own pipe handle and a valid out-pointer.
        let ok = unsafe { GetNamedPipeClientProcessId(self.0.as_raw_handle(), &mut pid) };
        assert!(
            ok != 0 && pid == std::process::id(),
            "connected to another pipe (client {pid})"
        );
        sim
    }

    /// An (empty) exception message, enough for the client to take as MSFS
    /// being there.
    fn answer(&mut self) {
        let mut msg = Vec::new();
        for v in [24u32, 5, 1, 0, 0, 0] {
            msg.extend(v.to_le_bytes());
        }
        let _ = self.0.write_all(&msg);
    }

    fn read_some(&mut self) {
        let mut buf = [0u8; 4096];
        let _ = self.0.read(&mut buf);
    }
}

/// The process's default thread pool, made small and all of it held until
/// dropped.
struct BusyPool(isize);

const POOL: u32 = 4;
static HELD: AtomicU32 = AtomicU32::new(0);
static GATE: AtomicIsize = AtomicIsize::new(0);

extern "system" fn hold(_: *mut c_void) -> u32 {
    HELD.fetch_add(1, Ordering::SeqCst);
    // SAFETY: the gate event lives until the process ends.
    unsafe { WaitForSingleObject(GATE.load(Ordering::SeqCst) as RawHandle, 10_000) };
    0
}

impl BusyPool {
    fn new() -> Self {
        // SAFETY: plain calls; the callback and event outlive the pool items.
        unsafe {
            let gate = CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) as isize;
            GATE.store(gate, Ordering::SeqCst);
            for _ in 0..POOL * 4 {
                // The flags' high word sets the pool's maximum.
                QueueUserWorkItem(hold, std::ptr::null_mut(), POOL << 16);
            }
            let end = Instant::now() + Duration::from_secs(5);
            while HELD.load(Ordering::SeqCst) < POOL && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            // Any more than that would take a moment to show.
            std::thread::sleep(Duration::from_millis(200));
            let held = HELD.load(Ordering::SeqCst);
            println!("round with {held} pool threads held");
            assert!(held >= POOL, "the thread pool is not full");
            BusyPool(gate)
        }
    }
}

impl Drop for BusyPool {
    fn drop(&mut self) {
        // SAFETY: the event made in `new`.
        unsafe { SetEvent(self.0 as RawHandle) };
    }
}

fn handles() -> u32 {
    let mut n = 0;
    // SAFETY: a valid out-pointer and the current process.
    unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) };
    n
}

const SEM_FAILCRITICALERRORS: u32 = 1;
const SEM_NOGPFAULTERRORBOX: u32 = 2;
const PIPE_ACCESS_DUPLEX: u32 = 3;
const THREAD_PRIORITY_HIGHEST: i32 = 2;
const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;
const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;

#[link(name = "kernel32")]
extern "system" {
    fn SetErrorMode(mode: u32) -> u32;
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
    fn GetNamedPipeClientProcessId(pipe: RawHandle, pid: *mut u32) -> i32;
    fn QueueUserWorkItem(f: extern "system" fn(*mut c_void) -> u32, context: *mut c_void, flags: u32) -> i32;
    fn CreateEventW(security: *mut c_void, manual_reset: i32, initial: i32, name: *const u16) -> RawHandle;
    fn SetEvent(event: RawHandle) -> i32;
    fn WaitForSingleObject(handle: RawHandle, ms: u32) -> u32;
    fn GetProcessHandleCount(process: RawHandle, count: *mut u32) -> i32;
    fn GetModuleHandleW(name: *const u16) -> RawHandle;
    fn GetCurrentProcess() -> RawHandle;
    fn GetCurrentThread() -> RawHandle;
    fn SetThreadPriority(thread: RawHandle, priority: i32) -> i32;
}
