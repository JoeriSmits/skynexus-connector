//! Only in a release build (`cargo test --release --test flight_panic`), as
//! only that ends the process on a panic: one in the thread of the flight
//! measurements leaves the process alive, one anywhere else still ends it.
#![cfg(not(debug_assertions))]

use std::process::Command;

const CHILD: &str = "SKYNEXUS_TEST_PANIC_IN";

#[test]
fn only_the_flight_measurements_fail_alone() {
    if let Ok(name) = std::env::var(CHILD) {
        skynexus_connector::run_log::log_panics(None);
        let t = std::thread::Builder::new().name(name).spawn(|| {
            let _ = std::panic::catch_unwind(|| panic!("on purpose"));
        });
        t.unwrap().join().unwrap();
        std::process::exit(42);
    }
    let run = |thread: &str| {
        Command::new(std::env::current_exe().unwrap())
            .env(CHILD, thread)
            .output()
            .unwrap()
            .status
            .code()
    };
    assert_eq!(run(skynexus_connector::flight::THREAD), Some(42));
    for other in ["sim-driver", "connector"] {
        assert_ne!(run(other), Some(42), "{other} went on");
    }
}
