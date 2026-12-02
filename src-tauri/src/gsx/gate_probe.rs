//! The gate probe, step 1: learns by which identifier GSX's `gate.select`
//! finds a parking, per airport and GSX profile, without anyone doing
//! anything, and posts it to `POST /api/connector/gsx-gate`.
//!
//! Parked at a gate, `gate.select` for that same gate is refused
//! (`already_parked`) and changes nothing, and the refusal names the gate
//! with its `bglName` and `number`. So the read loop asks GSX for the gate the
//! aircraft is parked at, by the identifiers [`super::commands::plan`] has for
//! it, in its order, and only:
//!
//! - while GSX is read and runs, the aircraft is parked there
//!   ([`super::parked::not_parked`]: `state` 5, the `parking` key that gate,
//!   every service quiet), GSX says its menu is not shown, no command of the
//!   EFB runs and [`super::hands::Hands`] is not off ([`look`]);
//! - once all that held for 20 s without a break ([`Hold`]);
//! - once per airport and gate, and at most 10 times per run ([`Probes`]);
//!   never again in a run after the route answered 404 or 503.
//!
//! At least 300 ms between two messages to GSX; before each one what GSX said
//! is heard and all of it is looked at again. It stops at the first answer
//! that is not `not_found` ([`goes_on`]); an ok (GSX prepared a gate although
//! the aircraft is parked there) stops it at once and is logged plainly.
//! Never `force`, never `revokeServices`, never a menu command, never a
//! pattern (the plan sends none). Its answers never go to the EFB as `last`
//! and never count in `Hands`. One log line per probe ([`line`]); the body
//! ([`body`]) is posted in the background ([`post_all`]), once more after
//! 30 s when that failed, and a failed post never touches reading GSX.

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::block::parkings;
use super::client::{CommandError, CommandResult};
use super::commands::{brief, plan, Try, ALREADY_SELECTED, LOG_VALUE, NOT_FOUND, NOT_READING, TIMEOUT};
use super::msg::{clean, Parking};
use super::parked::{not_parked, quiet, Spot};
use super::state::GsxState;
use crate::api::{ApiClient, ApiError};

/// The body's schema version.
pub const SCHEMA: u8 = 1;
/// How long everything must hold before a probe.
pub const HOLD: Duration = Duration::from_secs(20);
/// After a failed post, before the one retry.
pub const RETRY: Duration = Duration::from_secs(30);
/// Probes per run, at most.
pub const MAX_PROBES: usize = 10;
/// Tries of one probe, at most.
pub const MAX_TRIES: usize = 12;
/// The largest body the route takes, in bytes of its JSON.
pub const BODY_MAX: usize = 4_096;
const GATE_MAX: usize = 40;
const UI_MAX: usize = 80;
const VALUE_MAX: usize = 80;
const FIELD_MAX: usize = 40;
const CODE_MAX: usize = 40;
const VER_MAX: usize = 16;
const PARKINGS_MAX: usize = 5_000;
/// The code of an ok.
pub const OK: &str = "ok";
const ALREADY_PARKED: &str = "already_parked";

/// Why GSX is not probed now, for the log: the conditions [`look`] checks.
pub const NOT_RUNNING: &str = "GSX does not run";
pub const NO_AIRPORT: &str = "GSX has no airport that can be reported";
pub const NO_GATE: &str = "GSX has no gate that can be reported";
pub const MENU: &str = "GSX's menu is shown, or GSX does not say";
pub const NOT_ON_LIST: &str = "the gate is not once on GSX's list";
pub const NOT_PLANNED: &str = "the gate has nothing unique to ask by";
pub const PROBED: &str = "the gate was probed already, or probing is over for this run";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The aircraft parked at a gate that may be probed: where, and how GSX is
/// asked for it.
#[derive(Debug, Clone, PartialEq)]
pub struct Parked {
    pub airport: String,
    /// Its `uiGateName`, trimmed.
    pub gate: String,
    /// Its `uiName`, trimmed and cut.
    pub ui: Option<String>,
    pub tries: Vec<Try>,
}

/// An ICAO code as the route takes it: 3 to 4 of `[A-Z0-9]`.
fn reportable_airport(a: &str) -> bool {
    (3..=4).contains(&a.len()) && a.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Whether GSX may be probed now, and for what; why not otherwise. Every
/// condition but the time it held and that no EFB command runs (the read loop
/// does one thing at a time). `hands_off`: [`super::hands::Hands::off`].
/// `may`: whether this airport and gate may still be probed ([`Probes::may`]),
/// asked before anything costly, so a gate probed already costs nothing.
pub fn look(
    st: &GsxState,
    spot: &Spot,
    running: bool,
    hands_off: Option<&'static str>,
    may: &dyn Fn(&str, &str) -> bool,
) -> Result<Parked, &'static str> {
    if !running {
        return Err(NOT_RUNNING);
    }
    let airport = st.airport().filter(|a| reportable_airport(a)).ok_or(NO_AIRPORT)?;
    let padded = st.gate().ok_or(NO_GATE)?;
    let gate = padded.trim();
    if clean(gate, GATE_MAX).as_deref() != Some(gate) {
        return Err(NO_GATE);
    }
    if !may(airport, gate) {
        return Err(PROBED);
    }
    let p = st.parkings().iter().find(|p| p.is_called(gate)).ok_or(NOT_ON_LIST)?;
    let idle = !st.services().is_empty() && st.services().iter().all(|s| quiet(u64::from(s.state)));
    let names = [p.name.as_deref(), p.gate_name.as_deref()];
    if let Some(why) = not_parked(spot.state, spot.parking.as_deref(), names, idle) {
        return Err(why);
    }
    if spot.menu_shown != Some(false) {
        return Err(MENU);
    }
    let shown = parkings(st).map(|p| p.names);
    let h = st.handler().ok_or(NOT_ON_LIST)?;
    let planned = plan(gate, shown.as_deref(), &h.parkings, &h.bgl).map_err(|_| NOT_PLANNED)?;
    if let Some(why) = hands_off {
        return Err(why);
    }
    Ok(Parked {
        airport: airport.to_string(),
        gate: gate.to_string(),
        ui: p.name.as_deref().and_then(|n| clean(n, UI_MAX)),
        tries: planned.tries.into_iter().take(MAX_TRIES).collect(),
    })
}

/// How long [`look`] has said the same gate without a break.
#[derive(Debug, Default)]
pub struct Hold {
    since: Option<(String, String, Instant)>,
}

impl Hold {
    /// What [`look`] says now: the airport and gate, or nothing.
    pub fn see(&mut self, now: Option<(&str, &str)>, at: Instant) {
        let same = |(a, g, _): &(String, String, Instant)| now == Some((a.as_str(), g.as_str()));
        if !self.since.as_ref().is_some_and(same) {
            self.since = now.map(|(a, g)| (a.to_string(), g.to_string(), at));
        }
    }

    /// When it has held for `hold`, if it holds.
    pub fn due(&self, hold: Duration) -> Option<Instant> {
        self.since.as_ref().map(|(.., t)| *t + hold)
    }

    pub fn clear(&mut self) {
        self.since = None;
    }
}

/// What was probed in this run; the runner owns it, so it outlives sockets.
#[derive(Debug, Default)]
pub struct Probes {
    done: HashSet<(String, String)>,
    /// The route said 404 or 503: no more probes in this run.
    stopped: bool,
}

impl Probes {
    /// Whether this airport and gate may still be probed.
    pub fn may(&self, airport: &str, gate: &str) -> bool {
        let key = (airport.to_string(), gate.to_string());
        !self.stopped && self.done.len() < MAX_PROBES && !self.done.contains(&key)
    }

    /// A probe of it sends its first message.
    pub fn start(&mut self, airport: &str, gate: &str) {
        self.done.insert((airport.to_string(), gate.to_string()));
    }

    pub fn stop(&mut self) {
        self.stopped = true;
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }
}

/// Whether the probe asks by the next identifier after this answer: only
/// after `not_found`.
pub fn goes_on(code: &str) -> bool {
    code == NOT_FOUND
}

/// A code as the route takes it: 1 to 40 of `[a-z_]`.
fn reportable_code(c: &str) -> bool {
    (1..=CODE_MAX).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

/// GSX's answer as the code of a try: `ok`, its own code, `timeout` when it
/// did not answer, `not_reading` when it stopped or the socket failed;
/// `no_code` for a refusal without one, `other` for one the route would not take.
pub fn code_of(r: &Result<CommandResult, CommandError>) -> String {
    match r {
        Ok(r) if r.ok => OK.into(),
        Ok(r) => match r.code.as_deref() {
            None => "no_code".into(),
            Some(c) if reportable_code(c) => c.into(),
            Some(_) => "other".into(),
        },
        Err(CommandError::Timeout) => TIMEOUT.into(),
        Err(CommandError::Stopped | CommandError::Closed | CommandError::Send(_)) => NOT_READING.into(),
    }
}

/// What GSX's answer says of the gate: its BGL name and its number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub bgl: Option<String>,
    pub n: Option<u64>,
}

/// At most `max` UTF-16 code units of `s` (what JavaScript counts), as it is.
fn cut(s: &str, max: usize) -> String {
    let mut units = 0;
    s.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= max
        })
        .collect()
}

/// The gate of an `already_parked` or `already_selected` answer (`error.gate`,
/// else `payload.gate`); None for another answer or one without a gate.
pub fn found(code: &str, raw: &Value) -> Option<Found> {
    if code != ALREADY_PARKED && code != ALREADY_SELECTED {
        return None;
    }
    let gate = ["/error/gate", "/payload/gate"]
        .iter()
        .find_map(|at| raw.pointer(at).filter(|g| g.is_object()))?;
    let bgl = gate.get("bglName").and_then(Value::as_str);
    Some(Found {
        bgl: bgl.filter(|b| !b.trim().is_empty()).map(|b| cut(b, UI_MAX)),
        n: gate.get("number").and_then(Value::as_u64),
    })
}

/// Tells sceneries apart: the first 8 bytes of SHA-256 over GSX's parking
/// names (each `uiName`, else `uiGateName`, trimmed, empty ones left out,
/// sorted, each once, joined by `\n`), in lowercase hex.
pub fn profile(parkings: &[Parking]) -> String {
    fn name(p: &Parking) -> Option<&str> {
        p.name.as_deref().or(p.gate_name.as_deref()).map(str::trim)
    }
    let names: BTreeSet<&str> = parkings.iter().filter_map(name).filter(|n| !n.is_empty()).collect();
    let text = names.into_iter().collect::<Vec<_>>().join("\n");
    hex::encode(&Sha256::digest(text.as_bytes())[..8])
}

/// One try: the field, the value sent and GSX's answer ([`code_of`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Tried {
    pub field: &'static str,
    pub value: Value,
    pub code: String,
}

/// One probe, for the log and the post.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub airport: String,
    pub gate: String,
    pub ui: Option<String>,
    /// How many parkings GSX lists at the airport.
    pub parkings: usize,
    pub profile: String,
    pub tries: Vec<Tried>,
    pub found: Option<Found>,
    /// Why it stopped before an answer that ends it, if so.
    pub stopped: Option<&'static str>,
}

/// A value as the route takes it: text of at most `max` units, or a whole
/// number of 0 or more.
fn value(v: &Value, max: usize) -> Value {
    match v {
        Value::String(s) => json!(cut(s, max)),
        Value::Number(n) if n.is_u64() => v.clone(),
        other => json!(cut(&other.to_string(), max)),
    }
}

fn body_with(r: &Report, ver: &str, tries: &[Tried], max: usize) -> Value {
    let tries: Vec<Value> = tries
        .iter()
        .map(|t| json!({ "f": cut(t.field, FIELD_MAX), "v": value(&t.value, max), "c": t.code }))
        .collect();
    let found = r.found.as_ref().map(|f| json!({ "bgl": f.bgl, "n": f.n }));
    json!({
        "v": SCHEMA,
        "ver": ver,
        "apt": r.airport,
        "parkings": r.parkings.min(PARKINGS_MAX),
        "profile": r.profile,
        "gate": r.gate,
        "ui": r.ui,
        "tries": tries,
        "found": found,
    })
}

fn size(v: &Value) -> usize {
    serde_json::to_vec(v).map_or(usize::MAX, |b| b.len())
}

/// The POST body. `ui` and `found` are there as null when there is none, and
/// at most [`MAX_TRIES`] tries. When it would be over [`BODY_MAX`] the values
/// are shortened, and then the tries before the last one (the answer) left out.
pub fn body(r: &Report, ver: &str) -> Value {
    let ver = clean(ver, VER_MAX).unwrap_or_else(|| "0".into());
    let mut tries: Vec<Tried> = r.tries.iter().take(MAX_TRIES).cloned().collect();
    for max in [VALUE_MAX, 40, 16, 4] {
        let b = body_with(r, &ver, &tries, max);
        if size(&b) <= BODY_MAX {
            return b;
        }
    }
    loop {
        let b = body_with(r, &ver, &tries, 4);
        if size(&b) <= BODY_MAX || tries.len() <= 1 {
            return b;
        }
        tries.remove(tries.len() - 2);
    }
}

/// The probe in one line of the local log.
pub fn line(r: &Report) -> String {
    let tries: Vec<String> = r
        .tries
        .iter()
        .map(|t| format!("{} {}: {}", t.field, brief(&t.value, LOG_VALUE), t.code))
        .collect();
    let found = match &r.found {
        Some(f) => {
            let bgl = f.bgl.as_ref().map_or("none".into(), |b| brief(&json!(b), LOG_VALUE));
            let n = f.n.map_or("none".into(), |n| n.to_string());
            format!("bglName {bgl}, number {n}")
        }
        None => "nothing".into(),
    };
    let stopped = r.stopped.map_or(String::new(), |why| format!("; stopped: {why}"));
    let gate = brief(&json!(r.gate), LOG_VALUE);
    format!(
        "gsx: gate probe at {} {gate}, {} parkings, profile {}: {}; found {found}{stopped}",
        r.airport,
        r.parkings,
        r.profile,
        tries.join("; ")
    )
}

/// What became of one post.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Posted {
    Done,
    /// Try once more after the wait.
    Again,
    /// The route is not there or switched off: no more probes in this run.
    Stop,
}

async fn post_one(api: &ApiClient, credential: &str, body: &Value) -> Posted {
    match api.post_gsx_gate(credential, body).await {
        Ok(()) => Posted::Done,
        Err(
            e @ (ApiError::NotFound
            | ApiError::Disabled
            | ApiError::Unavailable { .. }
            | ApiError::NotConfigured { .. }),
        ) => {
            log::info!("gsx: SkyNexus does not take gate probes now ({e}); no more probes in this run");
            Posted::Stop
        }
        Err(e @ (ApiError::InvalidBody { .. } | ApiError::Unauthorized)) => {
            log::warn!("gsx: SkyNexus refused the gate probe ({e}); not resent");
            Posted::Done
        }
        Err(e) => {
            log::info!("gsx: cannot post the gate probe ({e})");
            Posted::Again
        }
    }
}

/// Posts the probes' bodies one after the other with the credential of the
/// moment, each once more after `retry` when that failed. A 404 or 503 stops
/// probing for the rest of the run, and drops what waits to be posted. Runs
/// until `bodies` closes.
pub async fn post_all(
    api: ApiClient,
    credential: watch::Receiver<Option<String>>,
    mut bodies: mpsc::Receiver<Value>,
    probes: Arc<Mutex<Probes>>,
    retry: Duration,
) {
    while let Some(body) = bodies.recv().await {
        // After a 404 or 503 what still waits is dropped too.
        if lock(&probes).stopped() {
            continue;
        }
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(retry).await;
            }
            let Some(c) = credential.borrow().clone() else {
                log::info!("gsx: the gate probe is not posted: signed out");
                break;
            };
            match post_one(&api, &c, &body).await {
                Posted::Done => break,
                Posted::Stop => {
                    lock(&probes).stop();
                    break;
                }
                Posted::Again if attempt == 0 => {
                    log::info!("gsx: retrying the gate probe in {} s", retry.as_secs());
                }
                Posted::Again => log::info!("gsx: the gate probe is not posted"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::commands::GATE_SELECT;
    use super::super::msg::Msg;
    use super::*;

    /// LPPT as Ramon's scenery has it: Stand 142 under Apron 14, and others.
    fn hd(gate: &str) -> Value {
        let p = |ui: &str, g: &str| json!({"uiName":ui,"uiGateName":g});
        json!({
            "airport":{"icao":"LPPT","parkings":[
                p("Apron 14| Stand 142", " Stand 142"),
                p("Apron 14| Stand 143", " Stand 143"),
                p("Gate 116", "Gate 116"),
            ]},
            "gate":{"uiGateName":gate,"uiName":"Apron 14| Stand 142"},
        })
    }

    fn services(states: &[u64]) -> Value {
        let s: Vec<Value> = states
            .iter()
            .enumerate()
            .map(|(i, n)| json!({"id":format!("S{i}"),"stateRaw":n}))
            .collect();
        json!(s)
    }

    struct World {
        st: GsxState,
        spot: Spot,
        running: bool,
        hands: Option<&'static str>,
    }

    fn put(w: &mut World, v: Value) {
        if let Msg::Update(mut u) = Msg::parse(&v) {
            if let Some(spot) = u.spot.take() {
                w.spot.apply(*spot);
            }
            w.st.apply(u);
        }
    }

    /// Parked at Stand 142, everything as it must be.
    fn parked() -> World {
        let mut w = World {
            st: GsxState::default(),
            spot: Spot::default(),
            running: true,
            hands: None,
        };
        put(
            &mut w,
            json!({"type":"snapshot","handlerData":hd(" Stand 142"),"services":services(&[1, 2, 3, 6]),
                "state":5,"parking":"Apron 14| Stand 142","menuShown":false}),
        );
        w
    }

    fn look_at(w: &World) -> Result<Parked, &'static str> {
        look(&w.st, &w.spot, w.running, w.hands, &|_: &str, _: &str| true)
    }

    #[test]
    fn a_gate_already_probed_is_not_planned_again() {
        let mut w = parked();
        let mut twice = hd(" Stand 142");
        twice["airport"]["parkings"][1]["uiGateName"] = json!("Stand 142 ");
        put(&mut w, patch("/handlerData", twice));
        let mut p = Probes::default();
        let of = |w: &World, p: &Probes| look(&w.st, &w.spot, true, None, &|a: &str, g: &str| p.may(a, g));
        assert_eq!(of(&w, &p), Err(NOT_PLANNED));
        p.start("LPPT", "Stand 142");
        assert_eq!(of(&w, &p), Err(PROBED), "before the list and the plan are looked at");
        let mut p = Probes::default();
        p.stop();
        assert_eq!(of(&parked(), &p), Err(PROBED));
    }

    fn patch(path: &str, v: Value) -> Value {
        json!({"type":"patch","path":path,"value":v})
    }

    #[test]
    fn parked_at_a_gate_on_the_list_with_everything_quiet_is_probed() {
        let p = look_at(&parked()).unwrap();
        assert_eq!((p.airport.as_str(), p.gate.as_str()), ("LPPT", "Stand 142"));
        assert_eq!(p.ui.as_deref(), Some("Apron 14| Stand 142"));
        let tries: Vec<(&str, Value)> = p.tries.iter().map(|t| (t.field, t.value.clone())).collect();
        assert_eq!(tries[0], ("uiGateName", json!(" Stand 142")));
        assert_eq!(tries.last().unwrap(), &("the digits of uiGateName", json!(142)));
        // The parking key by its gate name does too.
        let mut w = parked();
        put(&mut w, patch("/parking", json!("Stand 142")));
        assert!(look_at(&w).is_ok());
    }

    #[test]
    fn each_condition_broken_prevents_the_probe() {
        type Break = Box<dyn Fn(&mut World)>;
        let p = |path: &'static str, v: Value| -> Break { Box::new(move |w| put(w, patch(path, v.clone()))) };
        let mut cases: Vec<(&str, Break)> = vec![
            ("not running", Box::new(|w| w.running = false)),
            (
                "hands off",
                Box::new(|w| w.hands = Some("the pilot chooses a gate in GSX's menu")),
            ),
            ("no handlerData", p("/handlerData", json!(null))),
            ("no services", p("/services", json!(null))),
            ("no service at all", p("/services", json!([]))),
            ("state null", p("/state", json!(null))),
            ("state text", p("/state", json!("5"))),
            ("parking null", p("/parking", json!(null))),
            ("parking another", p("/parking", json!("Apron 14| Stand 143"))),
            ("menu shown", p("/menuShown", json!(true))),
            ("menu not said", p("/menuShown", json!(null))),
            ("menu odd", p("/menuShown", json!("no"))),
        ];
        for s in [0, 4, 5, 7, 8] {
            cases.push(("a service", p("/services", services(&[1, s]))));
        }
        for s in [0, 3, 4, 6, 8] {
            cases.push(("state", p("/state", json!(s))));
        }
        let mut other = hd(" Stand 142");
        other["airport"]["icao"] = json!("lppt");
        cases.push(("airport in lower case", p("/handlerData", other)));
        let mut other = hd(" Stand 142");
        other["airport"]["icao"] = json!("LPPTX");
        cases.push(("airport of 5", p("/handlerData", other)));
        cases.push(("no gate", p("/handlerData", hd("  "))));
        cases.push(("a gate not on the list", p("/handlerData", hd("Stand 99"))));
        let long = "G".repeat(41);
        let mut other = hd(&long);
        other["airport"]["parkings"][0]["uiGateName"] = json!(long);
        cases.push(("a gate name too long", p("/handlerData", other)));
        let mut twice = hd(" Stand 142");
        twice["airport"]["parkings"][1]["uiGateName"] = json!("Stand 142 ");
        cases.push(("a gate name twice", p("/handlerData", twice)));
        for (what, f) in cases {
            let mut w = parked();
            f(&mut w);
            assert!(look_at(&w).is_err(), "{what}");
        }
        // One as long as the EFB's gate list takes is probed.
        let mut w = parked();
        let ok = "G".repeat(24);
        let mut other = hd(&ok);
        other["airport"]["parkings"][0]["uiGateName"] = json!(ok);
        other["airport"]["parkings"][0]["uiName"] = json!(ok);
        put(&mut w, patch("/handlerData", other));
        put(&mut w, patch("/parking", json!(ok)));
        assert!(look_at(&w).is_ok());
    }

    #[test]
    fn the_hold_starts_over_at_every_break_and_every_other_gate() {
        let t0 = Instant::now();
        let s = |n: u64| t0 + Duration::from_secs(n);
        let mut h = Hold::default();
        assert_eq!(h.due(HOLD), None);
        h.see(Some(("LPPT", "Stand 142")), s(0));
        h.see(Some(("LPPT", "Stand 142")), s(15));
        assert_eq!(h.due(HOLD), Some(s(20)));
        h.see(None, s(16));
        assert_eq!(h.due(HOLD), None);
        h.see(Some(("LPPT", "Stand 142")), s(17));
        assert_eq!(h.due(HOLD), Some(s(37)));
        h.see(Some(("LPPT", "Stand 143")), s(18));
        assert_eq!(h.due(HOLD), Some(s(38)));
        h.see(Some(("EHAM", "Stand 143")), s(19));
        assert_eq!(h.due(HOLD), Some(s(39)));
        h.clear();
        assert_eq!(h.due(HOLD), None);
    }

    #[test]
    fn once_per_airport_and_gate_at_most_ten_and_never_after_a_stop() {
        let mut p = Probes::default();
        assert!(p.may("LPPT", "Stand 142"));
        p.start("LPPT", "Stand 142");
        assert!(!p.may("LPPT", "Stand 142"));
        assert!(p.may("LPPT", "Stand 143") && p.may("EHAM", "Stand 142"));
        for n in 1..MAX_PROBES {
            assert!(p.may("EHAM", &format!("G{n}")));
            p.start("EHAM", &format!("G{n}"));
        }
        assert!(!p.may("EHAM", "another"), "ten in this run");
        let mut p = Probes::default();
        p.stop();
        assert!(p.stopped() && !p.may("LPPT", "Stand 142"));
    }

    fn answer(ok: bool, code: Option<&str>) -> Result<CommandResult, CommandError> {
        Ok(CommandResult {
            ok,
            code: code.map(str::to_string),
            message: None,
            raw: json!({}),
        })
    }

    #[test]
    fn only_not_found_goes_on_and_every_answer_has_a_code_the_route_takes() {
        assert!(goes_on("not_found"));
        for c in [
            "ok",
            "already_parked",
            "already_selected",
            "ambiguous",
            "timeout",
            "not_reading",
            "other",
        ] {
            assert!(!goes_on(c), "{c}");
        }
        assert_eq!(code_of(&answer(true, None)), "ok");
        assert_eq!(code_of(&answer(true, Some("x"))), "ok");
        assert_eq!(code_of(&answer(false, Some("already_parked"))), "already_parked");
        assert_eq!(code_of(&answer(false, None)), "no_code");
        for odd in ["Not-Found", "", "x1", &"a".repeat(41)] {
            assert_eq!(code_of(&answer(false, Some(odd))), "other", "{odd}");
        }
        assert_eq!(code_of(&Err(CommandError::Timeout)), "timeout");
        assert_eq!(code_of(&Err(CommandError::Stopped)), "not_reading");
        assert_eq!(code_of(&Err(CommandError::Closed)), "not_reading");
    }

    #[test]
    fn found_is_the_gate_of_an_already_parked_or_selected_answer() {
        let no = |gate: Value| json!({"ok":false,"error":{"code":"already_parked","gate":gate}});
        let g = json!({"uiName":"Apron 14| Stand 142","bglName":"Parking 142","number":142});
        let want = Found {
            bgl: Some("Parking 142".into()),
            n: Some(142),
        };
        assert_eq!(found("already_parked", &no(g.clone())), Some(want.clone()));
        assert_eq!(found("already_selected", &no(g.clone())), Some(want.clone()));
        let in_payload = json!({"ok":false,"error":{"code":"already_parked"},"payload":{"gate":g}});
        assert_eq!(found("already_parked", &in_payload), Some(want));
        for code in ["ok", "not_found", "ambiguous"] {
            assert_eq!(found(code, &no(g.clone())), None, "{code}");
        }
        let none = Found { bgl: None, n: None };
        assert_eq!(found("already_parked", &no(json!({"uiName":"x"}))), Some(none.clone()));
        let odd = json!({"bglName":"  ","number":-1});
        assert_eq!(found("already_parked", &no(odd)), Some(none.clone()));
        let float = json!({"bglName":null,"number":1.5});
        assert_eq!(found("already_parked", &no(float)), Some(none));
        assert_eq!(found("already_parked", &no(json!(null))), None);
        assert_eq!(found("already_parked", &json!({"ok":false})), None);
        let long = found("already_parked", &no(json!({"bglName":"\u{e9}".repeat(90)}))).unwrap();
        assert_eq!(long.bgl.unwrap().chars().count(), 80);
    }

    fn parking(ui: Option<&str>, gate: Option<&str>) -> Parking {
        Parking {
            name: ui.map(str::to_string),
            gate_name: gate.map(str::to_string),
            ..Parking::default()
        }
    }

    #[test]
    fn the_profile_is_of_the_names_in_any_order() {
        let a = vec![
            parking(Some(" Apron 14| Stand 142 "), Some(" Stand 142")),
            parking(None, Some("Gate 116 ")),
            parking(Some("Gate 116"), None),
        ];
        let p = profile(&a);
        assert_eq!(
            p, "f43ec30641c29135",
            "SHA-256 of the sorted names, joined by a newline"
        );
        assert!(p.len() == 16 && p.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        let mut b = a.clone();
        b.reverse();
        assert_eq!(profile(&b), p);
        b.push(parking(Some("Gate 116"), Some("x")));
        assert_eq!(profile(&b), p, "each name once");
        b.push(parking(Some("Gate 117"), None));
        assert_ne!(profile(&b), p);
        assert_eq!(profile(&[parking(Some("Gate H1"), Some("other"))]), "c78b813856bb8599");
    }

    fn report(tries: Vec<Tried>, found: Option<Found>) -> Report {
        Report {
            airport: "LPPT".into(),
            gate: "Stand 142".into(),
            ui: Some("Apron 14| Stand 142".into()),
            parkings: 92,
            profile: "3f9a0c1d2b4e5a67".into(),
            tries,
            found,
            stopped: None,
        }
    }

    fn tried(field: &'static str, value: Value, code: &str) -> Tried {
        Tried {
            field,
            value,
            code: code.into(),
        }
    }

    #[test]
    fn the_body_is_the_contract() {
        let r = report(
            vec![
                tried("uiGateName", json!(" Stand 142"), "not_found"),
                tried("the digits of uiGateName", json!(142), "already_parked"),
            ],
            Some(Found {
                bgl: Some("Parking 142".into()),
                n: Some(142),
            }),
        );
        let want = json!({
            "v": 1, "ver": "0.2.3", "apt": "LPPT", "parkings": 92, "profile": "3f9a0c1d2b4e5a67",
            "gate": "Stand 142", "ui": "Apron 14| Stand 142",
            "tries": [
                { "f": "uiGateName", "v": " Stand 142", "c": "not_found" },
                { "f": "the digits of uiGateName", "v": 142, "c": "already_parked" }
            ],
            "found": { "bgl": "Parking 142", "n": 142 }
        });
        assert_eq!(body(&r, "0.2.3"), want);
        // Null, never left out.
        let mut bare = report(vec![tried("uiGateName", json!("x"), "timeout")], None);
        bare.ui = None;
        let b = body(&bare, "0.2.3");
        assert_eq!((b.get("ui"), b.get("found")), (Some(&Value::Null), Some(&Value::Null)));
        let none = report(vec![], Some(Found { bgl: None, n: None }));
        assert_eq!(body(&none, "0.2.3")["found"], json!({"bgl":null,"n":null}));
        bare.parkings = 9_999;
        assert_eq!(body(&bare, "0.2.3")["parkings"], 5_000);
        let ver = body(&bare, "0.2.3-a-very-long-pre-release")["ver"].clone();
        assert_eq!(ver.as_str().unwrap().len(), 16);
        assert_eq!(body(&bare, "")["ver"], "0", "never empty");
    }

    #[test]
    fn the_body_has_at_most_12_tries_and_fits_in_4096_bytes_with_its_answer() {
        let many: Vec<Tried> = (0..20)
            .map(|n| tried("uiName", json!(format!("G{n}")), "not_found"))
            .collect();
        let b = body(&report(many, None), "0.2.3");
        assert_eq!(b["tries"].as_array().unwrap().len(), 12);
        let long = tried("uiGateName", json!("x".repeat(200)), "not_found");
        assert_eq!(
            body(&report(vec![long], None), "0.2.3")["tries"][0]["v"]
                .as_str()
                .unwrap()
                .len(),
            80
        );
        // Text that takes 6 bytes a unit once escaped, everywhere it can be.
        let wide = "\u{1}".repeat(80);
        let mut tries: Vec<Tried> = (0..11)
            .map(|_| tried("bglName from customizedParkings", json!(wide), "not_found"))
            .collect();
        tries.push(tried("number", json!(142), "already_parked"));
        let mut r = report(
            tries,
            Some(Found {
                bgl: Some(wide.clone()),
                n: Some(142),
            }),
        );
        r.ui = Some(wide.clone());
        r.gate = wide[..40].to_string();
        let b = body(&r, "0.2.3");
        assert!(serde_json::to_vec(&b).unwrap().len() <= BODY_MAX);
        let sent = b["tries"].as_array().unwrap();
        assert_eq!(
            sent.last().unwrap(),
            &json!({"f":"number","v":142,"c":"already_parked"})
        );
        // Bigger still: tries before the answer go.
        r.gate = "\u{1}".repeat(40);
        r.ui = Some("\u{1}".repeat(80));
        let field: &'static str = Box::leak("\u{1}".repeat(40).into_boxed_str());
        let fields: Vec<Tried> = (0..12).map(|_| tried(field, json!("a"), &"a".repeat(40))).collect();
        let mut big = r.clone();
        big.tries = fields;
        big.tries[11] = tried("number", json!(1), "already_parked");
        assert!(
            serde_json::to_vec(&body_with(&big, "0.2.3", &big.tries, 4))
                .unwrap()
                .len()
                > BODY_MAX
        );
        let b = body(&big, "0.2.3");
        assert!(serde_json::to_vec(&b).unwrap().len() <= BODY_MAX);
        let sent = b["tries"].as_array().unwrap();
        assert!(sent.len() < 12 && sent.len() > 1, "{}", sent.len());
        assert_eq!(sent[0]["f"], json!(field), "the first stays");
        assert_eq!(sent.last().unwrap()["c"], "already_parked");
    }

    #[test]
    fn the_log_line_has_every_try_and_what_was_found() {
        let mut r = report(
            vec![
                tried("uiGateName", json!(" Stand 142"), "not_found"),
                tried("the digits of uiGateName", json!(142), "already_parked"),
            ],
            Some(Found {
                bgl: Some("Parking 142".into()),
                n: Some(142),
            }),
        );
        assert_eq!(
            line(&r),
            "gsx: gate probe at LPPT \"Stand 142\", 92 parkings, profile 3f9a0c1d2b4e5a67: \
             uiGateName \" Stand 142\": not_found; the digits of uiGateName 142: already_parked; \
             found bglName \"Parking 142\", number 142"
        );
        r.found = None;
        r.stopped = Some("GSX's state is not 5 (parked)");
        r.tries.truncate(1);
        assert!(line(&r).ends_with("not_found; found nothing; stopped: GSX's state is not 5 (parked)"));
    }

    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const GATE_PATH: &str = "/api/connector/gsx-gate";

    /// Posts `n` bodies to a server that answers in turn with `answers` (the
    /// last one repeating); what it got, and whether probing stopped.
    async fn post_to(answers: Vec<ResponseTemplate>, n: usize) -> (Vec<Value>, bool) {
        let s = MockServer::start().await;
        let last = answers.len() - 1;
        for (i, a) in answers.into_iter().enumerate() {
            let m = Mock::given(method("POST"))
                .and(path(GATE_PATH))
                .and(header("authorization", "Bearer snc_1"))
                .respond_with(a);
            let m = if i < last { m.up_to_n_times(1) } else { m };
            m.mount(&s).await;
        }
        let (tx, rx) = mpsc::channel(MAX_PROBES);
        let probes = Arc::new(Mutex::new(Probes::default()));
        let credential = watch::channel(Some("snc_1".to_string())).1;
        for i in 0..n {
            tx.send(json!({ "v": 1, "i": i })).await.unwrap();
        }
        drop(tx);
        let api = ApiClient::new(&s.uri());
        let run = post_all(api, credential, rx, probes.clone(), Duration::from_millis(20));
        tokio::time::timeout(Duration::from_secs(10), run).await.unwrap();
        let got = s.received_requests().await.unwrap();
        let bodies = got.iter().map(|r| serde_json::from_slice(&r.body).unwrap()).collect();
        let stopped = lock(&probes).stopped();
        (bodies, stopped)
    }

    #[tokio::test]
    async fn a_post_is_sent_once_and_once_more_after_a_failure() {
        let (got, stopped) = post_to(vec![ResponseTemplate::new(204)], 1).await;
        assert_eq!((got, stopped), (vec![json!({"v":1,"i":0})], false));
        for failure in [500, 429, 502] {
            let (got, stopped) = post_to(vec![ResponseTemplate::new(failure), ResponseTemplate::new(204)], 2).await;
            let i: Vec<&Value> = got.iter().map(|b| &b["i"]).collect();
            assert_eq!(i, [&json!(0), &json!(0), &json!(1)], "{failure}");
            assert!(!stopped);
        }
        let (got, _) = post_to(vec![ResponseTemplate::new(500)], 1).await;
        assert_eq!(got.len(), 2, "one retry only");
        for refused in [400, 401] {
            let (got, stopped) = post_to(vec![ResponseTemplate::new(refused)], 2).await;
            assert_eq!((got.len(), stopped), (2, false), "{refused}: not resent");
        }
    }

    #[tokio::test]
    async fn a_404_or_503_stops_probing() {
        let off = ResponseTemplate::new(503).set_body_json(json!({"error":"disabled"}));
        let down = ResponseTemplate::new(503).set_body_json(json!({"error":"unavailable"}));
        for r in [ResponseTemplate::new(404), off, down, ResponseTemplate::new(503)] {
            let (got, stopped) = post_to(vec![r], 3).await;
            assert_eq!((got.len(), stopped), (1, true), "what still waits is dropped too");
        }
    }

    #[test]
    fn the_forbidden_verbs_are_nowhere_in_the_code() {
        let code = include_str!("gate_probe.rs").split("#[cfg(test)]").next().unwrap();
        let code: Vec<&str> = code.lines().filter(|l| !l.trim_start().starts_with("//")).collect();
        let code = code.join("\n");
        for verb in ["force\": true", "revokeServices", "menu.", "\"*\"", "'?'"] {
            assert!(!code.contains(verb), "{verb}");
        }
        assert_eq!(GATE_SELECT, "gate.select");
    }
}
