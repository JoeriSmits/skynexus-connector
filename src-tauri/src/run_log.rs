//! What the log says about how a run ended. Every way out writes a line: the
//! tray's Quit and every other exit of the process ([`end`]; of a second copy
//! the first one says it was started), and a panic (a hook). A native crash,
//! a kill or a power loss cannot write one, so a small marker file
//! ([`MARKER_FILE`], next to the log) exists while the tray app runs: the next
//! start that still finds it logs that the run before did not close, with
//! that run's version and start time. All of it stays in the log folder;
//! nothing is sent anywhere.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use crate::logs;

/// `<version> <start time>` of the run in progress.
pub const MARKER_FILE: &str = "running.txt";

/// The log folder, for the panic hook.
static DIR: OnceLock<PathBuf> = OnceLock::new();
/// This process's marker and its text; None when it wrote none (headless).
static MARKER: Mutex<Option<(PathBuf, String)>> = Mutex::new(None);
static ENDED: AtomicBool = AtomicBool::new(false);

fn utc_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Whether a panic in this thread ends the process, as every panic did when
/// the release build aborted on one. Only the flight measurements may fail on
/// their own: nothing else reads or waits for that thread.
fn is_fatal(thread: Option<&str>) -> bool {
    thread != Some(crate::flight::THREAD)
}

/// From here on a panic leaves a line in the log, and ends the process
/// ([`is_fatal`]).
pub fn log_panics(dir: Option<PathBuf>) {
    if let Some(dir) = dir {
        let _ = DIR.set(dir);
    }
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Straight to the file: the panic may hold the logger's locks.
        let line = panic_line(
            std::thread::current().name(),
            info.location().map(|l| (l.file(), l.line())),
            info.payload().downcast_ref::<&'static str>().copied(),
        );
        if let Some(dir) = DIR.get() {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(logs::LOG_FILE));
            if let Ok(mut f) = file {
                let _ = writeln!(f, "[{} ERROR {}] {line}", utc_now(), module_path!());
            }
        }
        default_hook(info);
        // The release build unwinds only for the sake of that one thread.
        if !cfg!(debug_assertions) && is_fatal(std::thread::current().name()) {
            std::process::abort();
        }
    }));
}

/// Only text that is in the source: a formatted panic message can hold
/// anything (a path, a name, a reply), so those are left out. Of the source
/// file the last two parts of its path.
fn panic_line(thread: Option<&str>, at: Option<(&str, u32)>, message: Option<&'static str>) -> String {
    let place = at.map_or("an unknown place".to_string(), |(file, line)| {
        let mut parts: Vec<&str> = file.rsplit(['/', '\\']).take(2).collect();
        parts.reverse();
        format!("{}:{line}", parts.join("/"))
    });
    format!(
        "panic in thread {:?} at {place}: {}",
        thread.unwrap_or("unnamed"),
        message.unwrap_or("(message not logged)")
    )
}

/// A run of the tray app starts: says so when the one before did not close,
/// and writes this run's marker. Only once the process is known to be the
/// only copy, so a second one never touches the first one's marker.
pub fn begin(dir: &Path) {
    let path = dir.join(MARKER_FILE);
    if let Some(previous) = std::fs::read(&path).ok().map(|b| describe(&b)) {
        log::warn!("the previous run ({previous}) ended without closing: it crashed or was killed, or the PC went off");
    }
    let text = format!("{} {}\n", env!("CARGO_PKG_VERSION"), utc_now());
    write_marker(&path, &text);
    *marker() = Some((path, text));
}

fn marker() -> MutexGuard<'static, Option<(PathBuf, String)>> {
    MARKER.lock().unwrap_or_else(PoisonError::into_inner)
}

fn write_marker(path: &Path, text: &str) {
    if let Err(e) = std::fs::write(path, text) {
        log::warn!("cannot write {MARKER_FILE}: {e}");
    }
}

/// The marker's contents for the log; whatever else is in the file stays out.
fn describe(marker: &[u8]) -> String {
    let text = String::from_utf8_lossy(&marker[..marker.len().min(100)]);
    let mut words = text.split_whitespace().map(|w| {
        let plain = w.len() <= 30 && w.chars().all(|c| c.is_ascii_alphanumeric() || ".:-+".contains(c));
        plain.then_some(w)
    });
    let mut next = || words.next().flatten().unwrap_or("unknown");
    format!("version {}, started {}", next(), next())
}

/// The run ends by itself: the log's last line, and no marker any more. Only
/// the first call counts, until [`resume`].
pub fn end(why: &str) {
    if ENDED.swap(true, Ordering::SeqCst) {
        return;
    }
    log::info!("ended: {why}");
    if let Some((path, _)) = marker().as_ref() {
        let _ = std::fs::remove_file(path);
    }
}

/// The run goes on after all: the updater ends it just before it starts the
/// installer, which may fail. Nothing if it was not ended.
pub fn resume() {
    if !ENDED.swap(false, Ordering::SeqCst) {
        return;
    }
    log::info!("not ended: still running");
    if let Some((path, text)) = marker().as_ref() {
        write_marker(path, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_line_holds_source_text_only() {
        assert_eq!(
            panic_line(
                Some("sim-driver"),
                Some(("C:\\Users\\someone\\app\\src\\sim\\mod.rs", 12)),
                Some("no NUL")
            ),
            "panic in thread \"sim-driver\" at sim/mod.rs:12: no NUL"
        );
        assert_eq!(
            panic_line(None, Some(("lib.rs", 1)), None),
            "panic in thread \"unnamed\" at lib.rs:1: (message not logged)"
        );
    }

    #[test]
    fn only_the_flight_measurements_may_fail_alone() {
        assert!(!is_fatal(Some("flight-watch")));
        for name in [None, Some("main"), Some("sim-driver"), Some("connector")] {
            assert!(is_fatal(name));
        }
    }

    #[test]
    fn a_marker_is_read_as_a_version_and_a_time() {
        assert_eq!(
            describe(b"0.1.5 2026-11-30T20:40:52Z\n"),
            "version 0.1.5, started 2026-11-30T20:40:52Z"
        );
        assert_eq!(describe(b""), "version unknown, started unknown");
        assert_eq!(describe(b"0.1.5 C:\\Users\\someone"), "version 0.1.5, started unknown");
        assert_eq!(describe(&[0xff; 4000]), "version unknown, started unknown");
    }
}
