//! The thread of the flight measurements (Windows, MSFS). It waits until the
//! server asks for them and a flight is loaded, reads that flight and hands
//! the uploads to the async runtime. Nothing in the Connector waits for it,
//! and whatever goes wrong here, a panic included, ends here.

#![deny(clippy::indexing_slicing, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use tokio::sync::watch;

use super::recorder::{Pace, Recorder};
use super::{upload, vars, THREAD};
use crate::api::{ApiClient, Features};
use crate::frame::now_ms;
use crate::sim::msfs::flight_feed::{End, Event, Feed};

/// Between two looks at the messages: near a runway, and elsewhere.
const POLL_FRAME: Duration = Duration::from_millis(10);
const POLL_SECOND: Duration = Duration::from_millis(100);
const IDLE: Duration = Duration::from_secs(1);
/// Before connecting again after MSFS refused or fell silent.
const RETRY_S: u32 = 20;
/// The flights of one run after which it does not try again when they end in
/// silence: something is wrong here that waiting does not solve.
const MAX_SILENT: u32 = 10;

pub struct RunnerCfg {
    pub api: ApiClient,
    pub rt: tokio::runtime::Handle,
    pub credential: watch::Receiver<Option<String>>,
    pub features: watch::Receiver<Features>,
    /// The loaded aircraft's title; only MSFS has one, and only in a flight.
    pub aircraft: watch::Receiver<Option<String>>,
    pub stop: Arc<AtomicBool>,
}

impl RunnerCfg {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// The credential, while the server wants the measurements.
    fn allowed(&self) -> Option<String> {
        if self.stopped() || !self.features.borrow().flight_log {
            return None;
        }
        self.credential.borrow().clone()
    }

    fn wait(&self, seconds: u32) {
        for _ in 0..seconds {
            if self.stopped() {
                return;
            }
            std::thread::sleep(IDLE);
        }
    }
}

/// Starts the thread; the receiver hears when it is done. None when Windows
/// gives no thread: then there are no measurements.
pub fn start(cfg: RunnerCfg) -> Option<mpsc::Receiver<()>> {
    let (tx, rx) = mpsc::channel();
    let thread = std::thread::Builder::new().name(THREAD.into()).spawn(move || {
        if catch_unwind(AssertUnwindSafe(|| run(&cfg))).is_err() {
            log::warn!("flight log: stopped by an error; the Connector goes on without it");
        }
        let _ = tx.send(());
    });
    match thread {
        Ok(_) => Some(rx),
        Err(e) => {
            log::warn!("flight log: no thread: {e}");
            None
        }
    }
}

fn run(cfg: &RunnerCfg) {
    let mut silent = 0;
    while !cfg.stopped() && silent < MAX_SILENT {
        let Some(credential) = cfg.allowed().filter(|_| cfg.aircraft.borrow().is_some()) else {
            cfg.wait(1);
            continue;
        };
        let list = match cfg.rt.block_on(cfg.api.flight_vars(&credential)) {
            Ok(v) => vars::with_server(&v),
            Err(e) => {
                log::debug!("flight log: {e}; with the built-in list");
                vars::built_in()
            }
        };
        match Feed::connect("SkyNexus flight log", list.clone()) {
            Ok(mut feed) => {
                log::info!("flight log: reading {} values", list.len());
                match watch_flights(cfg, &mut feed, Recorder::new(list)) {
                    Some(End::Silent) => silent += 1,
                    Some(End::Quit) => silent = 0,
                    None => {}
                }
            }
            Err(e) => log::debug!("flight log: {e}"),
        }
        cfg.wait(RETRY_S);
    }
}

/// Until MSFS goes away, or the measurements are not wanted any more (None).
fn watch_flights(cfg: &RunnerCfg, feed: &mut Feed, mut rec: Recorder) -> Option<End> {
    loop {
        // Signed out or switched off: what was read is dropped.
        let credential = cfg.allowed()?;
        let ended = feed.poll(&mut |event| match event {
            Event::Frame(row) => rec.frame(now_ms(), &row),
            Event::Var(i, v) => rec.var(i, v),
            Event::Title(t) => rec.title(&t),
            Event::ShortFrame(_) => rec.short_frame(),
            Event::Refused(code, Some(i), _) => rec.refused(i, code),
            Event::Refused(_, None, _) | Event::Flying(true) => {}
            Event::Flying(false) => rec.end(),
        });
        if ended.is_err() {
            rec.end();
        }
        for body in rec.take() {
            let (api, credential) = (cfg.api.clone(), credential.clone());
            cfg.rt
                .spawn(async move { upload::send(api, credential, body, &upload::RETRIES).await });
        }
        if let Err(end) = ended {
            return Some(end);
        }
        feed.set_pace(rec.pace());
        std::thread::sleep(if rec.pace() == Pace::Frame {
            POLL_FRAME
        } else {
            POLL_SECOND
        });
    }
}
