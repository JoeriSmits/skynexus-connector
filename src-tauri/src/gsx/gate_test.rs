//! `--gsx-gate-test FILE`: finds out by which form of its name GSX's
//! `gate.select` knows a gate. Own socket, no SimConnect, no sign-in, nothing
//! goes to SkyNexus. The answers go to FILE, every line at once.
//!
//! It asks only for the gate the aircraft is parked at, never with force or
//! revokeServices, so a match is refused (`already_parked`,
//! `already_selected`) and nothing changes. A form GSX could take for another
//! parking is not sent, and an ok (a gate was prepared) ends the test. What it
//! can send is [`Ask`]: the menu is opened and closed, nothing in it is
//! picked. With `--watch` it keeps writing what changes in GSX's state, so a
//! pilot can pick a gate by hand.
//!
//! What it writes of GSX's state is gate names, flags and small numbers: no
//! other text ([`redact`]), and nothing of the flight, aircraft or billing.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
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

/// The most of a small value, and of an answer of GSX, on one line.
const SMALL: usize = 200;
const ANSWER: usize = 1_500;
/// A gate name shorter than this is not looked for inside other text.
const NAME_MIN: usize = 3;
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
    /// After this everything stops but closing the menu and the socket, which
    /// take at most two answers and the gap more.
    pub hard: Duration,
    pub watch: Duration,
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
            tries: s(65),
            hard: s(80),
            watch: s(15 * 60),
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

/// Runs until done, Ctrl+C, or with `watch` 15 minutes more.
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
        menu_open: false,
        open_ids: vec![],
        answers: vec![],
    };
    // Whatever ends the test, the menu is closed after it.
    let done = tokio::select! {
        r = s.test() => r,
        _ = &mut stop => Err(End::Stopped),
        _ = tokio::time::sleep_until(hard) => Err(End::TooLong),
    };
    if s.menu_open && !matches!(done, Err(End::Gone)) {
        s.report.line("closing the menu");
        let _ = s.close_menu().await;
    }
    s.summary();
    match done {
        Ok(()) if watch => {
            s.report.line("watching: pick a gate in GSX by hand now. Ctrl+C stops.");
            let end = Instant::now() + t.watch;
            let why = tokio::select! {
                r = s.hear(end, None) => r.err().unwrap_or(End::Done),
                _ = &mut stop => End::Stopped,
            };
            s.report.line(why.text());
        }
        Ok(()) => s.report.line(End::Done.text()),
        Err(why) => s.report.line(why.text()),
    }
    let _ = tokio::time::timeout(t.gap, s.ws.close(None)).await;
    Ok(())
}

/// Why the test ends.
#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    Done,
    /// Something it needs is not there; the file says what.
    Missing,
    /// GSX prepared a gate.
    Prepared,
    /// The gate, the list or GSX is not what it was.
    Changed,
    Silent,
    TooLong,
    Stopped,
    Gone,
}

impl End {
    fn text(self) -> &'static str {
        match self {
            End::Done => "done",
            End::Missing => "stopped: not everything the test needs is there",
            End::Prepared => {
                "GSX ANSWERED OK: A GATE WAS PREPARED. THE TEST STOPPED. CHECK THE GATE IN GSX BEFORE YOU GO ON."
            }
            End::Changed => "stopped: GSX, its gate or its gate list changed",
            End::Silent => "stopped: GSX does not answer",
            End::TooLong => "stopped: the test took too long",
            End::Stopped => "stopped by you",
            End::Gone => "stopped: GSX closed the connection",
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
    menu_shown: bool,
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
                let (caps, on) = (brief(&self.capabilities, SMALL), self.running);
                out.push(format!("hello: GSX running {on}, capabilities {caps}"));
            }
            Some("event") if v["topic"] == "engine" => {
                if let Some(on) = v.get("gsxRunning").and_then(Value::as_bool) {
                    self.running = on;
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

    fn key(&mut self, key: &str, v: &Value, out: &mut Vec<String>) {
        match key {
            "handlerData" => return self.handler_data(v, out),
            "parking" => self.parking = v.as_str().map(str::to_string).filter(|s| !s.trim().is_empty()),
            "menuShown" => self.menu_shown = v.as_bool().unwrap_or(false),
            "services" => {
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
        let (apt, n) = (json!(self.airport), self.parkings.len());
        self.show("handlerData.airport", &json!({"icao":apt,"parkings":n}), out);
        let gate = self.gate.as_ref().map_or(Value::Null, Gate::json);
        self.show("handlerData.gate", &gate, out);
        // Flags, whole numbers and gate names right under the two, but not
        // the first time: only a change says something.
        for of in ["airport", "gate"] {
            let fields = v.get(of).and_then(Value::as_object);
            for (k, v) in fields.into_iter().flatten().filter(|(k, _)| !private(k)) {
                let value = match v {
                    Value::Bool(_) | Value::String(_) | Value::Null => redact(v, &self.names),
                    Value::Number(n) if n.is_i64() || n.is_u64() => redact(v, &self.names),
                    _ => continue,
                };
                let key = format!("handlerData.{of}.{k}");
                let (first, mut lines) = (!self.shown.contains_key(&key), vec![]);
                self.show(&key, &value, &mut lines);
                if !first && gate_was == self.gate {
                    out.append(&mut lines);
                }
            }
        }
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Session<'a> {
    ws: Ws,
    t: &'a Timing,
    report: Report,
    world: World,
    next_id: u32,
    last_sent: Option<Instant>,
    /// The test opened the menu and has not closed it yet.
    menu_open: bool,
    /// The gates asked for that GSX has not answered.
    open_ids: Vec<String>,
    /// Round, form and code of every answer that was not `not_found`.
    answers: Vec<String>,
}

impl Session<'_> {
    /// Reads until `end`, or until the result with this id.
    async fn hear(&mut self, end: Instant, id: Option<&str>) -> Result<Option<Value>, End> {
        loop {
            let next = tokio::time::timeout_at(end, self.ws.next()).await;
            let v: Value = match next {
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
            if v["type"] == "result" {
                let was = self.open_ids.len();
                self.open_ids.retain(|i| v["id"] != i.as_str());
                if id.is_some_and(|id| v["id"] == id) {
                    return Ok(Some(v));
                }
                if self.open_ids.len() < was {
                    let of = v["id"].as_str().unwrap_or("-");
                    self.report.line(&format!("answer to {of}, late:{}", answer(Some(&v))));
                    if v["ok"] == json!(true) {
                        self.answers.push(format!("late answer to {of}: OK"));
                        return Err(End::Prepared);
                    }
                }
                continue;
            }
            for line in self.world.take(&v) {
                self.report.line(&line);
            }
        }
    }

    /// Sends it, at least the gap after the one before; what was sent and its id.
    async fn send(&mut self, ask: &Ask) -> Result<(String, String), End> {
        if let Some(t) = self.last_sent {
            self.hear(t + self.t.gap, None).await?;
        }
        self.next_id += 1;
        let id = format!("gt.{}", self.next_id);
        let text = ask.json(&id).to_string();
        if matches!(ask, Ask::Gate(_)) {
            self.open_ids.push(id.clone());
        }
        let sent = tokio::time::timeout(self.t.answer, self.ws.send(Message::text(text.clone()))).await;
        self.last_sent = Some(Instant::now());
        match sent {
            Ok(Ok(())) => Ok((id, text)),
            _ => Err(End::Gone),
        }
    }

    async fn close_menu(&mut self) -> Result<(), End> {
        let (id, text) = self.send(&Ask::MenuClose).await?;
        self.menu_open = false;
        self.report.line(&format!("sent {text}"));
        let r = self.hear(Instant::now() + self.t.answer, Some(&id)).await?;
        self.report.line(&answer(r.as_ref()));
        Ok(())
    }

    async fn test(&mut self) -> Result<(), End> {
        let found = self.prepare().await?;
        self.round("menu not touched", &found).await?;
        if self.world.menu_shown {
            self.report
                .line("a GSX menu is open already: close it and run the test again for the other rounds");
            return Ok(());
        }
        self.menu_open = true;
        let (id, text) = self.send(&Ask::MenuOpen).await?;
        self.report.line(&format!("sent {text}"));
        let wait = Instant::now() + self.t.answer;
        let r = self.hear(wait, Some(&id)).await?;
        self.report.line(&answer(r.as_ref()));
        self.hear(Instant::now() + self.t.menu, None).await?;
        self.round("menu open", &found).await?;
        self.close_menu().await?;
        self.hear(Instant::now() + self.t.menu, None).await?;
        self.round("menu closed again", &found).await
    }

    /// Reads GSX's state until there is a gate; what is missing otherwise.
    async fn prepare(&mut self) -> Result<Found, End> {
        self.send(&Ask::Subscribe).await?;
        self.send(&Ask::StateGet).await?;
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
            format!("menuShown: {}", w.menu_shown),
        ];
        for l in lines {
            self.report.line(&l);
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
            // Everything GSX said in the gap goes first.
            if let Some(t) = self.last_sent {
                self.hear(t + self.t.gap, None).await?;
            }
            if self.world.found().as_ref() != Some(found) || !self.world.running {
                return Err(End::Changed);
            }
            let (id, text) = self.send(&Ask::Gate(value.clone())).await?;
            self.report.line(&format!("{what}: sent {text}"));
            let r = self.hear(Instant::now() + self.t.answer, Some(&id)).await?;
            self.report.line(&answer(r.as_ref()));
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

/// GSX's answer, on one line.
fn answer(r: Option<&Value>) -> String {
    let Some(r) = r else {
        return "    no answer in time".into();
    };
    let mut out = format!("    ok {}", r["ok"]);
    let fields = [
        ("code", "/error/code"),
        ("message", "/error/message"),
        ("candidates", "/error/candidates"),
        ("gate", "/error/gate"),
        ("payload", "/payload"),
    ];
    for (what, at) in fields {
        if let Some(v) = r.pointer(at) {
            out += &format!(", {what} {}", brief(v, ANSWER));
        }
    }
    out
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
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn fast() -> Timing {
        Timing {
            gap: ms(2),
            connect: ms(2_000),
            data: ms(300),
            answer: ms(400),
            menu: ms(20),
            tries: ms(20_000),
            hard: ms(25_000),
            watch: ms(100),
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

    /// A GSX at the gate of `hd` (a `/handlerData` value). `after`: sent when
    /// so many gates were asked for, with the answer to that one.
    async fn gsx(model: Model, hd: Value, parking_key: Value, after: Vec<(usize, Value)>) -> Gsx {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let fake = Arc::new(Mutex::new(Fake::default()));
        let f = fake.clone();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
            let hello = json!({"type":"hello","protocol":1,"gsxRunning":true,"capabilities":["state","gate"]});
            ws.send(Message::text(hello.to_string())).await.unwrap();
            let list: Vec<Value> = hd["airport"]["parkings"].as_array().cloned().unwrap_or_default();
            let mut gates = 0;
            while let Some(Ok(m)) = ws.next().await {
                let Message::Text(t) = m else { continue };
                let v: Value = serde_json::from_str(&t).unwrap();
                f.lock().unwrap().got.push((Instant2::now(), v.clone()));
                let ok = json!({"type":"result","id":v["id"],"ok":true});
                let mut out = vec![];
                match v["verb"].as_str().unwrap_or("") {
                    "state.get" => {
                        out.push(ok);
                        out.push(json!({"type":"snapshot","handlerData":hd,"parking":parking_key,"menuShown":false,
                            "state":1,"message":{"text":"Welcome aboard KLM1234, Captain Jansen","visible":true},
                            "simBrief":{"callsign":"KLM1234"},"aircraft":"A320","airline":"KLM","statusHtml":"<b>KLM1234</b>",
                            "billing":{"pilot":"Jansen"},"receipt":{"total":12}}));
                    }
                    verb @ ("menu.open" | "menu.close") => {
                        let open = verb == "menu.open";
                        f.lock().unwrap().menu = open;
                        out.push(ok);
                        out.push(json!({"type":"patch","path":"/menuShown","value":open}));
                    }
                    "gate.select" => {
                        gates += 1;
                        let menu = f.lock().unwrap().menu;
                        let own = &hd["gate"];
                        let found = finds(model, menu, &list, &v["args"]["gate"]);
                        let no = |code: &str, more: Value| {
                            let mut e = json!({"code":code,"message":format!("{code} says GSX")});
                            for (k, v) in more.as_object().into_iter().flatten() {
                                e[k] = v.clone();
                            }
                            json!({"type":"result","id":v["id"],"ok":false,"error":e})
                        };
                        match &found[..] {
                            _ if model == Model::Silent => {}
                            [] => out.push(no("not_found", json!({}))),
                            [one] if one["uiGateName"] == own["uiGateName"] && one["index"] == own["index"] => {
                                out.push(no("already_parked", json!({"gate":{"uiName":one["uiName"]}})))
                            }
                            [one] => {
                                f.lock().unwrap().prepared += 1;
                                out.push(json!({"type":"result","id":v["id"],"ok":true,
                                    "payload":{"code":"ok","gate":{"uiName":one["uiName"]}}}));
                            }
                            many => out.push(no("ambiguous", json!({"candidates":many}))),
                        }
                        out.extend(after.iter().filter(|(n, _)| *n == gates).map(|(_, m)| m.clone()));
                    }
                    _ => out.push(ok),
                }
                for m in out {
                    if ws.send(Message::text(m.to_string())).await.is_err() {
                        return;
                    }
                }
            }
        });
        Gsx { port, fake }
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
            match v["verb"].as_str() {
                None => assert_eq!(v["type"], "subscribe"),
                Some("state.get" | "menu.open" | "menu.close") => assert_eq!(v["args"], json!({})),
                Some("gate.select") => {
                    let args = v["args"].as_object().unwrap();
                    assert_eq!(args.len(), 2, "{v}");
                    assert_eq!(args["force"], false);
                }
                Some(verb) => panic!("{verb} was sent"),
            }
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
        fixtures::limit(async {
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
                text.contains(r#"code "already_parked", message "already_parked says GSX", gate {"#),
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
        fixtures::limit(async {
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
        fixtures::limit(async {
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
        fixtures::limit(async {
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
        fixtures::limit(async {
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
        fixtures::limit(async {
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
        fixtures::limit(async {
            let mut no_gate = at("Gate H1", plain());
            no_gate["gate"] = json!(null);
            for (hd, want) in [
                (no_gate, "MISSING: GSX has no gate"),
                (json!({"airport":null,"gate":null}), "MISSING: GSX has no airport"),
            ] {
                let g = gsx(Model::Guide, hd, json!(null), vec![]).await;
                let text = run_on("missing", &g, &fast(), true).await;
                assert!(text.contains(want), "{text}");
                assert_eq!(g.verbs(), ["subscribe", "state.get"]);
                assert!(!text.contains("watching"), "{text}");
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
        fixtures::limit(async {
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
                let text = run_on("changed", &g, &fast(), true).await;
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
        fixtures::limit(async {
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
            let t = Timing { tries: ms(0), ..fast() };
            let g = gsx(Model::Guide, hd(), json!(null), vec![]).await;
            run_on("tries", &g, &t, false).await;
            assert!(g.asked().is_empty());
            assert_eq!(g.verbs()[2..], ["menu.open", "menu.close"]);
            // The hard limit, and Ctrl+C, while the menu is open.
            let slow = || Timing {
                menu: ms(60_000),
                ..fast()
            };
            let g = gsx(Model::Nothing, hd(), json!(null), vec![]).await;
            let t = Timing {
                hard: ms(1_000),
                ..slow()
            };
            let text = run_on("hard", &g, &t, false).await;
            assert!(text.contains("stopped: the test took too long"), "{text}");
            assert_eq!(g.verbs().last().unwrap(), "menu.close");
            let g = gsx(Model::Nothing, hd(), json!(null), vec![]).await;
            let path = file("ctrlc");
            let (url, t) = (format!("ws://127.0.0.1:{}", g.port), slow());
            run_until(&path, &url, true, &t, tokio::time::sleep(ms(1_000)))
                .await
                .unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("stopped by you") && !text.contains("watching"), "{text}");
            assert_eq!(g.verbs().last().unwrap(), "menu.close");
        })
        .await;
    }

    #[tokio::test]
    async fn a_menu_that_was_open_already_is_left_alone() {
        fixtures::limit(async {
            let open = json!({"type":"patch","path":"/menuShown","value":true});
            let g = gsx(Model::Nothing, at("Gate H1", plain()), json!(null), vec![(1, open)]).await;
            let text = run_on("open", &g, &fast(), false).await;
            assert!(text.contains("a GSX menu is open already"), "{text}");
            assert!(!g.verbs().iter().any(|v| v.starts_with("menu.")), "{:?}", g.verbs());
        })
        .await;
    }

    #[tokio::test]
    async fn an_ok_that_comes_too_late_ends_the_test_too() {
        fixtures::limit(async {
            let late = json!({"type":"result","id":"gt.3","ok":true,"payload":{"code":"ok"}});
            let no = json!({"type":"result","id":"gt.3","ok":false,"error":{"code":"not_found"}});
            let t = Timing {
                answer: ms(30),
                ..fast()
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
        assert!(t.hard + t.gap + t.answer * 2 + t.gap < Duration::from_secs(90));
        assert_eq!(t.watch, Duration::from_secs(900));
    }

    #[tokio::test]
    async fn there_is_a_gap_between_any_two_messages() {
        fixtures::limit(async {
            let t = Timing { gap: ms(40), ..fast() };
            let hd = at("Gate 5", vec![json!({"uiGateName":"Gate 5"})]);
            let g = gsx(Model::Guide, hd, json!(null), vec![]).await;
            run_on("gap", &g, &t, false).await;
            let got = g.fake.lock().unwrap();
            assert!(got.got.len() > 10);
            for w in got.got.windows(2) {
                // The receiving side may see two a little closer together.
                assert!(w[1].0 - w[0].0 >= ms(25), "{:?}", w[1].0 - w[0].0);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn watching_writes_what_changes_and_nothing_personal() {
        fixtures::limit(async {
            let patch = |k: &str, v: Value| json!({"type":"patch","path":format!("/{k}"),"value":v});
            let mut hd = at("Gate H1", plain());
            hd["airport"]["selected"] = json!(false);
            hd["airport"]["owner"] = json!("Jansen");
            let mut later = hd.clone();
            later["airport"]["selected"] = json!(true);
            later["airport"]["owner"] = json!("Pietersen");
            let last = {
                let g = Gate::parse(&hd["gate"]).unwrap();
                let w: Vec<Gate> = hd["airport"]["parkings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Gate::parse)
                    .collect();
                let others: Vec<&Gate> = w.iter().filter(|x| !x.same(&g)).collect();
                3 * forms(&g, None, &others).iter().filter(|(_, v)| v.is_ok()).count()
            };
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
                "watching",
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
        fixtures::limit(async {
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
