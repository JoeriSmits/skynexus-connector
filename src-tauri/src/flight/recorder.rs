//! Turns readings into uploads. Pure: the caller hands in every reading with
//! the time, so the same code runs in the tests and in a flight.
//!
//! Three uploads, all `{v: 1, kind, sim: "msfs", aircraft, connector}` and:
//! - `takeoff`: from the start of the roll until [`CLIMB_S`] after lift-off.
//! - `landing`: the last [`APPROACH_S`] before the touchdown until the
//!   aircraft is slow.
//!   Both have `at` (ms, real time, of the lift-off or touchdown), `cols` and
//!   `rows` (the first column is seconds from `at`; a value that is no number
//!   is null) and `vars` (`{name: [[seconds, value], ...]}`: what it was, then
//!   its changes).
//! - `log`: per variable what came in over the whole flight, without a
//!   position and without a time of day.
//!
//! Nothing here judges a value: that is for SkyNexus, which can be corrected
//! without a new release. Only what is no number at all is left out.

#![cfg_attr(
    not(test),
    deny(clippy::indexing_slicing, clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::collections::{BTreeMap, VecDeque};

use serde_json::{json, Value};

use super::vars::Var;

/// The take-off is kept this long after lift-off.
pub const CLIMB_S: f64 = 240.0;
/// The approach is kept this long before the touchdown.
pub const APPROACH_S: f64 = 480.0;
/// The roll is looked back on this far.
const ROLL_S: f64 = 100.0;
/// Every tenth of a second is kept this long before and after the touchdown.
const FINE_BEFORE_S: f64 = 20.0;
const FINE_AFTER_S: f64 = 10.0;
/// A landing ends below this speed, or after this long.
const SLOW_KT: f64 = 30.0;
const ROLLOUT_S: f64 = 150.0;
/// Back in the air for longer than this it was a touch-and-go, not a bounce.
const BOUNCE_S: f64 = 12.0;
/// On the ground again within this it was no lift-off.
const HOP_S: f64 = 6.0;
/// In the air for less than this there is no landing.
const MIN_AIR_S: f64 = 20.0;
/// Standing still this long after a landing ends the flight's log.
const PARKED_S: f64 = 120.0;
/// Two readings never count as further apart: loading and stutters.
const MAX_STEP_S: f64 = 3.0;
/// Moved further between two readings than any aircraft flies: slew, or
/// another flight.
const MAX_JUMP_DEG: f64 = 0.1;
/// Changes kept per variable.
const MAX_CHANGES: usize = 40;
/// Of the log: the first and the last changes per variable. One that changes
/// more often says enough with half of them.
const LOG_FIRST: usize = 8;
const LOG_LAST: usize = 8;
const LOG_BUSY: u32 = 16;
/// The largest upload; the server takes 96 KB.
pub const MAX_BODY: usize = 80 * 1024;

/// The columns of a frame block (`sim::flight_vars::FRAME_DATUMS`).
mod col {
    pub const ABS: usize = 0;
    pub const LAT: usize = 1;
    pub const LON: usize = 2;
    pub const ALT: usize = 3;
    pub const AGL: usize = 4;
    pub const AGL_WHEELS: usize = 5;
    pub const GS: usize = 6;
    pub const IAS: usize = 7;
    pub const VS: usize = 8;
    pub const VEL_Y: usize = 9;
    pub const G: usize = 10;
    pub const PITCH: usize = 11;
    pub const BANK: usize = 12;
    pub const HDG: usize = 13;
    pub const TRK: usize = 14;
    pub const DECEL: usize = 15;
    pub const GROUND: usize = 17;
}

/// What goes into `rows` after the seconds: column of the block, name,
/// decimals and a factor (MSFS counts nose down and left bank as positive).
const KEPT: [(usize, &str, i32, f64); 15] = [
    (col::LAT, "lat", 6, 1.0),
    (col::LON, "lon", 6, 1.0),
    (col::ALT, "alt", 1, 1.0),
    (col::AGL, "agl", 1, 1.0),
    (col::AGL_WHEELS, "wheels", 1, 1.0),
    (col::GS, "gs", 1, 1.0),
    (col::IAS, "ias", 1, 1.0),
    (col::VS, "vs", 0, 1.0),
    (col::VEL_Y, "climb", 1, 1.0),
    (col::G, "g", 2, 1.0),
    (col::PITCH, "pitch", 1, -1.0),
    (col::BANK, "bank", 1, -1.0),
    (col::HDG, "hdg", 1, 1.0),
    (col::TRK, "trk", 1, 1.0),
    (col::DECEL, "accel", 1, 1.0),
];

/// A number, or nothing.
fn finite(v: Option<&f64>) -> Option<f64> {
    v.copied().filter(|v| v.is_finite() && v.abs() < 1e9)
}

fn round(v: f64, decimals: i32) -> f64 {
    let f = 10f64.powi(decimals);
    let r = (v * f).round() / f;
    // No "-0.0".
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

/// One reading as it is kept.
#[derive(Debug, Clone)]
struct Sample {
    t: f64,
    gs: f64,
    ground: bool,
    values: [Option<f64>; KEPT.len()],
}

impl Sample {
    fn json(&self, zero: f64) -> Value {
        let mut out = Vec::with_capacity(KEPT.len() + 2);
        out.push(json!(round(self.t - zero, 2)));
        out.extend(self.values.iter().map(|v| json!(v)));
        out.push(json!(u8::from(self.ground)));
        Value::Array(out)
    }

    /// Of the readings that share a tenth of a second the last one counts,
    /// with the highest g of them: the peak of a touchdown lasts a frame.
    fn merge(&mut self, later: Sample) {
        let peak = |s: &Sample| {
            KEPT.iter()
                .zip(&s.values)
                .find(|(k, _)| k.0 == col::G)
                .and_then(|(_, v)| *v)
        };
        let g = match (peak(self), peak(&later)) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let ground = self.ground || later.ground;
        let t = self.t;
        *self = later;
        (self.t, self.ground) = (t, ground);
        if let Some((_, v)) = KEPT.iter().zip(self.values.iter_mut()).find(|(k, _)| k.0 == col::G) {
            *v = g;
        }
    }
}

/// A row of samples with at least `every` seconds in between.
#[derive(Debug, Default)]
struct Track(VecDeque<Sample>);

impl Track {
    fn add(&mut self, s: &Sample, every: f64) {
        if self.0.back().is_none_or(|b| s.t - b.t >= every - 1e-6) {
            self.0.push_back(s.clone());
        }
    }

    /// One per tenth of a second, whatever the frame rate.
    fn add_fine(&mut self, s: &Sample) {
        let tenth = |s: &Sample| (s.t * 10.0).floor();
        match self.0.back_mut() {
            Some(b) if tenth(b) == tenth(s) => b.merge(s.clone()),
            _ => self.0.push_back(s.clone()),
        }
    }

    fn forget_before(&mut self, t: f64) {
        while self.0.front().is_some_and(|s| s.t < t) {
            self.0.pop_front();
        }
    }
}

/// A take-off or a landing being written.
#[derive(Debug)]
struct Part {
    rows: Track,
    /// The lift-off or the touchdown.
    zero: f64,
    at_ms: u64,
}

#[derive(Debug, Default)]
enum Phase {
    /// Nothing known yet, or on the ground.
    #[default]
    Ground,
    Air,
    Rollout {
        landing: Part,
        /// Since when it is off the ground again.
        up: Option<f64>,
    },
}

/// One variable over the flight.
#[derive(Debug, Clone, Default)]
struct Seen {
    /// The changes, oldest first.
    recent: VecDeque<(f64, f64)>,
    first: Vec<(f64, f64)>,
    min: f64,
    max: f64,
    changes: u32,
    /// Readings that were no number.
    odd: u32,
    refused: Option<u32>,
}

impl Seen {
    fn push(&mut self, t: f64, v: f64) {
        let Some(v) = finite(Some(&v)) else {
            self.odd = self.odd.saturating_add(1);
            return;
        };
        let v = round(v, 4);
        match self.recent.back() {
            None => (self.min, self.max) = (v, v),
            Some(last) if last.1 == v => return,
            Some(_) => {
                self.changes = self.changes.saturating_add(1);
                self.min = self.min.min(v);
                self.max = self.max.max(v);
            }
        }
        if self.first.len() < LOG_FIRST {
            self.first.push((t, v));
        }
        self.recent.push_back((t, v));
        while self.recent.len() > MAX_CHANGES.max(LOG_LAST) {
            self.recent.pop_front();
        }
    }

    /// A new flight: only what it is now stays.
    fn restart(&mut self) {
        let now = self.recent.back().copied();
        let refused = self.refused;
        *self = Seen::default();
        self.refused = refused;
        if let Some((t, v)) = now {
            self.push(t, v);
        }
    }

    /// What it was at `from`, then its changes until `to`; the newest `max`.
    fn window(&self, from: f64, to: f64, max: usize) -> Vec<(f64, f64)> {
        let before = self.recent.iter().rev().find(|c| c.0 <= from).map(|c| (from, c.1));
        let within: Vec<_> = self
            .recent
            .iter()
            .filter(|c| c.0 > from && c.0 <= to)
            .copied()
            .collect();
        let skip = within.len().saturating_sub(max);
        before
            .filter(|_| skip == 0)
            .into_iter()
            .chain(within.into_iter().skip(skip))
            .collect()
    }
}

/// How the frames themselves came in.
#[derive(Debug, Default)]
struct Frames {
    count: u64,
    /// Blocks MSFS left something out of.
    short: u32,
    /// The longest gap near a runway, in real seconds.
    gap: f64,
    /// Lowest, highest and how often no number, per column of [`KEPT`].
    ranges: [Option<(f64, f64)>; KEPT.len()],
    odd: [u32; KEPT.len()],
}

/// What the recorder needs from the feed now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pace {
    /// Once a second is enough.
    Second,
    /// Near a runway: every simulation frame.
    Frame,
}

pub struct Recorder {
    vars: Vec<Var>,
    seen: Vec<Seen>,
    aircraft: Option<String>,
    /// Seconds in the simulator, standing still while it is paused.
    clock: f64,
    /// The last reading: real ms and `ABSOLUTE TIME`.
    last: Option<(u64, Option<f64>)>,
    last_place: Option<(f64, f64)>,
    pace: Pace,
    phase: Phase,
    roll: Track,
    approach: Track,
    fine: Track,
    takeoff: Option<Part>,
    /// Since when it flies.
    up: Option<f64>,
    still: Option<f64>,
    frames: Frames,
    /// Lift-offs and touchdowns of this log.
    marks: Vec<(f64, &'static str)>,
    out: Vec<Value>,
}

impl Recorder {
    pub fn new(vars: Vec<Var>) -> Self {
        Recorder {
            seen: vec![Seen::default(); vars.len()],
            vars,
            aircraft: None,
            clock: 0.0,
            last: None,
            last_place: None,
            pace: Pace::Second,
            phase: Phase::Ground,
            roll: Track::default(),
            approach: Track::default(),
            fine: Track::default(),
            takeoff: None,
            up: None,
            still: None,
            frames: Frames::default(),
            marks: Vec::new(),
            out: Vec::new(),
        }
    }

    pub fn pace(&self) -> Pace {
        self.pace
    }

    /// The uploads that are ready.
    pub fn take(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.out)
    }

    /// The loaded aircraft. Another one is another flight.
    pub fn title(&mut self, title: &str) {
        let title: String = title.trim().chars().filter(|c| !c.is_control()).take(120).collect();
        if title.is_empty() || self.aircraft.as_deref() == Some(title.as_str()) {
            return;
        }
        if self.aircraft.is_some() {
            self.end();
            self.seen.iter_mut().for_each(|s| *s = Seen::default());
        }
        self.aircraft = Some(title);
    }

    /// The flight stopped: back in the menus, or the simulator went away.
    pub fn end(&mut self) {
        if let Phase::Rollout { landing, up: None } = std::mem::take(&mut self.phase) {
            self.write("landing", &landing);
        }
        if let Some(t) = self.takeoff.take() {
            self.write("takeoff", &t);
        }
        self.write_log();
        self.forget_flight();
    }

    fn forget_flight(&mut self) {
        self.phase = Phase::Ground;
        self.roll = Track::default();
        self.approach = Track::default();
        self.fine = Track::default();
        self.takeoff = None;
        self.up = None;
        self.still = None;
        self.last = None;
        self.last_place = None;
        self.pace = Pace::Second;
    }

    pub fn var(&mut self, i: usize, v: f64) {
        let t = self.clock;
        if let Some(s) = self.seen.get_mut(i) {
            s.push(t, v);
        }
    }

    /// MSFS does not know this variable.
    pub fn refused(&mut self, i: usize, code: u32) {
        if let Some(s) = self.seen.get_mut(i) {
            s.refused = Some(code);
        }
    }

    /// A frame block that is not whole.
    pub fn short_frame(&mut self) {
        self.frames.short = self.frames.short.saturating_add(1);
    }

    /// One frame block at `now_ms`, real time.
    pub fn frame(&mut self, now_ms: u64, row: &[f64]) {
        let (Some(lat), Some(lon), Some(gs), Some(ground)) = (
            finite(row.get(col::LAT)).filter(|v| (-90.0..=90.0).contains(v)),
            finite(row.get(col::LON)).filter(|v| (-180.0..=180.0).contains(v)),
            finite(row.get(col::GS)).filter(|v| (0.0..2500.0).contains(v)),
            finite(row.get(col::GROUND)),
        ) else {
            // Without a place, a speed and the ground there is nothing to tell.
            self.short_frame();
            return;
        };
        let agl = finite(row.get(col::AGL));
        let ground = ground >= 0.5;
        // Seconds since the year 0: too large for `finite`.
        let abs = row.get(col::ABS).copied().filter(|v| v.is_finite());
        if !self.advance(now_ms, abs) {
            return;
        }
        if let Some((a, b)) = self.last_place.replace((lat, lon)) {
            let turn = (lon - b).abs();
            if (lat - a).abs() > MAX_JUMP_DEG || (turn.min(360.0 - turn) * lat.to_radians().cos()) > MAX_JUMP_DEG {
                self.forget_flight();
                self.last = Some((now_ms, abs));
                self.last_place = Some((lat, lon));
            }
        }
        let mut values = [None; KEPT.len()];
        let ranges = self.frames.ranges.iter_mut().zip(self.frames.odd.iter_mut());
        for ((slot, k), (range, odd)) in values.iter_mut().zip(&KEPT).zip(ranges) {
            *slot = finite(row.get(k.0)).map(|v| round(v * k.3, k.2));
            match (*slot, range.as_mut()) {
                (Some(v), Some(r)) => *r = (r.0.min(v), r.1.max(v)),
                (Some(v), None) => *range = Some((v, v)),
                (None, _) => *odd = odd.saturating_add(1),
            }
        }
        self.frames.count = self.frames.count.saturating_add(1);
        let s = Sample {
            t: self.clock,
            gs,
            ground,
            values,
        };
        self.step(&s, now_ms, agl);
        self.pace = if (ground && gs > 25.0) || (!ground && agl.is_none_or(|a| a < 300.0)) {
            Pace::Frame
        } else {
            Pace::Second
        };
    }

    /// Moves the clock on; false while the simulator stands still.
    fn advance(&mut self, now_ms: u64, abs: Option<f64>) -> bool {
        let Some((ms, before)) = self.last.replace((now_ms, abs)) else {
            return true;
        };
        if abs.is_some() && abs == before {
            return false;
        }
        let step = now_ms.saturating_sub(ms) as f64 / 1000.0;
        if self.pace == Pace::Frame {
            self.frames.gap = self.frames.gap.max(step);
        }
        self.clock += step.min(MAX_STEP_S);
        true
    }

    fn step(&mut self, s: &Sample, now_ms: u64, agl: Option<f64>) {
        match std::mem::take(&mut self.phase) {
            Phase::Ground => self.on_ground(s, now_ms),
            Phase::Air => self.in_air(s, now_ms, agl),
            Phase::Rollout { landing, up } => self.rolling_out(s, landing, up),
        }
    }

    fn on_ground(&mut self, s: &Sample, now_ms: u64) {
        if s.ground {
            self.roll.add(s, 0.5);
            self.roll.forget_before(s.t - ROLL_S);
            if s.gs >= 1.0 {
                self.still = None;
            } else if s.t - *self.still.get_or_insert(s.t) > PARKED_S && self.marks.iter().any(|m| m.1 == "landing") {
                self.write_log();
            }
            return;
        }
        self.phase = Phase::Air;
        self.up = Some(s.t);
        // Loaded in the air: a flight without a take-off.
        if self.roll.0.is_empty() {
            return;
        }
        let mut rows = std::mem::take(&mut self.roll);
        if let Some(i) = rows.0.iter().rposition(|r| r.gs < 5.0) {
            rows.0.drain(..i);
        }
        rows.add_fine(s);
        self.takeoff = Some(Part {
            rows,
            zero: s.t,
            at_ms: now_ms,
        });
        self.mark(s.t, "takeoff");
    }

    fn in_air(&mut self, s: &Sample, now_ms: u64, agl: Option<f64>) {
        let up = s.t - self.up.unwrap_or(s.t);
        if !s.ground {
            if let Some(t) = &mut self.takeoff {
                t.rows.add(s, if up < 20.0 { 0.5 } else { 3.0 });
                if up >= CLIMB_S {
                    if let Some(t) = self.takeoff.take() {
                        self.write("takeoff", &t);
                    }
                }
            }
            self.approach
                .add(s, if agl.is_some_and(|a| a < 1500.0) { 1.0 } else { 5.0 });
            self.approach.forget_before(s.t - APPROACH_S);
            self.fine.add_fine(s);
            self.fine.forget_before(s.t - FINE_BEFORE_S);
            self.phase = Phase::Air;
            return;
        }
        if up < HOP_S {
            // Not off the ground after all: the roll goes on.
            if let Some(t) = self.takeoff.take() {
                self.roll = t.rows;
                self.marks.pop();
            }
            self.up = None;
            self.approach = Track::default();
            self.fine = Track::default();
            self.on_ground(s, now_ms);
            return;
        }
        if let Some(t) = self.takeoff.take() {
            self.write("takeoff", &t);
        }
        let (mut rows, fine) = (std::mem::take(&mut self.approach), std::mem::take(&mut self.fine));
        self.up = None;
        if up < MIN_AIR_S {
            self.on_ground(s, now_ms);
            return;
        }
        if let Some(first) = fine.0.front().map(|f| f.t) {
            rows.0.retain(|r| r.t < first);
            rows.0.extend(fine.0);
        }
        rows.0.push_back(s.clone());
        self.mark(s.t, "landing");
        self.phase = Phase::Rollout {
            landing: Part {
                rows,
                zero: s.t,
                at_ms: now_ms,
            },
            up: None,
        };
    }

    fn rolling_out(&mut self, s: &Sample, mut landing: Part, up: Option<f64>) {
        let since = s.t - landing.zero;
        if since <= FINE_AFTER_S {
            landing.rows.add_fine(s);
        } else {
            landing.rows.add(s, 1.0);
        }
        let up = if s.ground { None } else { up.or(Some(s.t)) };
        if up.is_some_and(|u| s.t - u > BOUNCE_S) {
            // A touch-and-go: the landing is still to come.
            self.marks.pop();
            self.mark(landing.zero, "touch-and-go");
            self.up = up;
            self.phase = Phase::Air;
            return;
        }
        if s.ground && (since > ROLLOUT_S || (since > 3.0 && s.gs < SLOW_KT)) {
            self.write("landing", &landing);
            self.on_ground(s, landing.at_ms);
            return;
        }
        self.phase = Phase::Rollout { landing, up };
    }

    fn mark(&mut self, t: f64, what: &'static str) {
        if self.marks.len() < 20 {
            self.marks.push((t, what));
        }
    }

    fn head(&self, kind: &str) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert("v".into(), json!(1));
        m.insert("kind".into(), json!(kind));
        m.insert("sim".into(), json!("msfs"));
        m.insert("aircraft".into(), json!(self.aircraft));
        m.insert("connector".into(), json!(env!("CARGO_PKG_VERSION")));
        m
    }

    fn write(&mut self, kind: &str, part: &Part) {
        let (Some(first), Some(last)) = (part.rows.0.front(), part.rows.0.back()) else {
            return;
        };
        let (from, to) = (first.t, last.t);
        let cols: Vec<&str> = std::iter::once("s")
            .chain(KEPT.iter().map(|k| k.1))
            .chain(std::iter::once("ground"))
            .collect();
        let rows: Vec<Value> = part.rows.0.iter().map(|s| s.json(part.zero)).collect();
        let mut body = self.head(kind);
        body.insert("at".into(), json!(part.at_ms));
        body.insert("cols".into(), json!(cols));
        body.insert("rows".into(), Value::Array(rows));
        // The fewer changes per variable, the smaller; the rows matter more.
        for max in [MAX_CHANGES, 15, 5, 0] {
            body.insert("vars".into(), self.windows(from, to, part.zero, max));
            let v = Value::Object(body.clone());
            if v.to_string().len() <= MAX_BODY {
                self.out.push(v);
                return;
            }
        }
    }

    /// Per variable that says something: not one that is 0 all the time.
    fn windows(&self, from: f64, to: f64, zero: f64, max: usize) -> Value {
        let mut out = BTreeMap::new();
        for (var, seen) in self.vars.iter().zip(&self.seen) {
            let changes = if max == 0 {
                Vec::new()
            } else {
                seen.window(from, to, max)
            };
            if changes.iter().any(|c| c.1 != 0.0) {
                let list: Vec<Value> = changes.iter().map(|c| json!([round(c.0 - zero, 2), c.1])).collect();
                out.insert(var.name.as_str(), list);
            }
        }
        json!(out)
    }

    /// Per variable that answered: its range and when it changed, at most
    /// `most` of the first changes and as many of the last.
    fn log_vars(&self, zero: f64, most: usize) -> Value {
        let mut vars = BTreeMap::new();
        for (var, s) in self.vars.iter().zip(&self.seen) {
            let mut v = serde_json::Map::new();
            if let Some(code) = s.refused {
                v.insert("refused".into(), json!(code));
            }
            if s.odd > 0 {
                v.insert("odd".into(), json!(s.odd));
            }
            if !s.first.is_empty() {
                let most = if s.changes > LOG_BUSY {
                    most.min(LOG_FIRST / 2)
                } else {
                    most
                };
                let first = s.first.iter().take(most);
                let known = first.clone().next_back().map_or(f64::INFINITY, |f| f.0);
                let late: Vec<_> = s.recent.iter().filter(|c| c.0 > known).collect();
                let skip = late.len().saturating_sub(most.min(LOG_LAST));
                let when = first.chain(late.into_iter().skip(skip));
                v.insert("range".into(), json!([s.min, s.max]));
                v.insert("changes".into(), json!(s.changes));
                v.insert(
                    "when".into(),
                    when.map(|c| json!([round(c.0 - zero, 0), c.1])).collect(),
                );
            }
            if !v.is_empty() {
                vars.insert(var.name.as_str(), Value::Object(v));
            }
        }
        json!(vars)
    }

    /// The log of the flight, if there was one, and a new one begins.
    fn write_log(&mut self) {
        if !self.marks.is_empty() {
            let zero = self.marks.first().map_or(0.0, |m| m.0);
            let at = |t: f64| round(t - zero, 0);
            let mut frame = serde_json::Map::new();
            for ((k, range), odd) in KEPT.iter().zip(&self.frames.ranges).zip(&self.frames.odd) {
                // The place says where the flight was: only whether it came in.
                let place = k.0 == col::LAT || k.0 == col::LON;
                let range = range.map(|r| json!([r.0, r.1])).filter(|_| !place);
                frame.insert(k.1.into(), json!({ "range": range, "odd": odd }));
            }
            let marks: Vec<Value> = self.marks.iter().map(|m| json!([at(m.0), m.1])).collect();
            let mut body = self.head("log");
            body.insert("marks".into(), json!(marks));
            body.insert(
                "frames".into(),
                json!({ "count": self.frames.count, "short": self.frames.short, "gap": round(self.frames.gap, 2) }),
            );
            body.insert("frame".into(), Value::Object(frame));
            let silent = self.vars.iter().zip(&self.seen);
            let silent = silent.filter(|(_, s)| s.first.is_empty() && s.refused.is_none());
            body.insert("silent".into(), silent.map(|(v, _)| v.name.as_str()).collect());
            for most in [LOG_FIRST, 2, 0] {
                body.insert("vars".into(), self.log_vars(zero, most));
                let v = Value::Object(body.clone());
                if v.to_string().len() <= MAX_BODY {
                    self.out.push(v);
                    break;
                }
            }
        }
        self.marks.clear();
        self.frames = Frames::default();
        self.seen.iter_mut().for_each(Seen::restart);
    }
}

#[cfg(test)]
#[path = "recorder_tests.rs"]
mod tests;
