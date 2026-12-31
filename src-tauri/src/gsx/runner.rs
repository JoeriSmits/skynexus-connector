//! The GSX runner: detects GSX Pro while MSFS is connected, posts the
//! health to SkyNexus when it changed, and reads GSX for the relay frames.
//!
//! - Detects at once after MSFS connects (a flight loaded) and every 30 s
//!   after that; X-Plane and replays never probe and never post. While the
//!   socket is being read, detection does not open a second one. A probe
//!   reads only the hello and sends nothing; a socket that is not read is
//!   closed with a Close frame. An installed GSX is always dialled: a valid
//!   hello wins over `L:FSDT_GSX_COUATL_STARTED`.
//! - GSX's port answers before GSX runs, and says so (`gsxRunning`). Such a
//!   socket is kept and read, but the health is `GSX_NOT_RUNNING`, no block
//!   goes out and commands are `not_reading`. An `engine` event or another
//!   hello on the same socket, and nothing else, says when GSX starts (a snapshot is asked for,
//!   every 10 s and at most 6 times more until everything is there) or
//!   stops (the state and the block are cleared).
//! - POSTs `{health: {code, connectorVersion, schema: 1, reading}}` only
//!   when (code, reading) changed, and once after sign-in or an update. The
//!   last accepted value is kept on disk with a fingerprint of the
//!   credential, so a restart without a change posts nothing. A GSX that is
//!   not up yet in the first [`GsxTiming::settle`] after MSFS connected is
//!   not posted: Couatl starts some seconds after the flight loads, and a
//!   change between `GSX_NOT_RUNNING` and `GSX_OK` is posted only once it
//!   held for [`GsxTiming::flip_hold`]. For as
//!   long after a socket dropped, a port that refuses is a GSX that
//!   restarts (`GSX_NOT_RUNNING`), not one without the Remote API; so it is
//!   for 90 s after GSX said that it restarts.
//! - Nothing is read or posted before the first ticket (or after sign-out
//!   until the next one).
//! - Reads while `features.gsx && features.gsxRead && tray`, signed in and
//!   in MSFS. The read loop runs in its own task with a fresh [`GsxState`]
//!   per connection, stopped (and awaited) when any of that stops; the
//!   current block and gate list go on `out` for the frame builder
//!   ([`frame_json`]). Only the read loop subscribes (to `state`). A socket
//!   that drops, the subscription included, is redialled after 2 s, doubling
//!   to 30 s while sessions keep dropping (or, for the first 2 minutes, the
//!   port refuses), back to 2 s after one of 60 s.
//!   What got done ([`Latch`]) outlives the socket, MSFS without a flight
//!   for less than 5 minutes, and a lost connection to MSFS when the flight
//!   is back within 90 s; another sim or account forgets it.
//! - A 503 `disabled` stops posting until the next ticket; a 401 until the
//!   credential changes; a 400 is not resent for the same health. Any other
//!   failure (404, 5xx, network) holds that health for 30 s, doubling to
//!   30 min, and `Retry-After` when longer; a success or a changed health
//!   starts over.
//! - The relay's `cmd` messages ([`super::commands`]): `gsx.read` sets the
//!   read switch until the next ticket; `gsx.gate` and `gsx.simbrief` run
//!   in the read loop, one at a time, and their result rides on the blocks
//!   as `last`. A gate GSX does not list is `unknown_gate`, one it lists twice
//!   `ambiguous`; nothing runs while GSX is not read or not running. A gate
//!   GSX does not find is asked for by its next identifier, for 6 s at most;
//!   between two tries what GSX said meanwhile goes first. Where the pilot
//!   chooses a gate in GSX it is not asked ([`super::hands`]): that outlives
//!   the socket too, but not GSX, another sim or account.
//! - The local log has why GSX stopped and what was last sent to it, every
//!   try of a gate, what became of a SimBrief reload, what GSX waits for and
//!   says, its bills, and what the aircraft weighs loaded and at the push.
//! - Parked at a gate, with everything quiet for 20 s, the read loop asks GSX
//!   for that same gate once and posts what it answered ([`super::gate_probe`]):
//!   it runs as one thing at a time, so an EFB command meanwhile is `busy`,
//!   and its answers are never `last`.

use std::collections::HashSet;
use std::convert::Infallible;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, Instant};

use super::billing::Told;
use super::block::{block, gate_list, parkings, CmdResult, Emitter, GateList, GsxBlock, GsxParkings, Kept};
use super::client::GsxClient;
use super::commands::{
    brief, parse_cmd, plan, refused, reload_simbrief, select, select_args, Cmd, Plan, Try, ALREADY_SELECTED, BUSY,
    GATE_SELECT, LOG_GATE, LOG_VALUE, NOT_FOUND, NOT_READING, UNKNOWN_GATE,
};
use super::detect::{classify, GsxCode, Hello};
use super::gate_probe::{self, Hold, Parked, Probes, Report, Tried};
use super::hands::{Hands, STANDS};
use super::latch::Latch;
use super::message::{Messages, Shown};
use super::msg::Msg;
use super::parked::{Spot, GAP};
use super::receipt::{Added, Bills, GsxBill, Receipt};
use super::state::GsxState;
use super::timeline::{Moments, Timeline};
use super::waits::{Said, Waits};
use crate::api::{ApiClient, ApiError};
use crate::config::{credential_fingerprint, load_gsx_posted, save_gsx_posted, GsxPosted};
use crate::frame::{Frame, SimKind};
use crate::sim::{SimExtras, SimState};

/// The health object's schema version.
pub const HEALTH_SCHEMA: u8 = 1;
/// The longest `Retry-After` honoured from the GSX route.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(600);
/// Commands queued for the read loop; it drains them even while busy.
const READER_QUEUE: usize = 4;
/// A gate or SimBrief command that waited longer than this since the relay
/// delivered it is dropped, not run late.
const MAX_CMD_AGE: Duration = Duration::from_secs(10);

/// How long after its first try a gate may be asked for another way. With the
/// last try's own timeouts (3 s to send, 3 s to answer) a gate takes 12 s at
/// most, 22 s with the wait before it; SkyNexus waits 30 s.
const TRY_AGAIN_FOR: Duration = Duration::from_secs(6);
/// Messages read between two tries of a gate, at most.
const HEAR_MAX: usize = 1_000;

/// While GSX runs but has not sent everything, a snapshot is asked for again
/// this often, at most [`MAX_POLLS`] times.
const POLL_EVERY: Duration = Duration::from_secs(10);
const MAX_POLLS: u8 = 6;
/// After a dropped socket a port that refuses is dialled on the redial wait
/// this long, then every [`GsxTiming::detect_every`].
const REDIAL_FOR: Duration = Duration::from_secs(120);
/// After GSX said it restarts its port may be closed for this long.
const RESTARTS_FOR: Duration = Duration::from_secs(90);
/// While only [`Hands`] keep the gate probe off, it looks again this often:
/// hands come back on by time, without a message.
const PROBE_RECHECK: Duration = Duration::from_secs(5);
/// MSFS without a flight (its menus, a stall) keeps what got done for this
/// long.
const MSFS_AWAY: Duration = Duration::from_secs(5 * 60);
/// And one whose connection is lost this long, until a flight is loaded
/// again: an MSFS that crashed and came back at the same gate is not ready.
const MSFS_LOST: Duration = Duration::from_secs(90);

/// The time now in epoch ms, for the times on the block.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// What the frame builder puts on the next frames: the block, GSX's gate list
/// for its airport and its receipts.
#[derive(Debug, Clone, PartialEq)]
pub struct GsxFeed {
    pub block: GsxBlock,
    pub parkings: Option<GsxParkings>,
    pub bills: Vec<GsxBill>,
}

/// How the runner finds GSX: installed on this PC, and the Remote API port.
#[derive(Clone)]
pub struct GsxProbe {
    pub installed: Arc<dyn Fn() -> bool + Send + Sync>,
    pub port: Arc<dyn Fn() -> u16 + Send + Sync>,
}

impl GsxProbe {
    /// The ini and registry of this PC, and the port in the ini.
    pub fn system() -> Self {
        GsxProbe {
            installed: Arc::new(super::detect::installed_here),
            port: Arc::new(|| super::port::remote_port(&super::port::ini_path())),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct GsxTiming {
    /// Between detections while MSFS is connected.
    pub detect_every: Duration,
    /// After MSFS connected, `GSX_NOT_RUNNING` and `GSX_NO_API` wait this
    /// long before they are posted.
    pub settle: Duration,
    /// A change between `GSX_NOT_RUNNING` and `GSX_OK` is posted only after
    /// it held this long.
    pub flip_hold: Duration,
    /// After the GSX socket dropped, before the next detection; doubles
    /// on every drop up to `reconnect_max`.
    pub reconnect_after: Duration,
    pub reconnect_max: Duration,
    /// A session that lasted this long resets the reconnect wait.
    pub stable_after: Duration,
    /// After a failed health post, before the same health is posted again;
    /// doubles on every failure up to `post_backoff_max`.
    pub post_backoff: Duration,
    pub post_backoff_max: Duration,
    /// How long GSX names a gate before the aircraft is parked there.
    pub gate_stands: Duration,
    /// How long the gate probe's conditions hold before it runs, and the wait
    /// before its post is sent once more.
    pub probe_hold: Duration,
    pub probe_retry: Duration,
}

impl Default for GsxTiming {
    fn default() -> Self {
        GsxTiming {
            detect_every: Duration::from_secs(30),
            settle: Duration::from_secs(90),
            flip_hold: Duration::from_secs(5),
            reconnect_after: Duration::from_secs(2),
            reconnect_max: Duration::from_secs(30),
            stable_after: Duration::from_secs(60),
            post_backoff: Duration::from_secs(30),
            post_backoff_max: Duration::from_secs(30 * 60),
            gate_stands: STANDS,
            probe_hold: gate_probe::HOLD,
            probe_retry: gate_probe::RETRY,
        }
    }
}

/// The simulator as the runner sees it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SimLink {
    /// The connected sim with a flight loaded; None otherwise.
    pub kind: Option<SimKind>,
    /// Since when the connection to the sim is lost. Stays when it comes back
    /// without a flight: an MSFS that crashed starts in its menus.
    pub lost: Option<Instant>,
}

impl SimLink {
    pub fn flying(kind: SimKind) -> SimLink {
        SimLink {
            kind: Some(kind),
            lost: None,
        }
    }

    /// The link after the sim driver said `s` at `now`.
    pub fn after(self, s: &SimState, now: Instant) -> SimLink {
        match s {
            SimState::Connected { kind, .. } => SimLink::flying(*kind),
            SimState::NoFlight { .. } => SimLink {
                kind: None,
                lost: self.lost,
            },
            SimState::Searching | SimState::Unavailable { .. } | SimState::Finished => SimLink {
                kind: None,
                lost: self.lost.or(Some(now)),
            },
        }
    }
}

/// What the aircraft weighs in the sim, in kg.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Weight {
    pub gross: Option<f64>,
    pub fuel: Option<f64>,
}

pub struct GsxRunnerCfg {
    /// The connector credential; None while signed out.
    pub credential: watch::Receiver<Option<String>>,
    /// `(features.gsx, features.gsxRead)` of every ticket; None until the
    /// first ticket (and again after sign-out).
    pub features: watch::Receiver<Option<(bool, bool)>>,
    /// The tray's "Read GSX".
    pub tray: watch::Receiver<bool>,
    pub sim: watch::Receiver<SimLink>,
    /// Whether the aircraft is on the ground, for the log; None without frames.
    pub on_ground: watch::Receiver<Option<bool>>,
    /// What the aircraft weighs, for the log; nothing without frames.
    pub weight: watch::Receiver<Weight>,
    /// GSX L:vars from MSFS.
    pub extras: watch::Receiver<SimExtras>,
    pub probe: GsxProbe,
    /// Where the last posted health is kept; None keeps it in memory only.
    pub posted_file: Option<PathBuf>,
    pub timing: GsxTiming,
    /// The relay's `cmd` messages, unparsed, with the time each arrived.
    pub cmds: mpsc::Receiver<(Instant, Value)>,
    pub clock: Clock,
}

fn code_str(c: GsxCode) -> &'static str {
    match c {
        GsxCode::NotInstalled => "GSX_NOT_INSTALLED",
        GsxCode::NotRunning => "GSX_NOT_RUNNING",
        GsxCode::NoApi => "GSX_NO_API",
        GsxCode::Auth => "GSX_AUTH",
        GsxCode::Ok => "GSX_OK",
    }
}

/// The POST body.
fn body(p: &GsxPosted) -> Value {
    json!({ "health": {
        "code": code_str(p.code),
        "connectorVersion": p.version,
        "schema": HEALTH_SCHEMA,
        "reading": p.reading,
    }})
}

fn publish(out: &watch::Sender<Option<GsxFeed>>, v: Option<GsxFeed>) {
    out.send_if_modified(|cur| {
        let changed = *cur != v;
        *cur = v;
        changed
    });
}

/// What the runner hands the read loop.
enum ToReader {
    /// Run this on GSX; the relay delivered it at the `Instant`.
    Run(String, Cmd, Instant),
    /// Put this result on the blocks (a `gsx.read` the runner handled).
    Show(CmdResult),
}

/// The read loop's task; dropping it aborts the loop (and closes the socket).
struct Reader {
    task: JoinHandle<()>,
    /// Whether GSX runs, as the socket last said.
    running: watch::Receiver<bool>,
    started: Instant,
    cmds: mpsc::Sender<ToReader>,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Stops the read loop and waits until it is gone, so a block it was
/// publishing cannot land after the `None` that follows.
async fn stop(reader: &mut Option<Reader>) {
    if let Some(mut r) = reader.take() {
        // A finished task may have been awaited already (`reader_event`).
        if !r.task.is_finished() {
            r.task.abort();
            let _ = (&mut r.task).await;
        }
    }
}

/// Stops reading and clears the feed.
async fn stop_reading(reader: &mut Option<Reader>, out: &watch::Sender<Option<GsxFeed>>) {
    stop(reader).await;
    publish(out, None);
}

/// Resolves when the read loop ended by itself (the socket dropped), or GSX
/// started or stopped.
async fn reader_event(reader: &mut Option<Reader>) -> Wake {
    let Some(r) = reader else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = &mut r.task => return Wake::ReaderEnded,
        c = r.running.changed() => if c.is_ok() { return Wake::Other },
    }
    // The loop let go of the watch: it is ending.
    let _ = (&mut r.task).await;
    Wake::ReaderEnded
}

/// What it holds, also after a panic elsewhere: plain values only.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the read loop must send GSX after a message or a timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    Nothing,
    StateGet,
    Subscribe,
    /// Nothing: GSX no longer lets us read. The runner looks again.
    End,
}

/// What GSX's words about the plan are about.
fn what_differs(error: &str) -> &'static str {
    match error {
        e if e.starts_with("SimBrief aircraft") => "aircraft",
        e if e.contains("flight plan from") => "airports",
        _ => "other",
    }
}

/// What the runner gives every read loop.
struct Reading {
    on_ground: watch::Receiver<Option<bool>>,
    weight: watch::Receiver<Weight>,
    extras: watch::Receiver<SimExtras>,
    out: watch::Sender<Option<GsxFeed>>,
    latch: Arc<Mutex<Latch>>,
    waits: Arc<Mutex<Waits>>,
    messages: Arc<Mutex<Messages>>,
    bills: Arc<Mutex<Bills>>,
    hands: Arc<Mutex<Hands>>,
    /// When GSX last said that it restarts.
    restart: Arc<Mutex<Option<Instant>>>,
    clock: Clock,
    /// What the gate probe did in this run, where its bodies go to be posted,
    /// and how long its conditions hold first.
    probes: Arc<Mutex<Probes>>,
    probe_out: mpsc::Sender<Value>,
    probe_hold: Duration,
}

/// One connection that is read: the state GSX sent on it and when to ask
/// again. Sends nothing itself.
struct Session {
    cfg: Reading,
    running: watch::Sender<bool>,
    state: GsxState,
    last: Option<CmdResult>,
    timeline: Timeline,
    moments: Moments,
    /// The gate the log last said GSX has.
    gate: Option<String>,
    /// What the log last said of GSX's SimBrief plan.
    simbrief: Option<(Option<String>, Option<u64>)>,
    /// The last of its errors in the log.
    plan_err: Option<String>,
    /// Airports whose gate list is too big, already in the log.
    too_big: HashSet<String>,
    polls_left: u8,
    next_poll: Option<Instant>,
    /// What [`Hands`] calls this connection.
    socket: u64,
    /// GSX's `state`, `parking` key and `menuShown`, and since when the gate
    /// probe could run; when to look again while only hands keep it off.
    spot: Spot,
    hold: Hold,
    recheck: Option<Instant>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let now = Instant::now();
        lock(&self.cfg.waits).pause(now);
        lock(&self.cfg.messages).pause(now);
        lock(&self.cfg.hands).disconnected(self.socket, now);
    }
}

impl Session {
    fn new(cfg: Reading, running: watch::Sender<bool>) -> Self {
        let mut s = Session {
            cfg,
            running,
            state: GsxState::default(),
            last: None,
            timeline: Timeline::default(),
            moments: Moments::default(),
            gate: None,
            simbrief: None,
            plan_err: None,
            too_big: HashSet::new(),
            polls_left: 0,
            next_poll: None,
            socket: 0,
            spot: Spot::default(),
            hold: Hold::default(),
            recheck: None,
        };
        lock(&s.cfg.latch).pause();
        s.socket = lock(&s.cfg.hands).connected(s.runs());
        if s.runs() {
            s.expect_data();
        } else {
            lock(&s.cfg.messages).stopped();
            lock(&s.cfg.bills).stopped(Instant::now());
        }
        s
    }

    fn runs(&self) -> bool {
        *self.running.borrow()
    }

    fn expect_data(&mut self) {
        self.polls_left = MAX_POLLS;
        self.next_poll = (!self.state.complete()).then(|| Instant::now() + POLL_EVERY);
    }

    /// `why`: what said so.
    fn set_running(&mut self, on: bool, why: &str) {
        let changed = self.running.send_if_modified(|r| std::mem::replace(r, on) != on);
        if changed {
            log::info!("gsx: GSX {} ({why})", if on { "runs" } else { "stopped" });
        }
        if on {
            self.expect_data();
        } else {
            self.state.clear();
            self.spot.forget();
            self.moments = Moments::default();
            self.next_poll = None;
            lock(&self.cfg.latch).pause();
            lock(&self.cfg.waits).pause(Instant::now());
            lock(&self.cfg.messages).stopped();
            lock(&self.cfg.bills).stopped(Instant::now());
            lock(&self.cfg.hands).stopped();
        }
    }

    fn on_msg(&mut self, msg: Msg) -> Ask {
        match msg {
            Msg::Hello(h) => {
                // GSX starts over: what it said of the aircraft no longer counts.
                self.spot.forget();
                let Some(on) = h.open() else { return Ask::End };
                self.set_running(on, "hello");
                if on {
                    return Ask::Subscribe;
                }
            }
            Msg::Engine { on, restarting } => {
                let why = ["engine event", "engine event, restarting"][usize::from(restarting)];
                if restarting {
                    *lock(&self.cfg.restart) = Some(Instant::now());
                }
                self.spot.forget();
                self.set_running(on, why);
                if on {
                    return Ask::StateGet;
                }
            }
            Msg::Update(mut u) => {
                let menu = u.menu.take();
                let receipt = u.receipt.take();
                let message = u.message.take();
                if let Some(spot) = u.spot.take() {
                    self.spot.apply(*spot);
                }
                let (plan_sent, gate_sent) = (u.simbrief.is_some(), u.handler.is_some());
                self.state.apply(u);
                if plan_sent {
                    self.log_simbrief();
                }
                if gate_sent {
                    self.log_gate();
                }
                lock(&self.cfg.messages).at(self.state.airport());
                if let Some(m) = message {
                    self.on_message(m);
                }
                if let Some(r) = receipt {
                    self.on_receipt(r);
                }
                let now = Instant::now();
                let off = lock(&self.cfg.hands).look(&self.state, gate_sent, menu.as_ref(), now);
                if let (Some(why), Some(apt)) = (off, self.state.airport()) {
                    log::info!("gsx: hands off at {apt}: {why}");
                }
                if self.state.complete() {
                    self.next_poll = None;
                }
            }
            Msg::Other => {}
        }
        Ask::Nothing
    }

    /// Why GSX is not asked for a gate now, if so.
    fn hands_off(&self) -> Option<&'static str> {
        lock(&self.cfg.hands).off(Instant::now())
    }

    /// What GSX shows from now on, or nothing. Only a text that asks for
    /// something is in the log.
    fn on_message(&self, m: Option<Box<Shown>>) {
        let (now, epoch_ms) = (Instant::now(), (self.cfg.clock)());
        let new = lock(&self.cfg.messages).observe(m, now, epoch_ms);
        if let Some(text) = new {
            log::info!("gsx: GSX says: \"{text}\"");
        }
    }

    /// Keeps a receipt that is new. The log has what it is for and the
    /// amount, and nothing of one that is not understood.
    fn on_receipt(&mut self, r: Receipt) {
        let r = match r {
            Receipt::Read(r) => r,
            Receipt::Unread(key) => {
                if lock(&self.cfg.bills).unread(key) {
                    log::info!("gsx: a receipt that is not understood");
                }
                return;
            }
        };
        let (kind, currency) = (brief(&json!(r.kind), LOG_VALUE), brief(&json!(r.currency), LOG_VALUE));
        let amount = r.milli as f64 / 1_000.0;
        let added = lock(&self.cfg.bills).add(*r, self.state.airport(), (self.cfg.clock)());
        match added {
            Added::New => log::info!("gsx: receipt {kind}, {amount:.2} {currency}"),
            Added::Nowhere => log::info!("gsx: receipt {kind} not kept: GSX has no airport"),
            Added::Same => {}
        }
    }

    /// GSX's gate in the log, when it changed.
    fn log_gate(&mut self) {
        let now = self.state.gate();
        if self.gate.as_deref() != now {
            let name = now.map_or("none".into(), |g| brief(&json!(g), LOG_VALUE));
            log::info!("gsx: GSX's gate: {name}");
            self.gate = now.map(str::to_string);
        }
    }

    /// GSX's SimBrief plan in the log, when it changed. Of why GSX does not
    /// take it only what differs: the text names a flight.
    fn log_simbrief(&mut self) {
        let error = self.state.simbrief().and_then(|s| s.error.clone());
        if error.is_some() && error != self.plan_err {
            log::info!("gsx: another plan ({})", what_differs(error.as_deref().unwrap_or("")));
            self.plan_err = error;
        }
        let now = self.state.simbrief().map(|s| (s.status.clone(), s.gen));
        if self.simbrief == now {
            return;
        }
        match &now {
            Some((status, gen)) => {
                let gen = gen.map_or("-".into(), |g| g.to_string());
                let status = brief(&json!(status), LOG_VALUE);
                log::info!("gsx: simbrief gen {gen}, status {status}");
            }
            None => log::info!("gsx: simbrief gone"),
        }
        self.simbrief = now;
    }

    /// There is a block to send.
    fn shows(&self) -> bool {
        self.runs() && self.state.has_data()
    }

    /// The next moment something has to happen without a message. What only
    /// [`Session::publish`] moves on counts only while it has a block.
    /// `probe`: the gate probe's times count too (not while a command waits:
    /// it goes first).
    fn deadline(&self, probe: bool) -> Option<Instant> {
        let latch = lock(&self.cfg.latch).deadline().filter(|_| self.shows());
        let line = self.timeline.deadline().filter(|_| self.shows());
        let waits = lock(&self.cfg.waits).deadline().filter(|_| self.shows());
        let message = lock(&self.cfg.messages).deadline().filter(|_| self.shows());
        // Also while GSX does not run.
        let bills = lock(&self.cfg.bills).deadline();
        let (hold, recheck) = match probe {
            true => (self.hold.due(self.cfg.probe_hold), self.recheck),
            false => (None, None),
        };
        [self.next_poll, latch, line, waits, message, bills, hold, recheck]
            .into_iter()
            .flatten()
            .min()
    }

    fn on_timer(&mut self) -> Ask {
        let now = Instant::now();
        let told = lock(&self.cfg.bills).due(now);
        self.log_bills(told);
        if self.next_poll.is_some_and(|t| now >= t) {
            self.polls_left = self.polls_left.saturating_sub(1);
            self.next_poll = (self.polls_left > 0).then(|| now + POLL_EVERY);
            return Ask::StateGet;
        }
        Ask::Nothing
    }

    /// Lets what is kept of GSX see the state.
    fn observe(&mut self) {
        if !self.shows() {
            return;
        }
        let (now, epoch_ms) = (Instant::now(), (self.cfg.clock)());
        {
            let fluid = self.cfg.extras.borrow().deicing_type;
            let mut latch = lock(&self.cfg.latch);
            let before = latch.deice();
            latch.observe(&self.state, now, epoch_ms, fluid);
            if let Some(d) = latch.deice().filter(|d| before.as_ref() != Some(d)) {
                let fluid = d.kind.map_or("unknown".into(), |k| k.to_string());
                log::info!("gsx: de-iced, fluid type {fluid}");
            }
        }
        let news = lock(&self.cfg.waits).observe(&self.state, now, epoch_ms);
        for n in news {
            match n {
                Said::New { id, t } => log::info!("gsx: {id} waits for the pilot: \"{t}\""),
                Said::Over { id, secs } => log::info!("gsx: {id} no longer waits ({secs} s)"),
            }
        }
        for what in self.moments.observe(&self.state) {
            let kg = |w: Option<f64>| w.map_or("unknown".into(), |w| format!("{w:.0} kg"));
            let Weight { gross, fuel } = *self.cfg.weight.borrow();
            log::info!("gsx: {what}, gross weight {}, fuel {}", kg(gross), kg(fuel));
        }
        let told = lock(&self.cfg.bills).observe(&self.state, now, epoch_ms);
        self.log_bills(told);
    }

    /// The amounts of the bills GSX is making, when they are news.
    fn log_bills(&self, told: Vec<Told>) {
        for t in told {
            match t {
                Told::Amount { k, cur, cents } => {
                    let kind = brief(&json!(k), LOG_VALUE);
                    log::info!("gsx: bill {kind}, {:.2} \"{cur}\"", cents as f64 / 100.0);
                }
                Told::TooMany => log::info!("gsx: more bills than are kept; no new ones in this turnaround"),
            }
        }
    }

    /// Where the aircraft is, for the log.
    fn ground(&self) -> &'static str {
        match *self.cfg.on_ground.borrow() {
            Some(true) => "on the ground",
            Some(false) => "in the air",
            None => "ground unknown",
        }
    }

    /// Puts the state on the frames, or nothing while GSX does not run or
    /// has not said anything yet.
    fn publish(&mut self) {
        if !self.shows() {
            publish(&self.cfg.out, None);
            return;
        }
        let now = Instant::now();
        self.observe();
        // One lock at a time: two in one expression would both be held.
        let waits = lock(&self.cfg.waits).now();
        let msg = lock(&self.cfg.messages).now(now);
        let kept = {
            let latch = lock(&self.cfg.latch);
            Kept {
                done: latch.done(),
                waits,
                deice: latch.deice(),
                msg,
            }
        };
        let block = block(&self.state, &self.cfg.extras.borrow(), self.last.clone(), &kept);
        if let Some(line) = self.timeline.line(&block, now) {
            log::info!("{line}");
        }
        let parkings = match gate_list(&self.state) {
            GateList::List(p) => Some(p),
            GateList::Nothing => None,
            GateList::TooBig { apt, names } => {
                if self.too_big.insert(apt) {
                    log::info!("gsx: no gate list for this airport: {names} gates are too many");
                }
                None
            }
        };
        let bills = lock(&self.cfg.bills).list().to_vec();
        publish(&self.cfg.out, Some(GsxFeed { block, parkings, bills }));
    }

    /// The command to run on GSX; None when it was refused (`last` says so).
    fn accept(&mut self, id: String, cmd: Cmd, at: Instant) -> Option<(String, Cmd)> {
        let verb = cmd.verb();
        if at.elapsed() > MAX_CMD_AGE {
            log::info!("gsx: {verb} dropped; it waited {} s", at.elapsed().as_secs());
            return None;
        }
        if !self.runs() {
            log::info!("gsx: {verb} not run ({NOT_READING}): GSX does not run");
            self.last = Some(refused(id, NOT_READING));
            return None;
        }
        Some((id, cmd))
    }

    /// Whether GSX is parked as the gate probe needs it ([`gate_probe::look`]).
    /// `fresh`: also that this gate was not probed in this run, and that
    /// probing is not over; asked first, so a gate probed costs nothing.
    fn probe_look(&self, fresh: bool) -> Result<Parked, &'static str> {
        self.probe_look_by(fresh, self.hands_off())
    }

    fn probe_look_by(&self, fresh: bool, hands_off: Option<&'static str>) -> Result<Parked, &'static str> {
        let probes = &self.cfg.probes;
        let may = |a: &str, g: &str| !fresh || lock(probes).may(a, g);
        gate_probe::look(&self.state, &self.spot, self.runs(), hands_off, &may)
    }

    /// Looks whether the gate probe may run, and whether that held long
    /// enough: once per airport and gate, and not after the route said no.
    fn probe_due(&mut self, now: Instant) -> bool {
        let look = self.probe_look(true);
        let key = look.as_ref().ok();
        self.hold.see(key.map(|p| (p.airport.as_str(), p.gate.as_str())), now);
        let only_hands = look.is_err() && self.hands_off().is_some() && self.probe_look_by(true, None).is_ok();
        self.recheck = only_hands.then(|| now + PROBE_RECHECK);
        self.hold.due(self.cfg.probe_hold).is_some_and(|at| now >= at)
    }

    /// How GSX is asked for `gate` now. Only a gate on GSX's own list for its
    /// airport is.
    fn plan(&self, gate: &str) -> Result<Plan, &'static str> {
        let shown = parkings(&self.state).map(|p| p.names);
        let h = self.state.handler().ok_or(UNKNOWN_GATE)?;
        plan(gate, shown.as_deref(), &h.parkings, &h.bgl)
    }
}

async fn sleep_until_some(at: Option<Instant>) {
    match at {
        Some(t) => sleep_until(t).await,
        None => std::future::pending().await,
    }
}

/// Why a read loop ends.
enum Over {
    /// The runner let go of this session.
    LetGo,
    /// GSX ended it: how, for the log.
    Ended(String),
}

fn socket_gone(client: &GsxClient) -> Over {
    Over::Ended(format!("socket: {}", client.gone()))
}

async fn ask(client: &mut GsxClient, what: Ask) -> Result<(), Over> {
    let sent = match what {
        Ask::Nothing => return Ok(()),
        Ask::StateGet => client.state_get().await,
        Ask::Subscribe => client.subscribe().await,
        Ask::End => return Err(Over::Ended("hello: it can no longer be read".into())),
    };
    sent.map_err(|e| Over::Ended(format!("socket: cannot send ({e})")))
}

/// Takes a message, what got done with it too (more may come before the next
/// block is published); a GSX that stops with it is in the log with what was sent
/// before that.
fn take(client: &GsxClient, s: &mut Session, msg: Msg) -> Ask {
    let ran = s.runs();
    let what = s.on_msg(msg);
    s.observe();
    if ran && !s.runs() {
        log::info!("gsx: last sent to GSX: {}", client.last_sent());
    }
    what
}

/// Reads one GSX session into a fresh state and publishes the feed after
/// every message (and every L:var change). Runs the runner's commands one at
/// a time; one that comes while another waits for GSX is `busy`. The latest
/// result rides on every block as `last`. Clears the feed when the socket
/// closes.
async fn read_loop(mut client: GsxClient, mut s: Session, mut cmds: mpsc::Receiver<ToReader>) {
    let Err(over) = read_on(&mut client, &mut s, &mut cmds).await;
    if let Over::Ended(why) = over {
        if s.runs() {
            log::info!("gsx: GSX stopped ({why})");
            log::info!("gsx: last sent to GSX: {}", client.last_sent());
        } else {
            log::info!("gsx: the socket is done ({why})");
        }
    }
    lock(&s.cfg.latch).pause();
    publish(&s.cfg.out, None);
}

async fn read_on(
    client: &mut GsxClient,
    s: &mut Session,
    cmds: &mut mpsc::Receiver<ToReader>,
) -> Result<Infallible, Over> {
    // Only a session that is read subscribes. A GSX that drops here ends
    // the loop like any dropped socket, so the runner redials it with backoff.
    let mut todo = Ask::Subscribe;
    loop {
        ask(client, todo).await?;
        todo = Ask::Nothing;
        let deadline = s.deadline(cmds.is_empty());
        tokio::select! {
            // What GSX already said goes first, so no command runs on a GSX
            // that said it stopped.
            biased;
            msg = client.next() => {
                let Some(msg) = msg else { return Err(socket_gone(client)) };
                todo = take(client, s, msg);
            }
            r = s.cfg.extras.changed() => r.map_err(|_| Over::LetGo)?,
            _ = sleep_until_some(deadline) => todo = s.on_timer(),
            c = cmds.recv() => match c {
                None => return Err(Over::LetGo),
                Some(ToReader::Show(r)) => s.last = Some(r),
                Some(ToReader::Run(id, cmd, at)) => run_now(client, s, cmds, (id, cmd, at)).await?,
            },
        }
        s.publish();
        // A command that waits goes first: the probe is not started over it.
        if cmds.is_empty() && s.probe_due(Instant::now()) {
            let came = probe_gate(client, s, cmds).await?;
            hear_kept(client, s).await?;
            s.publish();
            // One that came while the probe waited to send ends it, and runs.
            if let Some(c) = came {
                run_now(client, s, cmds, c).await?;
                s.publish();
            }
        }
    }
}

/// An EFB command for GSX, and when the relay delivered it.
type Waiting = (String, Cmd, Instant);

/// Runs an EFB command on GSX now; its result is `last`.
async fn run_now(
    client: &mut GsxClient,
    s: &mut Session,
    cmds: &mut mpsc::Receiver<ToReader>,
    (id, cmd, at): Waiting,
) -> Result<(), Over> {
    if let Some((id, cmd)) = s.accept(id, cmd, at) {
        s.last = Some(run_cmd(client, s, cmds, &id, cmd).await?);
        // Before anything is published or run: GSX may have stopped.
        hear_kept(client, s).await?;
        // A command ran: the gate probe's wait starts over.
        s.hold.clear();
    }
    Ok(())
}

/// Handles what GSX said while a command waited.
async fn hear_kept(client: &mut GsxClient, s: &mut Session) -> Result<(), Over> {
    while let Some(msg) = client.kept() {
        let what = take(client, s, msg);
        ask(client, what).await?;
    }
    Ok(())
}

/// Waits for `run`; a command that comes meanwhile is `busy`.
async fn wait<T>(
    run: impl Future<Output = T>,
    s: &mut Session,
    cmds: &mut mpsc::Receiver<ToReader>,
) -> Result<T, Over> {
    tokio::pin!(run);
    loop {
        tokio::select! {
            biased;
            r = &mut run => return Ok(r),
            c = cmds.recv() => busy(s, c)?,
        }
    }
}

/// Runs one command on GSX.
async fn run_cmd(
    client: &mut GsxClient,
    s: &mut Session,
    cmds: &mut mpsc::Receiver<ToReader>,
    id: &str,
    cmd: Cmd,
) -> Result<CmdResult, Over> {
    match cmd {
        Cmd::Gate(gate) => ask_gate(client, s, cmds, id, &gate).await,
        Cmd::Simbrief => wait(reload_simbrief(client, id), s, cmds).await,
        // The runner handled it; GSX never sees it.
        Cmd::Read(_) => Ok(CmdResult {
            id: id.to_string(),
            ok: true,
            code: None,
        }),
    }
}

/// Asks GSX for `gate` by one identifier after the other, the next only when
/// GSX did not find the one before. What GSX said meanwhile goes first: no
/// try on a GSX that stopped or is at another airport, none where the pilot
/// chooses a gate ([`Hands`]), and none by a value that is not unique any more.
async fn ask_gate(
    client: &mut GsxClient,
    s: &mut Session,
    cmds: &mut mpsc::Receiver<ToReader>,
    id: &str,
    gate: &str,
) -> Result<CmdResult, Over> {
    let asked = {
        let (name, apt) = (brief(&json!(gate), LOG_VALUE), s.state.airport().unwrap_or("-"));
        format!("gsx.gate {name} at {apt}, {}", s.ground())
    };
    if let Some(why) = s.hands_off() {
        log::info!("gsx: {asked}: GSX not asked ({ALREADY_SELECTED}): {why}");
        return Ok(refused(id.to_string(), ALREADY_SELECTED));
    }
    let first = match s.plan(gate) {
        Ok(p) => p,
        Err(code) => {
            log::info!("gsx: {asked}: GSX not asked ({code})");
            return Ok(refused(id.to_string(), code));
        }
    };
    let n = s.state.parkings().len();
    log::info!("gsx: {asked}: {n} parkings{}", first.unused_text());
    let (started, airport) = (Instant::now(), s.state.airport().map(str::to_string));
    let mut tries = first.tries;
    let mut tried: Vec<Try> = vec![];
    let mut last = refused(id.to_string(), NOT_FOUND);
    while let Some(t) = tries.into_iter().find(|t| !tried.contains(t)) {
        last = wait(select(client, id, gate, &t, s.ground()), s, cmds).await?;
        tried.push(t);
        if last.ok {
            let p = s.state.parkings().iter().find(|p| p.is_called(gate));
            if let (Some(apt), Some(p)) = (&airport, p) {
                lock(&s.cfg.hands).answered_ok(apt, p);
            }
        }
        if last.code.as_deref() != Some(NOT_FOUND) {
            break;
        }
        hear(client, s).await?;
        if !s.runs() {
            return Ok(refused(id.to_string(), NOT_READING));
        }
        if s.state.airport() != airport.as_deref() {
            log::info!("gsx: gsx.gate: not tried again, GSX is at another airport");
            break;
        }
        if let Some(why) = s.hands_off() {
            log::info!("gsx: gsx.gate: not tried again, {why}");
            return Ok(refused(id.to_string(), ALREADY_SELECTED));
        }
        if started.elapsed() >= TRY_AGAIN_FOR {
            log::info!("gsx: gsx.gate: not tried again, GSX answers too slowly");
            break;
        }
        tries = s.plan(gate).map_or_else(|_| vec![], |p| p.tries);
    }
    Ok(last)
}

/// The gate probe ([`gate_probe`]) for the gate the aircraft is parked at:
/// one line in the log and a body for the post when anything was sent. A
/// socket that fails meanwhile ends the read loop after that. An EFB command
/// that comes while it waits to send ends it, and is handed back to be run.
async fn probe_gate(
    client: &mut GsxClient,
    s: &mut Session,
    cmds: &mut mpsc::Receiver<ToReader>,
) -> Result<Option<Waiting>, Over> {
    s.hold.clear();
    let Ok(first) = s.probe_look(true) else { return Ok(None) };
    let mut r = Report {
        airport: first.airport.clone(),
        gate: first.gate.clone(),
        ui: first.ui.clone(),
        parkings: s.state.parkings().len(),
        profile: gate_probe::profile(s.state.parkings()),
        tries: vec![],
        found: None,
        stopped: None,
    };
    let over = probe_tries(client, s, cmds, &first, &mut r).await;
    if r.tries.is_empty() {
        let why = r.stopped.unwrap_or("-");
        log::info!("gsx: gate probe at {} not sent: {why}", r.airport);
    } else {
        log::info!("{}", gate_probe::line(&r));
        let body = gate_probe::body(&r, env!("CARGO_PKG_VERSION"));
        if s.cfg.probe_out.try_send(body).is_err() {
            log::info!("gsx: the gate probe is not posted: too many are waiting to be posted");
        }
    }
    over
}

/// Asks GSX for the parked gate by one identifier after the other, at least
/// [`GAP`] after anything sent before, while it does not find it. Right
/// before every message what GSX said is heard and everything looked at
/// again; what broke stops it, as does an EFB command (handed back).
async fn probe_tries(
    client: &mut GsxClient,
    s: &mut Session,
    cmds: &mut mpsc::Receiver<ToReader>,
    first: &Parked,
    r: &mut Report,
) -> Result<Option<Waiting>, Over> {
    for t in &first.tries {
        if let Some(c) = gap(client, s, cmds).await? {
            r.stopped = Some("an EFB command came");
            return Ok(Some(c));
        }
        match s.probe_look(false) {
            Ok(p) if p.airport == first.airport && p.gate == first.gate && p.tries.contains(t) => {}
            Ok(_) => {
                r.stopped = Some("the gate or what it is asked by is another");
                return Ok(None);
            }
            Err(why) => {
                r.stopped = Some(why);
                return Ok(None);
            }
        }
        if r.tries.is_empty() {
            lock(&s.cfg.probes).start(&first.airport, &first.gate);
        }
        let answer = wait(client.command(GATE_SELECT, select_args(&t.value)), s, cmds).await?;
        let code = gate_probe::code_of(&answer);
        r.tries.push(Tried {
            field: t.field,
            value: t.value.clone(),
            code: code.clone(),
        });
        if code == gate_probe::OK {
            let v = brief(&t.value, LOG_VALUE);
            let took = answer.as_ref().ok().and_then(|a| a.raw.pointer("/payload/gate"));
            let took = brief(took.unwrap_or(&Value::Null), LOG_GATE);
            log::info!(
                "gsx: gate probe: GSX answered ok to {} {v} at {}: it prepared a gate although the aircraft \
                 is parked there; GSX took {took}; the probe stops",
                t.field,
                first.airport
            );
            return Ok(None);
        }
        if !gate_probe::goes_on(&code) {
            r.found = answer.ok().and_then(|a| gate_probe::found(&code, &a.raw));
            return Ok(None);
        }
    }
    Ok(None)
}

/// Waits until [`GAP`] passed since anything was sent to GSX, reading what
/// GSX says meanwhile, and hears what is left; waits again when what it said
/// made the loop send something. An EFB command that comes meanwhile, or
/// waits at the end, is handed back: the probe ends and it runs.
async fn gap(
    client: &mut GsxClient,
    s: &mut Session,
    cmds: &mut mpsc::Receiver<ToReader>,
) -> Result<Option<Waiting>, Over> {
    loop {
        let Some(at) = client.sent_at().map(|t| t + GAP).filter(|at| Instant::now() < *at) else {
            let before = client.sent_at();
            hear(client, s).await?;
            if client.sent_at() != before {
                continue;
            }
            return match cmds.try_recv() {
                Ok(c) => Ok(handed(s, c)),
                Err(mpsc::error::TryRecvError::Empty) => Ok(None),
                Err(mpsc::error::TryRecvError::Disconnected) => Err(Over::LetGo),
            };
        };
        tokio::select! {
            biased;
            msg = client.next() => {
                let Some(msg) = msg else { return Err(socket_gone(client)) };
                let what = take(client, s, msg);
                ask(client, what).await?;
                s.publish();
            }
            c = cmds.recv() => {
                if let Some(c) = handed(s, c.ok_or(Over::LetGo)?) {
                    return Ok(Some(c));
                }
            }
            _ = sleep_until(at) => {}
        }
    }
}

/// What came for the read loop while the probe waits to send: a command to
/// run is handed back, a `gsx.read` result goes on the blocks.
fn handed(s: &mut Session, c: ToReader) -> Option<Waiting> {
    match c {
        ToReader::Run(id, cmd, at) => Some((id, cmd, at)),
        ToReader::Show(r) => {
            s.last = Some(r);
            s.publish();
            None
        }
    }
}

/// A command for the read loop while it does something else: `busy`.
fn busy(s: &mut Session, c: Option<ToReader>) -> Result<(), Over> {
    match c.ok_or(Over::LetGo)? {
        ToReader::Run(id, ..) => s.last = Some(refused(id, BUSY)),
        ToReader::Show(r) => s.last = Some(r),
    }
    s.publish();
    Ok(())
}

/// Handles what GSX has said until now.
async fn hear(client: &mut GsxClient, s: &mut Session) -> Result<(), Over> {
    for _ in 0..HEAR_MAX {
        let msg = match client.ready().await {
            Ok(Some(msg)) => msg,
            Ok(None) => break,
            Err(_) => return Err(socket_gone(client)),
        };
        let what = take(client, s, msg);
        ask(client, what).await?;
    }
    Ok(())
}

/// Hands the `gsx.read` result to the read loop; kept until there is one.
fn deliver(pending: &mut Option<CmdResult>, reader: &Option<Reader>) {
    if let Some(rd) = reader {
        if let Some(r) = pending.take() {
            let _ = rd.cmds.try_send(ToReader::Show(r));
        }
    }
}

/// One relay `cmd` that arrived at `at`. A `gsx.read` sets the read
/// switch until the next ticket and returns true when that changed it (the
/// runner looks again at once); its ok goes on the blocks as soon as GSX is
/// read. The others go to the read loop; without one they are not run
/// (`not_reading`, which no block carries, so it is only logged).
fn on_cmd(
    (at, v): (Instant, Value),
    reader: &Option<Reader>,
    read_override: &mut Option<bool>,
    pending: &mut Option<CmdResult>,
) -> bool {
    let Some((id, cmd)) = parse_cmd(&v) else {
        log::debug!("gsx: ignoring a command the Connector does not run");
        return false;
    };
    let verb = cmd.verb();
    if let Cmd::Read(on) = cmd {
        *pending = Some(CmdResult {
            id,
            ok: true,
            code: None,
        });
        if *read_override != Some(on) {
            log::info!("gsx: reading switched {} from SkyNexus", if on { "on" } else { "off" });
            *read_override = Some(on);
            return true;
        }
        deliver(pending, reader);
        return false;
    }
    match reader.as_ref().map(|r| r.cmds.try_send(ToReader::Run(id, cmd, at))) {
        Some(Ok(())) => {}
        Some(Err(_)) => log::info!("gsx: {verb} dropped; the read loop is not taking commands"),
        None => log::info!("gsx: {verb} not run ({NOT_READING})"),
    }
    false
}

/// What a detection found.
struct Found {
    code: GsxCode,
    /// The open client and whether GSX runs.
    client: Option<(GsxClient, bool)>,
    /// Nobody answered on the port.
    refused: bool,
}

/// One detection: the hello only, nothing is sent. With a GSX that can be
/// read, also the open client and whether GSX runs, for the read loop; any
/// other socket is closed with a Close frame. An installed GSX is always
/// dialled: a valid hello wins over `L:FSDT_GSX_COUATL_STARTED`.
async fn probe(p: &GsxProbe, couatl: Option<bool>) -> Found {
    let found = |code, client, refused| Found { code, client, refused };
    if !(p.installed)() {
        return found(GsxCode::NotInstalled, None, false);
    }
    let (client, hello) = match GsxClient::connect((p.port)()).await {
        Ok((c, h)) => (Some(c), h),
        Err(h) => (None, h),
    };
    let (open, refused) = (hello.open(), hello == Hello::Refused);
    let code = classify(true, couatl, hello);
    match (client, open) {
        (Some(c), Some(running)) => found(code, Some((c, running)), refused),
        (Some(c), None) => {
            c.close().await;
            found(code, None, refused)
        }
        (None, _) => found(code, None, refused),
    }
}

/// Holds the health post after failures (404, 5xx, network): `base`, then
/// doubling up to `max`. A success, or a health that differs from the one
/// that failed, starts over.
struct PostBackoff {
    base: Duration,
    max: Duration,
    step: Option<Duration>,
    until: Option<Instant>,
    failed: Option<GsxPosted>,
}

impl PostBackoff {
    fn new(base: Duration, max: Duration) -> Self {
        PostBackoff {
            base,
            max,
            step: None,
            until: None,
            failed: None,
        }
    }

    /// True while `current` is the health that failed and its wait runs.
    fn holds(&mut self, now: Instant, current: &GsxPosted) -> bool {
        if self.failed.as_ref().is_some_and(|f| f != current) {
            self.reset();
        }
        self.until.is_some_and(|u| now < u)
    }

    /// `current` failed at `now`; returns the wait before it is sent again.
    fn fail(&mut self, now: Instant, current: &GsxPosted) -> Duration {
        let step = self.step.map_or(self.base, |s| s.saturating_mul(2)).min(self.max);
        self.step = Some(step);
        self.until = Some(now + step);
        self.failed = Some(current.clone());
        step
    }

    fn reset(&mut self) {
        self.step = None;
        self.until = None;
        self.failed = None;
    }
}

/// The wait before redialling a GSX whose socket dropped.
struct Redial {
    base: Duration,
    max: Duration,
    next: Duration,
}

impl Redial {
    fn new(base: Duration, max: Duration) -> Self {
        Redial { base, max, next: base }
    }

    /// The wait after a session that ran for `ran`: doubles every time, up
    /// to the cap, and starts over after a session of at least `stable`.
    fn after(&mut self, ran: Duration, stable: Duration) -> Duration {
        if ran >= stable {
            self.next = self.base;
        }
        let d = self.next;
        self.next = (d * 2).min(self.max);
        d
    }
}

type Features = Option<(bool, bool)>;

/// A task that ends with the runner.
struct Background(JoinHandle<()>);

impl Drop for Background {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The current ticket's features, and whether it is a ticket not seen before;
/// it is now. One look, so none can land in between.
fn take_ticket(features: &mut watch::Receiver<Features>) -> (Features, bool) {
    let f = features.borrow_and_update();
    (*f, f.has_changed())
}

enum Wake {
    Closed,
    Ticket,
    ReaderEnded,
    Other,
}

/// Runs until a watch sender is dropped. Abort the task to stop it.
pub async fn run(mut cfg: GsxRunnerCfg, api: ApiClient, out: watch::Sender<Option<GsxFeed>>) {
    let t = cfg.timing;
    let mut posted = cfg.posted_file.as_deref().and_then(load_gsx_posted);
    let mut reader: Option<Reader> = None;
    // The credential SkyNexus refused with 401; skip it until it changes.
    let mut refused: Option<String> = None;
    // 503 `disabled`: wait for the next ticket.
    let mut server_off = false;
    // A health the server refused with 400; not sent again.
    let mut invalid: Option<GsxPosted> = None;
    // `Retry-After` of the last failed post, whatever the health.
    let mut hold_until: Option<Instant> = None;
    let mut backoff = PostBackoff::new(t.post_backoff, t.post_backoff_max);
    let mut post_failing = false;
    let mut msfs_since: Option<Instant> = None;
    let mut last_logged: Option<GsxPosted> = None;
    let mut redial = Redial::new(t.reconnect_after, t.reconnect_max);
    // After a dropped socket: no probe (and no post) before this.
    let mut redial_at: Option<Instant> = None;
    let mut dropped_at: Option<Instant> = None;
    // What the last probe or the read loop said, and since when that code;
    // nothing is known right after a drop.
    let mut known: Option<GsxCode> = None;
    let mut code_since: Option<(GsxCode, Instant)> = None;
    let latch = Arc::new(Mutex::new(Latch::default()));
    let waits = Arc::new(Mutex::new(Waits::default()));
    let messages = Arc::new(Mutex::new(Messages::default()));
    let bills = Arc::new(Mutex::new(Bills::default()));
    let hands = Arc::new(Mutex::new(Hands::new(t.gate_stands)));
    let restart: Arc<Mutex<Option<Instant>>> = Arc::default();
    // The gate probes of this run, and their posts in the background: a post
    // that fails never touches reading GSX.
    let probes = Arc::new(Mutex::new(Probes::default()));
    let (probe_out, probe_bodies) = mpsc::channel(gate_probe::MAX_PROBES);
    let _poster = Background(tokio::spawn(gate_probe::post_all(
        api.clone(),
        cfg.credential.clone(),
        probe_bodies,
        probes.clone(),
        t.probe_retry,
    )));
    // The account the latch is of, and since when MSFS is away and lost.
    let mut latch_of: Option<String> = None;
    let mut away_since: Option<Instant> = None;
    let mut lost_since: Option<Instant> = None;
    // `gsx.read` from SkyNexus; the next ticket clears it.
    let mut read_override: Option<bool> = None;
    // The `gsx.read` result, for the next block when GSX is read after it.
    let mut pending: Option<CmdResult> = None;
    let mut cmds_open = true;
    loop {
        let mut flip_at: Option<Instant> = None;
        let credential = cfg.credential.borrow_and_update().clone();
        // A ticket that came together with another wake-up (the next detection,
        // say) is marked as seen here: it counts here, or it is never noticed.
        let (features, new_ticket) = take_ticket(&mut cfg.features);
        if new_ticket {
            server_off = false;
            read_override = None;
        }
        let tray = *cfg.tray.borrow_and_update();
        let SimLink { kind: sim, lost } = *cfg.sim.borrow_and_update();
        let msfs = sim == Some(SimKind::Msfs);
        let other_account = latch_of != credential;
        if !msfs || other_account {
            stop_reading(&mut reader, &out).await;
            dropped_at = None;
        }
        let gone_for_good = match sim {
            Some(SimKind::Msfs) => {
                let over = |t0: Option<Instant>, d| t0.is_some_and(|t0: Instant| t0.elapsed() >= d);
                let (away, lost) = (away_since.take(), lost_since.take());
                over(away, MSFS_AWAY) || over(lost, MSFS_LOST)
            }
            Some(_) => true,
            None => {
                lost_since = lost_since.or(lost);
                away_since.get_or_insert_with(Instant::now);
                false
            }
        };
        if gone_for_good || other_account {
            lock(&latch).reset();
            lock(&waits).reset();
            lock(&messages).reset();
            lock(&bills).reset();
            *lock(&hands) = Hands::new(t.gate_stands);
            latch_of = credential.clone();
        }
        let signed_in_msfs = credential.clone().filter(|_| msfs);
        // The settle window starts when MSFS connects, not at the ticket.
        let since = signed_in_msfs
            .as_ref()
            .map(|_| *msfs_since.get_or_insert_with(Instant::now));
        if since.is_none() {
            msfs_since = None;
        }
        // Nothing is read or posted before the first ticket says what is on.
        let active = signed_in_msfs.zip(features);
        if let (Some((credential, (gsx, gsx_read))), Some(since)) = (&active, since) {
            let (gsx, gsx_read) = (*gsx, read_override.unwrap_or(*gsx_read));
            if !(gsx && gsx_read && tray) {
                stop_reading(&mut reader, &out).await;
            }
            // Inside the redial wait nothing is probed; the wait does not
            // block, so tickets and switches are seen meanwhile.
            let redialing = reader.is_none() && redial_at.is_some_and(|d| Instant::now() < d);
            if !redialing {
                known = Some(match reader.as_mut().map(|r| *r.running.borrow_and_update()) {
                    Some(true) => GsxCode::Ok,
                    Some(false) => GsxCode::NotRunning,
                    None => {
                        let couatl = cfg.extras.borrow().couatl_started;
                        let Found { code, client, refused } = probe(&cfg.probe, couatl).await;
                        redial_at = None;
                        // GSX restarts: its port comes back within the minute.
                        if refused && dropped_at.is_some_and(|t0| t0.elapsed() < REDIAL_FOR) {
                            redial_at = Some(Instant::now() + redial.after(Duration::ZERO, t.stable_after));
                        }
                        match client {
                            Some((client, running)) if gsx && gsx_read && tray => {
                                let (tx, rx) = mpsc::channel(READER_QUEUE);
                                let (running_tx, running) = watch::channel(running);
                                let reading = Reading {
                                    on_ground: cfg.on_ground.clone(),
                                    weight: cfg.weight.clone(),
                                    extras: cfg.extras.clone(),
                                    out: out.clone(),
                                    latch: latch.clone(),
                                    waits: waits.clone(),
                                    messages: messages.clone(),
                                    bills: bills.clone(),
                                    hands: hands.clone(),
                                    restart: restart.clone(),
                                    clock: cfg.clock.clone(),
                                    probes: probes.clone(),
                                    probe_out: probe_out.clone(),
                                    probe_hold: t.probe_hold,
                                };
                                let session = Session::new(reading, running_tx);
                                let task = tokio::spawn(read_loop(client, session, rx));
                                reader = Some(Reader {
                                    task,
                                    running,
                                    started: Instant::now(),
                                    cmds: tx,
                                });
                            }
                            // Not read: detection was all this socket was for.
                            Some((client, _)) => client.close().await,
                            None => {}
                        }
                        let said = lock(&restart).is_some_and(|t0| t0.elapsed() < RESTARTS_FOR);
                        let restarts = said || dropped_at.is_some_and(|t0| t0.elapsed() < t.settle);
                        match code {
                            GsxCode::NoApi if restarts => GsxCode::NotRunning,
                            code => code,
                        }
                    }
                });
            }
            if let Some(code) = known {
                if code_since.is_none_or(|(c, _)| c != code) {
                    code_since = Some((code, Instant::now()));
                }
                let current = GsxPosted {
                    credential: credential_fingerprint(credential),
                    code,
                    version: env!("CARGO_PKG_VERSION").into(),
                    reading: reader.is_some() && code == GsxCode::Ok,
                };
                if last_logged.as_ref() != Some(&current) {
                    log::info!("gsx: {}, reading {}", code_str(code), current.reading);
                    last_logged = Some(current.clone());
                }
                let now = Instant::now();
                let settling =
                    matches!(code, GsxCode::NotRunning | GsxCode::NoApi) && now.duration_since(since) < t.settle;
                // GSX that starts or stops may be a restart: wait if it holds.
                let flips = posted.as_ref().is_some_and(|p| {
                    use GsxCode::{NotRunning, Ok};
                    let same = p.credential == current.credential && p.version == current.version;
                    same && matches!((p.code, code), (NotRunning, Ok) | (Ok, NotRunning))
                });
                flip_at = code_since
                    .map(|(_, t0)| t0 + t.flip_hold)
                    .filter(|at| flips && now < *at);
                let backing_off = backoff.holds(now, &current);
                let held = refused.as_ref() == Some(credential)
                    || server_off
                    || settling
                    || flip_at.is_some()
                    || invalid.as_ref() == Some(&current)
                    || backing_off
                    || hold_until.is_some_and(|h| now < h);
                if !held && posted.as_ref() != Some(&current) {
                    let result = api.post_gsx(credential, &body(&current)).await;
                    if result.is_ok()
                        || matches!(
                            result,
                            Err(ApiError::Unauthorized | ApiError::InvalidBody { .. } | ApiError::Disabled)
                        )
                    {
                        post_failing = false;
                        hold_until = None;
                        backoff.reset();
                    }
                    match result {
                        Ok(()) => {
                            if let Some(f) = cfg.posted_file.as_deref() {
                                if let Err(e) = save_gsx_posted(f, &current) {
                                    log::warn!("gsx: cannot keep the last health: {e}");
                                }
                            }
                            posted = Some(current);
                        }
                        Err(ApiError::Unauthorized) => {
                            log::warn!("gsx: SkyNexus refused the credential; not sending until it changes");
                            refused = Some(credential.clone());
                        }
                        Err(ApiError::InvalidBody { path }) => {
                            log::warn!("gsx: SkyNexus refused the health at {path}; not resending it");
                            invalid = Some(current);
                        }
                        Err(ApiError::Disabled) => {
                            log::info!("gsx: switched off on SkyNexus; asking again on the next ticket");
                            // The ticket of this round is marked as seen: only a newer
                            // one, also one that came during the post, turns it back on.
                            server_off = true;
                        }
                        Err(e) => {
                            let wait = backoff.fail(now, &current);
                            if !post_failing {
                                let secs = wait.as_secs();
                                log::info!("gsx: cannot post the health ({e}); retrying in {secs} s");
                                post_failing = true;
                            }
                            hold_until = e.retry_after().map(|d| now + d.min(MAX_RETRY_AFTER));
                        }
                    }
                }
            }
        } else {
            stop_reading(&mut reader, &out).await;
            known = None;
            code_since = None;
        }
        deliver(&mut pending, &reader);
        let next_detect = Instant::now() + t.detect_every;
        let wake = loop {
            tokio::select! {
                _ = sleep_until(next_detect), if active.is_some() => break Wake::Other,
                _ = sleep_until(redial_at.unwrap_or(next_detect)), if redial_at.is_some_and(|d| Instant::now() < d) => break Wake::Other,
                _ = sleep_until(flip_at.unwrap_or(next_detect)), if flip_at.is_some() => break Wake::Other,
                w = reader_event(&mut reader) => break w,
                r = cfg.features.changed() => break if r.is_err() { Wake::Closed } else { Wake::Ticket },
                r = cfg.credential.changed() => break if r.is_err() { Wake::Closed } else { Wake::Other },
                r = cfg.tray.changed() => break if r.is_err() { Wake::Closed } else { Wake::Other },
                r = cfg.sim.changed() => break if r.is_err() { Wake::Closed } else { Wake::Other },
                c = cfg.cmds.recv(), if cmds_open => match c {
                    None => cmds_open = false,
                    Some(c) => {
                        // A ticket that is there already goes first, whichever arm
                        // was picked: the command overrides it, not the other way.
                        let (_, new_ticket) = take_ticket(&mut cfg.features);
                        if new_ticket {
                            server_off = false;
                            read_override = None;
                        }
                        if on_cmd(c, &reader, &mut read_override, &mut pending) || new_ticket {
                            break Wake::Other;
                        }
                    }
                },
            }
        };
        match wake {
            Wake::Closed => {
                stop_reading(&mut reader, &out).await;
                return;
            }
            Wake::Ticket => {
                server_off = false;
                // The ticket says again whether GSX is read.
                read_override = None;
            }
            Wake::ReaderEnded => {
                let ran = reader.as_ref().map_or(Duration::ZERO, |r| r.started.elapsed());
                stop_reading(&mut reader, &out).await;
                // A GSX that accepts and drops at once is not dialled every 2 s.
                known = None;
                dropped_at = Some(Instant::now());
                redial_at = Some(Instant::now() + redial.after(ran, t.stable_after));
            }
            Wake::Other => {}
        }
    }
}

/// The JSON of a frame that is about to be sent, with the GSX fields the
/// emitter says are due on it. Call it only for frames that go out, so a
/// change or the one `null` is never spent on a frame that is dropped.
pub fn frame_json(
    f: &Frame,
    tl: Option<&str>,
    em: &mut Emitter,
    feed: Option<&GsxFeed>,
    now: std::time::Instant,
) -> String {
    let gsx = em.on_frame(now, feed.map(|x| x.block.clone()));
    let gates = feed
        .and_then(|x| x.parkings.as_ref())
        .filter(|p| em.parkings_due(&p.apt, now))
        .cloned();
    let bills = feed.map(|x| &x.bills).filter(|b| em.bills_due(b, now)).cloned();
    if gsx.is_none() && gates.is_none() && bills.is_none() {
        return f.to_json_with_tl(tl);
    }
    let mut f = f.clone();
    f.gsx = gsx;
    f.gsx_parkings = gates;
    f.gsx_bills = bills;
    // The block, the gate list and the receipts may push the frame over the relay's limit.
    f.fit_to_budget().to_json_with_tl(tl)
}

#[cfg(test)]
mod tests {
    use super::super::block::GsxLast;
    use super::super::fixtures;
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// The hello of a GSX that runs.
    const HELLO: &str =
        r#"{"v":1,"type":"hello","protocol":1,"engine":"couatl","gsxRunning":true,"authRequired":false}"#;

    /// The recording's snapshot at `gate` (H1 or H2).
    fn snapshot(gate: &str) -> String {
        let mut v = fixtures::board().snapshot_at(60_000);
        v["handlerData"]["gate"]["uiGateName"] = json!(format!(" {gate} "));
        v.to_string()
    }

    /// A local GSX: each connection gets the next script (the last one
    /// repeats), then stays open, or with `close` sends a Close frame and
    /// reads until the client is gone, so the close is clean on every OS
    /// (unread data would make it a reset on Windows).
    struct FakeGsx {
        port: u16,
        accepts: Arc<AtomicUsize>,
        closed: Arc<AtomicUsize>,
        /// Commands it got, other than `state.get`.
        got: Arc<Mutex<Vec<Value>>>,
        /// Every text message it got.
        all: Arc<Mutex<Vec<Value>>>,
        /// Close frames it got from the client.
        close_frames: Arc<AtomicUsize>,
        task: JoinHandle<()>,
    }

    /// How a fake GSX answers a command: after a wait, with `ok`.
    type Answer = Option<(Duration, bool)>;

    impl Drop for FakeGsx {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn fake_gsx(scripts: Vec<(Vec<String>, bool)>) -> FakeGsx {
        fake_gsx_answering(scripts, None).await
    }

    async fn fake_gsx_answering(scripts: Vec<(Vec<String>, bool)>, answer: Answer) -> FakeGsx {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (accepts, closed) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let got = Arc::new(Mutex::new(Vec::new()));
        let all = Arc::new(Mutex::new(Vec::new()));
        let close_frames = Arc::new(AtomicUsize::new(0));
        let (a, c, g) = (accepts.clone(), closed.clone(), got.clone());
        let (al, cf) = (all.clone(), close_frames.clone());
        let task = tokio::spawn(async move {
            loop {
                let (s, _) = l.accept().await.unwrap();
                let n = a.fetch_add(1, Ordering::SeqCst);
                let (msgs, close) = scripts[n.min(scripts.len() - 1)].clone();
                let (c, g, al, cf) = (c.clone(), g.clone(), al.clone(), cf.clone());
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(s).await else {
                        return;
                    };
                    for m in msgs {
                        if ws.send(Message::text(m)).await.is_err() {
                            break;
                        }
                    }
                    if close {
                        let _ = ws.close(None).await;
                    }
                    while let Some(Ok(m)) = ws.next().await {
                        if matches!(m, Message::Close(_)) {
                            cf.fetch_add(1, Ordering::SeqCst);
                        }
                        let Message::Text(t) = m else { continue };
                        let v: Value = serde_json::from_str(&t).unwrap();
                        al.lock().unwrap().push(v.clone());
                        if close || v["type"] != "command" || v["verb"] == "state.get" {
                            continue;
                        }
                        g.lock().unwrap().push(v.clone());
                        if let Some((wait, ok)) = answer {
                            tokio::time::sleep(wait).await;
                            let r = json!({"type":"result","id":v["id"],"ok":ok});
                            let _ = ws.send(Message::text(r.to_string())).await;
                        }
                    }
                    c.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        FakeGsx {
            port,
            accepts,
            closed,
            got,
            all,
            close_frames,
            task,
        }
    }

    async fn gsx_up() -> FakeGsx {
        fake_gsx(vec![(vec![HELLO.into(), snapshot("Gate H1")], false)]).await
    }

    fn refused_port() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    }

    async fn app(resp: ResponseTemplate) -> MockServer {
        let s = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/connector/gsx"))
            .respond_with(resp)
            .mount(&s)
            .await;
        s
    }

    fn fast() -> GsxTiming {
        GsxTiming {
            detect_every: Duration::from_millis(30),
            settle: Duration::ZERO,
            flip_hold: Duration::ZERO,
            reconnect_after: Duration::from_millis(10),
            reconnect_max: Duration::from_millis(40),
            stable_after: Duration::from_secs(60),
            post_backoff: Duration::from_millis(10),
            post_backoff_max: Duration::from_millis(40),
            gate_stands: Duration::ZERO,
            probe_hold: Duration::from_millis(50),
            probe_retry: Duration::from_millis(50),
        }
    }

    struct Opts {
        installed: bool,
        port: u16,
        sim: SimKind,
        features: Option<(bool, bool)>,
        file: Option<PathBuf>,
        timing: GsxTiming,
        couatl: Option<bool>,
    }

    fn opts(port: u16) -> Opts {
        Opts {
            installed: true,
            port,
            sim: SimKind::Msfs,
            features: Some((true, true)),
            file: None,
            timing: fast(),
            couatl: None,
        }
    }

    struct H {
        out: watch::Receiver<Option<GsxFeed>>,
        credential: watch::Sender<Option<String>>,
        features: watch::Sender<Option<(bool, bool)>>,
        tray: watch::Sender<bool>,
        sim: watch::Sender<SimLink>,
        _extras: watch::Sender<SimExtras>,
        cmds: mpsc::Sender<(Instant, Value)>,
        task: JoinHandle<()>,
    }

    impl H {
        async fn cmd(&self, id: &str, verb: &str, args: Value) {
            self.cmd_at(Instant::now(), id, verb, args).await;
        }

        /// A command the relay received at `at`.
        async fn cmd_at(&self, at: Instant, id: &str, verb: &str, args: Value) {
            let v = json!({"type":"cmd","id":id,"verb":verb,"args":args});
            self.cmds.send((at, v)).await.unwrap();
        }

        /// Waits for a block whose `last` is `(id, ok, code)`.
        async fn last_is(&mut self, id: &str, ok: bool, code: Option<&str>) {
            let want = GsxLast {
                id: id.into(),
                ok,
                code: code.map(str::to_string),
            };
            let is = |f: &Option<GsxFeed>| f.as_ref().and_then(|f| f.block.last.as_ref()) == Some(&want);
            let got = tokio::time::timeout(Duration::from_secs(5), self.out.wait_for(is));
            got.await.expect("no such last").unwrap();
        }
    }

    impl Drop for H {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn start(app: &MockServer, o: Opts) -> H {
        let (out_tx, out) = watch::channel(None);
        let (credential, credential_rx) = watch::channel(Some("snc_1".to_string()));
        let (features, features_rx) = watch::channel(o.features);
        let (tray, tray_rx) = watch::channel(true);
        let (sim, sim_rx) = watch::channel(SimLink::flying(o.sim));
        let ex = SimExtras {
            couatl_started: o.couatl,
            ..SimExtras::default()
        };
        let (extras, extras_rx) = watch::channel(ex);
        let (cmds, cmds_rx) = mpsc::channel(16);
        let installed = o.installed;
        let port = o.port;
        let cfg = GsxRunnerCfg {
            credential: credential_rx,
            features: features_rx,
            tray: tray_rx,
            sim: sim_rx,
            on_ground: watch::channel(None).1,
            weight: watch::channel(Weight::default()).1,
            extras: extras_rx,
            probe: GsxProbe {
                installed: Arc::new(move || installed),
                port: Arc::new(move || port),
            },
            posted_file: o.file,
            timing: o.timing,
            cmds: cmds_rx,
            clock: Arc::new(crate::frame::now_ms),
        };
        let task = tokio::spawn(run(cfg, ApiClient::new(&app.uri()), out_tx));
        H {
            out,
            credential,
            features,
            tray,
            sim,
            _extras: extras,
            cmds,
            task,
        }
    }

    async fn posts(app: &MockServer) -> Vec<Value> {
        let reqs = app.received_requests().await.unwrap();
        reqs.iter().map(|r| serde_json::from_slice(&r.body).unwrap()).collect()
    }

    async fn until(what: &str, mut f: impl AsyncFnMut() -> bool) {
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while !f().await {
            assert!(std::time::Instant::now() < end, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn n_posts(app: &MockServer, n: usize) {
        until("posts", async || posts(app).await.len() >= n).await;
    }

    fn quiet() -> tokio::time::Sleep {
        tokio::time::sleep(Duration::from_millis(200))
    }

    fn health(b: &Value) -> &Value {
        &b["health"]
    }

    fn temp_file(name: &str) -> PathBuf {
        let pid = std::process::id();
        let d = std::env::temp_dir().join(format!("snx-gsx-runner-{name}-{pid}"));
        let _ = std::fs::remove_dir_all(&d);
        d.join("gsx-health.json")
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_connection_stays_lost_until_a_flight_is_loaded() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let flight = |kind| SimState::Connected {
            kind,
            detail: String::new(),
        };
        let menu = SimState::NoFlight { kind: SimKind::Msfs };
        let none = |lost| SimLink { kind: None, lost };
        let flying = SimLink::default().after(&flight(SimKind::Msfs), at(0));
        assert_eq!(flying, SimLink::flying(SimKind::Msfs));
        assert_eq!(flying.after(&menu, at(1)), none(None), "the menus are no loss");
        for gone in [
            SimState::Searching,
            SimState::Unavailable { reason: "x".into() },
            SimState::Finished,
        ] {
            let lost = flying.after(&gone, at(5));
            assert_eq!(lost, none(Some(at(5))));
            assert_eq!(lost.after(&SimState::Searching, at(9)), lost, "since the first");
            assert_eq!(lost.after(&menu, at(9)), lost, "connected, but no flight yet");
            let back = lost.after(&flight(SimKind::Xplane), at(9));
            assert_eq!(back, SimLink::flying(SimKind::Xplane));
        }
    }

    #[tokio::test]
    async fn x_plane_and_replays_never_probe_or_post() {
        fixtures::limit(async {
            for sim in [SimKind::Xplane, SimKind::Replay] {
                let g = gsx_up().await;
                let a = app(ResponseTemplate::new(204)).await;
                let h = start(&a, Opts { sim, ..opts(g.port) });
                quiet().await;
                assert_eq!(g.accepts.load(Ordering::SeqCst), 0, "{sim:?}");
                assert!(posts(&a).await.is_empty(), "{sim:?}");
                assert_eq!(*h.out.borrow(), None);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn not_installed_posts_once_and_a_restart_posts_nothing() {
        fixtures::limit(async {
            let file = temp_file("restart");
            let a = app(ResponseTemplate::new(204)).await;
            let o = || Opts {
                installed: false,
                file: Some(file.clone()),
                ..opts(refused_port())
            };
            let h = start(&a, o());
            n_posts(&a, 1).await;
            quiet().await;
            let sent = posts(&a).await;
            assert_eq!(sent.len(), 1, "several detections, one POST");
            let hl = health(&sent[0]);
            assert_eq!(hl["code"], "GSX_NOT_INSTALLED");
            assert_eq!(hl["reading"], false);
            assert_eq!(hl["schema"], 1);
            assert_eq!(hl["connectorVersion"], env!("CARGO_PKG_VERSION"));
            assert!(hl.get("gsxVersion").is_none(), "absent, never null");
            assert_eq!(sent[0].as_object().unwrap().len(), 1, "only health");
            drop(h);
            // A restart with the saved value: nothing new to say.
            let _h = start(&a, o());
            quiet().await;
            assert_eq!(posts(&a).await.len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn an_update_posts_once_though_nothing_else_changed() {
        fixtures::limit(async {
            let file = temp_file("update");
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let fp = credential_fingerprint("snc_1");
            // What 0.1.5 left behind.
            let old = json!({"credential":fp,"code":"GSX_NOT_INSTALLED","gsxVersion":"couatl","reading":false});
            std::fs::write(&file, old.to_string()).unwrap();
            let a = app(ResponseTemplate::new(204)).await;
            let o = Opts {
                installed: false,
                file: Some(file),
                ..opts(refused_port())
            };
            let _h = start(&a, o);
            n_posts(&a, 1).await;
            quiet().await;
            assert_eq!(posts(&a).await.len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_new_sign_in_posts_once_even_with_a_saved_value() {
        fixtures::limit(async {
            let file = temp_file("signin");
            let a = app(ResponseTemplate::new(204)).await;
            let o = Opts {
                installed: false,
                file: Some(file),
                ..opts(refused_port())
            };
            let h = start(&a, o);
            n_posts(&a, 1).await;
            h.credential.send_replace(None);
            quiet().await;
            assert_eq!(posts(&a).await.len(), 1, "nothing while signed out");
            h.credential.send_replace(Some("snc_2".into()));
            n_posts(&a, 2).await;
            let reqs = a.received_requests().await.unwrap();
            assert_eq!(reqs[1].headers["authorization"], "Bearer snc_2");
        })
        .await;
    }

    #[tokio::test]
    async fn gsx_up_posts_ok_then_streams_blocks() {
        fixtures::limit(async {
            let g = gsx_up().await;
            let a = app(ResponseTemplate::new(204)).await;
            let mut h = start(&a, opts(g.port));
            n_posts(&a, 1).await;
            let hl = health(&posts(&a).await[0]).clone();
            assert_eq!(hl["code"], "GSX_OK");
            assert!(hl.get("gsxVersion").is_none(), "there is no version to tell");
            assert_eq!(hl["reading"], true);
            let feed = h.out.wait_for(Option::is_some).await.unwrap().clone().unwrap();
            assert_eq!(feed.block.apt.as_deref(), Some("EHAM"));
            assert_eq!(feed.block.gate.as_deref(), Some("Gate H1"));
            assert_eq!(feed.block.svc.len(), 12);
            assert_eq!(feed.parkings.unwrap().names.len(), 284);
            quiet().await;
            assert_eq!(posts(&a).await.len(), 1, "no change, no post");
            assert_eq!(g.accepts.load(Ordering::SeqCst), 1, "no second socket");
        })
        .await;
    }

    #[tokio::test]
    async fn gsx_read_off_posts_reading_false_once_and_publishes_none() {
        fixtures::limit(async {
            let g = gsx_up().await;
            let a = app(ResponseTemplate::new(204)).await;
            let h = start(
                &a,
                Opts {
                    features: Some((true, false)),
                    ..opts(g.port)
                },
            );
            n_posts(&a, 1).await;
            quiet().await;
            let sent = posts(&a).await;
            assert_eq!(sent.len(), 1);
            assert_eq!(health(&sent[0])["code"], "GSX_OK");
            assert_eq!(health(&sent[0])["reading"], false);
            assert_eq!(*h.out.borrow(), None);
        })
        .await;
    }

    #[tokio::test]
    async fn the_tray_switch_and_the_kill_switch_stop_reading() {
        fixtures::limit(async {
            let g = gsx_up().await;
            let a = app(ResponseTemplate::new(204)).await;
            let mut h = start(&a, opts(g.port));
            h.out.wait_for(Option::is_some).await.unwrap();
            h.tray.send_replace(false);
            h.out.wait_for(Option::is_none).await.unwrap();
            n_posts(&a, 2).await;
            assert_eq!(health(&posts(&a).await[1])["reading"], false);
            until("the socket closed", async || g.closed.load(Ordering::SeqCst) >= 1).await;
            h.tray.send_replace(true);
            h.out.wait_for(Option::is_some).await.unwrap();
            h.features.send_replace(Some((false, true)));
            h.out.wait_for(Option::is_none).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn leaving_msfs_aborts_the_read_loop() {
        fixtures::limit(async {
            let g = gsx_up().await;
            let a = app(ResponseTemplate::new(204)).await;
            let mut h = start(&a, opts(g.port));
            h.out.wait_for(Option::is_some).await.unwrap();
            h.sim.send_replace(SimLink::default());
            h.out.wait_for(Option::is_none).await.unwrap();
            until("the socket closed", async || g.closed.load(Ordering::SeqCst) == 1).await;
            quiet().await;
            assert_eq!(g.accepts.load(Ordering::SeqCst), 1, "no probes without MSFS");
        })
        .await;
    }

    #[tokio::test]
    async fn a_dropped_socket_clears_the_block_and_reconnects_fresh() {
        fixtures::limit(async {
            let first = (vec![HELLO.into(), snapshot("Gate H1")], true);
            // The second session sends only a patch: no snapshot yet.
            let patch = json!({"type":"patch","path":"/services","value":[{"id":"GPU","stateRaw":5}]});
            let second = (vec![HELLO.into(), patch.to_string()], false);
            let g = fake_gsx(vec![first, second]).await;
            let a = app(ResponseTemplate::new(204)).await;
            let mut h = start(&a, opts(g.port));
            until("a reconnect", async || g.accepts.load(Ordering::SeqCst) >= 2).await;
            let fresh = |f: &Option<GsxFeed>| f.as_ref().is_some_and(|f| f.block.svc.len() == 1);
            let feed = tokio::time::timeout(Duration::from_secs(5), h.out.wait_for(fresh));
            let feed = feed.await.expect("no fresh block").unwrap().clone().unwrap();
            let b = feed.block;
            assert_eq!(b.svc[0].id, "GPU", "no services from the old session");
            assert_eq!((b.apt, b.gate), (None, None), "nothing from the old snapshot");
            assert_eq!(feed.parkings, None);
        })
        .await;
    }

    #[tokio::test]
    async fn not_up_yet_after_msfs_connects_waits_for_the_settle_time() {
        fixtures::limit(async {
            let a = app(ResponseTemplate::new(204)).await;
            let timing = GsxTiming {
                settle: Duration::from_secs(30),
                ..fast()
            };
            let _h = start(
                &a,
                Opts {
                    timing,
                    ..opts(refused_port())
                },
            );
            quiet().await;
            assert!(posts(&a).await.is_empty(), "GSX_NOT_RUNNING is held back");
        })
        .await;
    }

    #[tokio::test]
    async fn the_settle_window_elapses_then_not_running_posts() {
        fixtures::limit(async {
            let a = app(ResponseTemplate::new(204)).await;
            let timing = GsxTiming {
                settle: Duration::from_millis(300),
                ..fast()
            };
            let o = Opts {
                timing,
                ..opts(refused_port())
            };
            let t0 = std::time::Instant::now();
            let _h = start(&a, o);
            n_posts(&a, 1).await;
            assert!(t0.elapsed() >= Duration::from_millis(300), "not inside the window");
            assert_eq!(health(&posts(&a).await[0])["code"], "GSX_NOT_RUNNING");
        })
        .await;
    }

    #[tokio::test]
    async fn gsx_ok_posts_at_once_inside_the_settle_window() {
        fixtures::limit(async {
            let g = gsx_up().await;
            let a = app(ResponseTemplate::new(204)).await;
            let timing = GsxTiming {
                settle: Duration::from_secs(30),
                ..fast()
            };
            let o = Opts { timing, ..opts(g.port) };
            let _h = start(&a, o);
            n_posts(&a, 1).await;
            assert_eq!(health(&posts(&a).await[0])["code"], "GSX_OK");
        })
        .await;
    }

    #[tokio::test]
    async fn nothing_is_read_or_posted_before_the_first_ticket() {
        fixtures::limit(async {
            let g = gsx_up().await;
            let a = app(ResponseTemplate::new(204)).await;
            let o = Opts {
                features: None,
                ..opts(g.port)
            };
            let mut h = start(&a, o);
            quiet().await;
            assert!(posts(&a).await.is_empty(), "no post before a ticket");
            assert_eq!(g.accepts.load(Ordering::SeqCst), 0, "no read");
            assert_eq!(*h.out.borrow(), None);
            h.features.send_replace(Some((true, true)));
            h.out.wait_for(Option::is_some).await.unwrap();
            n_posts(&a, 1).await;
            quiet().await;
            assert_eq!(posts(&a).await.len(), 1, "then once");
            // Signed out (or a new account): back to waiting.
            h.features.send_replace(None);
            h.out.wait_for(Option::is_none).await.unwrap();
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_late_block_never_lands_after_the_none() {
        fixtures::limit(async {
            // A GSX that patches without pause: the read loop publishes all the time.
            let patches = (0..4000).map(|n| {
                let value = json!({"gate":{"uiGateName":format!("D {}", n % 50)}});
                let p = json!({"type":"patch","path":"/handlerData","value":value});
                p.to_string()
            });
            let msgs = [HELLO.to_string(), snapshot("Gate H1")].into_iter().chain(patches);
            let g = fake_gsx(vec![(msgs.collect(), false)]).await;
            let a = app(ResponseTemplate::new(204)).await;
            let mut h = start(&a, opts(g.port));
            for _ in 0..10 {
                h.out.wait_for(Option::is_some).await.unwrap();
                h.tray.send_replace(false);
                h.out.wait_for(Option::is_none).await.unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
                assert_eq!(*h.out.borrow(), None, "a block landed after the None");
                h.tray.send_replace(true);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_gsx_that_drops_at_once_is_redialled_ever_slower() {
        fixtures::limit(async {
            let g = fake_gsx(vec![(vec![HELLO.into(), snapshot("Gate H1")], true)]).await;
            let a = app(ResponseTemplate::new(204)).await;
            let timing = GsxTiming {
                reconnect_after: Duration::from_millis(40),
                reconnect_max: Duration::from_millis(320),
                ..fast()
            };
            let _h = start(&a, Opts { timing, ..opts(g.port) });
            // Waits 40, 80, 160, 320: five dials in 600 ms, not fifteen.
            tokio::time::sleep(Duration::from_millis(600)).await;
            let n = g.accepts.load(Ordering::SeqCst);
            assert!((3..=6).contains(&n), "{n} dials");
        })
        .await;
    }

    #[tokio::test]
    async fn a_gsx_that_drops_right_after_its_hello_is_redialled_ever_slower() {
        fixtures::limit(async {
            // Hello, then a Close before the subscription: the read loop ends at
            // once and the runner backs off, on every OS.
            let g = fake_gsx(vec![(vec![HELLO.into()], true)]).await;
            let a = app(ResponseTemplate::new(204)).await;
            let timing = GsxTiming {
                reconnect_after: Duration::from_millis(40),
                reconnect_max: Duration::from_millis(320),
                ..fast()
            };
            let _h = start(&a, Opts { timing, ..opts(g.port) });
            tokio::time::sleep(Duration::from_millis(600)).await;
            let n = g.accepts.load(Ordering::SeqCst);
            assert!((3..=6).contains(&n), "{n} dials");
        })
        .await;
    }

    #[tokio::test]
    async fn with_reading_off_detection_only_reads_the_hello() {
        fixtures::limit(async {
            for features in [(true, false), (false, true)] {
                let g = gsx_up().await;
                let a = app(ResponseTemplate::new(204)).await;
                let o = Opts {
                    features: Some(features),
                    ..opts(g.port)
                };
                let _h = start(&a, o);
                n_posts(&a, 1).await;
                until("three probes", async || g.accepts.load(Ordering::SeqCst) >= 3).await;
                until("closed probes", async || g.close_frames.load(Ordering::SeqCst) >= 2).await;
                let all = g.all.lock().unwrap().clone();
                assert!(all.is_empty(), "{features:?}: no subscribe or state.get: {all:?}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn couatl_reading_zero_does_not_stop_a_gsx_that_says_hello() {
        fixtures::limit(async {
            let g = gsx_up().await;
            let a = app(ResponseTemplate::new(204)).await;
            let o = Opts {
                couatl: Some(false),
                ..opts(g.port)
            };
            let mut h = start(&a, o);
            let up = tokio::time::timeout(Duration::from_secs(5), h.out.wait_for(Option::is_some));
            up.await.expect("GSX was not read").unwrap();
            n_posts(&a, 1).await;
            assert_eq!(health(&posts(&a).await[0])["code"], "GSX_OK");
        })
        .await;
    }

    #[tokio::test]
    async fn failed_posts_back_off_and_success_resets() {
        fixtures::limit(async {
            let a = MockServer::start().await;
            let down = ResponseTemplate::new(503).set_body_json(json!({ "error": "unavailable" }));
            Mock::given(method("POST"))
                .respond_with(down)
                .up_to_n_times(5)
                .with_priority(1)
                .mount(&a)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(204))
                .with_priority(5)
                .mount(&a)
                .await;
            let timing = GsxTiming {
                detect_every: Duration::from_millis(5),
                post_backoff: Duration::from_millis(20),
                post_backoff_max: Duration::from_millis(160),
                ..fast()
            };
            let o = Opts {
                installed: false,
                timing,
                ..opts(refused_port())
            };
            let t0 = std::time::Instant::now();
            let h = start(&a, o);
            // Waits 20, 40, 80, 160, 160 ms: about 460 ms for five failures.
            n_posts(&a, 6).await;
            let took = t0.elapsed();
            assert!(took >= Duration::from_millis(400), "{took:?}");
            quiet().await;
            assert_eq!(posts(&a).await.len(), 6, "accepted, then quiet");
            // A new sign-in after the success posts at once.
            h.credential.send_replace(Some("snc_2".into()));
            n_posts(&a, 7).await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_changed_health_posts_at_once_during_the_backoff() {
        fixtures::limit(async {
            let g = gsx_up().await;
            let a = app(ResponseTemplate::new(404)).await;
            let timing = GsxTiming {
                post_backoff: Duration::from_secs(10),
                post_backoff_max: Duration::from_secs(60),
                ..fast()
            };
            let mut h = start(&a, Opts { timing, ..opts(g.port) });
            h.out.wait_for(Option::is_some).await.unwrap();
            n_posts(&a, 1).await;
            quiet().await;
            assert_eq!(posts(&a).await.len(), 1, "404: held for the backoff");
            h.tray.send_replace(false);
            n_posts(&a, 2).await;
            assert_eq!(health(&posts(&a).await[1])["reading"], false);
            quiet().await;
            assert_eq!(posts(&a).await.len(), 2);
        })
        .await;
    }

    #[test]
    fn post_backoff_doubles_to_its_cap_and_starts_over() {
        let ms = Duration::from_millis;
        let mut b = PostBackoff::new(ms(30), ms(200));
        let t0 = Instant::now();
        let p = |code| GsxPosted {
            credential: "f".into(),
            code,
            version: "0.1.9".into(),
            reading: false,
        };
        let (down, up) = (p(GsxCode::NotRunning), p(GsxCode::Ok));
        let steps: Vec<_> = (0..5).map(|_| b.fail(t0, &down)).collect();
        assert_eq!(steps, [ms(30), ms(60), ms(120), ms(200), ms(200)]);
        assert!(b.holds(t0 + ms(199), &down));
        assert!(!b.holds(t0 + ms(200), &down));
        assert!(b.holds(t0 + ms(10), &down));
        assert!(!b.holds(t0 + ms(10), &up), "another health is not held");
        assert_eq!(b.fail(t0, &up), ms(30), "and starts over");
        b.reset();
        assert!(!b.holds(t0, &up));
        assert_eq!(b.fail(t0, &up), ms(30), "a success starts over");
    }

    #[test]
    fn the_redial_wait_doubles_to_its_cap_and_resets_after_a_long_session() {
        let ms = Duration::from_millis;
        let mut r = Redial::new(ms(2), ms(30));
        let short = ms(1);
        let stable = ms(60);
        let waits: Vec<_> = (0..6).map(|_| r.after(short, stable)).collect();
        assert_eq!(waits, [ms(2), ms(4), ms(8), ms(16), ms(30), ms(30)]);
        assert_eq!(r.after(stable, stable), ms(2), "a long session resets it");
        assert_eq!(r.after(short, stable), ms(4));
    }

    #[tokio::test]
    async fn a_ticket_that_comes_with_a_detection_is_not_lost() {
        let off = json!({ "error": "disabled" });
        let a = app(ResponseTemplate::new(503).set_body_json(off)).await;
        let o = Opts {
            installed: false,
            ..opts(refused_port())
        };
        let h = start(&a, o);
        for round in 1..=10 {
            // Every ticket asks SkyNexus again.
            n_posts(&a, round).await;
            // Let the next detection and this ticket fall due in one turn.
            tokio::spawn(async { std::thread::sleep(Duration::from_millis(60)) });
            tokio::time::sleep(Duration::from_millis(1)).await;
            h.features.send_replace(Some((true, true)));
        }
    }

    /// How many of `n` `gsx.read` commands that come right after a ticket,
    /// against what it says, are lost. The runner sees both in one turn, or
    /// while it posts (`post_ms`).
    async fn reads_lost_after_a_ticket(n: usize, on: bool, post_ms: u64) -> usize {
        let mut lost = 0;
        for _ in 0..n {
            let g = gsx_answering(0).await;
            let slow = ResponseTemplate::new(204).set_delay(Duration::from_millis(post_ms));
            let a = app(slow).await;
            let o = Opts {
                features: Some((true, !on)),
                ..opts(g.port)
            };
            let mut h = start(&a, o);
            n_posts(&a, 1).await;
            if post_ms == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            h.features.send_replace(Some((true, !on)));
            h.cmd("r1", "gsx.read", json!({ "on": on })).await;
            let ms = Duration::from_secs(2);
            let as_told = |f: &Option<GsxFeed>| f.is_some() == on;
            // It must also stay so: past the next detections.
            let told = tokio::time::timeout(ms, h.out.wait_for(as_told)).await.is_ok();
            tokio::time::sleep(Duration::from_millis(80)).await;
            if !told || h.out.borrow().is_some() != on {
                lost += 1;
            }
        }
        lost
    }

    #[tokio::test]
    async fn a_gsx_read_right_after_a_ticket_is_not_lost() {
        for on in [true, false] {
            assert_eq!(reads_lost_after_a_ticket(RACES, on, 0).await, 0, "on: {on}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_gsx_read_right_after_a_ticket_is_not_lost_on_many_threads() {
        for on in [true, false] {
            assert_eq!(reads_lost_after_a_ticket(RACES, on, 0).await, 0, "on: {on}");
        }
    }

    #[tokio::test]
    async fn a_gsx_read_after_a_ticket_during_a_post_is_not_lost() {
        for on in [true, false] {
            assert_eq!(reads_lost_after_a_ticket(RACES / 4, on, 60).await, 0, "on: {on}");
        }
    }

    /// A ticket and a command that says nothing about reading, in one turn:
    /// whichever arm the runner takes, the ticket counts, and at once.
    #[tokio::test]
    async fn a_ticket_that_comes_with_another_command_counts_at_once() {
        for _ in 0..RACES {
            let g = gsx_answering(0).await;
            let a = app(ResponseTemplate::new(204)).await;
            let mut o = opts(g.port);
            // The next detection must not be what notices it.
            o.timing.detect_every = Duration::from_secs(600);
            let mut h = start(&a, o);
            h.out.wait_for(Option::is_some).await.unwrap();
            h.cmd("r1", "gsx.read", json!({"on":false})).await;
            h.out.wait_for(Option::is_none).await.unwrap();
            // Until it waits again.
            n_posts(&a, 2).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            h.features.send_replace(Some((true, true)));
            h.cmd("s1", "gsx.simbrief", json!({})).await;
            let read = tokio::time::timeout(Duration::from_secs(2), h.out.wait_for(Option::is_some));
            assert!(read.await.is_ok(), "the ticket ends what gsx.read said");
        }
    }

    #[tokio::test]
    async fn a_ticket_that_comes_with_another_command_is_asked_about_again() {
        let off = json!({ "error": "disabled" });
        for _ in 0..RACES {
            let resp = ResponseTemplate::new(503).set_body_json(off.clone());
            let a = app(resp).await;
            let mut o = Opts {
                installed: false,
                ..opts(refused_port())
            };
            o.timing.detect_every = Duration::from_secs(600);
            let h = start(&a, o);
            n_posts(&a, 1).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            h.features.send_replace(Some((true, true)));
            h.cmd("s1", "gsx.simbrief", json!({})).await;
            n_posts(&a, 2).await;
        }
    }

    #[tokio::test]
    async fn a_ticket_during_the_post_that_gets_disabled_counts() {
        let off = json!({ "error": "disabled" });
        let resp = ResponseTemplate::new(503).set_body_json(off);
        let a = app(resp.set_delay(Duration::from_millis(150))).await;
        let o = Opts {
            installed: false,
            ..opts(refused_port())
        };
        let h = start(&a, o);
        n_posts(&a, 1).await;
        h.features.send_replace(Some((true, true)));
        n_posts(&a, 2).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(posts(&a).await.len(), 2, "once per ticket");
    }

    /// Tries per race; more only take longer.
    const RACES: usize = 20;

    #[tokio::test]
    async fn disabled_stops_posting_until_the_next_ticket() {
        fixtures::limit(async {
            let a = MockServer::start().await;
            let off = json!({ "error": "disabled" });
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(503).set_body_json(off))
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&a)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(204))
                .with_priority(5)
                .mount(&a)
                .await;
            let h = start(
                &a,
                Opts {
                    installed: false,
                    ..opts(refused_port())
                },
            );
            n_posts(&a, 1).await;
            quiet().await;
            assert_eq!(posts(&a).await.len(), 1, "no retries while switched off");
            h.features.send_replace(Some((true, true)));
            n_posts(&a, 2).await;
            quiet().await;
            assert_eq!(posts(&a).await.len(), 2, "accepted, then quiet");
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_credential_stops_until_it_changes() {
        fixtures::limit(async {
            let a = app(ResponseTemplate::new(401).set_body_json(json!({ "error": "revoked" }))).await;
            let h = start(
                &a,
                Opts {
                    installed: false,
                    ..opts(refused_port())
                },
            );
            n_posts(&a, 1).await;
            quiet().await;
            assert_eq!(posts(&a).await.len(), 1);
            h.credential.send_replace(Some("snc_2".into()));
            n_posts(&a, 2).await;
            let reqs = a.received_requests().await.unwrap();
            assert_eq!(reqs[1].headers["authorization"], "Bearer snc_2");
        })
        .await;
    }

    #[tokio::test]
    async fn an_invalid_body_is_not_resent() {
        fixtures::limit(async {
            let bad = json!({ "error": "invalid_body", "path": "health.code" });
            let a = app(ResponseTemplate::new(400).set_body_json(bad)).await;
            let _h = start(
                &a,
                Opts {
                    installed: false,
                    ..opts(refused_port())
                },
            );
            n_posts(&a, 1).await;
            quiet().await;
            assert_eq!(posts(&a).await.len(), 1);
        })
        .await;
    }

    async fn gsx_answering(wait_ms: u64) -> FakeGsx {
        let script = vec![(vec![HELLO.into(), snapshot("Gate H1")], false)];
        fake_gsx_answering(script, Some((Duration::from_millis(wait_ms), true))).await
    }

    fn sent(g: &FakeGsx) -> Vec<Value> {
        g.got.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn a_gate_runs_on_gsx_and_its_result_lands_on_the_block() {
        fixtures::limit(async {
            let g = gsx_answering(0).await;
            let a = app(ResponseTemplate::new(204)).await;
            let mut h = start(&a, opts(g.port));
            h.out.wait_for(Option::is_some).await.unwrap();
            h.cmd("c1", "gsx.gate", json!({"gate":"Gate H2"})).await;
            h.last_is("c1", true, None).await;
            let got = sent(&g);
            assert_eq!(got.len(), 1);
            assert_eq!(got[0]["verb"], "gate.select");
            assert_eq!(got[0]["args"]["gate"], " Gate H2 ");
            h.cmd("c2", "gsx.simbrief", json!({})).await;
            h.last_is("c2", true, None).await;
            assert_eq!(sent(&g)[1]["args"]["command"], "RELOAD_SIMBRIEF");
        })
        .await;
    }

    #[tokio::test]
    async fn a_gate_gsx_does_not_list_is_unknown_and_not_sent() {
        fixtures::limit(async {
            let g = gsx_answering(0).await;
            let a = app(ResponseTemplate::new(204)).await;
            let mut h = start(&a, opts(g.port));
            h.out.wait_for(Option::is_some).await.unwrap();
            h.cmd("c1", "gsx.gate", json!({"gate":"Gate 999"})).await;
            h.last_is("c1", false, Some("unknown_gate")).await;
            h.cmd("c2", "gsx.gate", json!({"gate":"gate h2"})).await;
            h.last_is("c2", false, Some("unknown_gate")).await;
            assert!(sent(&g).is_empty(), "GSX was never asked");
        })
        .await;
    }

    #[tokio::test]
    async fn a_command_older_than_10_s_is_dropped() {
        fixtures::limit(async {
            let g = gsx_answering(0).await;
            let a = app(ResponseTemplate::new(204)).await;
            let mut h = start(&a, opts(g.port));
            h.out.wait_for(Option::is_some).await.unwrap();
            let old = Instant::now().checked_sub(Duration::from_secs(11)).unwrap();
            h.cmd_at(old, "c1", "gsx.gate", json!({"gate":"Gate H2"})).await;
            h.cmd("c2", "gsx.simbrief", json!({})).await;
            h.last_is("c2", true, None).await;
            let got = sent(&g);
            assert_eq!(got.len(), 1, "c1 never ran");
            assert_eq!(got[0]["verb"], "command.run");
        })
        .await;
    }

    #[tokio::test]
    async fn a_ticket_during_the_redial_wait_clears_the_read_override() {
        fixtures::limit(async {
            // Probe 1 stays open; the reading session (2) drops at once.
            let up = (vec![HELLO.into(), snapshot("Gate H1")], false);
            let drops = (vec![HELLO.into(), snapshot("Gate H1")], true);
            let g = fake_gsx(vec![up.clone(), drops, up]).await;
            let a = app(ResponseTemplate::new(204)).await;
            let timing = GsxTiming {
                reconnect_after: Duration::from_millis(400),
                ..fast()
            };
            let o = Opts {
                features: Some((true, false)),
                timing,
                ..opts(g.port)
            };
            let h = start(&a, o);
            n_posts(&a, 1).await;
            h.cmd("r1", "gsx.read", json!({"on":true})).await;
            until("the session dropped", async || g.closed.load(Ordering::SeqCst) >= 1).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            // Inside the 400 ms wait: the ticket says GSX is not read.
            h.features.send_replace(Some((true, false)));
            tokio::time::sleep(Duration::from_millis(700)).await;
            assert_eq!(*h.out.borrow(), None, "the override outlived the ticket");
            let last = posts(&a).await.last().cloned().unwrap();
            assert_eq!(health(&last)["reading"], false);
        })
        .await;
    }

    #[tokio::test]
    async fn the_same_gsx_read_twice_probes_once() {
        fixtures::limit(async {
            let g = gsx_answering(0).await;
            let a = app(ResponseTemplate::new(204)).await;
            let timing = GsxTiming {
                detect_every: Duration::from_secs(30),
                ..fast()
            };
            let o = Opts {
                features: Some((true, false)),
                timing,
                ..opts(g.port)
            };
            let mut h = start(&a, o);
            n_posts(&a, 1).await;
            h.tray.send_replace(false);
            until("a probe for the tray", async || g.accepts.load(Ordering::SeqCst) >= 2).await;
            quiet().await;
            let before = g.accepts.load(Ordering::SeqCst);
            h.cmd("r1", "gsx.read", json!({"on":true})).await;
            until("a probe for r1", async || g.accepts.load(Ordering::SeqCst) > before).await;
            h.cmd("r2", "gsx.read", json!({"on":true})).await;
            quiet().await;
            assert_eq!(g.accepts.load(Ordering::SeqCst), before + 1, "r2 changed nothing");
            // Tray back on: reading, and r2's ok is the last result.
            h.tray.send_replace(true);
            h.last_is("r2", true, None).await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_second_command_while_one_runs_is_busy() {
        fixtures::limit(async {
            let g = gsx_answering(400).await;
            let a = app(ResponseTemplate::new(204)).await;
            let mut h = start(&a, opts(g.port));
            h.out.wait_for(Option::is_some).await.unwrap();
            h.cmd("c1", "gsx.gate", json!({"gate":"Gate H2"})).await;
            until("c1 at GSX", async || sent(&g).len() == 1).await;
            h.cmd("c2", "gsx.simbrief", json!({})).await;
            h.last_is("c2", false, Some("busy")).await;
            h.last_is("c1", true, None).await;
            assert_eq!(sent(&g).len(), 1, "c2 never reached GSX");
        })
        .await;
    }

    #[tokio::test]
    async fn commands_while_not_reading_are_not_run() {
        fixtures::limit(async {
            let g = gsx_answering(0).await;
            let a = app(ResponseTemplate::new(204)).await;
            let o = Opts {
                features: Some((true, false)),
                ..opts(g.port)
            };
            let h = start(&a, o);
            n_posts(&a, 1).await;
            h.cmd("c1", "gsx.gate", json!({"gate":"Gate H2"})).await;
            h.cmd("c2", "gsx.simbrief", json!({})).await;
            quiet().await;
            assert!(sent(&g).is_empty());
            assert_eq!(*h.out.borrow(), None);
        })
        .await;
    }

    #[tokio::test]
    async fn services_and_pushback_never_reach_gsx() {
        fixtures::limit(async {
            let g = gsx_answering(0).await;
            let a = app(ResponseTemplate::new(204)).await;
            let mut h = start(&a, opts(g.port));
            h.out.wait_for(Option::is_some).await.unwrap();
            h.cmd("c1", "gsx.service", json!({"service":"Boarding"})).await;
            h.cmd("c2", "gsx.push", json!({})).await;
            h.cmd("c3", "gsx.gate", json!({"gate":"Gate H2"})).await;
            h.last_is("c3", true, None).await;
            assert_eq!(sent(&g).len(), 1, "only the gate");
        })
        .await;
    }

    #[tokio::test]
    async fn gsx_read_off_holds_until_the_next_ticket() {
        fixtures::limit(async {
            let g = gsx_answering(0).await;
            let a = app(ResponseTemplate::new(204)).await;
            let mut h = start(&a, opts(g.port));
            h.out.wait_for(Option::is_some).await.unwrap();
            h.cmd("r1", "gsx.read", json!({"on":false})).await;
            h.out.wait_for(Option::is_none).await.unwrap();
            n_posts(&a, 2).await;
            assert_eq!(health(&posts(&a).await[1])["reading"], false);
            quiet().await;
            assert_eq!(*h.out.borrow(), None, "still off");
            // The next ticket wins again.
            h.features.send_replace(Some((true, true)));
            h.out.wait_for(Option::is_some).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn gsx_read_on_reads_against_the_ticket_and_says_ok() {
        fixtures::limit(async {
            let g = gsx_answering(0).await;
            let a = app(ResponseTemplate::new(204)).await;
            let o = Opts {
                features: Some((true, false)),
                ..opts(g.port)
            };
            let mut h = start(&a, o);
            n_posts(&a, 1).await;
            h.cmd("r1", "gsx.read", json!({"on":true})).await;
            h.last_is("r1", true, None).await;
            h.features.send_replace(Some((true, false)));
            h.out.wait_for(Option::is_none).await.unwrap();
        })
        .await;
    }

    /// The read loop on its own: GSX's snapshot parked at H1 is already on
    /// the socket and an EFB command already waits when the loop starts, so
    /// the gate probe is due at the same time as the command.
    #[tokio::test]
    async fn a_command_that_waits_when_the_probe_is_due_goes_first() {
        fixtures::limit(async {
            let mut snap: Value = serde_json::from_str(&snapshot("Gate H1")).unwrap();
            snap["menuShown"] = json!(false);
            let script = vec![HELLO.to_string(), snap.to_string()];
            let g = fake_gsx_answering(vec![(script, false)], Some((Duration::ZERO, true))).await;
            fixtures::capture_log();
            let (client, _) = GsxClient::connect(g.port).await.unwrap_or_else(|_| panic!("refused"));
            // The snapshot is in the socket's buffer.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let (probe_out, mut bodies) = mpsc::channel(4);
            // Held: a watch whose sender is gone ends the loop.
            let (_extras, extras) = watch::channel(SimExtras::default());
            let reading = Reading {
                on_ground: watch::channel(None).1,
                weight: watch::channel(Weight::default()).1,
                extras,
                out: watch::channel(None).0,
                latch: Arc::default(),
                waits: Arc::default(),
                messages: Arc::default(),
                bills: Arc::default(),
                hands: Arc::new(Mutex::new(Hands::new(Duration::ZERO))),
                restart: Arc::default(),
                clock: Arc::new(crate::frame::now_ms),
                probes: Arc::default(),
                probe_out,
                probe_hold: Duration::ZERO,
            };
            let s = Session::new(reading, watch::channel(true).0);
            let (tx, rx) = mpsc::channel(READER_QUEUE);
            tx.send(ToReader::Run("c1".into(), Cmd::Simbrief, Instant::now()))
                .await
                .unwrap();
            let task = tokio::spawn(read_loop(client, s, rx));
            let body = tokio::time::timeout(Duration::from_secs(5), bodies.recv()).await;
            assert!(
                body.is_ok_and(|b| b.is_some()),
                "{:#?} {:?}",
                fixtures::logged(),
                sent(&g)
            );
            let verbs: Vec<Value> = sent(&g).iter().map(|c| c["verb"].clone()).collect();
            assert_eq!(verbs, ["command.run", "gate.select"]);
            task.abort();
        })
        .await;
    }

    fn frame() -> Frame {
        let own = crate::frame::Own {
            lat: 52.3,
            lon: 4.7,
            alt_ft: 0.0,
            gs_kt: 0.0,
            hdg: 0.0,
            trk: 0.0,
            vs_fpm: 0.0,
            on_ground: true,
            fuel_kg: None,
            gw_kg: None,
            zulu_sec: None,
            placed_at: None,
            crashed_at: None,
            callsign: None,
            tl: None,
        };
        Frame::new(SimKind::Msfs, 1, own)
    }

    fn feed() -> GsxFeed {
        let mut st = GsxState::default();
        if let Msg::Update(u) = Msg::parse(&serde_json::from_str(&snapshot("Gate H1")).unwrap()) {
            st.apply(u);
        }
        GsxFeed {
            block: block(&st, &SimExtras::default(), None, &Default::default()),
            parkings: parkings(&st),
            bills: vec![],
        }
    }

    #[test]
    fn frames_carry_the_block_and_gates_when_due() {
        let (mut em, t0) = (Emitter::default(), std::time::Instant::now());
        let f = frame();
        let at = |ms| t0 + Duration::from_millis(ms);
        let plain = frame_json(&f, Some("0123456789ab"), &mut em, None, at(0));
        assert!(!plain.contains("gsx"));
        let fd = feed();
        let v: Value = serde_json::from_str(&frame_json(&f, None, &mut em, Some(&fd), at(250))).unwrap();
        assert_eq!(v["gsx"]["gate"], "Gate H1");
        assert_eq!(v["gsxParkings"]["apt"], "EHAM");
        let next = frame_json(&f, Some("0123456789ab"), &mut em, Some(&fd), at(500));
        assert!(!next.contains("gsx"), "unchanged: nothing until the heartbeat");
        assert!(next.contains(r#""tl":"0123456789ab""#));
        let gone = frame_json(&f, None, &mut em, None, at(750));
        assert!(gone.contains(r#""gsx":null"#));
        assert!(!frame_json(&f, None, &mut em, None, at(1000)).contains("gsx"));
    }

    #[test]
    fn receipts_ride_on_a_frame_when_due_also_without_a_block() {
        let (mut em, t0) = (Emitter::default(), std::time::Instant::now());
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut fd = feed();
        assert!(!frame_json(&frame(), None, &mut em, Some(&fd), at(0)).contains("gsxBills"));
        fd.bills.push(GsxBill {
            at: 7,
            apt: "XAAA".into(),
            k: "CATERING".into(),
            op: "Acme".into(),
            cur: "€".into(),
            amt: 47.25,
        });
        let mut v: Value = serde_json::from_str(&frame_json(&frame(), None, &mut em, Some(&fd), at(250))).unwrap();
        let want = json!([{"at":7,"apt":"XAAA","k":"CATERING","op":"Acme","cur":"€","amt":47.25}]);
        assert_eq!(v["gsxBills"].take(), want);
        assert_eq!(v.get("gsx"), None, "the block is not due");
        let next = frame_json(&frame(), None, &mut em, Some(&fd), at(500));
        assert!(!next.contains("gsxBills"));
        assert!(frame_json(&frame(), None, &mut em, Some(&fd), at(60_250)).contains("gsxBills"));
        assert!(!frame_json(&frame(), None, &mut em, None, at(60_500)).contains("gsxBills"));
    }

    #[test]
    fn a_feed_without_gates_sends_no_gate_list() {
        let (mut em, t0) = (Emitter::default(), std::time::Instant::now());
        let fd = GsxFeed {
            parkings: None,
            ..feed()
        };
        let json = frame_json(&frame(), None, &mut em, Some(&fd), t0);
        assert!(json.contains(r#""gsx":{"#) && !json.contains("gsxParkings"));
        // The gate list arrives later: it goes out on the next frame.
        let json = frame_json(&frame(), None, &mut em, Some(&feed()), t0);
        assert!(json.contains("gsxParkings"));
    }
}
