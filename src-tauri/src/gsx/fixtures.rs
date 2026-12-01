//! The recordings the GSX tests replay: two sanitised captures of GSX's
//! Remote API at EHAM, `tests/fixtures/gsx/turnaround-*.jsonl`, one
//! `{"at": ms, "msg": {..}}` per line.

use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};

/// The `ts` both recordings start at, in epoch ms.
pub const EPOCH_MS: u64 = 1_796_000_000_000;

#[derive(Debug, Clone)]
pub struct Line {
    pub at: u64,
    pub msg: Value,
}

pub struct Fixture {
    pub name: &'static str,
    pub lines: Vec<Line>,
}

pub fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gsx")
}

fn load(name: &'static str) -> Fixture {
    let text = std::fs::read_to_string(dir().join(format!("{name}.jsonl"))).unwrap();
    let lines = text.lines().map(|l| {
        let mut v: Value = serde_json::from_str(l).unwrap();
        Line {
            at: v["at"].as_u64().unwrap(),
            msg: v["msg"].take(),
        }
    });
    Fixture {
        name,
        lines: lines.collect(),
    }
}

/// Boarding at H1 (connected before GSX ran), then the pushback.
pub fn board() -> Fixture {
    load("turnaround-board")
}

/// Connected before GSX ran; a gate, the airport gone, a GSX restart (and a
/// new socket), refuelling that flickers, deboarding.
pub fn deboard() -> Fixture {
    load("turnaround-deboard")
}

impl Fixture {
    /// True when line `i` is the hello of a new connection: the recorder
    /// subscribed right after it.
    pub fn connects(&self, i: usize) -> bool {
        self.lines[i].msg["type"] == "hello" && self.lines.get(i + 1).is_some_and(|l| l.msg["id"] == "subscribe")
    }

    /// The snapshot GSX answers at `at`: every patch since the last hello
    /// folded together.
    pub fn snapshot_at(&self, at: u64) -> Value {
        let seen = self.lines.iter().take_while(|l| l.at <= at).map(|l| &l.msg);
        fold(seen)
    }

    /// The first patch of `/handlerData` with a gate.
    pub fn handler_data(&self) -> Value {
        let hd = |l: &&Line| l.msg["path"] == "/handlerData" && l.msg["value"]["gate"].is_object();
        self.lines.iter().find(hd).unwrap().msg.clone()
    }
}

/// The snapshot after `msgs`: their patches since the last hello, folded.
pub fn fold<'a>(msgs: impl Iterator<Item = &'a Value>) -> Value {
    let empty = || json!({"v":1,"type":"snapshot","ts":1_796_000_000});
    let mut snap = empty();
    for m in msgs {
        match m["type"].as_str() {
            Some("hello") => snap = empty(),
            Some("patch") => {
                let key = m["path"].as_str().unwrap().trim_start_matches('/');
                let map = snap.as_object_mut().unwrap();
                match &m["value"] {
                    Value::Null => map.remove(key),
                    v => map.insert(key.into(), v.clone()),
                };
            }
            _ => {}
        }
    }
    snap
}

/// The recording's handlerData patch blown up to the 1.7 MB a real one has.
pub fn handler_data_of_real_size() -> Value {
    let mut v = board().handler_data();
    for p in v["value"]["airport"]["parkings"].as_array_mut().unwrap() {
        p["padding"] = json!("x".repeat(6_200));
    }
    v
}

/// Messages GSX should never send; none of them may change anything.
pub fn garbage() -> Vec<Value> {
    vec![
        json!(null),
        json!("text"),
        json!([1, 2]),
        json!({"type":7}),
        json!({"type":"patch"}),
        json!({"type":"patch","path":5,"value":1}),
        json!({"type":"patch","path":"/services"}),
        json!({"type":"patch","path":"/services","value":"nope"}),
        json!({"type":"patch","path":"/services","value":{"Boarding":1}}),
        json!({"type":"patch","path":"/services","value":[{"stateRaw":1}, 7, null]}),
        json!({"type":"patch","path":"/handlerData","value":[1]}),
        json!({"type":"patch","path":"/handlerData","value":true}),
        json!({"type":"patch","path":"/handlerData/airport/icao","value":"LFPG"}),
        json!({"type":"patch","path":"/services/0/stateRaw","value":5}),
        json!({"type":"patch","path":"/simbrief","value":"x"}),
        json!({"type":"patch","path":"/state","value":0}),
        json!({"type":"patch","path":"","value":{}}),
        json!({"type":"patch","path":"/","value":{}}),
        json!({"type":"patch","path":"/menu","value":null}),
        json!({"type":"patch","path":"/receipt","value":null}),
        json!({"type":"patch","path":"/receipt","value":{"html":7}}),
        json!({"type":"patch","path":"/billing","value":7}),
        json!({"type":"patch","path":"/billing","value":{"builders":"x"}}),
        json!({"type":"patch","path":"/billing/builders","value":[]}),
        json!({"type":"patch","path":"/operators","value":["x"]}),
        json!({"type":"patch","path":"/message","value":"Please wait"}),
        json!({"type":"patch","path":"/message","value":{"text":"Please wait","visible":"yes"}}),
        json!({"type":"snapshot"}),
        json!({"type":"snapshot","v":1,"ts":1}),
        json!({"type":"snapshot","services":"nope","handlerData":3}),
        json!({"type":"snapshot","state":{"handlerData":{}}}),
        json!({"type":"event"}),
        json!({"type":"event","topic":"engine"}),
        json!({"type":"event","topic":"engine","gsxRunning":"no"}),
        json!({"type":"event","topic":"other","gsxRunning":false}),
        json!({"type":"result","id":"a"}),
        json!({"type":"hello"}),
        json!({"type":"hello","engine":7}),
        json!({"type":"hello","protocol":"x","gsxRunning":false}),
        json!({"type":"mystery","x":1}),
    ]
}

thread_local! {
    static LOGGED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }

    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) && r.target().contains("::gsx") {
            let _ = LOGGED.try_with(|l| l.borrow_mut().push(r.args().to_string()));
        }
    }

    fn flush(&self) {}
}

/// From here on [`logged`] has what this thread's GSX code logs.
pub fn capture_log() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = log::set_logger(&Capture);
        log::set_max_level(log::LevelFilter::Info);
    });
    LOGGED.with(|l| l.borrow_mut().clear());
}

/// The log lines since [`capture_log`], as they are in the file.
pub fn logged() -> Vec<String> {
    LOGGED.with(|l| l.borrow().clone())
}

/// A test that hangs fails.
pub async fn limit<T>(test: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), test)
        .await
        .expect("the test hangs")
}
