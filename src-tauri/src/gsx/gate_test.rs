//! `--gsx-gate-test FILE`: finds out by which form of its name GSX's
//! `gate.select` knows a gate. Own socket, no SimConnect, no sign-in, nothing
//! goes to SkyNexus. The answers go to FILE, every line at once.
//!
//! It asks only for the gate the aircraft is parked at, never with force or
//! revokeServices, and looks right before every message that it still is:
//! state 5, the `parking` key that gate, no service that runs
//! ([`World::not_parked`]). So a match is refused (`already_parked`,
//! `already_selected`) and nothing changes. A form GSX could take for another
//! parking is not sent, and an ok (a gate was prepared) ends the test. What it
//! can send is [`Ask`]: the menu is opened and closed, nothing in it is
//! picked, and only a menu it opened itself is closed, as long as it is still
//! that one ([`super::own_menu`]). With `--watch` it keeps writing what changes in GSX's state, so a
//! pilot can pick a gate by hand.
//!
//! What it writes of GSX's state is gate names, flags and small numbers: no
//! other text ([`redact`]), and nothing of the flight, aircraft or billing. Of
//! what changes in a parking it writes the names of the fields.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use super::commands::{answers_to, brief, digits_mean, may_have_number};
use super::msg::{parking, Parking};
use super::own_menu::{MenuTimes, OwnMenu};

/// The most of a small value, and of an answer of GSX, on one line.
const SMALL: usize = 200;
const ANSWER: usize = 1_500;
/// A gate name shorter than this is not looked for inside other text.
const NAME_MIN: usize = 3;
/// So many parkings that changed at once are one line, so many fields named,
/// and so many of these lines written in all.
const PARKINGS_MAX: usize = 5;
const FIELDS_MAX: usize = 12;
const CHANGES_MAX: usize = 2_000;
/// What waits for the menu to be as it was looks this often, and waits so many
/// redraws at most.
const LOOK_EVERY: Duration = Duration::from_millis(10);
const REDRAWS_MAX: u32 = 8;
/// So many answers missing in a row end the test.
const MAX_SILENT: u32 = 3;

pub struct Timing {
    /// At least this long between two messages to GSX.
    pub gap: Duration,
    pub connect: Duration,
    /// How long GSX gets to send its state.
    pub data: Duration,
    /// How long GSX gets to answer.
    pub answer: Duration,
    /// After `menu.open` and `menu.close`.
    pub menu: Duration,
    /// After this no gate is asked for any more.
    pub tries: Duration,
    /// After this everything stops but closing the menu, reading what still
    /// comes and closing the socket: at most three answers, two gaps and the
    /// wait for the menu more.
    pub hard: Duration,
    pub watch: Duration,
    pub menu_times: MenuTimes,
}

impl Default for Timing {
    fn default() -> Self {
        let s = Duration::from_secs;
        Timing {
            gap: Duration::from_millis(300),
            connect: s(3),
            data: s(10),
            answer: s(3),
            menu: s(2),
            tries: s(60),
            hard: s(75),
            watch: s(30 * 60),
            menu_times: MenuTimes {
                redraw: Duration::from_millis(300),
                freeze: Duration::from_millis(100),
                text: s(2),
            },
        }
    }
}

/// Everything this mode can send to GSX.
#[derive(Debug, Clone, PartialEq)]
enum Ask {
    Subscribe,
    StateGet,
    MenuOpen,
    MenuClose,
    Gate(Value),
}

impl Ask {
    fn json(&self, id: &str) -> Value {
        let command = |verb: &str, args: Value| json!({"type":"command","id":id,"verb":verb,"args":args});
        match self {
            Ask::Subscribe => json!({"type":"subscribe","id":id,"channels":["state"]}),
            Ask::StateGet => command("state.get", json!({})),
            Ask::MenuOpen => command("menu.open", json!({})),
            Ask::MenuClose => command("menu.close", json!({})),
            Ask::Gate(gate) => command("gate.select", json!({"gate":gate,"force":false})),
        }
    }
}

/// Runs until done, Ctrl+C, or with `watch` 30 minutes more.
pub async fn run(path: &Path, port: u16, watch: bool) -> anyhow::Result<()> {
    let url = format!("ws://127.0.0.1:{port}");
    run_until(path, &url, watch, &Timing::default(), async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}

/// The file. Each line goes to the system at once, so closing the window
/// loses nothing; the terminal gets it too, if there is one.
struct Report {
    file: std::fs::File,
    started: Instant,
}

impl Report {
    fn line(&mut self, text: &str) {
        let line = format!("{:7.1} s  {text}\n", self.started.elapsed().as_secs_f32());
        if let Err(e) = self.file.write_all(line.as_bytes()).and_then(|_| self.file.flush()) {
            log::warn!("gsx-gate-test: cannot write: {e}");
        }
        if !cfg!(test) {
            let _ = std::io::stdout().write_all(line.as_bytes());
        }
    }
}

pub async fn run_until(
    path: &Path,
    url: &str,
    watch: bool,
    t: &Timing,
    stop: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let file = std::fs::OpenOptions::new().create(true).append(true).open(path);
    let mut report = Report {
        file: file.with_context(|| format!("open {}", path.display()))?,
        started: Instant::now(),
    };
    let (version, at) = (env!("CARGO_PKG_VERSION"), crate::frame::now_ms() / 1_000);
    report.line(&format!(
        "SkyNexus Connector {version}, GSX gate test, at unix time {at}"
    ));
    let end = if watch { "watching" } else { "done" };
    report.line(&format!(
        "run this parked at a gate, services off. Leave the GSX menu closed and alone, and do not press Ctrl+C, until it says \"{end}\""
    ));
    tokio::pin!(stop);
    let hard = report.started + t.hard;
    let connect = tokio::time::timeout(t.connect, tokio_tungstenite::connect_async(url));
    let ws = match connect.await {
        Ok(Ok((ws, _))) => ws,
        _ => {
            report.line(&format!("MISSING: nothing answers at {url}. Is GSX running?"));
            return Ok(());
        }
    };
    let mut s = Session {
        ws,
        t,
        report,
        world: World::default(),
        next_id: 0,
        last_sent: None,
        menu: Menu::NotOurs,
        needs_menu: false,
        prepared: false,
        opened: false,
        open_ids: vec![],
        answers: vec![],
    };
    let mut end = tokio::select! {
        r = s.test() => r.err().unwrap_or(End::Done),
        _ = &mut stop => End::Stopped,
        _ = tokio::time::sleep_until(hard) => End::TooLong,
    };
    // Whatever ended the test, the menu it opened is closed after it.
    if matches!(s.menu, Menu::Ours(_)) {
        s.report.line("closing the menu of the test");
        if s.close_menu().await == Err(End::Gone) {
            end = End::Gone;
        }
    }
    let end_of = |s: &Session, end: End| if s.prepared { End::Prepared } else { end };
    if watch && end_of(&s, end).watches() {
        s.summary();
        s.say_if_open();
        s.report.line(end.text());
        s.report
            .line("watching: pick a gate in GSX by hand now. Ctrl+C stops it.");
        let until = Instant::now() + t.watch;
        end = tokio::select! {
            r = s.hear(until, None) => r.err().unwrap_or(End::Watched),
            _ = &mut stop => End::Stopped,
        };
    } else {
        // What still comes: an ok to a gate that got no answer in time.
        let more = if s.open_ids.is_empty() { t.gap } else { t.answer };
        let _ = s.hear(Instant::now() + more, None).await;
        s.summary();
        s.say_if_open();
    }
    let end = end_of(&s, end);
    s.report.line(end.text());
    let _ = tokio::time::timeout(t.gap, s.ws.close(None)).await;
    Ok(())
}

/// Why the test ends.
#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    Done,
    /// Something it needs is not there; the file says what.
    Missing,
    /// The aircraft is not parked; the file says by what.
    NotParked,
    /// GSX prepared a gate.
    Prepared,
    /// The gate, the list or GSX is not what it was.
    Changed,
    /// A menu is open before a round without one, or GSX does not say.
    MenuShown,
    /// The menu the test opened is gone: it was closed, or GSX restarted.
    MenuLost,
    Silent,
    TooLong,
    Stopped,
    Gone,
    /// The time to watch is over.
    Watched,
}

impl End {
    /// `--watch` goes on after this. Not after an ok: that stops at once.
    fn watches(self) -> bool {
        !matches!(self, End::Prepared | End::Stopped | End::Gone)
    }

    fn text(self) -> &'static str {
        match self {
            End::Done => "done",
            End::Missing => "stopped: not everything the test needs is there",
            End::Prepared => {
                "GSX ANSWERED OK: A GATE WAS PREPARED. THE TEST STOPPED. CHECK THE GATE IN GSX BEFORE YOU GO ON."
            }
            End::NotParked => "stopped: GSX does not say that the aircraft is parked",
            End::Changed => "stopped: GSX, its gate or its gate list changed, a GSX menu was opened, or the aircraft is not parked any more",
            End::MenuShown => {
                "stopped: a GSX menu is open already, or GSX does not say: close it and run the test again"
            }
            End::MenuLost => "the menu of the test is gone: no menu is closed any more",
            End::Silent => "stopped: GSX does not answer",
            End::TooLong => "stopped: the test took too long",
            End::Stopped => "stopped by you",
            End::Gone => "stopped: GSX closed the connection",
            End::Watched => "done watching",
        }
    }
}

/// One parking with everything it may be known by.
#[derive(Debug, Clone, Default, PartialEq)]
struct Gate {
    p: Parking,
    /// `uiNameWithParkingSystem` and `uiGateNameWithParkingSystem`.
    name_ps: Option<String>,
    gate_name_ps: Option<String>,
    index: Option<i64>,
}

impl Gate {
    fn parse(v: &Value) -> Option<Gate> {
        let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let text = |k: &str| text(k).filter(|s| !s.trim().is_empty());
        Some(Gate {
            p: parking(v)?,
            name_ps: text("uiNameWithParkingSystem"),
            gate_name_ps: text("uiGateNameWithParkingSystem"),
            index: v.get("index").and_then(Value::as_i64),
        })
    }

    fn texts(&self) -> impl Iterator<Item = &str> {
        let all = [
            &self.p.gate_name,
            &self.p.name,
            &self.p.bgl,
            &self.name_ps,
            &self.gate_name_ps,
        ];
        all.into_iter().flatten().map(String::as_str)
    }

    /// The entry of GSX's list that this is.
    fn same(&self, o: &Gate) -> bool {
        self.p.gate_name == o.p.gate_name && self.p.name == o.p.name && self.index == o.index
    }

    /// GSX could take this parking when it is asked for `v`. `exact`: `v` is a
    /// name as GSX has it, which it knows before it matches anything looser.
    fn answers_to(&self, v: &str, exact: bool) -> bool {
        if answers_to(&self.p, v, false) || self.texts().any(|t| fold(t) == fold(v)) {
            return true;
        }
        !exact && self.texts().any(|t| compact(t).ends_with(&compact(v)))
    }

    fn json(&self) -> Value {
        json!({
            "uiGateName": self.p.gate_name, "uiName": self.p.name,
            "uiGateNameWithParkingSystem": self.gate_name_ps, "uiNameWithParkingSystem": self.name_ps,
            "bglName": self.p.bgl, "number": self.p.number, "index": self.index,
        })
    }
}

fn fold(s: &str) -> String {
    s.trim().to_lowercase()
}

fn compact(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && *c != '_')
        .collect::<String>()
        .to_lowercase()
}

/// "H1" of " Gate H1 ": without the word before the number, and without spaces.
fn short(name: &str) -> Option<String> {
    let words: Vec<&str> = name.split_whitespace().collect();
    let (first, rest) = words.split_first()?;
    let rest = rest.concat();
    let word = first.len() > 1 && first.chars().all(char::is_alphabetic);
    (word && rest.chars().any(|c| c.is_ascii_digit())).then_some(rest)
}

/// The name as a BGL file may have it: "GateH1", "Gate H 1" and the same in
/// capitals with an underscore for the space, of " Gate H1 ".
fn bgl_style(name: &str) -> Vec<String> {
    let Some(short) = short(name) else { return vec![] };
    let word = name.split_whitespace().next().unwrap_or("");
    let upper = |s: &str| format!("{word} {s}").to_uppercase();
    let mut out = vec![format!("{word}{short}")];
    let spaced = spaced(&short);
    out.extend(spaced.as_ref().map(|s| format!("{word} {s}")));
    out.push(upper(&short));
    for s in [Some(short), spaced].into_iter().flatten() {
        out.push(format!("{word}_{s}").to_uppercase());
    }
    out
}

/// "H 1" of "H1".
fn spaced(short: &str) -> Option<String> {
    let at = short.find(|c: char| c.is_ascii_digit()).filter(|at| *at > 0)?;
    Some(format!("{} {}", short[..at].trim_end(), &short[at..]))
}

fn single_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A form of the gate's name: what it is, and the value or why it is not sent.
type Form = (String, Result<Value, String>);

/// Every form of `gate` worth asking for, in order, each value once.
fn forms(gate: &Gate, parking_key: Option<&str>, others: &[&Gate]) -> Vec<Form> {
    let mut out: Vec<Form> = vec![];
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let mut add = |what: String, v: &str, exact: bool| {
        // Digits may be a number, but not as GSX's own exact gate name.
        let own = gate.p.gate_name.as_deref().is_some_and(|n| n.trim() == v.trim());
        let means = |o: &&&Gate| o.answers_to(v, exact) || (!own && digits_mean(&o.p, v));
        let taken = others.iter().filter(means).count();
        let r = if v.trim().is_empty() {
            return;
        } else if let Some(first) = seen.get(v) {
            Err(format!("the same as {first}"))
        } else if v.contains(['*', '?']) {
            Err("GSX would read it as a pattern".into())
        } else if taken > 0 {
            Err(format!("not unique, {taken} other parkings could be meant"))
        } else {
            Ok(json!(v))
        };
        seen.entry(v.to_string()).or_insert_with(|| what.clone());
        out.push((what, r));
    };
    let names = [
        ("uiGateName", gate.p.gate_name.as_deref()),
        ("uiName", gate.p.name.as_deref()),
        ("uiNameWithParkingSystem", gate.name_ps.as_deref()),
        ("uiGateNameWithParkingSystem", gate.gate_name_ps.as_deref()),
        ("parking", parking_key),
    ];
    for (what, v) in names {
        let Some(v) = v else { continue };
        add(format!("{what} raw"), v, true);
        add(format!("{what} trimmed"), v.trim(), true);
    }
    let name = gate.p.gate_name.as_deref().unwrap_or("");
    let short = short(name);
    if let Some(s) = &short {
        add("short".into(), s, false);
        if let Some(s) = spaced(s) {
            add("short with a space".into(), &s, false);
        }
    }
    add("uiGateName lower case".into(), &fold(name), false);
    for (what, v) in [("uiName", &gate.p.name), ("uiNameWithParkingSystem", &gate.name_ps)] {
        let v = single_spaces(v.as_deref().unwrap_or(""));
        add(format!("{what} single spaces"), &v, false);
    }
    for v in bgl_style(name) {
        add("BGL style".into(), &v, false);
    }
    add("bglName".into(), gate.p.bgl.as_deref().unwrap_or(""), false);
    let mut ints: Vec<u32> = vec![];
    let runs: Vec<&str> = name
        .split(|c: char| !c.is_ascii_digit())
        .filter(|r| !r.is_empty())
        .collect();
    let digits = match runs[..] {
        [one] => one.parse().ok(),
        _ => None,
    };
    for (what, n) in [("number", gate.p.number), ("the digits as a number", digits)] {
        let Some(n) = n else { continue };
        let taken = others.iter().filter(|o| may_have_number(&o.p, n)).count();
        let r = if ints.contains(&n) {
            Err("the same as number".into())
        } else if n == 0 {
            Err("0 may be none".into())
        } else if taken > 0 {
            Err(format!("not unique, {taken} other parkings could have it"))
        } else {
            Ok(json!(n))
        };
        ints.push(n);
        out.push((what.into(), r));
    }
    out
}

/// GSX's state, as far as this mode looks at it.
#[derive(Debug, Default)]
struct World {
    capabilities: Value,
    running: bool,
    airport: Option<String>,
    parkings: Vec<Gate>,
    gate: Option<Gate>,
    /// The airport's `dataSourcesAvailable`, and how many `customizedParkings`.
    sources: Value,
    customized: Option<u64>,
    parking: Option<String>,
    /// What GSX says of the aircraft; None when it does not say.
    state: Option<i64>,
    /// GSX said of every service that it does not run.
    idle: bool,
    menu_shown: Option<bool>,
    /// Since when it says without a break that no menu is shown.
    menu_off: Option<Instant>,
    /// A menu was shown, or GSX did not say, since this was last reset.
    menu_seen: bool,
    /// The airport the fields below are of.
    prints_of: Option<String>,
    /// The field names there were, and of every parking its name and what
    /// its fields looked like: field and hash.
    field_names: Vec<String>,
    prints: HashMap<String, Vec<(u16, u64)>>,
    change_lines: usize,
    /// What was last written of every key.
    shown: BTreeMap<String, String>,
    /// GSX's gate names, for [`redact`].
    names: BTreeSet<String>,
}

/// Keys of which nothing is written, at any depth.
fn private(key: &str) -> bool {
    const NEVER: [&str; 17] = [
        "simbrief", "aircraft", "airline", "operator", "billing", "receipt", "invoice", "html", "icon", "logo",
        "settings", "callsign", "flight", "pilot", "user", "livery", "bars",
    ];
    let key = key.to_lowercase();
    NEVER.iter().any(|n| key.contains(n))
}

/// A value without what could be personal: flags, small whole numbers and
/// GSX's own gate names stay; of other text only which gate name is in it.
fn redact(v: &Value, names: &BTreeSet<String>) -> Value {
    match v {
        Value::Null | Value::Bool(_) => v.clone(),
        Value::Number(n) if n.as_i64().is_some_and(|n| n.abs() < 100_000) => v.clone(),
        Value::Number(_) => json!("<number>"),
        Value::String(s) if s.trim().is_empty() || names.contains(s.trim()) => v.clone(),
        Value::String(s) => {
            let inside = |n: &&String| {
                let next = |at: usize| s[at + n.len()..].chars().next();
                n.chars().count() >= NAME_MIN
                    && s.match_indices(n.as_str())
                        .any(|(at, _)| !next(at).is_some_and(char::is_alphanumeric))
            };
            match names.iter().filter(inside).max_by_key(|n| n.len()) {
                Some(n) => json!(format!("<text with {n}>")),
                None => json!("<text>"),
            }
        }
        Value::Array(a) => a.iter().map(|v| redact(v, names)).collect(),
        Value::Object(m) => {
            let of = m.iter().filter(|(k, _)| !private(k));
            of.map(|(k, v)| (k.clone(), redact(v, names)))
                .collect::<Map<_, _>>()
                .into()
        }
    }
}

/// A short label as it is; what looks like a path is not written.
fn plain(s: &str) -> Value {
    let path = s.contains(['\\', '/', ':', '@']) || s.len() > 80;
    json!(if path { "<text>" } else { s })
}

impl World {
    /// Takes a message; the lines to write about what changed.
    fn take(&mut self, v: &Value) -> Vec<String> {
        let mut out = vec![];
        match v.get("type").and_then(Value::as_str) {
            Some("hello") => {
                self.capabilities = v.get("capabilities").cloned().unwrap_or(Value::Null);
                self.running = v.get("gsxRunning").and_then(Value::as_bool).unwrap_or(true);
                self.forget();
                let (caps, on) = (brief(&self.capabilities, SMALL), self.running);
                out.push(format!("hello: GSX running {on}, capabilities {caps}"));
            }
            Some("event") if v["topic"] == "engine" => {
                if let Some(on) = v.get("gsxRunning").and_then(Value::as_bool) {
                    self.running = on;
                    if !on {
                        self.forget();
                    }
                    let restarting = v["restarting"] == json!(true);
                    out.push(format!("engine event: GSX running {on}, restarting {restarting}"));
                }
            }
            Some("snapshot") => {
                // The gate names first: they say what may be written of the rest.
                let mut all: Vec<_> = v.as_object().into_iter().flatten().collect();
                all.sort_by_key(|(k, _)| *k != "handlerData");
                for (k, v) in all {
                    if !["v", "type", "ts", "id", "ok"].contains(&k.as_str()) {
                        self.key(k, v, &mut out);
                    }
                }
            }
            Some("patch") => {
                if let (Some(path), Some(v)) = (v.get("path").and_then(Value::as_str), v.get("value")) {
                    self.key(path.trim_start_matches('/'), v, &mut out);
                }
            }
            _ => {}
        }
        out
    }

    /// GSX starts over: nothing it said of the aircraft or a menu counts.
    fn forget(&mut self) {
        (self.state, self.parking, self.idle) = (None, None, false);
        self.menu(None);
    }

    fn menu(&mut self, shown: Option<bool>) {
        self.menu_shown = shown;
        if shown == Some(false) {
            self.menu_off.get_or_insert_with(Instant::now);
        } else {
            self.menu_off = None;
            self.menu_seen = true;
        }
    }

    /// Why the aircraft is not parked at `gate`, as far as GSX says: what it
    /// does not say counts as not parked.
    fn not_parked(&self, gate: &Gate) -> Option<&'static str> {
        let key = self.parking.as_deref().map(single_spaces);
        let names = [&gate.p.name, &gate.p.gate_name].map(|n| n.as_deref().map(single_spaces));
        if self.state != Some(5) {
            return Some("GSX's state is not 5 (parked)");
        }
        if key.is_none() || !names.contains(&key) {
            return Some("GSX's parking key is not the gate it has");
        }
        (!self.idle).then_some("a service is requested or runs, or GSX does not say")
    }

    fn key(&mut self, key: &str, v: &Value, out: &mut Vec<String>) {
        match key {
            "handlerData" => return self.handler_data(v, out),
            "parking" => self.parking = v.as_str().map(str::to_string).filter(|s| !s.trim().is_empty()),
            "state" => self.state = v.as_i64(),
            "menuShown" => self.menu(v.as_bool()),
            "menu" => {
                for (what, at) in [("subtitle", "/subtitle"), ("entries[0]", "/entries/0")] {
                    let text = redact(v.pointer(at).unwrap_or(&Value::Null), &self.names);
                    self.show(&format!("menu.{what}"), &text, out);
                }
            }
            "services" => {
                let quiet = |s: &Value| matches!(s["stateRaw"].as_u64(), Some(1 | 2 | 3 | 6));
                self.idle = v.as_array().is_some_and(|a| !a.is_empty() && a.iter().all(quiet));
                for s in v.as_array().into_iter().flatten() {
                    if let (Some(id), Some(n)) = (s["id"].as_str(), s["stateRaw"].as_u64()) {
                        if id.len() <= 40 && id.chars().all(char::is_alphanumeric) {
                            self.show(&format!("services {id}"), &json!(n), out);
                        }
                    }
                }
                return;
            }
            _ => {}
        }
        if key.contains('/') || private(key) {
            return;
        }
        let safe = ["parking", "state", "stateText"].contains(&key);
        let value = match v {
            _ if safe => v.clone(),
            Value::Object(m) if key == "airport" => json!(m.get("icao")),
            v => redact(v, &self.names),
        };
        self.show(key, &value, out);
    }

    /// A line for `key` when its value is another one than was last written.
    fn show(&mut self, key: &str, v: &Value, out: &mut Vec<String>) {
        let text = brief(v, SMALL);
        if self.shown.get(key) != Some(&text) {
            out.push(format!("{key} = {text}"));
            self.shown.insert(key.to_string(), text);
        }
    }

    fn handler_data(&mut self, v: &Value, out: &mut Vec<String>) {
        let at = |p: &str| v.pointer(p);
        self.airport = at("/airport/icao").and_then(Value::as_str).map(str::to_string);
        let list = at("/airport/parkings").and_then(Value::as_array);
        self.parkings = list.into_iter().flatten().filter_map(Gate::parse).collect();
        let none = Value::Null;
        self.sources = match at("/airport/dataSourcesAvailable").unwrap_or(&none) {
            Value::String(s) => plain(s),
            Value::Array(a) => a.iter().map(|v| v.as_str().map_or(Value::Null, plain)).collect(),
            Value::Null => Value::Null,
            _ => json!("<other>"),
        };
        self.customized = match at("/airport/customizedParkings").unwrap_or(&none) {
            Value::Array(a) => Some(a.len() as u64),
            Value::Object(m) => Some(m.len() as u64),
            v => v.as_u64(),
        };
        let gate_was = self.gate.take();
        self.gate = at("/gate").and_then(Gate::parse);
        for g in &self.parkings {
            for t in g.texts() {
                if !self.names.contains(t.trim()) {
                    self.names.insert(t.trim().to_string());
                }
            }
        }
        let same_airport = self.prints_of == self.airport;
        let mut lines = self.parking_changes(list.map_or(&[], Vec::as_slice), same_airport);
        self.prints_of = self.airport.clone();
        let (apt, n) = (json!(self.airport), self.parkings.len());
        self.show("handlerData.airport", &json!({"icao":apt,"parkings":n}), out);
        let gate = self.gate.as_ref().map_or(Value::Null, Gate::json);
        self.show("handlerData.gate", &gate, out);
        out.append(&mut lines);
        // Of lists and objects only that they changed. Flags, whole numbers and gate names right under the two, but not
        // the first time: only a change says something.
        for of in ["airport", "gate"] {
            let fields = v.get(of).and_then(Value::as_object);
            for (k, v) in fields.into_iter().flatten().filter(|(k, _)| !private(k)) {
                let key = format!("handlerData.{of}.{k}");
                if v.is_array() || v.is_object() {
                    let was = self.shown.insert(format!("{key} as a whole"), print(v).to_string());
                    let other = was.is_some_and(|w| w != print(v).to_string());
                    if other && k != "parkings" && same_airport && gate_was == self.gate && plain_name(k) {
                        out.extend(self.change(format!("{key} changed")));
                    }
                    continue;
                }
                let value = match v {
                    Value::Bool(_) | Value::String(_) | Value::Null => redact(v, &self.names),
                    Value::Number(n) if n.is_i64() || n.is_u64() => redact(v, &self.names),
                    _ => continue,
                };
                let (first, mut lines) = (!self.shown.contains_key(&key), vec![]);
                self.show(&key, &value, &mut lines);
                if !first && gate_was == self.gate {
                    out.append(&mut lines);
                }
            }
        }
    }
}

/// What a value looked like, to see that it changed without keeping it.
fn print(v: &Value) -> u64 {
    let mut h = DefaultHasher::new();
    v.to_string().hash(&mut h);
    h.finish()
}

/// A field name that can be written as it is.
fn plain_name(k: &str) -> bool {
    k.len() <= 40 && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

impl World {
    /// A line about a change, if there may be more of them.
    fn change(&mut self, line: String) -> Option<String> {
        self.change_lines += 1;
        (self.change_lines <= CHANGES_MAX).then_some(line)
    }

    /// Which fields of which parkings are not what they were, by name.
    fn parking_changes(&mut self, list: &[Value], same_airport: bool) -> Vec<String> {
        let mut now = HashMap::new();
        let mut changed: Vec<(String, BTreeSet<u16>)> = vec![];
        for (n, p) in list.iter().enumerate() {
            let Some(fields) = p.as_object() else { continue };
            let of = |(k, v): (&String, &Value)| (self.field_id(k), print(v));
            let prints: Vec<(u16, u64)> = fields.iter().map(of).collect();
            let key = p
                .get("index")
                .filter(|i| !i.is_null())
                .map_or(n.to_string(), Value::to_string);
            if let Some(was) = self.prints.get(&key).filter(|w| **w != prints) {
                let differs = |a: &[(u16, u64)], b: &[(u16, u64)]| -> Vec<u16> {
                    a.iter().filter(|f| !b.contains(f)).map(|f| f.0).collect()
                };
                let ids = [differs(was, &prints), differs(&prints, was)].concat();
                let name = ["uiGateName", "uiName"].iter().find_map(|k| p[*k].as_str());
                let name = name.map_or(format!("{n}"), |s| brief(&json!(s.trim()), 60));
                changed.push((name, ids.into_iter().collect()));
            }
            now.insert(key, prints);
        }
        self.prints = now;
        if !same_airport || changed.is_empty() {
            return vec![];
        }
        let lines: Vec<String> = if changed.len() > PARKINGS_MAX {
            let all = changed.iter().flat_map(|(_, f)| f.iter().copied()).collect();
            let n = changed.len();
            vec![format!(
                "handlerData.airport.parkings: {n} changed: {}",
                self.names_of(&all)
            )]
        } else {
            let of = |(name, f): &(String, BTreeSet<u16>)| {
                format!("handlerData.airport.parkings {name} changed: {}", self.names_of(f))
            };
            changed.iter().map(of).collect()
        };
        lines.into_iter().filter_map(|l| self.change(l)).collect()
    }

    fn field_id(&mut self, name: &str) -> u16 {
        let name = if plain_name(name) { name } else { "<field>" };
        let at = self.field_names.iter().position(|n| n == name).unwrap_or_else(|| {
            // GSX has some 130; a list without end is not kept.
            if self.field_names.len() < 1_000 {
                self.field_names.push(name.to_string());
            }
            self.field_names.len() - 1
        });
        at as u16
    }

    fn names_of(&self, ids: &BTreeSet<u16>) -> String {
        let mut names: Vec<&str> = ids
            .iter()
            .filter_map(|i| self.field_names.get(*i as usize))
            .map(String::as_str)
            .collect();
        names.sort_unstable();
        let more = names.len().saturating_sub(FIELDS_MAX);
        names.truncate(FIELDS_MAX);
        let tail = if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        };
        names.join(", ") + &tail
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The menu that is shown, if any.
#[derive(Debug, Clone, PartialEq)]
enum Menu {
    /// Not one the test may close.
    NotOurs,
    /// The test opened it.
    Ours(OwnMenu),
    /// It was the test's; what is shown since is not.
    Lost,
}

struct Session<'a> {
    ws: Ws,
    t: &'a Timing,
    report: Report,
    world: World,
    next_id: u32,
    last_sent: Option<Instant>,
    menu: Menu,
    /// What is asked now is for with the menu of the test open.
    needs_menu: bool,
    /// GSX answered ok to a gate.
    prepared: bool,
    /// The test opened a menu, at any time.
    opened: bool,
    /// The gates asked for that GSX has not answered.
    open_ids: Vec<String>,
    /// Round, form and code of every answer that was not `not_found`.
    answers: Vec<String>,
}

impl Session<'_> {
    /// Reads until `end`, or until the result with this id.
    async fn hear(&mut self, end: Instant, id: Option<&str>) -> Result<Option<Value>, End> {
        let mut yielded = false;
        loop {
            let next = tokio::time::timeout_at(end, self.ws.next()).await;
            let v: Value = match next {
                // Once more around the runtime: after many messages at once
                // it gives none, though more are here.
                Err(_) if !yielded => {
                    yielded = true;
                    tokio::task::yield_now().await;
                    continue;
                }
                Err(_) => return Ok(None),
                Ok(Some(Ok(Message::Text(t)))) => match serde_json::from_str(&t) {
                    Ok(v) => v,
                    Err(_) => continue,
                },
                Ok(Some(Ok(Message::Ping(p)))) => {
                    let _ = self.ws.send(Message::Pong(p)).await;
                    continue;
                }
                Ok(Some(Ok(Message::Close(_))) | Some(Err(_)) | None) => return Err(End::Gone),
                Ok(Some(Ok(_))) => continue,
            };
            yielded = false;
            if v["type"] == "result" {
                let was = self.open_ids.len();
                self.open_ids.retain(|i| v["id"] != i.as_str());
                if id.is_some_and(|id| v["id"] == id) {
                    return Ok(Some(v));
                }
                if self.open_ids.len() < was {
                    let of = v["id"].as_str().unwrap_or("-");
                    let text = answer(Some(&v), &self.world.names);
                    self.report.line(&format!("answer to {of}, late:{text}"));
                    if v["ok"] == json!(true) {
                        self.prepared = true;
                        self.answers.push(format!("late answer to {of}: OK"));
                        return Err(End::Prepared);
                    }
                }
                continue;
            }
            for line in self.world.take(&v) {
                self.report.line(&line);
            }
            if let Menu::Ours(m) = &mut self.menu {
                m.message(&v, Instant::now());
            }
            self.menu_lost();
        }
    }

    /// The menu of the test is not (or no longer) there; the first time it
    /// says so.
    fn menu_lost(&mut self) -> bool {
        if let Menu::Ours(m) = &mut self.menu {
            if !m.lost(Instant::now()) {
                return false;
            }
            self.menu = Menu::Lost;
            self.report.line(End::MenuLost.text());
        }
        true
    }

    fn menu_settled(&mut self) -> bool {
        match &mut self.menu {
            Menu::Ours(m) => m.settled(Instant::now()),
            _ => false,
        }
    }

    /// Waits until the menu of the test is there and stays as it is. One that
    /// does not come to rest is as good as lost.
    async fn settle(&mut self) -> Result<(), End> {
        let t = self.t.menu_times;
        let end = Instant::now() + t.redraw * REDRAWS_MAX;
        loop {
            if self.menu_lost() {
                return Err(End::MenuLost);
            }
            if self.menu_settled() {
                return Ok(());
            }
            if Instant::now() >= end {
                self.menu = Menu::Lost;
                self.report.line(End::MenuLost.text());
                return Err(End::MenuLost);
            }
            self.drain(Instant::now() + LOOK_EVERY, None).await?;
        }
    }

    /// [`Session::hear`], but a late ok does not end it.
    async fn drain(&mut self, end: Instant, id: Option<&str>) -> Result<Option<Value>, End> {
        loop {
            match self.hear(end, id).await {
                Err(End::Prepared) => {}
                r => return r,
            }
        }
    }

    /// Whether this may go to GSX now, looked at right before it goes.
    fn allowed(&mut self, found: &Found) -> Result<(), End> {
        let why = match () {
            _ if !self.world.running => Some("GSX does not run"),
            _ if self.world.found().as_ref() != Some(found) => Some("the gate or the gate list is another"),
            _ => self.world.not_parked(&found.gate),
        };
        if let Some(why) = why {
            self.report.line(&format!("NOT SENT: {why}"));
            return Err(End::Changed);
        }
        // Without the test's own menu none may be shown, nor have been since
        // the round began: the pilot may have picked another gate in it.
        if !self.needs_menu && (self.world.menu_seen || self.world.menu_shown != Some(false)) {
            self.report.line("NOT SENT: a GSX menu was opened");
            return Err(End::Changed);
        }
        Ok(())
    }

    /// Sends it, at least the gap after the one before, if with `found` (a
    /// gate, and the menu) that is still allowed then; what was sent and its
    /// id. Between the last look at what GSX said and sending nothing waits.
    async fn send(&mut self, ask: &Ask, found: Option<&Found>) -> Result<(String, String), End> {
        if let Some(t) = self.last_sent {
            self.hear(t + self.t.gap, None).await?;
        }
        if self.needs_menu {
            self.settle().await?;
        }
        if self.prepared {
            return Err(End::Prepared);
        }
        if let Some(found) = found {
            self.allowed(found)?;
        }
        self.put(ask).await
    }

    async fn put(&mut self, ask: &Ask) -> Result<(String, String), End> {
        self.next_id += 1;
        let id = format!("gt.{}", self.next_id);
        let text = ask.json(&id).to_string();
        match ask {
            Ask::Gate(_) => self.open_ids.push(id.clone()),
            Ask::MenuOpen => {
                self.opened = true;
                self.menu = Menu::Ours(OwnMenu::opened(Instant::now(), self.t.menu_times));
            }
            Ask::MenuClose => self.menu = Menu::NotOurs,
            Ask::Subscribe | Ask::StateGet => {}
        }
        let sent = tokio::time::timeout(self.t.answer, self.ws.send(Message::text(text.clone()))).await;
        self.last_sent = Some(Instant::now());
        match sent {
            Ok(Ok(())) => Ok((id, text)),
            _ => Err(End::Gone),
        }
    }

    /// Closes the menu of the test, whatever else comes meanwhile; not one
    /// that is not the test's any more, and none while it is away.
    async fn close_menu(&mut self) -> Result<(), End> {
        let before = self.last_sent.map_or(Instant::now(), |t| t + self.t.gap);
        let mut r = self.drain(before, None).await.map(|_| ());
        if r.is_ok() && matches!(self.menu, Menu::Ours(_)) {
            r = self.settle().await;
        }
        if !matches!(self.menu, Menu::Ours(_)) {
            return if r == Err(End::MenuLost) { Ok(()) } else { r };
        }
        if r.is_ok() {
            match self.put(&Ask::MenuClose).await {
                Ok((id, text)) => {
                    self.report.line(&format!("sent {text}"));
                    let wait = Instant::now() + self.t.answer;
                    let got = self.drain(wait, Some(&id)).await;
                    if let Ok(v) = &got {
                        self.report.line(&answer(v.as_ref(), &self.world.names));
                    }
                    r = got.map(|_| ());
                }
                Err(e) => r = Err(e),
            }
        }
        if r == Err(End::Gone) {
            self.menu = Menu::NotOurs;
            self.report
                .line("THE CONNECTION IS LOST: THE GSX MENU MAY STILL BE OPEN. CLOSE IT IN GSX.");
        }
        r
    }

    /// Waits until no menu is shown, without a break for `long`; a redraw is
    /// no closed menu. A round without one starts with it.
    async fn no_menu(&mut self, long: Duration) -> Result<(), End> {
        let end = Instant::now() + long * 3;
        while self.world.menu_off.is_none_or(|t| t.elapsed() < long) {
            if Instant::now() >= end {
                return Err(End::MenuShown);
            }
            self.hear(Instant::now() + LOOK_EVERY, None).await?;
        }
        self.world.menu_seen = false;
        Ok(())
    }

    /// The test leaves a menu open that it opened or that came after it.
    fn say_if_open(&mut self) {
        if self.opened && self.world.menu_shown == Some(true) {
            self.report
                .line("A GSX MENU IS STILL OPEN, AND THE TEST LEAVES IT ALONE: CLOSE IT IN GSX.");
        }
    }

    async fn test(&mut self) -> Result<(), End> {
        let found = self.prepare().await?;
        // No menu for this long, and none since, also holds for menu.open.
        self.no_menu(self.t.menu_times.redraw).await?;
        self.round("menu not touched", &found).await?;
        let (id, text) = self.send(&Ask::MenuOpen, Some(&found)).await?;
        self.report.line(&format!("sent {text}"));
        let wait = Instant::now() + self.t.answer;
        let r = self.hear(wait, Some(&id)).await?;
        self.report.line(&answer(r.as_ref(), &self.world.names));
        if r.is_some_and(|r| r["ok"] != json!(true)) {
            self.menu = Menu::NotOurs;
            self.report.line("GSX did not open its menu: no other rounds");
            return Ok(());
        }
        self.hear(Instant::now() + self.t.menu, None).await?;
        self.needs_menu = true;
        let r = self.round("menu open", &found).await;
        self.needs_menu = false;
        // Who closed it or opened another may have picked a gate in it.
        r.map_err(|e| if e == End::MenuLost { End::Changed } else { e })?;
        self.close_menu().await?;
        if self.menu == Menu::Lost {
            return Err(End::Changed);
        }
        self.no_menu(self.t.menu).await?;
        if self.prepared {
            return Err(End::Prepared);
        }
        self.round("menu closed again", &found).await
    }

    /// Reads GSX's state until there is a gate; what is missing otherwise.
    async fn prepare(&mut self) -> Result<Found, End> {
        self.send(&Ask::Subscribe, None).await?;
        self.send(&Ask::StateGet, None).await?;
        let end = Instant::now() + self.t.data;
        while self.world.missing().is_some() && Instant::now() < end {
            let next = (Instant::now() + self.t.gap).min(end);
            self.hear(next, None).await?;
        }
        if let Some(what) = self.world.missing() {
            self.report.line(&format!("MISSING: {what}"));
            return Err(End::Missing);
        }
        // Keys that come after handlerData.
        self.hear(Instant::now() + self.t.gap, None).await?;
        let Some(found) = self.world.found() else {
            self.report.line("MISSING: the gate is not in GSX's gate list");
            return Err(End::Missing);
        };
        let caps = self.world.capabilities.clone();
        let w = &self.world;
        let has = |c: &str| w.capabilities.as_array().is_some_and(|a| a.iter().any(|x| x == c));
        let lines = [
            format!("capabilities: {}", brief(&caps, SMALL)),
            format!("the gate capability is there: {}", has("gate")),
            format!(
                "airport: {}, {} parkings",
                w.airport.as_deref().unwrap_or("-"),
                w.parkings.len()
            ),
            format!("dataSourcesAvailable: {}", w.sources),
            format!(
                "customizedParkings: {}",
                w.customized.map_or("not given".into(), |n| n.to_string())
            ),
            format!("the gate: {}", found.gate.json()),
            format!("the parking key: {}", json!(w.parking)),
            format!("state: {}, menuShown: {}", json!(w.state), json!(w.menu_shown)),
        ];
        for l in lines {
            self.report.line(&l);
        }
        if let Some(why) = self.world.not_parked(&found.gate) {
            self.report.line(&format!("NOT PARKED: {why}"));
            return Err(End::NotParked);
        }
        Ok(found)
    }

    /// Asks for every form once.
    async fn round(&mut self, label: &str, found: &Found) -> Result<(), End> {
        self.report.line(&format!("--- {label} ---"));
        let mut silent = 0;
        for (what, value) in &found.forms {
            let value = match value {
                Ok(v) => v,
                Err(why) => {
                    self.report.line(&format!("{what}: not sent, {why}"));
                    continue;
                }
            };
            if self.report.started.elapsed() >= self.t.tries {
                self.report.line("no more time for the other forms");
                return Ok(());
            }
            let (id, text) = self.send(&Ask::Gate(value.clone()), Some(found)).await?;
            self.report.line(&format!("{what}: sent {text}"));
            let r = self.hear(Instant::now() + self.t.answer, Some(&id)).await?;
            self.report.line(&answer(r.as_ref(), &self.world.names));
            let Some(r) = r else {
                silent += 1;
                if silent >= MAX_SILENT {
                    return Err(End::Silent);
                }
                continue;
            };
            silent = 0;
            let ok = r["ok"] == json!(true);
            let code = r.pointer("/error/code").and_then(Value::as_str).unwrap_or("-");
            if ok || code != "not_found" {
                let code = if ok { "OK" } else { code };
                self.answers.push(format!("{label}: {what} {value}: {code}"));
            }
            if ok {
                self.prepared = true;
                self.report.line(End::Prepared.text());
                return Err(End::Prepared);
            }
        }
        Ok(())
    }

    fn summary(&mut self) {
        self.report.line("--- every answer that was not not_found ---");
        for l in std::mem::take(&mut self.answers) {
            self.report.line(&l);
        }
        self.report.line("---");
    }
}

/// GSX's answer, on one line: its code and the gate it names as they are, of
/// the rest what [`redact`] leaves.
fn answer(r: Option<&Value>, names: &BTreeSet<String>) -> String {
    let Some(r) = r else {
        return "    no answer in time".into();
    };
    let mut out = format!("    ok {}", r["ok"]);
    for what in ["code", "message", "candidates", "gate"] {
        if let Some(v) = r.get("error").and_then(|e| e.get(what)) {
            out += &format!(", {what} {}", brief(&answer_field(what, v, names), ANSWER));
        }
    }
    if let Some(v) = r.get("payload") {
        out += &format!(", payload {}", brief(&answer_field("payload", v, names), ANSWER));
    }
    out
}

fn answer_field(key: &str, v: &Value, names: &BTreeSet<String>) -> Value {
    const AS_IT_IS: [&str; 6] = ["code", "gate", "uiName", "uiGateName", "number", "bglName"];
    match v {
        Value::Object(m) => {
            let of = m.iter().filter(|(k, _)| !private(k));
            let of = of.map(|(k, v)| (k.clone(), answer_field(k, v, names)));
            of.collect::<Map<_, _>>().into()
        }
        Value::Array(a) => a.iter().map(|v| answer_field("", v, names)).collect(),
        v if AS_IT_IS.contains(&key) => v.clone(),
        v => redact(v, names),
    }
}

/// The gate the aircraft is parked at and the ways to ask for it.
#[derive(Debug, Clone, PartialEq)]
struct Found {
    gate: Gate,
    airport: Option<String>,
    forms: Vec<Form>,
}

impl World {
    fn missing(&self) -> Option<&'static str> {
        if !self.running {
            return Some("GSX does not run");
        }
        if self.airport.is_none() || self.parkings.is_empty() {
            return Some("GSX has no airport with gates (handlerData.airport)");
        }
        if self.gate.is_none() {
            return Some("GSX has no gate (handlerData.gate): park at a gate first");
        }
        None
    }

    /// None when the gate is not exactly one of GSX's list.
    fn found(&self) -> Option<Found> {
        let gate = self.gate.as_ref()?;
        let is = |g: &&Gate| g.same(gate);
        let others: Vec<&Gate> = self.parkings.iter().filter(|g| !is(g)).collect();
        (others.len() + 1 == self.parkings.len()).then(|| Found {
            gate: gate.clone(),
            airport: self.airport.clone(),
            forms: forms(gate, self.parking.as_deref(), &others),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixtures;
    use super::*;
    use futures_util::FutureExt;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    /// What fails a test at once, also in [`steady`]: something was sent that
    /// may never be.
    struct Never;

    fn never(sent: bool, what: &str) {
        if sent {
            eprintln!("sent, and may never be: {what}");
            std::panic::panic_any(Never);
        }
    }

    /// Runs a test of real times that only checks what must come. A busy PC
    /// can hold a message or a timer up for longer than such a test allows
    /// for, so it may fail twice; what is really wrong fails every time. One
    /// that checks what may not come runs [`once`], with times far apart.
    async fn steady(test: impl AsyncFn()) {
        for _ in 0..2 {
            let run = std::panic::AssertUnwindSafe(test()).catch_unwind();
            match fixtures::limit(run).await {
                Ok(()) => return,
                Err(e) if e.is::<Never>() => std::panic::resume_unwind(e),
                Err(_) => eprintln!("once more: the PC may have been too busy"),
            }
        }
        fixtures::limit(test()).await;
    }

    /// Runs a test that may not fail at all.
    async fn once(test: impl std::future::Future<Output = ()>) {
        let long = Duration::from_secs(240);
        tokio::time::timeout(long, test).await.expect("the test hangs");
    }

    #[tokio::test]
    async fn what_may_never_be_sent_fails_a_test_at_once() {
        for (is_never, runs) in [(true, 1), (false, 3)] {
            let n = std::sync::atomic::AtomicUsize::new(0);
            let test = steady(async || {
                n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                never(is_never, "x");
                panic!("y");
            });
            let end = std::panic::AssertUnwindSafe(test).catch_unwind().await;
            assert!(end.is_err());
            assert_eq!(n.into_inner(), runs);
        }
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn fast() -> Timing {
        Timing {
            gap: ms(5),
            connect: ms(2_000),
            data: ms(300),
            answer: ms(400),
            menu: ms(20),
            tries: ms(20_000),
            hard: ms(25_000),
            watch: ms(100),
            menu_times: MenuTimes {
                redraw: ms(80),
                freeze: ms(20),
                text: ms(400),
            },
        }
    }

    /// How a fake GSX finds what it is asked for.
    #[derive(Clone, Copy, PartialEq)]
    enum Model {
        /// As the guide says of `selectGate`: BGL name and number, UI gate
        /// name, full name, the end of a UI gate name; a number by number.
        Guide,
        /// The guide's, but only while the menu is open.
        GuideInMenu,
        /// Every parking that has the text somewhere in its name.
        Search,
        /// The first of those, whatever it is.
        FirstFound,
        Nothing,
        Silent,
    }

    /// The parkings of `list` a GSX of this model finds.
    fn finds(model: Model, menu: bool, list: &[Value], asked: &Value) -> Vec<Value> {
        let text = |p: &Value, k: &str| p[k].as_str().unwrap_or("").trim().to_lowercase();
        let by = |f: &dyn Fn(&Value) -> bool| list.iter().filter(|p| f(p)).cloned().collect::<Vec<_>>();
        if model == Model::Nothing || (model == Model::GuideInMenu && !menu) {
            return vec![];
        }
        let Some(q) = asked.as_str().map(|s| s.trim().to_lowercase()) else {
            return by(&|p| p["number"] == *asked);
        };
        match model {
            Model::Search => by(&|p| text(p, "uiName").contains(&q) || text(p, "uiGateName").contains(&q)),
            Model::FirstFound => {
                let mut l = by(&|p| text(p, "uiGateName").contains(&q));
                l.truncate(1);
                l
            }
            _ => {
                let bgl = |p: &Value| {
                    let (b, n) = (text(p, "bglName"), p["number"].to_string());
                    // "Parking 12" with number 12 is the whole name (the guide's result shows that shape).
                    if b.ends_with(&n) {
                        b
                    } else {
                        b + &n
                    }
                };
                let steps: [&dyn Fn(&Value) -> bool; 4] = [
                    &|p| bgl(p) == q || text(p, "bglName") == q,
                    &|p| text(p, "uiGateName") == q,
                    &|p| text(p, "uiName") == q,
                    &|p| text(p, "uiGateName").ends_with(&q),
                ];
                steps.iter().map(|f| by(*f)).find(|l| !l.is_empty()).unwrap_or_default()
            }
        }
    }

    #[derive(Default)]
    struct Fake {
        got: Vec<(Instant2, Value)>,
        prepared: usize,
        menu: bool,
        /// What it sent of `menuShown`, and when.
        shown: Vec<(Instant2, bool)>,
    }

    type Instant2 = std::time::Instant;

    #[derive(Clone)]
    struct Gsx {
        port: u16,
        fake: Arc<Mutex<Fake>>,
    }

    impl Gsx {
        fn got(&self) -> Vec<Value> {
            self.fake.lock().unwrap().got.iter().map(|(_, v)| v.clone()).collect()
        }

        fn verbs(&self) -> Vec<String> {
            let verb = |v: &Value| v["verb"].as_str().unwrap_or("subscribe").to_string();
            self.got().iter().map(verb).collect()
        }

        fn asked(&self) -> Vec<Value> {
            let of = |v: &Value| (v["verb"] == "gate.select").then(|| v["args"]["gate"].clone());
            self.got().iter().filter_map(of).collect()
        }
    }

    /// A fake GSX: what it sends and when.
    #[derive(Clone)]
    struct Spec {
        model: Model,
        hd: Value,
        parking: Value,
        state: Value,
        services: Value,
        menu: Value,
        /// After the state was sent, and so many ms.
        after_state: Vec<(u64, Value)>,
        /// After so many gates were asked for, and so many ms, this.
        after: Vec<(usize, u64, Value)>,
        /// The same after `menu.open`.
        after_menu: Vec<(u64, Value)>,
        /// After `menu.close`.
        after_close: Vec<(u64, Value)>,
        /// What GSX draws when it opened its menu.
        draws: Vec<Value>,
        /// The answer to `menu.open`.
        opens: Value,
        /// Gates asked for with the menu open get no answer, but the first
        /// of them an ok after so many ms.
        late_ok_in_menu: Option<u64>,
        /// The ok to the last gate comes so long after `menu.close`.
        ok_after_close: Option<u64>,
        /// The socket drops when so many gates were asked for.
        drop_at: Option<usize>,
        /// The answer to a gate comes after so many ms.
        answers_after: u64,
        /// This gate gets no answer.
        silent_at: Option<usize>,
    }

    fn idle() -> Value {
        json!([{"id":"Boarding","stateRaw":1},{"id":"Catering","stateRaw":3},{"id":"GPU","stateRaw":2},{"id":"Cleaning","stateRaw":6}])
    }

    /// Parked at the gate of `hd`, as GSX says it then.
    fn spec(model: Model, hd: Value) -> Spec {
        let own = &hd["gate"];
        let key = [&own["uiName"], &own["uiGateName"]].into_iter().find(|v| v.is_string());
        Spec {
            model,
            parking: key.cloned().unwrap_or_default(),
            hd,
            state: json!(5),
            services: idle(),
            menu: json!(false),
            after_state: vec![],
            after: vec![],
            after_menu: vec![],
            after_close: vec![],
            draws: vec![patch("menuShown", json!(true)), own_menu()],
            opens: json!({"ok":true}),
            late_ok_in_menu: None,
            ok_after_close: None,
            drop_at: None,
            answers_after: 0,
            silent_at: None,
        }
    }

    async fn gsx(model: Model, hd: Value, parking_key: Value, after: Vec<(usize, Value)>) -> Gsx {
        let mut s = spec(model, hd);
        if !parking_key.is_null() {
            s.parking = parking_key;
        }
        s.after = after.into_iter().map(|(n, v)| (n, 0, v)).collect();
        start(s).await
    }

    async fn start(s: Spec) -> Gsx {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let fake = Arc::new(Mutex::new(Fake::default()));
        let (f, w) = (fake.clone(), fake.clone());
        tokio::spawn(async move {
            let (c, _) = l.accept().await.unwrap();
            let (mut sink, mut stream) = tokio_tungstenite::accept_async(c).await.unwrap().split();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
            let writer = tokio::spawn(async move {
                while let Some(v) = rx.recv().await {
                    if let Some(on) = v["value"].as_bool().filter(|_| v["path"] == "/menuShown") {
                        w.lock().unwrap().shown.push((Instant2::now(), on));
                    }
                    if sink.send(Message::text(v.to_string())).await.is_err() {
                        return;
                    }
                }
            });
            let send = |delay: u64, v: Value| {
                if delay == 0 {
                    let _ = tx.send(v);
                    return;
                }
                let tx = tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(ms(delay)).await;
                    let _ = tx.send(v);
                });
            };
            send(
                0,
                json!({"type":"hello","protocol":1,"gsxRunning":true,"capabilities":["state","gate"]}),
            );
            let list: Vec<Value> = s.hd["airport"]["parkings"].as_array().cloned().unwrap_or_default();
            let (mut gates, mut in_menu) = (0, 0);
            let mut last_gate = Value::Null;
            while let Some(Ok(m)) = stream.next().await {
                let Message::Text(t) = m else { continue };
                let v: Value = serde_json::from_str(&t).unwrap();
                f.lock().unwrap().got.push((Instant2::now(), v.clone()));
                let ok = |id: &Value| json!({"type":"result","id":id,"ok":true,"payload":{"code":"ok"}});
                match v["verb"].as_str().unwrap_or("") {
                    "state.get" => {
                        send(0, json!({"type":"result","id":v["id"],"ok":true}));
                        let mut snap = json!({"type":"snapshot","handlerData":s.hd,"parking":s.parking,"menuShown":s.menu,
                            "state":s.state,"services":s.services,
                            "message":{"text":"Welcome aboard KLM1234, Captain Jansen","visible":true},
                            "simBrief":{"callsign":"KLM1234"},"aircraft":"A320","airline":"KLM","statusHtml":"<b>KLM1234</b>",
                            "billing":{"pilot":"Jansen"},"receipt":{"total":12}});
                        for k in ["menuShown", "state", "services"] {
                            if snap[k].is_null() {
                                snap.as_object_mut().unwrap().remove(k);
                            }
                        }
                        send(0, snap);
                        s.after_state.iter().for_each(|(d, m)| send(*d, m.clone()));
                    }
                    "menu.open" => {
                        let mut r = s.opens.clone();
                        (r["type"], r["id"]) = (json!("result"), v["id"].clone());
                        send(0, r);
                        if s.opens["ok"] == true {
                            f.lock().unwrap().menu = true;
                            for m in &s.draws {
                                send(0, m.clone());
                            }
                        }
                        s.after_menu.iter().for_each(|(d, m)| send(*d, m.clone()));
                    }
                    "menu.close" => {
                        f.lock().unwrap().menu = false;
                        if let Some(d) = s.ok_after_close {
                            send(d, ok(&last_gate));
                            send(d + 20, json!({"type":"result","id":v["id"],"ok":true}));
                        } else {
                            send(0, json!({"type":"result","id":v["id"],"ok":true}));
                        }
                        send(0, json!({"type":"patch","path":"/menuShown","value":false}));
                        send(0, empty_menu());
                        s.after_close.iter().for_each(|(d, m)| send(*d, m.clone()));
                    }
                    "gate.select" => {
                        gates += 1;
                        last_gate = v["id"].clone();
                        if s.drop_at == Some(gates) {
                            writer.abort();
                            return;
                        }
                        let menu = f.lock().unwrap().menu;
                        let own = &s.hd["gate"];
                        let found = finds(s.model, menu, &list, &v["args"]["gate"]);
                        let no = |code: &str, more: Value| {
                            let mut e = json!({"code":code,"message":format!("{code} says GSX")});
                            for (k, v) in more.as_object().into_iter().flatten() {
                                e[k] = v.clone();
                            }
                            json!({"type":"result","id":v["id"],"ok":false,"error":e})
                        };
                        in_menu += usize::from(menu);
                        match (&found[..], s.late_ok_in_menu.filter(|_| menu)) {
                            (_, Some(d)) => {
                                if in_menu == 1 {
                                    send(d, ok(&v["id"]));
                                }
                            }
                            (_, None) if s.model == Model::Silent || s.silent_at == Some(gates) => {}
                            ([], _) => send(s.answers_after, no("not_found", json!({}))),
                            ([one], _) if one["uiGateName"] == own["uiGateName"] && one["index"] == own["index"] => {
                                send(0, no("already_parked", json!({"gate":{"uiName":one["uiName"]}})))
                            }
                            ([one], _) => {
                                f.lock().unwrap().prepared += 1;
                                send(
                                    0,
                                    json!({"type":"result","id":v["id"],"ok":true,
                                    "payload":{"code":"ok","gate":{"uiName":one["uiName"]}}}),
                                );
                            }
                            (many, _) => send(0, no("ambiguous", json!({"candidates":many}))),
                        }
                        let due = s.after.iter().filter(|(n, ..)| *n == gates);
                        due.for_each(|(_, d, m)| send(*d, m.clone()));
                    }
                    _ => send(0, json!({"type":"result","id":v["id"],"ok":true})),
                }
            }
        });
        Gsx { port, fake }
    }

    fn menu(title: &str, entries: &[&str]) -> Value {
        patch("menu", json!({"title":title,"subtitle":"","entries":entries}))
    }

    fn own_menu() -> Value {
        menu("Activate Services at EHAM", &["Request Boarding", "Request Catering"])
    }

    fn question() -> Value {
        menu("Request FollowMe?", &["Yes", "No"])
    }

    fn empty_menu() -> Value {
        menu("", &[])
    }

    fn patch(k: &str, v: Value) -> Value {
        json!({"type":"patch","path":format!("/{k}"),"value":v})
    }

    /// How many forms of Gate H1 of [`plain`] are sent in a round.
    fn forms_sent(hd: &Value) -> usize {
        let g = Gate::parse(&hd["gate"]).unwrap();
        let list = hd["airport"]["parkings"].as_array().unwrap();
        let w: Vec<Gate> = list.iter().filter_map(Gate::parse).collect();
        let others: Vec<&Gate> = w.iter().filter(|x| !x.same(&g)).collect();
        let own = g.p.name.as_deref();
        forms(&g, own, &others).iter().filter(|(_, v)| v.is_ok()).count()
    }

    /// handlerData with these parkings, at the one called `gate`.
    fn at(gate: &str, list: Vec<Value>) -> Value {
        let mut list = list;
        for (i, p) in list.iter_mut().enumerate() {
            p["index"] = json!(i);
        }
        let own = list
            .iter()
            .find(|p| p["uiGateName"].as_str().is_some_and(|n| n.trim() == gate));
        json!({"airport":{"icao":"EHAM","parkings":list},"gate":own})
    }

    /// Two piers of ten gates and ten parkings, in the shape EHAM has.
    fn plain() -> Vec<Value> {
        let p = |area: &str, name: String| {
            json!({"uiGateName":format!(" {name} "),"uiName":format!("{area} | {name} "),
                "uiNameWithParkingSystem":format!("{area}   {name} "),"uiGateNameWithParkingSystem":format!(" {name} (Safedock)"),
                "uiType":"Gate Medium"})
        };
        let mut all = vec![];
        for n in 1..=10 {
            all.push(p("H-Pier", format!("Gate H{n}")));
            all.push(p("D-Pier", format!("Gate D {n}")));
            all.push(p("R-Platform", format!("Parking {n}")));
        }
        all
    }

    fn file(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("snx-gate-test-{name}-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    async fn run_on(name: &str, g: &Gsx, t: &Timing, watch: bool) -> String {
        let path = file(name);
        let url = format!("ws://127.0.0.1:{}", g.port);
        run_until(&path, &url, watch, t, std::future::pending()).await.unwrap();
        std::fs::read_to_string(&path).unwrap()
    }

    /// Runs it against a GSX of this model at `gate` of `list`.
    async fn run_at(name: &str, model: Model, gate: &str, list: Vec<Value>) -> (String, Gsx) {
        let hd = at(gate, list);
        let key = hd["gate"]["uiName"].clone();
        let g = gsx(model, hd, key, vec![]).await;
        let text = run_on(name, &g, &fast(), false).await;
        (text, g)
    }

    /// What this mode may ever send; anything else fails the test.
    fn only_allowed(g: &Gsx) {
        for v in g.got() {
            let plain = v["args"] == json!({});
            let ok = match v["verb"].as_str() {
                None => v["type"] == "subscribe",
                Some("state.get" | "menu.open" | "menu.close") => plain,
                Some("gate.select") => {
                    let args = v["args"].as_object().map(|a| a.len());
                    args == Some(2) && v["args"]["force"] == false && v["args"].get("gate").is_some()
                }
                Some(_) => false,
            };
            never(!ok, &v.to_string());
        }
    }

    /// One gate alone, which has few forms.
    fn alone() -> Value {
        at("Gate H1", vec![json!({"uiGateName":"Gate H1"})])
    }

    /// Times for a test of what may not be sent: what a busy PC holds up for
    /// a quarter of a second changes nothing in it.
    fn roomy() -> Timing {
        Timing {
            connect: ms(10_000),
            data: ms(1_500),
            answer: ms(1_500),
            tries: ms(120_000),
            hard: ms(150_000),
            menu_times: MenuTimes {
                text: ms(2_000),
                ..fast().menu_times
            },
            ..fast()
        }
    }

    fn summary(text: &str) -> Vec<String> {
        let lines: Vec<&str> = text.lines().map(|l| l[11..].trim_end()).collect();
        let from = lines.iter().position(|l| l.starts_with("--- every answer")).unwrap();
        let of = lines[from + 1..].iter().take_while(|l| **l != "---");
        of.map(|l| l.to_string()).collect()
    }

    #[tokio::test]
    async fn every_form_is_asked_for_in_three_rounds() {
        steady(async || {
            let (text, g) = run_at("guide", Model::Guide, "Gate H1", plain()).await;
            only_allowed(&g);
            let asked = g.asked();
            let one = asked.len() / 3;
            assert_eq!(asked.len(), one * 3, "{text}");
            assert!(asked[..one] == asked[one..2 * one] && asked[..one] == asked[2 * one..]);
            for want in [
                " Gate H1 ",
                "Gate H1",
                "H-Pier | Gate H1 ",
                "H-Pier | Gate H1",
                "H-Pier   Gate H1 ",
                "H-Pier   Gate H1",
                " Gate H1 (Safedock)",
                "Gate H1 (Safedock)",
                "H1",
                "H 1",
                "gate h1",
                "H-Pier Gate H1",
            ] {
                assert!(asked[..one].contains(&json!(want)), "{want} of {asked:?}\n{text}");
            }
            let verbs = g.verbs();
            let gate: Vec<String> = vec!["gate.select".into(); one];
            let want: Vec<String> = [
                vec!["subscribe".into(), "state.get".into()],
                gate.clone(),
                vec!["menu.open".into()],
                gate.clone(),
                vec!["menu.close".into()],
                gate,
            ]
            .concat();
            assert_eq!(verbs, want);
            assert_eq!(g.fake.lock().unwrap().prepared, 0);
            let found = summary(&text);
            let has = |s: &str| found.iter().any(|l| l == s);
            assert!(
                has(r#"menu not touched: uiGateName raw " Gate H1 ": already_parked"#),
                "{text}"
            );
            assert!(has(r#"menu closed again: short "H1": already_parked"#), "{text}");
            // The exact JSON and the answer are there, and what is the same is said.
            assert!(
                text.contains(r#"short: sent {"#) && text.contains(r#""gate":"H1""#),
                "{text}"
            );
            assert!(
                text.contains(r#"code "already_parked", message "<text>", gate {"#),
                "{text}"
            );
            assert!(text.contains("parking raw: not sent, the same as uiName raw"), "{text}");
            assert!(text.contains(r#"capabilities: ["state","gate"]"#), "{text}");
            assert!(text.contains("airport: EHAM, 30 parkings"), "{text}");
            assert!(text.contains("the digits as a number: not sent, not unique"), "{text}");
            assert!(text.trim_end().ends_with("done"), "{text}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_gsx_that_only_finds_a_gate_with_its_menu_open_shows_as_that() {
        steady(async || {
            let (text, g) = run_at("menu", Model::GuideInMenu, "Gate H1", plain()).await;
            only_allowed(&g);
            let found = summary(&text);
            assert!(
                !found.is_empty() && found.iter().all(|l| l.starts_with("menu open: ")),
                "{text}"
            );
            assert!(
                text.contains("menuShown = true") && text.contains("menuShown = false"),
                "{text}"
            );
            assert!(!g.fake.lock().unwrap().menu);
        })
        .await;
    }

    #[tokio::test]
    async fn an_ambiguous_answer_is_written_with_its_candidates() {
        steady(async || {
            let (text, g) = run_at("search", Model::Search, "Gate H1", plain()).await;
            only_allowed(&g);
            assert_eq!(g.fake.lock().unwrap().prepared, 0);
            assert!(
                text.contains("ambiguous") && text.contains("candidates [") && text.contains("Gate H10"),
                "{text}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn an_ok_ends_the_test_at_once_in_capitals() {
        once(async {
            // Gate H10 comes before Gate H1, and this GSX takes the first.
            let mut list = plain();
            list.reverse();
            let (text, g) = run_at("ok", Model::FirstFound, "Gate H1", list).await;
            only_allowed(&g);
            assert_eq!(g.asked().len(), 1, "{text}");
            assert_eq!(g.verbs().last().unwrap(), "gate.select");
            assert!(text.contains("GSX ANSWERED OK: A GATE WAS PREPARED"), "{text}");
            assert_eq!(summary(&text), [r#"menu not touched: uiGateName raw " Gate H1 ": OK"#]);
        })
        .await;
    }

    #[tokio::test]
    async fn what_another_parking_could_be_meant_by_is_not_sent() {
        once(async {
            let mut list = plain();
            list.push(json!({"uiGateName":" Stand H1 ","uiName":"South | Stand H1 "}));
            list.push(json!({"uiGateName":" Cargo ","bglName":"Gate H","number":1}));
            let (text, g) = run_at("twice", Model::Guide, "Gate H1", list).await;
            only_allowed(&g);
            assert_eq!(g.fake.lock().unwrap().prepared, 0, "{text}");
            for never in ["H1", "H 1", "Gate H1", " Gate H1 ", "gate h1"] {
                assert!(!g.asked().contains(&json!(never)), "{never}\n{text}");
            }
            assert!(g.asked().contains(&json!("H-Pier | Gate H1")));
            assert!(text.contains("short: not sent, not unique"), "{text}");
            // A gate with everything, and numbers of its own.
            let own = json!({"uiGateName":"Gate 5","uiName":"Gate 5","bglName":"Stand X","number":77});
            let (text, g) = run_at(
                "own",
                Model::Guide,
                "Gate 5",
                vec![own, json!({"uiGateName":"Gate 6","number":6})],
            )
            .await;
            assert!(
                g.asked().contains(&json!(77)) && g.asked().contains(&json!("Stand X")),
                "{text}"
            );
            assert!(g.asked().contains(&json!(5)), "no other has 5: {text}");
            // Two parkings that cannot be told apart.
            let two = vec![json!({"uiGateName":"A"}), json!({"uiGateName":"A"})];
            let mut hd = at("A", two);
            hd["airport"]["parkings"][1]["index"] = json!(0);
            let g = gsx(Model::Guide, hd, json!(null), vec![]).await;
            let text = run_on("equal", &g, &fast(), false).await;
            assert!(text.contains("MISSING: the gate is not in GSX's gate list"), "{text}");
            assert!(g.asked().is_empty());
            let (text, g) = run_at("wild", Model::Guide, "Gate *", vec![json!({"uiGateName":"Gate *"})]).await;
            assert!(g.asked().is_empty() && text.contains("pattern"), "{text}");
        })
        .await;
    }

    /// Every gate of the EHAM recording, and of shapes with BGL names: no form
    /// of one finds another, in any order the guide has it.
    #[test]
    fn no_form_of_a_gate_can_mean_another() {
        let eham = fixtures::board().handler_data()["value"]["airport"]["parkings"].take();
        let bgl = |kind: &str, n: u32| {
            json!({"uiGateName":format!(" {kind} {n} "),"uiName":format!("Apron | {kind} {n} "),
                "bglName":format!("{kind} {n}"),"number":n})
        };
        let split =
            |l: &str, n: u32| json!({"uiGateName":format!("Gate {l}{n}"),"bglName":format!("Gate {l}"),"number":n});
        let lists = [
            eham.as_array().unwrap().clone(),
            ["Gate", "Parking"]
                .iter()
                .flat_map(|k| (1..=40).map(move |n| bgl(k, n)))
                .collect(),
            ["A", "B"]
                .iter()
                .flat_map(|l| (1..=40).map(move |n| split(l, n)))
                .collect(),
        ];
        for mut list in lists {
            for (i, p) in list.iter_mut().enumerate() {
                p["index"] = json!(i);
            }
            let gates: Vec<Gate> = list.iter().filter_map(Gate::parse).collect();
            let mut sent = 0;
            for own in &gates {
                let others: Vec<&Gate> = gates.iter().filter(|g| !g.same(own)).collect();
                for (what, v) in forms(own, own.p.name.as_deref(), &others) {
                    let Ok(v) = v else { continue };
                    sent += 1;
                    for p in finds(Model::Guide, true, &list, &v) {
                        assert_eq!(p["index"], json!(own.index), "{what} {v}");
                    }
                }
            }
            assert!(sent > 4 * gates.len(), "{sent}");
        }
    }

    #[test]
    fn the_bgl_style_names_are_asked_for_when_they_mean_no_other() {
        let of = |name: &str, others: &[&str]| -> Vec<String> {
            let gate = |n: &str| Gate::parse(&json!({ "uiGateName": n })).unwrap();
            let others: Vec<Gate> = others.iter().map(|n| gate(n)).collect();
            let sent = forms(&gate(name), None, &others.iter().collect::<Vec<_>>());
            let text = |(_, v): Form| v.ok().and_then(|v| v.as_str().map(str::to_string));
            sent.into_iter().filter_map(text).collect()
        };
        let h1 = of(" Gate H1 ", &["Gate H2", "Gate H10", "Parking 1"]);
        for want in ["GateH1", "Gate H 1", "GATE H1", "GATE_H1", "GATE_H 1"] {
            assert!(h1.iter().any(|f| f == want), "{want} of {h1:?}");
        }
        let p2 = of("Parking 2", &["Parking 12", "Gate 2"]);
        for want in ["Parking2", "PARKING 2"] {
            assert!(p2.iter().any(|f| f == want), "{want} of {p2:?}");
        }
        for other in ["GateH1", "GATE_H 1", "Gate H 1", "South Gate H1", "gate_h1"] {
            let h1 = of(" Gate H1 ", &[other]);
            for never in ["GateH1", "Gate H 1", "GATE H1", "GATE_H1", "GATE_H 1"] {
                assert!(!h1.iter().any(|f| f == never), "{never} next to {other}");
            }
        }
    }

    #[tokio::test]
    async fn the_airport_profile_is_in_the_file() {
        steady(async || {
            let custom = [json!(["Gate H1", "Gate H2"]), json!({"a":1,"b":2}), json!(2)];
            for (i, c) in custom.into_iter().enumerate() {
                let mut hd = at("Gate H1", plain());
                hd["airport"]["dataSourcesAvailable"] =
                    json!(["Default", "User Python customization", "C:\\Users\\Jansen\\x.py"]);
                hd["airport"]["customizedParkings"] = c;
                let g = gsx(Model::Nothing, hd, json!(null), vec![]).await;
                let text = run_on(&format!("profile{i}"), &g, &fast(), false).await;
                let want = r#"dataSourcesAvailable: ["Default","User Python customization","<text>"]"#;
                assert!(text.contains(want), "{text}");
                assert!(text.contains("customizedParkings: 2"), "{text}");
                assert!(!text.contains("Jansen"), "{text}");
            }
            let (text, _) = run_at("noprofile", Model::Nothing, "Gate H1", plain()).await;
            assert!(
                text.contains("dataSourcesAvailable: null") && text.contains("customizedParkings: not given"),
                "{text}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn what_is_missing_is_written_and_nothing_is_asked() {
        once(async {
            let mut no_gate = at("Gate H1", plain());
            no_gate["gate"] = json!(null);
            for (hd, want) in [
                (no_gate, "MISSING: GSX has no gate"),
                (json!({"airport":null,"gate":null}), "MISSING: GSX has no airport"),
            ] {
                let g = gsx(Model::Guide, hd, json!(null), vec![]).await;
                let text = run_on("missing", &g, &roomy(), true).await;
                assert!(text.contains(want), "{text}");
                assert_eq!(g.verbs(), ["subscribe", "state.get"]);
                assert!(text.contains("watching: pick"), "{text}");
            }
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("ws://{}", l.local_addr().unwrap());
            drop(l);
            let path = file("refused");
            run_until(&path, &url, false, &fast(), std::future::pending())
                .await
                .unwrap();
            assert!(std::fs::read_to_string(&path)
                .unwrap()
                .contains("MISSING: nothing answers"));
        })
        .await;
    }

    #[tokio::test]
    async fn another_gate_or_a_gsx_that_stops_ends_the_test() {
        once(async {
            let patch = |hd: Value| json!({"type":"patch","path":"/handlerData","value":hd});
            let mut gone = at("Gate H1", plain());
            gone["gate"] = json!(null);
            let mut more = plain();
            more.push(json!({"uiGateName":"Gate H1 bis"}));
            for m in [
                patch(gone),
                patch(at("Gate H2", plain())),
                patch(at("Gate H1", more)),
                json!({"type":"event","topic":"engine","gsxRunning":false,"restarting":true}),
            ] {
                let g = gsx(Model::Nothing, at("Gate H1", plain()), json!(null), vec![(3, m)]).await;
                let text = run_on(
                    "changed",
                    &g,
                    &Timing {
                        gap: ms(400),
                        ..roomy()
                    },
                    true,
                )
                .await;
                assert_eq!(g.asked().len(), 3, "{text}");
                assert!(
                    text.contains("stopped: GSX, its gate or its gate list changed"),
                    "{text}"
                );
                assert!(!g.verbs().iter().any(|v| v == "menu.open"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_silent_gsx_a_long_test_and_ctrl_c_end_it_with_the_menu_closed() {
        once(async {
            let t = Timing {
                answer: ms(30),
                ..fast()
            };
            let hd = || at("Gate H1", plain());
            let g = gsx(Model::Silent, hd(), json!(null), vec![]).await;
            let text = run_on("silent", &g, &t, false).await;
            assert_eq!(g.asked().len(), MAX_SILENT as usize, "{text}");
            assert!(text.contains("stopped: GSX does not answer"), "{text}");
            // No time for more tries: the rounds end, the menu is closed.
            let t = Timing {
                tries: ms(0),
                ..roomy()
            };
            let g = gsx(Model::Guide, hd(), json!(null), vec![]).await;
            run_on("tries", &g, &t, false).await;
            assert!(g.asked().is_empty());
            assert_eq!(g.verbs()[2..], ["menu.open", "menu.close"]);
            // The hard limit, and Ctrl+C, while the menu is open.
            let slow = || Timing {
                menu: ms(60_000),
                ..roomy()
            };
            let hd = alone;
            let g = gsx(Model::Nothing, hd(), json!(null), vec![]).await;
            let t = Timing {
                hard: ms(3_000),
                ..slow()
            };
            let text = run_on("hard", &g, &t, false).await;
            assert!(text.contains("stopped: the test took too long"), "{text}");
            assert_eq!(g.verbs().last().unwrap(), "menu.close");
            let g = gsx(Model::Nothing, hd(), json!(null), vec![]).await;
            let path = file("ctrlc");
            let (url, t) = (format!("ws://127.0.0.1:{}", g.port), slow());
            run_until(&path, &url, true, &t, tokio::time::sleep(ms(3_000)))
                .await
                .unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(
                text.contains("stopped by you") && !text.contains("watching: pick"),
                "{text}"
            );
            assert_eq!(g.verbs().last().unwrap(), "menu.close");
        })
        .await;
    }

    #[tokio::test]
    async fn a_menu_that_was_open_already_is_left_alone() {
        once(async {
            let open = json!({"type":"patch","path":"/menuShown","value":true});
            let g = gsx(Model::Nothing, at("Gate H1", plain()), json!(null), vec![(1, open)]).await;
            let text = run_on(
                "open",
                &g,
                &Timing {
                    gap: ms(400),
                    ..roomy()
                },
                false,
            )
            .await;
            assert!(text.contains("a GSX menu was opened"), "{text}");
            assert_eq!(g.asked().len(), 1, "{text}");
            assert!(!g.verbs().iter().any(|v| v.starts_with("menu.")), "{:?}", g.verbs());
        })
        .await;
    }

    #[tokio::test]
    async fn an_ok_that_comes_too_late_ends_the_test_too() {
        once(async {
            let late = json!({"type":"result","id":"gt.3","ok":true,"payload":{"code":"ok"}});
            let no = json!({"type":"result","id":"gt.3","ok":false,"error":{"code":"not_found"}});
            let t = Timing {
                answer: ms(300),
                ..roomy()
            };
            for (m, asked) in [(late, 2), (no, MAX_SILENT as usize)] {
                let g = gsx(Model::Silent, at("Gate H1", plain()), json!(null), vec![(2, m)]).await;
                let text = run_on("late", &g, &t, false).await;
                assert_eq!(g.asked().len(), asked, "{text}");
                assert!(text.contains("answer to gt.3, late"), "{text}");
                assert_eq!(text.contains("GSX ANSWERED OK"), asked == 2, "{text}");
            }
        })
        .await;
    }

    #[test]
    fn the_shipping_times_stay_under_90_seconds() {
        let t = Timing::default();
        assert!(t.gap >= ms(300));
        assert!(t.tries < t.hard);
        // Closing the menu (gap, send, answer) and the socket come after it.
        let settle = t.menu_times.redraw * REDRAWS_MAX;
        let after = t.gap + settle + t.answer + t.answer + t.answer + t.gap;
        assert_eq!(t.menu_times.redraw, ms(300));
        assert!(t.hard + after < Duration::from_secs(90));
        assert_eq!(t.watch, Duration::from_secs(30 * 60));
    }

    #[tokio::test]
    async fn there_is_a_gap_between_any_two_messages() {
        once(async {
            let t = Timing { gap: ms(80), ..fast() };
            let hd = at("Gate 5", vec![json!({"uiGateName":"Gate 5"})]);
            let g = gsx(Model::Guide, hd, json!(null), vec![]).await;
            run_on("gap", &g, &t, false).await;
            let got = g.fake.lock().unwrap();
            assert!(got.got.len() > 10);
            // All of them together: a busy PC may deliver two close to each
            // other, but none of the gaps can be missing.
            let n = got.got.len() as u32;
            let all = got.got[n as usize - 1].0 - got.got[0].0;
            assert!(all >= t.gap * (n - 2), "{n} in {all:?}");
        })
        .await;
    }

    #[tokio::test]
    async fn watching_writes_what_changes_and_nothing_personal() {
        once(async {
            let mut hd = at("Gate H1", plain());
            hd["airport"]["selected"] = json!(false);
            hd["airport"]["owner"] = json!("Jansen");
            let mut later = hd.clone();
            later["airport"]["selected"] = json!(true);
            later["airport"]["owner"] = json!("Pietersen");
            let last = 3 * forms_sent(&hd);
            let after = [
                patch("parking", json!("H-Pier | Gate H2 ")),
                patch(
                    "newKey",
                    json!({"gate":" Gate H2 ","on":true,"id":123456789,"who":"KLM1234","flightNumber":77}),
                ),
                patch(
                    "newKey",
                    json!({"gate":" Gate H2 ","on":true,"id":987654321,"who":"KLM9999"}),
                ),
                patch(
                    "message",
                    json!({"text":"KLM1234: taxi to Gate H10, Captain Jansen","visible":true}),
                ),
                patch("simBrief", json!({"callsign":"KLM1234"})),
                patch("commandIconsSvg", json!({"x":"y"})),
                patch(
                    "services",
                    json!([{"id":"Boarding","stateRaw":4,"operator":"Jansen BV"}]),
                ),
                patch("handlerData", later),
            ];
            let after = after.into_iter().map(|m| (last, m)).collect();
            let g = gsx(Model::Nothing, hd, json!("H-Pier | Gate H1 "), after).await;
            let path = file("watch");
            let url = format!("ws://127.0.0.1:{}", g.port);
            let t = Timing {
                watch: ms(1_000),
                ..fast()
            };
            run_until(&path, &url, true, &t, std::future::pending()).await.unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            only_allowed(&g);
            for want in [
                "watching: pick",
                r#"parking = "H-Pier | Gate H2 ""#,
                r#"newKey = {"gate":" Gate H2 ","id":"<number>","on":true,"who":"<text>"}"#,
                r#"message = {"text":"<text with Gate H10>","visible":true}"#,
                "services Boarding = 4",
                "handlerData.airport.selected = true",
            ] {
                assert!(text.contains(want), "{want}\n{text}");
            }
            assert_eq!(text.matches("newKey = ").count(), 1);
            let lower = text.to_lowercase();
            for never in [
                "klm",
                "jansen",
                "pietersen",
                "a320",
                "captain",
                "simbrief",
                "<b>",
                "receipt",
                "billing",
                "icons",
                "12345",
            ] {
                assert!(!lower.contains(never), "{never}\n{text}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn it_appends_and_every_line_is_there_when_it_is_cut_off() {
        steady(async || {
            let hd = at("Gate H1", plain());
            let g = gsx(Model::Nothing, hd, json!(null), vec![]).await;
            let path = file("cut");
            std::fs::write(&path, "before\n").unwrap();
            let (url, t) = (format!("ws://127.0.0.1:{}", g.port), fast());
            let run = run_until(&path, &url, false, &t, std::future::pending());
            // Dropped in the middle, as when the process is killed.
            let asked = async {
                while g.asked().len() < 5 {
                    tokio::time::sleep(ms(1)).await
                }
            };
            tokio::select! { _ = run => panic!("too fast"), _ = asked => {} }
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(
                text.starts_with("before\n") && text.contains("short: sent") || text.contains("uiName trimmed: sent"),
                "{text}"
            );
        })
        .await;
    }

    const H2: &str = "H-Pier | Gate H2 ";

    /// What makes a parked aircraft one that is not.
    fn not_parked() -> Vec<(&'static str, Value)> {
        let busy = |n: Value| json!([{"id":"Boarding","stateRaw":1},{"id":"Departure","stateRaw":n}]);
        let mut all = vec![
            ("parking", json!(null)),
            ("parking", json!("")),
            ("parking", json!(H2)),
            ("parking", json!("h-pier | gate h1")),
            ("services", json!(null)),
            ("services", json!([])),
            ("services", json!("x")),
            ("services", json!([{"id":"Boarding"}])),
        ];
        all.extend([0, 1, 2, 3, 4, 6, 7, 8].map(|n| ("state", json!(n))));
        all.extend([json!(null), json!("5"), json!(5.5), json!([5])].map(|v| ("state", v)));
        all.extend([4, 5, 7, 0, 8].map(|n| ("services", busy(json!(n)))));
        all
    }

    #[tokio::test]
    async fn an_aircraft_that_is_not_parked_is_never_asked_for() {
        once(async {
            for (k, v) in not_parked() {
                let mut s = spec(Model::Guide, at("Gate H1", plain()));
                match k {
                    "state" => s.state = v.clone(),
                    "parking" => s.parking = v.clone(),
                    _ => s.services = v.clone(),
                }
                let g = start(s).await;
                let text = run_on("notparked", &g, &roomy(), true).await;
                assert_eq!(g.verbs(), ["subscribe", "state.get"], "{k} {v}\n{text}");
                assert!(
                    text.contains("NOT PARKED") && text.contains("watching: pick"),
                    "{k} {v}\n{text}"
                );
            }
            // A pushback to H2 is being planned while GSX's gate is H1.
            let mut s = spec(Model::Guide, at("Gate H1", plain()));
            (s.state, s.parking) = (json!(3), json!(H2));
            let g = start(s).await;
            run_on("state3", &g, &roomy(), false).await;
            assert!(g.asked().is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn parked_is_by_either_name_whatever_the_spaces() {
        steady(async || {
            for key in ["H-Pier | Gate H1", "  H-Pier  |  Gate H1 ", "Gate H1", " Gate  H1 "] {
                let mut s = spec(Model::Nothing, at("Gate H1", plain()));
                s.parking = json!(key);
                let g = start(s).await;
                let text = run_on("parked", &g, &fast(), false).await;
                assert!(g.asked().len() > 30, "{key}\n{text}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn one_that_leaves_its_gate_is_not_asked_for_again() {
        once(async {
            let hd = alone();
            let n = forms_sent(&hd);
            for (k, v) in not_parked() {
                let mut s = spec(Model::Nothing, hd.clone());
                s.after = vec![(4, 0, patch(k, v.clone()))];
                let g = start(s).await;
                let text = run_on("leaves", &g, &Timing { gap: ms(60), ..roomy() }, true).await;
                assert_eq!(g.asked().len(), 4, "{k} {v}\n{text}");
                assert!(!g.verbs().iter().any(|v| v.starts_with("menu.")), "{k} {v}");
                assert!(
                    text.contains("stopped: GSX, its gate") && text.contains("watching: pick"),
                    "{text}"
                );
            }
            // In the gap right before the next gate, before menu.open, and in
            // the round with the menu open (which is closed then).
            for (asked, menu) in [
                (2, vec![]),
                (n, vec![]),
                (n + 3, vec!["menu.open", "menu.close"]),
                (2 * n, vec!["menu.open", "menu.close"]),
            ] {
                let mut s = spec(Model::Nothing, hd.clone());
                s.after = vec![(asked, 20, patch("state", json!(6)))];
                let g = start(s).await;
                let t = Timing {
                    gap: ms(300),
                    menu: ms(300),
                    ..roomy()
                };
                let text = run_on("gap", &g, &t, false).await;
                assert_eq!(g.asked().len(), asked, "{text}");
                let verbs = g.verbs();
                let of: Vec<&String> = verbs.iter().filter(|v| v.starts_with("menu.")).collect();
                assert_eq!(of, menu, "{text}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_gsx_that_restarts_is_not_parked_until_it_says_so() {
        once(async {
            for m in [
                json!({"type":"hello","protocol":1,"gsxRunning":true,"capabilities":["gate"]}),
                json!({"type":"event","topic":"engine","gsxRunning":false}),
            ] {
                let mut s = spec(Model::Nothing, at("Gate H1", plain()));
                let on = json!({"type":"event","topic":"engine","gsxRunning":true});
                s.after = vec![(3, 0, m), (3, 0, on)];
                let g = start(s).await;
                let text = run_on(
                    "restart",
                    &g,
                    &Timing {
                        gap: ms(400),
                        ..roomy()
                    },
                    false,
                )
                .await;
                assert_eq!(g.asked().len(), 3, "{text}");
            }
        })
        .await;
    }

    fn slow_gap() -> Timing {
        Timing {
            gap: ms(400),
            ..roomy()
        }
    }

    /// Ends when so many gates were asked for, and `more` ms later.
    async fn when_asked(g: &Gsx, n: usize, more: u64) {
        while g.asked().len() < n {
            tokio::time::sleep(ms(2)).await;
        }
        tokio::time::sleep(ms(more)).await;
    }

    async fn run_stopped(name: &str, g: &Gsx, t: &Timing, n: usize, more: u64) -> String {
        let path = file(name);
        let url = format!("ws://127.0.0.1:{}", g.port);
        run_until(&path, &url, true, t, when_asked(g, n, more)).await.unwrap();
        std::fs::read_to_string(&path).unwrap()
    }

    fn times(g: &Gsx, verb: &str) -> usize {
        g.verbs().iter().filter(|v| *v == verb).count()
    }

    #[tokio::test]
    async fn the_menu_is_closed_also_when_a_late_ok_comes_first() {
        once(async {
            let hd = at("Gate H1", vec![json!({"uiGateName":"Gate H1"})]);
            let n = forms_sent(&hd);
            // Ctrl+C while a gate waits; its ok comes in the gap before the
            // close, or while the close waits for its answer.
            for (gap, close) in [(Some(100), None), (None, Some(50))] {
                let mut s = spec(Model::Nothing, hd.clone());
                s.late_ok_in_menu = gap.or(Some(600_000));
                s.ok_after_close = close;
                let g = start(s).await;
                let text = run_stopped("lateok", &g, &slow_gap(), n + 1, 10).await;
                assert_eq!(times(&g, "menu.close"), 1, "{text}");
                assert_eq!(g.asked().len(), n + 1);
                let closed = text.split("menu.close").nth(1).unwrap();
                assert!(closed.contains("      ok true\n"), "its answer is there: {text}");
                assert!(text.contains("GSX ANSWERED OK: A GATE WAS PREPARED"), "{text}");
                assert!(text.trim_end().ends_with("BEFORE YOU GO ON."), "{text}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_socket_that_drops_with_the_menu_open_is_said() {
        steady(async || {
            let hd = at("Gate H1", vec![json!({"uiGateName":"Gate H1"})]);
            let n = forms_sent(&hd);
            for (at, open) in [(1, false), (n + 2, true), (2 * n + 1, false)] {
                let mut s = spec(Model::Nothing, hd.clone());
                s.drop_at = Some(at);
                let g = start(s).await;
                let text = run_on("drop", &g, &fast(), true).await;
                assert_eq!(text.contains("THE GSX MENU MAY STILL BE OPEN"), open, "{at}\n{text}");
                assert!(text.contains("stopped: GSX closed the connection"), "{text}");
                assert!(!text.contains("watching: pick"), "{text}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_menu_that_is_not_the_tests_own_is_never_closed() {
        once(async {
            let hd = at("Gate H1", plain());
            let n = forms_sent(&hd);
            let shown = |on: bool| patch("menuShown", json!(on));
            let t = Timing {
                gap: ms(40),
                menu: ms(60),
                ..roomy()
            };
            // The pilot closes the menu; another opens after it, or not; one
            // takes its place without a false; or it is not known. The menu
            // that is back is so 500 ms later, and a redraw takes 80.
            for messages in [
                vec![(500, shown(false)), (500, empty_menu())],
                vec![(500, shown(false)), (530, shown(true)), (531, question())],
                vec![(500, shown(false)), (501, empty_menu()), (502, shown(true))],
                vec![(500, shown(false)), (1_000, shown(true)), (1_001, own_menu())],
                vec![(500, question())],
                vec![(500, question()), (510, own_menu())],
                vec![(500, patch("menuShown", json!(null)))],
            ] {
                let mut s = spec(Model::Nothing, hd.clone());
                s.after_menu = messages.clone();
                let g = start(s).await;
                let text = run_on("lost", &g, &t, false).await;
                assert_eq!(times(&g, "menu.close"), 0, "{messages:?}\n{text}");
                assert_eq!(times(&g, "menu.open"), 1);
                // It ends in the round with the menu open.
                let asked = g.asked().len();
                assert!(asked > n && asked < 2 * n, "{asked} {n} {messages:?}\n{text}");
                let shown = text.lines().rfind(|l| l.contains("menuShown = ")).unwrap();
                let open = shown.ends_with("true");
                assert_eq!(text.contains("A GSX MENU IS STILL OPEN"), open, "{messages:?}\n{text}");
                assert!(text.contains("stopped: GSX, its gate"), "{text}");
                assert!(text.contains("the menu of the test is gone"), "{text}");
            }
            // The same with Ctrl+C, and with a change in the gap before the close.
            let hd = alone();
            let n = forms_sent(&hd);
            let mut s = spec(Model::Nothing, hd.clone());
            s.after_menu = vec![(400, shown(false)), (410, shown(true)), (411, question())];
            let g = start(s).await;
            let wait = Timing { menu: ms(60_000), ..t };
            let url = format!("ws://127.0.0.1:{}", g.port);
            let stop = async {
                when_asked(&g, n, 1_200).await;
            };
            run_until(&file("lostc"), &url, false, &wait, stop).await.unwrap();
            assert_eq!((times(&g, "menu.open"), times(&g, "menu.close")), (1, 0));
            let mut s = spec(Model::Nothing, hd.clone());
            s.after = vec![
                (2 * n, 10, shown(false)),
                (2 * n, 30, shown(true)),
                (2 * n, 31, question()),
            ];
            let g = start(s).await;
            let slow = Timing {
                gap: ms(400),
                menu: ms(20),
                ..roomy()
            };
            let text = run_on("lostgap", &g, &slow, false).await;
            assert_eq!((g.asked().len(), times(&g, "menu.close")), (2 * n, 0), "{text}");
            // Closed by the pilot in that gap, and it stays closed.
            let mut s = spec(Model::Nothing, hd.clone());
            s.after = vec![(2 * n, 10, shown(false)), (2 * n, 11, empty_menu())];
            let g = start(s).await;
            let text = run_on("lostgap2", &g, &slow, false).await;
            assert_eq!((g.asked().len(), times(&g, "menu.close")), (2 * n, 0), "{text}");
            assert!(text.contains("stopped: GSX, its gate"), "{text}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_menu_that_gsx_draws_anew_is_still_the_tests() {
        steady(async || {
            let hd = at("Gate H1", plain());
            let n = forms_sent(&hd);
            let shown = |on: bool| patch("menuShown", json!(on));
            let t = Timing {
                gap: ms(30),
                menu: ms(60),
                ..fast()
            };
            let redraw = |at: u64| {
                let m = [(0, shown(false)), (8, empty_menu()), (9, shown(true)), (50, own_menu())];
                m.map(|(d, v)| (at + d, v)).to_vec()
            };
            let quick = |at: u64| vec![(at, shown(false)), (at + 30, shown(true))];
            // Again and again, with and without a word about the menu.
            let kinds: [&dyn Fn(u64) -> Vec<(u64, Value)>; 2] = [&redraw, &quick];
            for at in kinds {
                let mut s = spec(Model::Nothing, hd.clone());
                s.after_menu = [100, 400, 700].into_iter().flat_map(at).collect();
                let g = start(s).await;
                let text = run_on("redraw", &g, &t, false).await;
                assert_eq!(g.asked().len(), 3 * n, "{text}");
                assert_eq!((times(&g, "menu.open"), times(&g, "menu.close")), (1, 1), "{text}");
                assert!(!text.contains("the menu of the test is gone"), "{text}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn nothing_is_sent_while_the_menu_is_away_or_just_back() {
        once(async {
            let hd = alone();
            let n = forms_sent(&hd);
            let shown = |on: bool| patch("menuShown", json!(on));
            let t = Timing {
                gap: ms(10),
                menu: ms(60),
                menu_times: MenuTimes {
                    redraw: ms(900),
                    ..roomy().menu_times
                },
                ..roomy()
            };
            // Away from 1500 to 1900 ms after it opened, its text back at 1950.
            let away = |back: Value| {
                vec![
                    (1_500, shown(false)),
                    (1_501, empty_menu()),
                    (1_900, shown(true)),
                    (1_950, back),
                ]
            };
            for (back, ours) in [(own_menu(), true), (question(), false)] {
                let mut s = spec(Model::Nothing, hd.clone());
                s.after_menu = away(back);
                // Slow answers, so that it is still asking then.
                s.answers_after = 200;
                let g = start(s).await;
                let text = run_on("away", &g, &t, false).await;
                let got = g.fake.lock().unwrap();
                let away = got.shown.iter().position(|(_, on)| !on).unwrap();
                let (from, back) = (got.shown[away].0, got.shown[away + 1].0);
                let in_it = got
                    .got
                    .iter()
                    .filter(|(at, _)| *at > from + ms(300) && *at < back + ms(880))
                    .count();
                drop(got);
                assert_eq!(in_it, 0, "{text}");
                assert_eq!(times(&g, "menu.close"), usize::from(ours), "{text}");
                assert_eq!(g.asked().len() >= 2 * n, ours, "{text}");
            }
            // Ctrl+C in the middle: closed when it is back, left when not.
            for (back, closed) in [(own_menu(), 1), (question(), 0)] {
                let mut s = spec(Model::Nothing, hd.clone());
                s.after_menu = away(back);
                let g = start(s).await;
                let wait = Timing { menu: ms(60_000), ..t };
                let url = format!("ws://127.0.0.1:{}", g.port);
                let stop = async {
                    while times(&g, "menu.open") == 0 {
                        tokio::time::sleep(ms(2)).await;
                    }
                    tokio::time::sleep(ms(1_700)).await;
                };
                run_until(&file("awayc"), &url, false, &wait, stop).await.unwrap();
                assert_eq!(times(&g, "menu.close"), closed);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_late_ok_while_the_menu_is_away_ends_it_too() {
        once(async {
            let hd = alone();
            let n = forms_sent(&hd);
            let mut s = spec(Model::Nothing, hd);
            s.silent_at = Some(n + 1);
            let ok = json!({"type":"result","id":format!("gt.{}", n + 4),"ok":true});
            s.after = vec![
                (n + 1, 10, patch("menuShown", json!(false))),
                (n + 1, 700, ok),
                (n + 1, 720, patch("menuShown", json!(true))),
            ];
            let t = Timing {
                answer: ms(300),
                menu_times: MenuTimes {
                    redraw: ms(1_100),
                    ..roomy().menu_times
                },
                ..roomy()
            };
            let g = start(s).await;
            let text = run_on("awayok", &g, &t, false).await;
            assert_eq!((g.asked().len(), times(&g, "menu.close")), (n + 1, 1), "{text}");
            assert!(text.trim_end().ends_with("BEFORE YOU GO ON."), "{text}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_menu_that_never_shows_or_says_nothing_is_not_closed() {
        once(async {
            let hd = at("Gate H1", plain());
            let n = forms_sent(&hd);
            for draws in [
                vec![],
                vec![patch("menuShown", json!(true))],
                vec![own_menu()],
                vec![patch("menuShown", json!(true)), patch("menu", json!({"title":"x"}))],
            ] {
                let mut s = spec(Model::Nothing, hd.clone());
                s.draws = draws.clone();
                let g = start(s).await;
                let text = run_on("never", &g, &fast(), false).await;
                assert_eq!(times(&g, "menu.close"), 0, "{draws:?}\n{text}");
                assert!(text.contains("the menu of the test is gone"), "{text}");
                assert_eq!(g.asked().len(), n, "{draws:?}\n{text}");
                let open = draws.contains(&patch("menuShown", json!(true)));
                assert_eq!(text.contains("A GSX MENU IS STILL OPEN"), open, "{draws:?}\n{text}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn no_menu_is_opened_over_another_or_when_that_is_not_known() {
        once(async {
            let hd = alone();
            let n = forms_sent(&hd);
            let t = Timing {
                gap: ms(400),
                menu: ms(20),
                ..roomy()
            };
            let mut late = spec(Model::Nothing, hd.clone());
            late.after = vec![(n, 10, patch("menuShown", json!(true)))];
            let mut open = spec(Model::Nothing, hd.clone());
            open.menu = json!(true);
            let mut unknown = spec(Model::Nothing, hd.clone());
            unknown.menu = json!(null);
            for (s, asked, why) in [
                (late, n, "a GSX menu was opened"),
                (open, 0, "a GSX menu is open already"),
                (unknown, 0, "a GSX menu is open already"),
            ] {
                let g = start(s).await;
                let text = run_on("over", &g, &t, false).await;
                assert_eq!(g.asked().len(), asked, "{text}");
                assert!(!g.verbs().iter().any(|v| v.starts_with("menu.")), "{text}");
                assert!(text.contains(why), "{text}");
                assert!(
                    !text.contains("A GSX MENU IS STILL OPEN"),
                    "not after one of the test's: {text}"
                );
            }
            // GSX refuses to open it: nothing of ours to close.
            let mut s = spec(Model::Nothing, hd);
            s.opens = json!({"ok":false,"error":{"code":"unavailable"}});
            s.after_menu = vec![(10, patch("menuShown", json!(true)))];
            let g = start(s).await;
            let text = run_on("refuses", &g, &roomy(), false).await;
            assert_eq!(times(&g, "menu.close"), 0, "{text}");
            assert_eq!(g.asked().len(), n, "{text}");
        })
        .await;
    }

    /// The pilot opens GSX's menu while the test asks without one, and picks
    /// a gate.
    #[tokio::test]
    async fn a_menu_the_pilot_opens_ends_the_rounds_without_one() {
        once(async {
            let hd = alone();
            let n = forms_sent(&hd);
            let shown = |on: bool| patch("menuShown", json!(on));
            // Stays open; closed at once, or long before the next gate; a
            // menu that is there for a moment; and one that is not known.
            let kinds = [
                vec![(5, shown(true)), (6, question())],
                vec![
                    (5, shown(true)),
                    (6, question()),
                    (12, shown(false)),
                    (13, empty_menu()),
                ],
                vec![(5, shown(true)), (500, shown(false))],
                vec![(20, shown(true)), (20, shown(false))],
                vec![(5, patch("menuShown", json!(null)))],
                vec![(5, patch("menuShown", json!(null))), (10, shown(false))],
            ];
            for kind in &kinds {
                for at in [1, 3, 2 * n + 3] {
                    let mut s = spec(Model::Nothing, hd.clone());
                    s.after = kind.iter().map(|(d, m)| (at, *d, m.clone())).collect();
                    s.answers_after = 120;
                    let g = start(s).await;
                    let t = Timing {
                        gap: ms(10),
                        menu: ms(200),
                        ..roomy()
                    };
                    let text = run_on("pick", &g, &t, true).await;
                    assert_eq!(g.asked().len(), at, "{kind:?}\n{text}");
                    let opened = usize::from(at > n);
                    assert_eq!((times(&g, "menu.open"), times(&g, "menu.close")), (opened, opened));
                    assert!(text.contains("a GSX menu was opened"), "{text}");
                    assert!(
                        text.contains("stopped: GSX, its gate") && text.contains("watching: pick"),
                        "{text}"
                    );
                }
            }
            // Long after it was closed again, the next gate still is not asked.
            let mut s = spec(Model::Nothing, hd.clone());
            s.after = vec![(3, 5, shown(true)), (3, 15, shown(false))];
            s.answers_after = 500;
            let g = start(s).await;
            let text = run_on("picklong", &g, &roomy(), false).await;
            assert_eq!(g.asked().len(), 3, "{text}");
        })
        .await;
    }

    #[tokio::test]
    async fn between_the_close_and_the_last_round_the_menu_stays_closed() {
        once(async {
            let hd = alone();
            let n = forms_sent(&hd);
            let shown = |on: bool| patch("menuShown", json!(on));
            let t = Timing {
                menu: ms(800),
                ..roomy()
            };
            let run = |back: Option<u64>| {
                let mut s = spec(Model::Nothing, hd.clone());
                s.after_close = match back {
                    Some(b) => vec![(250, shown(true)), (b, shown(false))],
                    None => vec![(250, shown(true))],
                };
                s
            };
            // Open again and closed: it waits for the whole time once more.
            let g = start(run(Some(260))).await;
            let text = run_on("closed", &g, &t, false).await;
            assert_eq!(g.asked().len(), 3 * n, "{text}");
            {
                let got = g.fake.lock().unwrap();
                let close = got.got.iter().position(|(_, v)| v["verb"] == "menu.close").unwrap();
                let waited = got.got[close + 1].0 - got.got[close].0;
                assert!(waited >= ms(1_040), "{waited:?}");
            }
            let g = start(run(None)).await;
            let text = run_on("closed2", &g, &t, false).await;
            assert_eq!(g.asked().len(), 2 * n, "{text}");
            assert!(text.contains("a GSX menu is open already"), "{text}");
            assert!(text.contains("A GSX MENU IS STILL OPEN"), "{text}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_question_that_is_drawn_anew_is_not_opened_over() {
        once(async {
            let hd = alone();
            let n = forms_sent(&hd);
            let shown = |on: bool| patch("menuShown", json!(on));
            let t = Timing {
                gap: ms(300),
                menu: ms(20),
                menu_times: MenuTimes {
                    redraw: ms(500),
                    ..roomy().menu_times
                },
                ..roomy()
            };
            let redraws = |from: u64| (0..40).flat_map(move |k| [(from + k * 150, false), (from + k * 150 + 60, true)]);
            // There from the start, or it comes in the last gap of the first
            // round; and every other form is skipped for want of time.
            let mut first = spec(Model::Nothing, hd.clone());
            first.menu = json!(true);
            first.after_state = redraws(100).map(|(d, on)| (d, shown(on))).collect();
            let mut last = spec(Model::Nothing, hd.clone());
            last.after = redraws(10).map(|(d, on)| (n, d, shown(!on))).collect();
            for (s, asked, tries) in [(first.clone(), 0, 20_000), (first, 0, 0), (last, n, 20_000)] {
                let g = start(s).await;
                let t = Timing { tries: ms(tries), ..t };
                let text = run_on("overredraw", &g, &t, false).await;
                assert_eq!(g.asked().len(), asked, "{text}");
                assert!(!g.verbs().iter().any(|v| v.starts_with("menu.")), "{text}");
            }
            // False for less than 500 ms when it starts, and then for good:
            // it waits for that.
            let mut s = spec(Model::Nothing, hd);
            s.menu = json!(true);
            s.after_state = vec![(0, shown(false))];
            let g = start(s).await;
            let t = Timing { gap: ms(5), ..t };
            let text = run_on("waits", &g, &t, false).await;
            assert_eq!(g.asked().len(), 3 * n, "{text}");
            let got = g.fake.lock().unwrap();
            assert!(got.got[2].0 - got.got[1].0 >= ms(480), "{text}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_menu_that_stays_open_is_said_also_at_ctrl_c() {
        once(async {
            let hd = alone();
            let n = forms_sent(&hd);
            let shown = |on: bool| patch("menuShown", json!(on));
            let t = Timing {
                gap: ms(600),
                ..roomy()
            };
            let still = "A GSX MENU IS STILL OPEN";
            // A question takes the place of the test's menu, and Ctrl+C.
            let mut s = spec(Model::Nothing, hd.clone());
            s.after = vec![(n + 2, 1, question())];
            let g = start(s).await;
            let text = run_stopped("lostint", &g, &t, n + 2, 300).await;
            assert_eq!(times(&g, "menu.close"), 0, "{text}");
            assert!(text.contains(still) && text.contains("stopped by you"), "{text}");
            // Closed by the pilot since: nothing to say.
            let mut s = spec(Model::Nothing, hd.clone());
            s.after = vec![(n + 2, 1, question()), (n + 2, 100, shown(false))];
            let g = start(s).await;
            let text = run_stopped("lostint2", &g, &t, n + 2, 400).await;
            assert!(!text.contains(still), "{text}");
            // With --watch before it watches, and the normal run never.
            let mut s = spec(Model::Nothing, hd.clone());
            s.after = vec![(n + 2, 1, question())];
            let g = start(s).await;
            let text = run_on("lostwatch", &g, &t, true).await;
            let at = |w: &str| text.find(w).unwrap_or_else(|| panic!("{w}\n{text}"));
            assert!(at(still) < at("watching: pick"), "{text}");
            let g = start(spec(Model::Nothing, hd)).await;
            let text = run_on("normal", &g, &roomy(), true).await;
            assert!(!text.contains(still), "{text}");
        })
        .await;
    }

    #[tokio::test]
    async fn what_shows_a_selected_gate_is_written_by_name_only() {
        once(async {
            let mut hd = at("Gate H1", plain());
            hd["airport"]["deIceAreas"] = json!([1]);
            hd["airport"]["starts"] = json!([1]);
            hd["airport"]["operators"] = json!(["Jansen"]);
            hd["gate"]["vehiclePositions"] = json!({"a":1});
            let last = 3 * forms_sent(&hd);
            let h6 = hd["airport"]["parkings"]
                .as_array()
                .unwrap()
                .iter()
                .position(|p| p["uiGateName"] == " Gate H6 ")
                .unwrap();
            let mut one = hd.clone();
            for (k, v) in [
                ("lcs", json!("SECRET1")),
                ("preferredTextures", json!({"a":"SECRET2"})),
                ("odd key!", json!(1)),
            ] {
                one["airport"]["parkings"][h6][k] = v;
            }
            let mut two = one.clone();
            two["airport"]["parkings"][h6].as_object_mut().unwrap().remove("lcs");
            two["airport"]["deIceAreas"] = json!(["SECRET3"]);
            two["airport"]["operators"] = json!(["Pietersen"]);
            two["gate"]["vehiclePositions"] = json!({"a":"SECRET4"});
            let mut all = two.clone();
            for p in all["airport"]["parkings"].as_array_mut().unwrap() {
                p["heading"] = json!(12.5);
            }
            let mut away = at("Gate D 3", plain());
            away["airport"]["icao"] = json!("EDDF");
            for p in away["airport"]["parkings"].as_array_mut().unwrap() {
                p["heading"] = json!(99);
            }
            let icons = vec!["data:image/png;base64,SECRET5"; 10];
            let mut s = spec(Model::Nothing, hd);
            let hd = |v| patch("handlerData", v);
            let menu = json!({"title":"Change parking or service","subtitle":"H-Pier | Gate H2 \u{2639}",
                "disabled":vec![false; 80],"icons":icons,
                "entries":["Change Facility [H-Pier   Gate H6 ]","Captain Jansen","Request FollowMe"]});
            s.after = [hd(one), hd(two), hd(all), hd(away), patch("menu", menu)]
                .map(|m| (last, 0, m))
                .to_vec();
            let g = start(s).await;
            let t = Timing {
                watch: ms(800),
                ..fast()
            };
            let text = run_on("selected", &g, &t, true).await;
            let lines: Vec<&str> = text.lines().map(|l| &l[11..]).collect();
            for want in [
                "handlerData.airport.parkings \"Gate H6\" changed: <field>, lcs, preferredTextures",
                "handlerData.airport.parkings \"Gate H6\" changed: lcs",
                "handlerData.airport.deIceAreas changed",
                "handlerData.gate.vehiclePositions changed",
                "handlerData.airport.parkings: 30 changed: heading",
                "menu.subtitle = \"<text with H-Pier | Gate H2>\"",
                "menu.entries[0] = \"<text with H-Pier   Gate H6>\"",
            ] {
                assert_eq!(lines.iter().filter(|l| **l == want).count(), 1, "{want}\n{text}");
            }
            let of = lines.iter().filter(|l| l.starts_with("handlerData.airport.parkings"));
            assert_eq!(of.count(), 3, "nothing for another airport\n{text}");
            assert!(!lines.iter().any(|l| l.contains("starts")), "{text}");
            for never in ["SECRET", "Jansen", "Pietersen", "Captain", "operators", "odd key"] {
                assert!(!text.contains(never), "{never}\n{text}");
            }
        })
        .await;
    }

    #[test]
    fn changes_of_parkings_are_bounded() {
        let mut w = World::default();
        let mut total = 0;
        for n in 0..5_000 {
            let mut hd = at("Gate H1", plain());
            for p in hd["airport"]["parkings"].as_array_mut().unwrap().iter_mut().take(5) {
                for k in 0..60 {
                    p[format!("field{k}")] = json!(n);
                }
            }
            let lines = w.take(&patch("handlerData", hd));
            assert!(lines.len() <= 10 && lines.iter().all(|l| l.len() < 400), "{lines:?}");
            total += lines.len();
        }
        assert!(total > 100 && total <= 2_100, "{total}");
    }

    #[tokio::test]
    async fn the_text_of_an_answer_is_redacted_but_for_code_and_gate() {
        once(async {
            let e = json!({"code":"assigned_to_other","message":"KLM1234 of Captain Jansen is at Gate H1",
                "gate":{"uiName":"H-Pier | Gate X9 ","gate":"X9","number":9,"occupant":"KLM1234"},
                "candidates":[{"uiName":"X","gate":"X1","number":1,"bglName":"P 1","who":"Jansen"}]});
            let payload =
                json!({"code":"busy","note":"KLM1234","gate":{"uiName":"Gate Q","who":"Jansen"},"operator":"Jansen"});
            let mut s = spec(Model::Silent, at("Gate H1", plain()));
            s.after = vec![(
                1,
                0,
                json!({"type":"result","id":"gt.3","ok":false,"error":e,"payload":payload}),
            )];
            let t = Timing {
                answer: ms(100),
                ..fast()
            };
            let g = start(s).await;
            let text = run_on("redacted", &g, &t, false).await;
            for want in [
                r#"code "assigned_to_other", message "<text with Gate H1>""#,
                r#"candidates [{"bglName":"P 1","gate":"X1","number":1,"uiName":"X","who":"<text>"}]"#,
                r#"gate {"gate":"X9","number":9,"occupant":"<text>","uiName":"H-Pier | Gate X9 "}"#,
                r#"payload {"code":"busy","gate":{"uiName":"Gate Q","who":"<text>"},"note":"<text>"}"#,
            ] {
                assert!(text.contains(want), "{want}\n{text}");
            }
            let mut s = spec(Model::Nothing, at("Gate H1", plain()));
            s.opens = json!({"ok":true,"payload":{"menu":"KLM1234 Jansen","code":"ok"}});
            let g = start(s).await;
            let both = text + &run_on("redacted2", &g, &fast(), false).await;
            assert!(both.contains(r#"payload {"code":"ok","menu":"<text>"}"#), "{both}");
            assert!(!both.contains("KLM") && !both.contains("Jansen"), "{both}");
        })
        .await;
    }

    #[tokio::test]
    async fn an_ok_after_the_last_gate_is_in_the_file_too() {
        once(async {
            let hd = at("Gate H1", vec![json!({"uiGateName":"Gate H1"})]);
            let n = forms_sent(&hd);
            let t = Timing {
                answer: ms(800),
                gap: ms(40),
                ..roomy()
            };
            // The last gate gets no answer in time, but an ok after that.
            let id = format!("gt.{}", 3 * n + 4);
            let ok = json!({"type":"result","id":id,"ok":true,"payload":{"code":"ok"}});
            let mut s = spec(Model::Nothing, hd.clone());
            s.silent_at = Some(3 * n);
            s.after = vec![(3 * n, 1_200, ok)];
            let g = start(s).await;
            let text = run_on("last", &g, &t, false).await;
            assert_eq!(g.asked().len(), 3 * n, "{text}");
            assert!(text.trim_end().ends_with("BEFORE YOU GO ON."), "{text}");
            // The same for one that waits at Ctrl+C.
            let mut s = spec(Model::Silent, hd);
            s.after = vec![(1, 400, json!({"type":"result","id":"gt.3","ok":true}))];
            let g = start(s).await;
            let text = run_stopped("lastc", &g, &t, 1, 30).await;
            assert!(text.trim_end().ends_with("BEFORE YOU GO ON."), "{text}");
        })
        .await;
    }

    #[tokio::test]
    async fn what_to_do_is_said_first() {
        steady(async || {
            for (watch, want) in [(true, "until it says \"watching\""), (false, "until it says \"done\"")] {
                let g = start(spec(Model::Nothing, at("Gate H1", plain()))).await;
                let text = run_on("said", &g, &fast(), watch).await;
                let line = text.lines().nth(1).unwrap();
                assert!(line.contains("parked at a gate") && line.contains(want), "{line}");
                assert!(line.contains("Leave the GSX menu closed and alone"), "{line}");
            }
        })
        .await;
    }

    /// No code of this mode has the name of a verb it must never send.
    #[test]
    fn the_forbidden_verbs_are_nowhere_in_the_code() {
        let code = include_str!("gate_test.rs").split("#[cfg(test)]").next().unwrap();
        let verbs = [
            "menu.pick",
            "menu.search",
            "menu.toggle",
            "menu.home",
            "service.",
            "handler.set",
            "command.run",
            "input.",
            "prompt.",
            "settings.",
            "reposition",
            "\"revoke",
            "force\":true",
            "RESTART",
        ];
        for v in verbs {
            assert!(!code.contains(v), "{v}");
        }
        assert_eq!(code.matches("\"verb\"").count(), 1, "one place makes commands");
        let sent = [
            Ask::Subscribe,
            Ask::StateGet,
            Ask::MenuOpen,
            Ask::MenuClose,
            Ask::Gate(json!("x")),
        ];
        let verbs: Vec<Value> = sent.iter().map(|a| a.json("i")["verb"].clone()).collect();
        assert_eq!(
            verbs,
            [
                json!(null),
                json!("state.get"),
                json!("menu.open"),
                json!("menu.close"),
                json!("gate.select")
            ]
        );
    }
}
