//! How a run ended, in the log and the marker file. Each ending is a child
//! process (this same executable) with its own log folder.

use std::path::{Path, PathBuf};
use std::process::Command;

use skynexus_connector::{logs, run_log};

const END_ENV: &str = "SNX_RUN_LOG_END";
const DIR_ENV: &str = "SNX_RUN_LOG_DIR";

/// One run that ends as `how`, in a child process; nothing in a normal run.
#[test]
fn child() {
    let Ok(how) = std::env::var(END_ENV) else { return };
    let dir = PathBuf::from(std::env::var_os(DIR_ENV).unwrap());
    env_logger::Builder::new()
        .filter_level(log::LevelFilter::Info)
        .target(env_logger::Target::Pipe(Box::new(logs::Tee::new(logs::open(&dir)))))
        .init();
    run_log::log_panics(Some(dir.clone()));
    if how != "second copy" {
        run_log::begin(&dir);
    }
    match how.as_str() {
        "quit" => {
            run_log::end("closed");
            run_log::end("again");
            std::process::exit(0);
        }
        "second copy" => run_log::end("not the first copy"),
        "crash" => std::process::abort(),
        // The installer of an update does not start: the app runs on.
        "update fails, then crash" | "update fails, then quit" => {
            let before = std::fs::read(dir.join(run_log::MARKER_FILE)).unwrap();
            run_log::end("an update is being installed");
            assert!(!dir.join(run_log::MARKER_FILE).exists());
            run_log::resume();
            assert_eq!(std::fs::read(dir.join(run_log::MARKER_FILE)).unwrap(), before);
            if how.ends_with("quit") {
                run_log::end("closed");
                std::process::exit(0);
            }
            std::process::abort();
        }
        // It fails before the run was ended: nothing to take back.
        "update fails early" => {
            run_log::resume();
            run_log::end("closed");
        }
        "panic" => {
            let secret = "C:\\Users\\someone";
            let _ = std::panic::catch_unwind(|| panic!("in the source"));
            let _ = std::panic::catch_unwind(|| panic!("not found: {secret}"));
            std::process::abort();
        }
        other => unreachable!("{other}"),
    }
}

fn run(dir: &Path, how: &str) -> String {
    let log = dir.join(logs::LOG_FILE);
    let _ = std::fs::remove_file(&log);
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--test-threads=1"])
        .env(END_ENV, how)
        .env(DIR_ENV, dir)
        .output()
        .unwrap();
    std::fs::read_to_string(&log).unwrap_or_default()
}

#[test]
fn every_ending_is_in_the_log() {
    let dir = std::env::temp_dir().join(format!("snx-run-log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join(run_log::MARKER_FILE);

    let log = run(&dir, "quit");
    assert!(!log.contains("previous run"), "{log}");
    assert!(log.contains("ended: closed"), "{log}");
    assert_eq!(log.matches("ended:").count(), 1, "said once: {log}");
    assert!(!marker.exists());

    let log = run(&dir, "crash");
    assert!(!log.contains("ended:"), "{log}");
    assert!(marker.exists(), "a crash leaves the marker");
    let text = std::fs::read_to_string(&marker).unwrap();
    let started = text.split_whitespace().nth(1).unwrap().to_string();

    let log = run(&dir, "second copy");
    assert!(log.contains("ended: not the first copy"), "{log}");
    assert!(marker.exists(), "another copy's marker is left alone");

    let log = run(&dir, "panic");
    let expected = format!(
        "the previous run (version {}, started {started}) ended without closing",
        env!("CARGO_PKG_VERSION")
    );
    assert!(log.contains(&expected), "{log}");
    assert!(log.contains("panic in thread"), "{log}");
    assert!(log.contains("tests/run_log.rs:"), "{log}");
    assert!(log.contains(": in the source\n"), "{log}");
    assert!(log.contains(": (message not logged)\n"), "{log}");
    assert!(!log.contains("someone"), "{log}");

    let log = run(&dir, "quit");
    assert!(log.contains("previous run"), "{log}");
    let log = run(&dir, "quit");
    assert!(!log.contains("previous run"), "{log}");

    let log = run(&dir, "update fails, then quit");
    assert!(log.contains("not ended: still running"), "{log}");
    assert!(log.contains("ended: closed"), "{log}");
    assert!(!marker.exists());
    let log = run(&dir, "update fails early");
    assert!(!log.contains("not ended"), "{log}");
    assert!(log.contains("ended: closed"), "{log}");
    assert!(!marker.exists());
    run(&dir, "update fails, then crash");
    assert!(marker.exists(), "watched again after the failed update");
    let log = run(&dir, "quit");
    assert!(log.contains("previous run"), "{log}");
    let _ = std::fs::remove_dir_all(&dir);
}
