//! The recordings over a local WebSocket, through everything that ships: the
//! real client, the runner and its read loop, the latch, the block and the
//! frame emitter. Time is virtual and only moves when a test moves it; what
//! was sent is known to be handled when GSX's pings came back.
//!
//! Two tests write what the relay frames carried, per recording, to
//! `tests/fixtures/gsx/turnaround-*.blocks.jsonl` (`{"at": ms, "gsx"?,
//! "gsxParkings"?, "gsxBills"?}`, only frames that carried one) and compare with it.
//! SkyNexus's own tests read those files. `GSX_UPDATE_GOLDEN=1 cargo test
//! golden` writes them again.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::task::{spawn_blocking, yield_now, JoinHandle};
use tokio::time::{advance, Instant};
use tokio_tungstenite::tungstenite::Message;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::block::Emitter;
use super::fixtures::{self, fold, Fixture, EPOCH_MS};
use super::runner::{frame_json, run, GsxFeed, GsxProbe, GsxRunnerCfg, GsxTiming, SimLink, Weight};
use crate::api::ApiClient;
use crate::frame::{Frame, Own, SimKind};
use crate::sim::{SimExtras, SimState};

/// Real milliseconds; the virtual clock stands still.
async fn real_ms(ms: u64) {
    let _ = spawn_blocking(move || std::thread::sleep(Duration::from_millis(ms))).await;
}

/// Holds the virtual clock: without a blocking task in flight tokio would
/// move it on its own whenever everything waits for the sockets. A virtual
/// timeout cannot end a test that hangs, so this ends it after a while.
struct Frozen(#[allow(dead_code)] std::sync::mpsc::Sender<()>);

fn freeze() -> Frozen {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    drop(spawn_blocking(move || {
        let end = std::sync::mpsc::RecvTimeoutError::Timeout;
        if rx.recv_timeout(Duration::from_secs(300)) == Err(end) {
            eprintln!("a GSX replay test hangs");
            std::process::abort();
        }
    }));
    Frozen(tx)
}

/// What the fake GSX does with what it is asked, shared by its connections.
#[derive(Default)]
struct Brain {
    /// The answer to `subscribe` and `state.get`; None: no answer.
    snapshot: Option<Value>,
    /// Answers to commands, in order; null: none; none left: ok.
    answers: VecDeque<Value>,
    /// Sent right before the next answer to a command.
    before_answer: Option<Value>,
    /// Sent with the next answer to a command, right after it.
    after_answer: Option<Value>,
    /// Everything it got.
    got: Vec<Value>,
}

/// One connection to the fake GSX, from its side.
struct Conn {
    out: mpsc::UnboundedSender<Message>,
    pongs: watch::Receiver<u64>,
    pings: u64,
    task: JoinHandle<()>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(
    s: tokio::net::TcpStream,
    brain: Arc<Mutex<Brain>>,
    mut out: mpsc::UnboundedReceiver<Message>,
    pong: watch::Sender<u64>,
) {
    let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
    loop {
        tokio::select! {
            m = out.recv() => match m {
                Some(m) => if ws.send(m).await.is_err() { return },
                None => return,
            },
            m = ws.next() => match m {
                Some(Ok(Message::Pong(p))) => {
                    let n = String::from_utf8_lossy(&p).parse().unwrap();
                    pong.send_if_modified(|v| { let new = n > *v; if new { *v = n }; new });
                }
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(&t).unwrap();
                    let (id, ok) = (v["id"].clone(), json!({"v":1,"type":"result","ok":true}));
                    let mut replies = vec![];
                    {
                        let mut b = brain.lock().unwrap();
                        b.got.push(v.clone());
                        let state = v["type"] == "subscribe" || v["verb"] == "state.get";
                        if state {
                            if let Some(snap) = &b.snapshot {
                                replies.extend([ok, snap.clone()]);
                            }
                        } else {
                            let a = b.answers.pop_front().unwrap_or(ok);
                            replies.extend((!a.is_null()).then_some(a));
                        }
                    }
                    if let Some(r) = replies.first_mut() {
                        r["id"] = id;
                    }
                    let first = brain.lock().unwrap().before_answer.take_if(|_| v["verb"] != "state.get");
                    let last = brain.lock().unwrap().after_answer.take_if(|_| v["verb"] != "state.get");
                    for r in first.into_iter().chain(replies).chain(last) {
                        if ws.feed(Message::text(r.to_string())).await.is_err() { return }
                    }
                    if ws.flush().await.is_err() { return }
                }
                Some(Ok(_)) => {}
                _ => return,
            },
        }
    }
}

struct Rig {
    brain: Arc<Mutex<Brain>>,
    conns: mpsc::UnboundedReceiver<Conn>,
    conn: Option<Conn>,
    out: watch::Receiver<Option<GsxFeed>>,
    features: watch::Sender<Option<(bool, bool)>>,
    sim: watch::Sender<SimLink>,
    extras: watch::Sender<SimExtras>,
    on_ground: watch::Sender<Option<bool>>,
    weight: watch::Sender<Weight>,
    cmds: mpsc::Sender<(Instant, Value)>,
    app: MockServer,
    /// When it dialled, in virtual seconds.
    dials: Arc<Mutex<Vec<u64>>>,
    t0: Instant,
    credential: watch::Sender<Option<String>>,
    _tray: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
    _frozen: Frozen,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.tasks.iter().for_each(|t| t.abort());
    }
}

/// `refuse`: after this many connections the port is closed.
async fn rig_with(timing: GsxTiming, couatl: Option<bool>, refuse: usize) -> Rig {
    let frozen = freeze();
    let app = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/connector/gsx"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&app)
        .await;
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let brain = Arc::new(Mutex::new(Brain::default()));
    let (conn_tx, conns) = mpsc::unbounded_channel();
    let b = brain.clone();
    let accept = tokio::spawn(async move {
        for _ in 0..refuse {
            let (s, _) = l.accept().await.unwrap();
            let (out, out_rx) = mpsc::unbounded_channel();
            let (pong, pongs) = watch::channel(0);
            let task = tokio::spawn(serve(s, b.clone(), out_rx, pong));
            let _ = conn_tx.send(Conn {
                out,
                pongs,
                pings: 0,
                task,
            });
        }
        drop(l);
        std::future::pending::<()>().await;
    });
    let (out_tx, out) = watch::channel(None);
    let (credential, credential_rx) = watch::channel(Some("snc_1".to_string()));
    let (features, features_rx) = watch::channel(Some((true, true)));
    let (tray, tray_rx) = watch::channel(true);
    let (sim, sim_rx) = watch::channel(SimLink::flying(SimKind::Msfs));
    let (extras, extras_rx) = watch::channel(SimExtras {
        couatl_started: couatl,
        ..SimExtras::default()
    });
    let (on_ground, on_ground_rx) = watch::channel(Some(true));
    let (weight, weight_rx) = watch::channel(Weight::default());
    let (cmds, cmds_rx) = mpsc::channel(16);
    let t0 = Instant::now();
    let dials = Arc::new(Mutex::new(Vec::new()));
    let d = dials.clone();
    let cfg = GsxRunnerCfg {
        credential: credential_rx,
        features: features_rx,
        tray: tray_rx,
        sim: sim_rx,
        on_ground: on_ground_rx,
        weight: weight_rx,
        extras: extras_rx,
        probe: GsxProbe {
            installed: Arc::new(|| true),
            port: Arc::new(move || {
                d.lock().unwrap().push(t0.elapsed().as_secs());
                port
            }),
        },
        posted_file: None,
        timing,
        cmds: cmds_rx,
        clock: Arc::new(move || EPOCH_MS + t0.elapsed().as_millis() as u64),
    };
    let task = tokio::spawn(run(cfg, ApiClient::new(&app.uri()), out_tx));
    Rig {
        brain,
        conns,
        conn: None,
        out,
        features,
        sim,
        extras,
        on_ground,
        weight,
        cmds,
        app,
        dials,
        t0,
        credential,
        _tray: tray,
        tasks: vec![task, accept],
        _frozen: frozen,
    }
}

/// The shipping timing, but a GSX that starts or stops is posted at once, and
/// a gate GSX names is where the aircraft is parked.
fn no_settle() -> GsxTiming {
    GsxTiming {
        settle: Duration::ZERO,
        flip_hold: Duration::ZERO,
        gate_stands: Duration::ZERO,
        ..GsxTiming::default()
    }
}

async fn rig() -> Rig {
    rig_with(no_settle(), None, usize::MAX).await
}

fn hello(gsx_running: bool) -> Value {
    let mut h = fixtures::board().lines[0].msg.clone();
    h["gsxRunning"] = json!(gsx_running);
    h
}

fn engine(gsx_running: bool) -> Value {
    json!({"v":1,"type":"event","topic":"engine","gsxRunning":gsx_running})
}

impl Rig {
    fn now(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    async fn advance_to(&self, at: u64) {
        if at > self.now() {
            advance(Duration::from_millis(at - self.now())).await;
        }
    }

    /// Moves the clock by `secs` in steps of half a second, everything that
    /// comes due in between handled.
    async fn pass(&mut self, secs: u64) {
        for _ in 0..secs * 2 {
            advance(Duration::from_millis(500)).await;
            self.settle().await;
        }
    }

    /// The next connection the Connector opens.
    async fn accept(&mut self) {
        self.conn = None;
        self.accept_within(0).await;
    }

    /// The next connection; the clock moves on by up to `secs` when it does
    /// not come at once (a redial wait, a probe).
    async fn accept_within(&mut self, secs: u64) {
        for n in 0..5_000u64 {
            if let Ok(c) = self.conns.try_recv() {
                self.conn = Some(c);
                return;
            }
            if n % 50 == 49 && n / 50 < secs {
                advance(Duration::from_secs(1)).await;
            }
            real_ms(2).await;
        }
        panic!("the Connector did not dial");
    }

    fn raw(&self, m: Message) {
        self.conn.as_ref().unwrap().out.send(m).unwrap();
    }

    async fn send(&mut self, m: &Value) {
        self.raw(Message::text(m.to_string()));
        self.settle().await;
    }

    /// Everything GSX sent, and what the Connector does about it, is done: a
    /// ping that comes back was read after all that. Three, because the
    /// answer to a `state.get` is sent after the first.
    async fn settle(&mut self) {
        for _ in 0..3 {
            yield_now().await;
            let Some(c) = &mut self.conn else { continue };
            c.pings += 1;
            let n = c.pings;
            if c.out.send(Message::Ping(n.to_string().into_bytes().into())).is_err() {
                return;
            }
            if c.pongs.wait_for(|p| *p >= n).await.is_err() {
                return; // the connection is gone
            }
        }
    }

    /// A connection that answers with the fixture's hello; `gsx_running` as
    /// given, `snapshot` is what it answers.
    async fn connect(&mut self, gsx_running: bool, snapshot: Option<Value>) {
        self.brain.lock().unwrap().snapshot = snapshot;
        self.accept().await;
        self.raw(Message::text(hello(gsx_running).to_string()));
        self.until("the subscription", |r| r.count("subscribe") > 0).await;
        self.settle().await;
    }

    /// GSX drops the socket.
    async fn close(&mut self) {
        self.conn = None;
        self.until("no block", |r| r.feed().is_none()).await;
    }

    async fn until(&mut self, what: &str, f: impl Fn(&Rig) -> bool) {
        for _ in 0..5_000 {
            if f(self) {
                return;
            }
            real_ms(2).await;
        }
        panic!("timed out waiting for {what}");
    }

    fn got(&self) -> Vec<Value> {
        self.brain.lock().unwrap().got.clone()
    }

    /// How many messages of this type or verb GSX got.
    fn count(&self, what: &str) -> usize {
        let is = |v: &&Value| v["type"] == what || v["verb"] == what;
        self.got().iter().filter(is).count()
    }

    /// The commands GSX got, without `state.get`.
    fn commands(&self) -> Vec<Value> {
        let is = |v: &Value| v["type"] == "command" && v["verb"] != "state.get";
        self.got().into_iter().filter(is).collect()
    }

    fn feed(&self) -> Option<GsxFeed> {
        self.out.borrow().clone()
    }

    fn block(&self) -> Value {
        serde_json::to_value(self.feed().expect("no block").block).unwrap()
    }

    fn svc(&self, id: &str) -> Value {
        let b = self.block();
        let list = b["svc"].as_array().unwrap();
        list.iter().find(|s| s["id"] == id).cloned().unwrap_or_default()
    }

    async fn posts(&self) -> Vec<(String, bool)> {
        let reqs = self.app.received_requests().await.unwrap();
        let reqs: Vec<_> = reqs
            .into_iter()
            .filter(|r| r.url.path() == "/api/connector/gsx")
            .collect();
        let health = |r: &wiremock::Request| {
            let v: Value = serde_json::from_slice(&r.body).unwrap();
            let h = v["health"].clone();
            assert!(h.get("gsxVersion").is_none(), "{h}");
            assert_eq!(h["connectorVersion"], env!("CARGO_PKG_VERSION"));
            (h["code"].as_str().unwrap().to_string(), h["reading"].as_bool().unwrap())
        };
        reqs.iter().map(health).collect()
    }

    /// Waits until exactly these healths were posted.
    async fn posted(&mut self, want: &[(&str, bool)]) {
        for _ in 0..5_000 {
            if self.posts().await.len() >= want.len() {
                break;
            }
            real_ms(2).await;
        }
        let got = self.posts().await;
        let got: Vec<(&str, bool)> = got.iter().map(|(c, r)| (c.as_str(), *r)).collect();
        assert_eq!(got, want);
        // The answer reached the runner, too.
        real_ms(20).await;
    }

    /// `secs` pass and these are still the only healths posted.
    async fn only_posted(&mut self, secs: u64, want: &[(&str, bool)]) {
        self.pass(secs).await;
        real_ms(50).await;
        self.posted(want).await;
    }

    async fn cmd(&mut self, id: &str, verb: &str, args: Value) {
        let v = json!({"type":"cmd","id":id,"verb":verb,"args":args});
        self.cmds.send((Instant::now(), v)).await.unwrap();
    }

    async fn last_is(&mut self, id: &str, ok: bool, code: Option<&str>) {
        let want = json!({"id":id,"ok":ok,"code":code});
        self.until(&format!("last {want}"), |r| {
            r.feed().is_some() && r.block()["last"] == want
        })
        .await;
    }

    /// Sends the fixture's patches up to `at` at once, without moving time.
    async fn patches(&mut self, f: &Fixture, from: u64, to: u64) {
        for l in f.lines.iter().filter(|l| l.at > from && l.at <= to) {
            if l.msg["type"] == "patch" {
                self.send(&l.msg).await;
            }
        }
    }
}

const OK: (&str, bool) = ("GSX_OK", true);
const NOT_RUNNING: (&str, bool) = ("GSX_NOT_RUNNING", false);

fn own() -> Frame {
    let own = Own {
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

/// Plays the whole recording in virtual time with a relay frame every half
/// second; the frames that carried something of GSX, and the posts.
async fn play(f: &Fixture) -> (Vec<Value>, Vec<(String, bool)>) {
    let mut r = rig().await;
    let (mut em, std0) = (Emitter::default(), std::time::Instant::now());
    let mut frames = vec![];
    let mut tick = 0;
    let end = f.lines.last().unwrap().at + 10_000;
    let mut i = 0;
    let mut running = None;
    let mut posted = 0;
    while tick <= end {
        while i < f.lines.len() && f.lines[i].at <= tick {
            let l = &f.lines[i];
            r.advance_to(l.at).await;
            r.brain.lock().unwrap().snapshot = Some(fold(f.lines[..=i].iter().map(|l| &l.msg)));
            if f.connects(i) {
                r.accept().await;
                r.raw(Message::text(l.msg.to_string()));
                let n = f.lines[..i].iter().filter(|l| l.msg["type"] == "hello").count();
                let subscriptions = usize::from(n > 0) + 1;
                r.until("the subscription", |r| r.count("subscribe") >= subscriptions)
                    .await;
                r.settle().await;
            } else {
                r.send(&l.msg).await;
            }
            // A GSX that starts or stops is posted before time moves on.
            if let Some(on) = l.msg["gsxRunning"].as_bool() {
                if running != Some(on) {
                    running = Some(on);
                    posted += 1;
                    for _ in 0..5_000 {
                        if r.posts().await.len() >= posted {
                            break;
                        }
                        real_ms(2).await;
                    }
                    real_ms(20).await;
                }
            }
            i += 1;
        }
        r.advance_to(tick).await;
        // The old socket goes 3 s before the recorder's new one was made, so
        // the Connector has dialled (after 2 s) when the new hello comes.
        if f.lines.get(i).is_some_and(|l| f.connects(i) && l.at <= tick + 3_000) && r.conn.is_some() {
            r.close().await;
            real_ms(300).await;
        }
        if r.conn.is_none() {
            real_ms(20).await;
        }
        r.settle().await;
        let now = std0 + Duration::from_millis(tick);
        let frame = frame_json(&own(), None, &mut em, r.feed().as_ref(), now);
        let v: Value = serde_json::from_str(&frame).unwrap();
        let mut line = serde_json::Map::from_iter([("at".to_string(), json!(tick))]);
        for k in ["gsx", "gsxParkings", "gsxBills"] {
            if let Some(x) = v.get(k) {
                line.insert(k.into(), x.clone());
            }
        }
        if line.len() > 1 {
            frames.push(Value::Object(line));
        }
        tick += 500;
    }
    assert!(r.commands().is_empty(), "reading never writes to GSX");
    let posts = r.posts().await;
    (frames, posts)
}

fn golden(f: &Fixture, frames: &[Value]) {
    let path = fixtures::dir().join(format!("{}.blocks.jsonl", f.name));
    if std::env::var_os("GSX_UPDATE_GOLDEN").is_some() {
        let text: String = frames.iter().map(|v| format!("{v}\n")).collect();
        std::fs::write(&path, text).unwrap();
    }
    let text = std::fs::read_to_string(&path).unwrap();
    let want: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    for (got, want) in frames.iter().zip(&want) {
        assert_eq!(got, want, "regenerate with GSX_UPDATE_GOLDEN=1 if this is meant");
    }
    assert_eq!(frames.len(), want.len());
}

/// The block the relay frames last carried at `at`.
fn block_at(frames: &[Value], at: u64) -> &Value {
    let upto = |v: &&Value| v["at"].as_u64().unwrap() <= at && v.get("gsx").is_some();
    &frames.iter().rfind(upto).unwrap()["gsx"]
}

fn state(block: &Value, id: &str) -> u64 {
    let list = block["svc"].as_array().unwrap();
    list.iter().find(|s| s["id"] == id).unwrap()["s"].as_u64().unwrap()
}

fn own_posts(posts: &[(String, bool)]) -> Vec<(&str, bool)> {
    posts.iter().map(|(c, r)| (c.as_str(), *r)).collect()
}

#[tokio::test(start_paused = true)]
async fn golden_board() {
    let f = fixtures::board();
    let (frames, posts) = play(&f).await;
    golden(&f, &frames);
    assert_eq!(own_posts(&posts), [NOT_RUNNING, OK]);
    let at = |ms| block_at(&frames, ms);

    let first = frames[0]["at"].as_u64().unwrap();
    assert_eq!(first, 43_500, "nothing before the engine event at 43.4 s");
    assert_eq!(at(50_000)["apt"], "EHAM");
    assert_eq!(at(60_000)["gate"], "Gate H1");
    assert_eq!(at(130_000).get("gate"), None, "the gate went for a moment");
    assert_eq!(at(160_000)["gate"], "Gate H1");

    // Boarding: passengers and cargo from the detail, never "2/2" or "3/3".
    assert_eq!(state(at(230_000), "Boarding"), 4);
    assert_eq!(at(230_000)["pax"], json!({"board":0,"total":11}));
    assert_eq!(at(626_000)["pax"], json!({"board":2,"total":11}));
    assert_eq!(at(650_000)["pax"], json!({"board":11,"total":11}));
    assert_eq!(at(650_000)["cargo"], json!({"done":0,"total":2}));
    assert_eq!(at(1_320_000)["cargo"], json!({"done":1,"total":2}));
    assert_eq!(at(1_370_000)["cargo"], json!({"done":2,"total":2}));
    assert_eq!(state(at(1_390_000), "Boarding"), 6);

    // Completed falls back to available after 10 s; what got done stays.
    assert_eq!(state(at(1_400_000), "Boarding"), 1);
    assert_eq!(at(1_400_000).get("pax"), None);
    let done = json!({
        "Boarding": EPOCH_MS + 1_383_389,
        "Catering": EPOCH_MS + 444_305,
        "Refueling": EPOCH_MS + 680_320,
    });
    assert_eq!(at(1_400_000)["done"], done);
    assert_eq!(
        at(1_380_000)["done"].get("Boarding"),
        None,
        "cargo full is not completed"
    );
    assert_eq!(at(440_000).get("done"), None);

    // Pushback requested: the others bypassed, what got done kept. Gone once
    // it moves.
    let asked = at(1_500_000);
    assert_eq!((state(asked, "Departure"), state(asked, "Boarding")), (4, 3));
    assert_eq!(asked["done"], done);
    let end = at(1_530_000);
    assert_eq!((state(end, "Departure"), state(end, "Boarding")), (5, 3));
    assert_eq!(end.get("done"), None);

    for v in frames.iter().filter_map(|v| v.get("gsx")) {
        assert!(v.get("ver").is_none() && v.get("cargoPct").is_none());
        assert!(v["svc"].as_array().unwrap().iter().all(|s| s.get("p").is_none()));
        assert!(v.to_string().len() <= 1500);
    }
    let lists: Vec<&Value> = frames.iter().filter_map(|v| v.get("gsxParkings")).collect();
    assert!(lists.len() > 20, "once a minute");
    assert!(lists.iter().all(|p| p["names"].as_array().unwrap().len() == 284));
}

#[tokio::test(start_paused = true)]
async fn golden_deboard() {
    let f = fixtures::deboard();
    let (frames, posts) = play(&f).await;
    golden(&f, &frames);
    assert_eq!(own_posts(&posts), [NOT_RUNNING, OK, NOT_RUNNING, OK]);
    let at = |ms| block_at(&frames, ms);

    assert_eq!(frames[0]["at"], 94_000, "data from 93.3 s, the engine event at 93.7 s");
    assert_eq!(at(150_000)["gate"], "Gate H2");
    // In flight the airport is cleared; GSX still runs.
    assert_eq!((at(360_000).get("apt"), at(360_000).get("gate")), (None, None));
    assert_eq!(at(360_000)["svc"].as_array().unwrap().len(), 12);
    // The restart: null, and nothing until GSX runs again.
    assert_eq!(*at(380_000), Value::Null);
    let between = |v: &&Value| (400_000..445_500).contains(&v["at"].as_u64().unwrap());
    assert_eq!(frames.iter().filter(between).count(), 0, "no block, nulls over");
    assert_eq!(at(446_000)["apt"], "EHAM");
    assert_eq!(
        at(446_000)["svc"].as_array().unwrap().len(),
        12,
        "all of it in the patches"
    );
    assert_eq!(at(470_000)["gate"], "Gate H1");

    // Refuelling flickers between available and requested; nothing is done.
    let flicker: Vec<u64> = frames
        .iter()
        .filter(|v| (477_000..513_000).contains(&v["at"].as_u64().unwrap()))
        .filter_map(|v| v.get("gsx").map(|b| state(b, "Refueling")))
        .collect();
    assert!(flicker.contains(&1) && flicker.contains(&4), "{flicker:?}");
    assert!(flicker.len() <= 37, "at most one change per second: {}", flicker.len());
    assert_eq!(at(520_000).get("done"), None);

    // Deboarding's counts are not Boarding's.
    assert_eq!(state(at(700_000), "Deboarding"), 5);
    assert_eq!((at(700_000).get("pax"), at(700_000).get("cargo")), (None, None));
    // Completed while deboarding runs, without fuel: kept (SkyNexus looks at
    // the fuel itself).
    let done = json!({ "Refueling": EPOCH_MS + 770_385 });
    assert_eq!(at(775_000)["done"], done);
    assert_eq!(state(at(785_000), "Refueling"), 1);
    assert_eq!(at(785_000)["done"], done);
}

#[tokio::test(start_paused = true)]
async fn a_connection_to_a_gsx_that_runs_gets_everything_from_the_snapshot() {
    let f = fixtures::board();
    for at in [60_000, 300_000, 650_000, 1_320_000] {
        // By patches, as recorded.
        let mut a = rig().await;
        a.connect(false, None).await;
        a.patches(&f, 0, at).await;
        a.send(&engine(true)).await;
        // By one snapshot.
        let mut b = rig().await;
        b.connect(true, Some(f.snapshot_at(at))).await;
        let feed = b.feed().expect("no block from a snapshot");
        assert_eq!(feed.block.apt.as_deref(), Some("EHAM"));
        assert_eq!(feed.block.gate.as_deref(), Some("Gate H1"));
        assert_eq!(feed.parkings.as_ref().unwrap().names.len(), 284);
        let mut patched = a.feed().unwrap();
        // Only the patches saw Catering and Refueling get done.
        patched.block.done.clear();
        assert_eq!(feed, patched, "{at}");
        b.posted(&[OK]).await;
        assert_eq!((b.count("subscribe"), b.count("state.get")), (1, 1));
    }
}

#[tokio::test(start_paused = true)]
async fn before_gsx_runs_nothing_is_published_and_the_socket_is_kept() {
    let mut r = rig().await;
    r.connect(false, Some(fold([].iter()))).await;
    r.posted(&[NOT_RUNNING]).await;
    r.pass(120).await;
    assert_eq!(r.feed(), None);
    assert!(r.conns.try_recv().is_err(), "one socket, however long GSX takes");
    assert_eq!(r.count("state.get"), 1, "no polling while GSX does not run");
    // The second hello still says it does not run; the socket stays.
    let mut again = fixtures::board().lines[5].msg.clone();
    assert_eq!((&again["type"], &again["gsxRunning"]), (&json!("hello"), &json!(false)));
    r.send(&again).await;
    assert_eq!(r.feed(), None);
    r.posted(&[NOT_RUNNING]).await;
    // One that says it runs: subscribe again, and ask for everything.
    r.brain.lock().unwrap().snapshot = Some(fixtures::board().snapshot_at(60_000));
    again["gsxRunning"] = json!(true);
    r.send(&again).await;
    assert_eq!((r.count("subscribe"), r.count("state.get")), (2, 2));
    assert_eq!(r.block()["gate"], "Gate H1");
    r.posted(&[NOT_RUNNING, OK]).await;
    assert!(r.conns.try_recv().is_err(), "still the same socket");
}

#[tokio::test(start_paused = true)]
async fn while_gsx_runs_without_data_a_snapshot_is_asked_for_six_more_times() {
    let mut r = rig().await;
    r.connect(true, Some(fold([].iter()))).await;
    for n in 0..=6 {
        assert_eq!(r.count("state.get"), 1 + n, "after {n} waits");
        assert_eq!(r.feed(), None);
        r.pass(10).await;
    }
    r.pass(120).await;
    assert_eq!(r.count("state.get"), 7, "then no more");
    assert_eq!(r.count("subscribe"), 1);
    r.posted(&[OK]).await;
}

#[tokio::test(start_paused = true)]
async fn the_polling_stops_when_everything_is_there() {
    let f = fixtures::deboard();
    let mut r = rig().await;
    r.connect(true, None).await;
    // Made up: both recordings have the services right before handlerData.
    let hd = f.lines.iter().find(|l| l.at == 445_817).unwrap().msg.clone();
    r.send(&hd).await;
    assert_eq!(r.block()["apt"], "EHAM");
    assert_eq!(r.block()["svc"], json!([]));
    r.pass(10).await;
    assert_eq!(r.count("state.get"), 2, "the services are missing");
    r.brain.lock().unwrap().snapshot = Some(f.snapshot_at(354_000));
    r.pass(10).await;
    assert_eq!(r.count("state.get"), 3);
    assert_eq!(r.block()["svc"].as_array().unwrap().len(), 12);
    r.pass(60).await;
    assert_eq!(r.count("state.get"), 3);
}

#[tokio::test(start_paused = true)]
async fn data_from_a_gsx_that_says_it_does_not_run_is_never_published() {
    let f = fixtures::board();
    for stop in [None, Some(engine(false)), Some(hello(false))] {
        let mut r = rig().await;
        r.connect(false, None).await;
        if let Some(m) = stop {
            r.send(&engine(true)).await;
            r.send(&m).await;
        }
        r.patches(&f, 0, 650_000).await;
        r.send(&f.snapshot_at(650_000)).await;
        r.pass(120).await;
        assert_eq!(r.feed(), None);
        r.cmd("c1", "gsx.simbrief", json!({})).await;
        r.settle().await;
        assert!(r.commands().is_empty());
        let posts = r.posts().await;
        assert_eq!(posts.last().unwrap().0, "GSX_NOT_RUNNING");
        r.send(&engine(true)).await;
        assert_eq!(r.block()["gate"], "Gate H1");
    }
}

#[tokio::test(start_paused = true)]
async fn a_gsx_that_stops_while_a_command_waits_ends_it_and_what_is_queued() {
    for stop in [engine(false), hello(false)] {
        let mut r = boarded(60_000).await;
        r.brain.lock().unwrap().answers = VecDeque::from([Value::Null]);
        r.cmd("c1", "gsx.gate", json!({"gate":"Gate H2"})).await;
        r.until("c1 at GSX", |r| r.commands().len() == 1).await;
        // In one go: GSX stops, and a command is already in the queue.
        r.raw(Message::text(stop.to_string()));
        r.until("no block", |r| r.feed().is_none()).await;
        r.cmd("c2", "gsx.simbrief", json!({})).await;
        r.settle().await;
        assert_eq!(r.feed(), None);
        r.brain.lock().unwrap().snapshot = Some(fixtures::board().snapshot_at(60_000));
        r.send(&engine(true)).await;
        r.last_is("c2", false, Some("not_reading")).await;
        assert_eq!(r.commands().len(), 1, "c2 was never sent");
    }
}

#[tokio::test(start_paused = true)]
async fn a_gate_not_found_is_not_asked_for_again_when_gsx_stopped() {
    let no = json!({"v":1,"type":"result","ok":false,"error":{"code":"not_found"}});
    let mut r = boarded(60_000).await;
    {
        let mut b = r.brain.lock().unwrap();
        b.answers = VecDeque::from([no]);
        b.before_answer = Some(engine(false));
    }
    r.cmd("c1", "gsx.gate", json!({"gate":"Gate H2"})).await;
    r.until("c1 at GSX", |r| !r.commands().is_empty()).await;
    r.settle().await;
    assert_eq!(r.feed(), None);
    assert_eq!(r.commands().len(), 1);
    r.send(&engine(true)).await;
    r.send(&fixtures::board().handler_data()).await;
    r.last_is("c1", false, Some("not_reading")).await;
}

/// A rig on the board recording, all of it up to `at`, connected while GSX
/// ran: what got done is in the latch.
async fn boarded(at: u64) -> Rig {
    let f = fixtures::board();
    let mut r = rig().await;
    r.connect(true, Some(f.snapshot_at(60_000))).await;
    r.patches(&f, 60_000, at).await;
    r.posted(&[OK]).await;
    r
}

#[tokio::test(start_paused = true)]
async fn a_gsx_restart_on_the_same_socket_clears_the_block_and_keeps_what_got_done() {
    let f = fixtures::board();
    let mut r = boarded(1_400_000).await;
    let done = r.block()["done"].clone();
    assert_eq!(done.as_object().unwrap().len(), 3);
    r.send(&json!({"v":1,"type":"event","topic":"engine","gsxRunning":false,"restarting":true}))
        .await;
    assert_eq!(r.feed(), None);
    r.posted(&[OK, NOT_RUNNING]).await;
    r.pass(70).await;
    assert_eq!(r.feed(), None);
    // It comes back as it first came up: services, handlerData, the event.
    r.brain.lock().unwrap().snapshot = None;
    r.patches(&f, 0, 43_383).await;
    assert_eq!(r.feed(), None, "not before it says it runs");
    r.send(&engine(true)).await;
    r.posted(&[OK, NOT_RUNNING, OK]).await;
    r.patches(&f, 43_383, 60_000).await;
    assert_eq!(r.block()["gate"], "Gate H1");
    assert_eq!(r.svc("Boarding")["s"], 1);
    assert_eq!(r.block()["done"], done);
    // At another gate it is another turnaround.
    let mut hd = f.handler_data();
    hd["value"]["gate"]["uiGateName"] = json!(" Gate H2 ");
    r.send(&hd).await;
    assert_eq!(r.block().get("done"), None);
}

#[tokio::test(start_paused = true)]
async fn a_gsx_that_comes_back_shows_nothing_of_before() {
    for stop in [engine(false), hello(false)] {
        let mut r = boarded(650_000).await;
        r.brain.lock().unwrap().snapshot = None;
        r.send(&stop).await;
        assert_eq!(r.feed(), None);
        r.send(&engine(true)).await;
        assert_eq!(r.feed(), None, "it runs, but has not said anything yet");
        r.send(&fixtures::board().handler_data()).await;
        let b = r.block();
        assert_eq!((&b["gate"], &b["svc"]), (&json!("Gate H1"), &json!([])));
        assert_eq!(b.get("pax"), None);
    }
}

/// `/services` with Boarding performing, waiting for `texts`.
fn boards(texts: &[&str]) -> Value {
    json!({"v":1,"type":"patch","path":"/services","value":[
        {"id":"Boarding","stateRaw":5,"detail":{"waitConditions":texts,"waitingFor":["a truck to leave"]}}]})
}

#[tokio::test(start_paused = true)]
async fn a_wait_keeps_its_time_over_a_flicker_and_a_dropped_socket_and_not_over_a_restart() {
    let f = fixtures::board();
    let mut r = boarded(60_000).await;
    fixtures::capture_log();
    r.send(&boards(&["open the nose hold"])).await;
    let want = |at: u64| json!([{"id":"Boarding","t":"open the nose hold","at":EPOCH_MS + at}]);
    let first = r.now();
    assert_eq!(r.block()["wait"], want(first));
    r.pass(30).await;
    r.send(&boards(&[])).await;
    assert_eq!(r.block().get("wait"), None);
    r.pass(4).await;
    r.send(&boards(&["open the nose hold"])).await;
    assert_eq!(r.block()["wait"], want(first));

    // The socket drops and is back after 2 s.
    r.pass(30).await;
    r.close().await;
    r.accept_within(4).await;
    let mut snap = f.snapshot_at(60_000);
    snap["services"] = boards(&["open the nose hold"])["value"].clone();
    r.brain.lock().unwrap().snapshot = Some(snap);
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    r.settle().await;
    assert_eq!(r.block()["wait"], want(first));
    let lines = |log: Vec<String>| log.iter().filter(|l| l.contains("waits for")).count();
    assert_eq!(lines(fixtures::logged()), 1, "one line");
    let line = "gsx: Boarding waits for the pilot: \"open the nose hold\"";
    assert!(fixtures::logged().iter().any(|l| l == line));

    // GSX restarts: what it waits for after that is new.
    r.brain.lock().unwrap().snapshot = None;
    r.send(&engine(false)).await;
    r.pass(30).await;
    r.send(&engine(true)).await;
    r.send(&boards(&["open the nose hold"])).await;
    assert_eq!(r.block()["wait"], want(r.now()));
    assert_eq!(lines(fixtures::logged()), 2);
    // Another account starts with nothing, however short the gap.
    r.pass(10).await;
    let mut snap = f.snapshot_at(60_000);
    snap["services"] = boards(&["open the nose hold"])["value"].clone();
    r.brain.lock().unwrap().snapshot = Some(snap);
    r.credential.send_replace(Some("snc_2".into()));
    r.until("no block", |r| r.feed().is_none()).await;
    r.accept().await;
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    r.settle().await;
    assert_eq!(r.block()["wait"], want(r.now()));
}

#[tokio::test(start_paused = true)]
async fn the_log_says_how_long_a_wait_stood_with_no_message_at_all() {
    let mut r = boarded(60_000).await;
    fixtures::capture_log();
    r.send(&boards(&["open the nose hold"])).await;
    r.pass(41).await;
    r.send(&boards(&[])).await;
    r.pass(5).await;
    let lines = || {
        let all = fixtures::logged().into_iter();
        all.filter(|l| l.contains("waits")).collect::<Vec<_>>()
    };
    let first = "gsx: Boarding waits for the pilot: \"open the nose hold\"";
    assert_eq!(lines(), [first]);
    r.pass(1).await;
    assert_eq!(lines(), [first, "gsx: Boarding no longer waits (41 s)"]);
    // At a GSX that stopped it is in the log when GSX is back.
    r.send(&boards(&["open the nose hold"])).await;
    r.pass(7).await;
    r.send(&engine(false)).await;
    r.pass(30).await;
    assert_eq!(lines().len(), 3);
    r.send(&engine(true)).await;
    r.send(&services()).await;
    assert_eq!(lines()[3..], ["gsx: Boarding no longer waits (7 s)"]);
}

#[tokio::test(start_paused = true)]
async fn a_wait_after_a_long_drop_is_a_new_one() {
    let mut r = boarded(60_000).await;
    r.send(&boards(&["open the nose hold"])).await;
    let hd = fixtures::board().handler_data();
    r.redial(20, &hd).await;
    r.send(&boards(&["open the nose hold"])).await;
    assert_eq!(r.block()["wait"][0]["at"], EPOCH_MS + r.now());
    // The whole gap counts, also the part without the services.
    r.redial(0, &hd).await;
    r.pass(6).await;
    r.send(&boards(&["open the nose hold"])).await;
    assert_eq!(r.block()["wait"][0]["at"], EPOCH_MS + r.now());
}

fn message(text: &str) -> Value {
    json!({"v":1,"type":"patch","path":"/message","value":{"text":text,"visible":!text.is_empty()}})
}

#[tokio::test(start_paused = true)]
async fn what_gsx_asks_rides_on_the_block_for_a_minute_after_it_is_shown() {
    let f = fixtures::board();
    let mut r = boarded(60_000).await;
    fixtures::capture_log();
    r.send(&message("Boarding is completed")).await;
    assert_eq!(r.block().get("msg"), None);
    r.send(&message("Please set the brake")).await;
    let want = |at: u64| json!({"t":"Please set the brake","at":EPOCH_MS + at});
    let first = r.now();
    assert_eq!(r.block()["msg"], want(first));
    r.pass(6).await;
    r.send(&message("")).await;
    r.pass(59).await;
    assert_eq!(r.block()["msg"], want(first));
    r.pass(1).await;
    assert_eq!(r.block().get("msg"), None, "with no message at all");

    // It shows over a dropped socket, longer than a wait may be gone.
    r.send(&message("Please set the brake")).await;
    let first = r.now();
    r.pass(10).await;
    r.close().await;
    r.pass(20).await;
    while r.conns.try_recv().is_ok() {}
    let mut snap = f.snapshot_at(60_000);
    snap["message"] = message("Please set the brake")["value"].clone();
    r.brain.lock().unwrap().snapshot = Some(snap.clone());
    r.accept_within(40).await;
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    r.settle().await;
    assert_eq!(r.block()["msg"], want(first));
    let says = |log: Vec<String>| log.into_iter().filter(|l| l.contains("says")).collect::<Vec<_>>();
    let line = |t: &str| format!("gsx: GSX says: \"{t}\"");
    let brake = line("Please set the brake");
    assert_eq!(
        says(fixtures::logged()),
        [brake.clone(), brake.clone()],
        "each showing once, and only what it asks"
    );

    // One that the next connection does not have goes a minute after the drop.
    snap.as_object_mut().unwrap().remove("message");
    r.brain.lock().unwrap().snapshot = Some(snap.clone());
    r.close().await;
    r.pass(1).await;
    r.accept_within(40).await;
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    r.settle().await;
    assert_eq!(r.block()["msg"], want(first));
    r.pass(60).await;
    assert_eq!(r.block().get("msg"), None);

    // Another airport ends it, and so does a GSX that stops.
    let mut hd = f.handler_data();
    hd["value"]["airport"]["icao"] = json!("XAAA");
    r.send(&hd).await;
    assert_eq!(r.block().get("msg"), None);
    r.brain.lock().unwrap().snapshot = None;
    for stop in [engine(false), hello(false)] {
        r.send(&message("Please set the brake")).await;
        assert!(r.block().get("msg").is_some());
        r.send(&stop).await;
        r.send(&engine(true)).await;
        r.send(&services()).await;
        assert_eq!(r.block().get("msg"), None);
    }
    // A socket to a GSX that does not run yet, too.
    r.send(&message("Please set the brake")).await;
    r.close().await;
    r.again(2, false, &[engine(true), services()]).await;
    assert_eq!(r.block().get("msg"), None);
    // Another account has nothing of it, at the same airport.
    r.send(&f.handler_data()).await;
    r.send(&message("Please set the brake")).await;
    assert!(r.block().get("msg").is_some());
    r.credential.send_replace(Some("snc_2".into()));
    r.until("no block", |r| r.feed().is_none()).await;
    snap.as_object_mut().unwrap().remove("message");
    r.brain.lock().unwrap().snapshot = Some(snap);
    r.accept().await;
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    r.settle().await;
    assert_eq!(r.block().get("msg"), None);
}

#[tokio::test(start_paused = true)]
async fn another_plan_rides_on_the_block_and_the_log_has_only_what_differs() {
    let mut r = boarded(60_000).await;
    fixtures::capture_log();
    let sb = |e: &str| json!({"v":1,"type":"patch","path":"/simbrief","value":{"status":"error","error":e,"gen":0}});
    let aircraft = "SimBrief aircraft XX1A is not the one here";
    let airports = "Another flight plan from XAAA than from XBBB to XCCC";
    r.send(&sb(aircraft)).await;
    assert_eq!(r.block()["planErr"], aircraft);
    r.send(&sb("No SimBrief plan loaded")).await;
    assert_eq!(r.block().get("planErr"), None);
    r.send(&sb(aircraft)).await;
    r.send(&sb(airports)).await;
    assert_eq!(r.block()["planErr"], airports);
    r.send(&sb("anything else")).await;
    assert_eq!(r.block()["planErr"], "anything else");
    let mut ok = sb("anything else");
    ok["value"]["status"] = json!("ok");
    r.send(&ok).await;
    assert_eq!(r.block().get("planErr"), None);
    let log = fixtures::logged();
    let lines: Vec<&String> = log.iter().filter(|l| l.contains("another plan")).collect();
    let of = |what: &str| format!("gsx: another plan ({what})");
    assert_eq!(lines, [&of("aircraft"), &of("airports"), &of("other")]);
    let all = log.join(" ");
    assert!(
        !all.contains("XX1A") && !all.contains("XAAA") && !all.contains("anything"),
        "{all}"
    );
}

#[tokio::test(start_paused = true)]
async fn de_icing_is_on_the_block_with_the_fluid_of_the_sim_and_outlives_the_socket() {
    let f = fixtures::board();
    let mut r = boarded(60_000).await;
    fixtures::capture_log();
    let deice = |s: u8| json!({"v":1,"type":"patch","path":"/services","value":[{"id":"DeIce","stateRaw":s}]});
    r.send(&deice(5)).await;
    assert_eq!(r.block().get("deice"), None);
    r.pass(60).await;
    r.extras.send_replace(SimExtras {
        deicing_type: Some(4),
        ..SimExtras::default()
    });
    r.settle().await;
    r.send(&deice(6)).await;
    let want = json!({"at":EPOCH_MS + r.now(),"type":4});
    assert_eq!(r.block()["deice"], want);
    r.pass(10).await;
    r.send(&deice(1)).await;
    r.extras.send_replace(SimExtras::default());
    r.settle().await;
    assert_eq!(r.block()["deice"], want);
    r.close().await;
    r.accept_within(4).await;
    r.brain.lock().unwrap().snapshot = Some(f.snapshot_at(60_000));
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    r.settle().await;
    assert_eq!(r.block()["deice"], want);
    let log = fixtures::logged();
    let lines: Vec<&String> = log.iter().filter(|l| l.contains("de-iced")).collect();
    assert_eq!(lines, ["gsx: de-iced, fluid type 4"]);
    // It goes by itself after three hours, with no message at all.
    advance(Duration::from_secs(3 * 3_600)).await;
    r.settle().await;
    r.until("not de-iced", |r| r.block().get("deice").is_none()).await;
}

/// A receipt with this number and total, and a logo of some size.
fn receipt(number: &str, total: &str) -> Value {
    let html = format!(
        "<title>CATERING RECEIPT - Acme Catering</title><style>td {{}}</style><img src=\"data:{}\">\
         <p>Receipt #:</p><p>{number}</p><table><tr><td>Subtotal</td><td>€9.00</td></tr>\
         <tr><td>Total</td><td>{total}</td><td>~$ 9.99</td></tr></table>",
        "A".repeat(50_000)
    );
    json!({"v":1,"type":"patch","path":"/receipt","value":{"operator":"Acme Catering","html":html,"logo":"x"}})
}

#[tokio::test(start_paused = true)]
async fn a_receipt_goes_out_once_however_often_gsx_gives_it() {
    let f = fixtures::board();
    let mut r = boarded(60_000).await;
    fixtures::capture_log();
    let bills = |r: &Rig| serde_json::to_value(r.feed().unwrap().bills).unwrap();
    assert_eq!(bills(&r), json!([]));
    r.send(&receipt("GSX-20260102T030405Z-XAAA", "€47.25")).await;
    let one = |at: u64, apt: &str, amt: f64| json!({"at":EPOCH_MS + at,"apt":apt,"k":"CATERING","op":"Acme Catering","cur":"€","amt":amt});
    let first = one(r.now(), "XAAA", 47.25);
    assert_eq!(bills(&r), json!([first]));
    r.pass(30).await;
    r.send(&receipt("GSX-20260102T030405Z-XAAA", "€47.25")).await;
    r.send(&json!({"v":1,"type":"patch","path":"/receipt","value":null}))
        .await;
    assert_eq!(bills(&r), json!([first]), "it stays when GSX takes it away");
    // Not understood: nothing goes out.
    for _ in 0..2 {
        r.send(&receipt("GSX-20260102T030406Z-XAAA", "a lot")).await;
    }
    assert_eq!(bills(&r), json!([first]));

    // Again after a reconnect, in the snapshot.
    r.close().await;
    r.accept_within(4).await;
    let mut snap = f.snapshot_at(60_000);
    snap["receipt"] = receipt("GSX-20260102T030405Z-XAAA", "€47.25")["value"].clone();
    r.brain.lock().unwrap().snapshot = Some(snap);
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    r.settle().await;
    assert_eq!(bills(&r), json!([first]));
    // And after a restart of GSX, where another one comes.
    r.send(&engine(false)).await;
    r.pass(30).await;
    r.send(&engine(true)).await;
    r.send(&receipt("A-2", "9.876,50 €")).await;
    let second = one(r.now(), "EHAM", 9876.50);
    assert_eq!(
        bills(&r),
        json!([first, second]),
        "a number without an airport has GSX's"
    );

    let log = fixtures::logged();
    let lines: Vec<&String> = log.iter().filter(|l| l.contains("receipt")).collect();
    let want = [
        "gsx: receipt \"CATERING\", 47.25 \"€\"",
        "gsx: a receipt that is not understood",
        "gsx: receipt \"CATERING\", 9876.50 \"€\"",
    ];
    assert_eq!(lines, want);
    let all = log.join(" ");
    assert!(
        !all.contains("Acme") && !all.contains("XAAA") && !all.contains("a lot"),
        "{all}"
    );
    // One with a time of its own has that time, however late it comes.
    let late = receipt("GSX-20261129T200000Z-XBBB", "€1.00");
    r.send(&late).await;
    assert_eq!(bills(&r)[0]["at"], EPOCH_MS - 17_600_000);
    // Another account has nothing of it.
    r.credential.send_replace(Some("snc_2".into()));
    r.until("no block", |r| r.feed().is_none()).await;
    r.brain.lock().unwrap().snapshot = Some(f.snapshot_at(60_000));
    r.accept().await;
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    r.settle().await;
    assert_eq!(bills(&r), json!([]));
}

/// The bills GSX is making, and its timers, as it sends them every second.
fn billing(ground: f64, second: u64) -> Value {
    json!({"v":1,"type":"patch","path":"/billing","value":{
        "builders":[{"friendly":"Ground Handling","subtotal":ground,
            "lines":[{"amount":ground,"description":"Made up"}]}],
        "timers":[{"amount":0,"friendly":"A bus","hours":second as f64 / 3600.0,"running":true}],
        "fxSnapshot":{"fxRate":0.5,"localCurrency":"EUR","canonicalCurrency":null}}})
}

#[tokio::test(start_paused = true)]
async fn the_bill_gsx_is_making_goes_out_when_its_amount_changes() {
    let f = fixtures::board();
    let mut r = boarded(60_000).await;
    fixtures::capture_log();
    let bills = |r: &Rig| serde_json::to_value(r.feed().unwrap().bills).unwrap();
    let ops = json!({"v":1,"type":"patch","path":"/operators","value":{"handling":"Acme Ground"}});
    r.send(&ops).await;
    r.send(&billing(20.0, 0)).await;
    let first = r.now();
    let of = |at: u64, cur: &str, amt: f64| json!({"at":EPOCH_MS + at,"apt":"EHAM","k":"GROUND HANDLING","op":"Acme Ground","cur":cur,"amt":amt});
    assert_eq!(bills(&r), json!([of(first, "EUR", 10.0)]));
    // Every second the same again is no news.
    let (mut em, std0) = (Emitter::default(), std::time::Instant::now());
    let mut seen = r.out.clone();
    seen.borrow_and_update();
    let mut sent = 0;
    for s in 1..=30u64 {
        r.pass(1).await;
        r.send(&billing(20.0, s)).await;
        let now = std0 + Duration::from_secs(s);
        let frame = frame_json(&own(), None, &mut em, r.feed().as_ref(), now);
        sent += usize::from(frame.contains("gsxBills"));
    }
    assert!(!seen.has_changed().unwrap());
    assert_eq!(sent, 1);
    r.send(&billing(30.0, 31)).await;
    let frame = frame_json(&own(), None, &mut em, r.feed().as_ref(), std0 + Duration::from_secs(31));
    assert!(frame.contains("\"amt\":15.0"), "{frame}");

    // Over a dropped socket it is the same one, with the amount of now.
    r.close().await;
    r.accept_within(4).await;
    let mut snap = f.snapshot_at(60_000);
    snap["billing"] = billing(32.0, 40)["value"].clone();
    r.brain.lock().unwrap().snapshot = Some(snap.clone());
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    r.settle().await;
    assert_eq!(bills(&r), json!([of(first, "EUR", 16.0)]));
    // It goes, and its receipt takes its place.
    r.send(&json!({"v":1,"type":"patch","path":"/billing","value":null}))
        .await;
    assert_eq!(bills(&r), json!([of(first, "EUR", 16.0)]));
    r.pass(61).await;
    let mut paid = receipt("A-1", "€19.36");
    let html = paid["value"]["html"]
        .as_str()
        .unwrap()
        .replace("CATERING", "GROUND HANDLING");
    paid["value"]["html"] = json!(html);
    r.send(&paid).await;
    assert_eq!(bills(&r), json!([of(first, "€", 19.36)]));
    let log = fixtures::logged();
    let lines: Vec<&String> = log.iter().filter(|l| l.contains("HANDLING")).collect();
    let want = [
        "gsx: bill \"GROUND HANDLING\", 10.00 \"EUR\"",
        "gsx: bill \"GROUND HANDLING\", 16.00 \"EUR\"",
        "gsx: receipt \"GROUND HANDLING\", 19.36 \"€\"",
    ];
    assert_eq!(lines, want);
    assert!(!log.join(" ").contains("Acme"));

    // GSX stops while it makes one: its last amount is in the log.
    let next = f.handler_data();
    let mut there = next.clone();
    there["value"]["airport"]["icao"] = json!("XAAA");
    r.send(&there).await;
    r.send(&billing(2.0, 50)).await;
    let second = r.now();
    r.send(&billing(4.0, 51)).await;
    r.brain.lock().unwrap().snapshot = None;
    r.send(&engine(false)).await;
    let last = || {
        fixtures::logged()
            .iter()
            .filter(|l| l.contains(" 2.00 \"EUR\""))
            .count()
    };
    assert_eq!(last(), 0);
    // With GSX stopped and no message at all.
    r.pass(61).await;
    assert_eq!(last(), 1);
    r.send(&engine(true)).await;
    r.send(&there).await;
    assert_eq!(bills(&r)[1]["at"], json!(EPOCH_MS + second));
    assert_eq!(
        (&bills(&r)[1]["apt"], &bills(&r)[1]["amt"]),
        (&json!("XAAA"), &json!(2.0))
    );
    // Another account has nothing of it, and what still runs is new to it.
    r.credential.send_replace(Some("snc_2".into()));
    r.until("no block", |r| r.feed().is_none()).await;
    r.brain.lock().unwrap().snapshot = Some(snap);
    r.accept().await;
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    r.settle().await;
    let only = json!({"at":EPOCH_MS + r.now(),"apt":"EHAM","k":"GROUND HANDLING","op":"Ground Handling","cur":"EUR","amt":16.0});
    assert_eq!(bills(&r), json!([only]));
}

#[tokio::test(start_paused = true)]
async fn a_bill_of_a_gsx_that_restarted_is_another_one_when_it_is_less() {
    let hd = fixtures::board().handler_data();
    let seen = |r: &Rig| r.feed().unwrap().bills.iter().map(|b| b.amt).collect::<Vec<_>>();
    // On the same socket, and on another one that says it does not run.
    for redial in [false, true] {
        let mut r = boarded(60_000).await;
        r.brain.lock().unwrap().snapshot = None;
        r.send(&billing(20.0, 0)).await;
        if redial {
            r.close().await;
            r.again(2, false, &[engine(true)]).await;
        } else {
            r.send(&engine(false)).await;
            r.send(&engine(true)).await;
        }
        for m in [services(), hd.clone(), billing(8.0, 1)] {
            r.send(&m).await;
        }
        assert_eq!(seen(&r), [10.0, 4.0], "{redial}");
        // A socket that drops while it runs is no restart.
        r.redial(2, &hd).await;
        r.send(&billing(6.0, 2)).await;
        assert_eq!(seen(&r), [10.0, 3.0], "{redial}");
    }
}

#[tokio::test(start_paused = true)]
async fn the_log_has_the_weights_when_boarding_completes_and_the_push_starts() {
    let f = fixtures::board();
    let mut r = boarded(1_370_000).await;
    fixtures::capture_log();
    let lines = || {
        let all = fixtures::logged().into_iter();
        all.filter(|l| l.contains("weight")).collect::<Vec<_>>()
    };
    let weigh = |gross, fuel| Weight { gross, fuel };
    r.weight.send_replace(weigh(Some(61_234.0), Some(7_890.4)));
    r.patches(&f, 1_370_000, 1_400_000).await;
    let loaded = "gsx: Boarding completed, gross weight 61234 kg, fuel 7890 kg";
    assert_eq!(lines(), [loaded]);
    r.weight.send_replace(weigh(None, Some(0.0)));
    r.patches(&f, 1_400_000, 1_530_000).await;
    let push = "gsx: the push starts, gross weight unknown, fuel 0 kg";
    assert_eq!(lines(), [loaded, push]);
    // Nothing of a GSX that stopped goes on in the next one.
    r.brain.lock().unwrap().snapshot = None;
    r.send(&json!({"v":1,"type":"patch","path":"/services","value":[{"id":"Boarding","stateRaw":5}]}))
        .await;
    r.send(&engine(false)).await;
    r.send(&engine(true)).await;
    r.send(&json!({"v":1,"type":"patch","path":"/services","value":[{"id":"Boarding","stateRaw":6}]}))
        .await;
    assert_eq!(lines().len(), 2);
    // Nothing while it does not run, either.
    r.send(&engine(false)).await;
    for s in [5, 6] {
        r.send(&json!({"v":1,"type":"patch","path":"/services","value":[{"id":"Boarding","stateRaw":s}]}))
            .await;
    }
    assert_eq!(lines().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_socket_is_redialled_and_keeps_what_got_done() {
    let f = fixtures::board();
    let mut r = boarded(1_000_000).await;
    r.pass(1).await;
    let done = r.block()["done"].clone();
    assert_eq!(done.as_object().unwrap().len(), 2, "Catering and Refueling");
    r.close().await;
    r.accept_within(4).await;
    r.brain.lock().unwrap().snapshot = Some(f.snapshot_at(1_000_000));
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    r.settle().await;
    assert_eq!(r.block()["done"], done, "with the time it was done");
    // Boarding still runs; the detail before the drop and after it count.
    r.patches(&f, 1_000_000, 1_384_000).await;
    assert_eq!(r.svc("Boarding")["s"], 6);
    r.pass(1).await;
    let done = r.block()["done"].clone();
    assert_eq!(done.as_object().unwrap().len(), 3);
    // A socket that drops while GSX says completed: the same completion.
    r.close().await;
    r.accept_within(6).await;
    r.brain.lock().unwrap().snapshot = Some(f.snapshot_at(1_384_000));
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    r.settle().await;
    assert_eq!(r.svc("Boarding")["s"], 6);
    assert_eq!(r.block()["done"], done);
    r.patches(&f, 1_384_000, 1_400_000).await;
    assert_eq!(r.svc("Boarding")["s"], 1);
    assert_eq!(r.block()["done"], done);
}

#[tokio::test(start_paused = true)]
async fn boarding_cut_short_is_not_done() {
    let f = fixtures::board();
    let mut r = boarded(1_320_000).await;
    // GSX says completed with a hold that never got full.
    let mut cut = f.lines.iter().find(|l| l.at == 1_312_311).unwrap().msg.clone();
    for s in cut["value"].as_array_mut().unwrap() {
        if s["id"] == "Boarding" {
            s["stateRaw"] = json!(6);
        }
    }
    r.send(&cut).await;
    assert_eq!(r.svc("Boarding")["s"], 6);
    assert_eq!(r.block()["done"].get("Boarding"), None);
}

/// What got done at H1, after `away` took MSFS or the account away for
/// `secs` and everything came back as it was.
async fn done_after(secs: u64, away: impl Fn(&Rig), back: impl Fn(&Rig)) -> usize {
    let f = fixtures::board();
    let mut r = boarded(1_400_000).await;
    assert_eq!(r.block()["done"].as_object().unwrap().len(), 3);
    away(&r);
    r.until("no block", |r| r.feed().is_none()).await;
    r.conn = None;
    for _ in 0..secs {
        advance(Duration::from_secs(1)).await;
        yield_now().await;
    }
    real_ms(20).await;
    back(&r);
    r.brain.lock().unwrap().snapshot = Some(f.snapshot_at(1_400_000));
    r.accept_within(0).await;
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    assert_eq!(r.block()["gate"], "Gate H1");
    r.block()["done"].as_object().map_or(0, |d| d.len())
}

#[tokio::test(start_paused = true)]
async fn msfs_away_for_less_than_five_minutes_keeps_what_got_done() {
    // The ESC menu, a stall: the driver says there is no flight.
    let gone = |r: &Rig| {
        let _ = r.sim.send_replace(SimLink::default());
    };
    let msfs = |r: &Rig| {
        let _ = r.sim.send_replace(SimLink::flying(SimKind::Msfs));
    };
    assert_eq!(done_after(0, gone, msfs).await, 3);
    assert_eq!(done_after(20, gone, msfs).await, 3);
    assert_eq!(done_after(299, gone, msfs).await, 3);
    assert_eq!(done_after(300, gone, msfs).await, 0);
}

#[tokio::test(start_paused = true)]
async fn a_lost_simulator_forgets_what_got_done_after_90_s() {
    // What the sim driver said, through the link the engine keeps.
    let say = |r: &Rig, s: SimState| {
        let next = r.sim.borrow().after(&s, Instant::now());
        let _ = r.sim.send_replace(next);
    };
    let menu = || SimState::NoFlight { kind: SimKind::Msfs };
    let flight = |r: &Rig| {
        say(
            r,
            SimState::Connected {
                kind: SimKind::Msfs,
                detail: String::new(),
            },
        )
    };
    let lost = |r: &Rig| say(r, SimState::Searching);
    assert_eq!(done_after(0, lost, flight).await, 3);
    assert_eq!(done_after(89, lost, flight).await, 3);
    assert_eq!(done_after(90, lost, flight).await, 0);
    assert_eq!(done_after(250, |r| say(r, menu()), flight).await, 3, "the menus");
    // A crash: MSFS is back within the 90 s, in its menus, and the flight
    // takes longer.
    let crash = |r: &Rig| {
        lost(r);
        say(r, menu());
    };
    assert_eq!(done_after(89, crash, flight).await, 3);
    assert_eq!(done_after(90, crash, flight).await, 0);
    // First the menus, then the crash: the 90 s start there.
    let f = fixtures::board();
    for (secs, want) in [(89, 3), (90, 0)] {
        let mut r = boarded(1_400_000).await;
        say(&r, menu());
        r.until("no block", |r| r.feed().is_none()).await;
        r.conn = None;
        r.pass(100).await;
        lost(&r);
        real_ms(20).await;
        r.pass(secs).await;
        real_ms(20).await;
        flight(&r);
        r.brain.lock().unwrap().snapshot = Some(f.snapshot_at(1_400_000));
        r.accept_within(0).await;
        r.raw(Message::text(hello(true).to_string()));
        r.until("a block", |r| r.feed().is_some()).await;
        let done = r.block()["done"].as_object().map_or(0, |d| d.len());
        assert_eq!(done, want, "{secs}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_loss_of_before_does_not_count_the_next_time() {
    let f = fixtures::board();
    let mut r = boarded(1_400_000).await;
    r.brain.lock().unwrap().snapshot = Some(f.snapshot_at(1_400_000));
    // Away and lost for long, then the menus for a moment.
    for (secs, lost) in [(400, true), (10, false)] {
        let since = lost.then(Instant::now);
        let _ = r.sim.send_replace(SimLink {
            kind: None,
            lost: since,
        });
        r.until("no block", |r| r.feed().is_none()).await;
        r.conn = None;
        r.pass(secs).await;
        real_ms(20).await;
        let _ = r.sim.send_replace(SimLink::flying(SimKind::Msfs));
        r.accept_within(0).await;
        r.raw(Message::text(hello(true).to_string()));
        r.until("a block", |r| r.feed().is_some()).await;
        r.settle().await;
        if lost {
            assert_eq!(r.block().get("done"), None);
            for s in [5, 6, 1] {
                let m = json!({"v":1,"type":"patch","path":"/services","value":[{"id":"Refueling","stateRaw":s}]});
                r.send(&m).await;
            }
        }
        assert!(r.block().get("done").is_some(), "{secs}");
    }
}

#[tokio::test(start_paused = true)]
async fn another_sim_or_account_forgets_what_got_done_at_once() {
    let msfs = |r: &Rig| {
        let _ = r.sim.send_replace(SimLink::flying(SimKind::Msfs));
    };
    for other in [SimKind::Xplane, SimKind::Replay] {
        let away = |r: &Rig| {
            let _ = r.sim.send_replace(SimLink::flying(other));
        };
        assert_eq!(done_after(0, away, msfs).await, 0, "{other:?}");
    }
    let sign_in = |r: &Rig| {
        let _ = r.credential.send_replace(Some("snc_1".into()));
    };
    let sign_out = |r: &Rig| {
        let _ = r.credential.send_replace(None);
    };
    assert_eq!(done_after(0, sign_out, sign_in).await, 0);
    // Signed in as someone else before the runner saw the sign-out.
    let other = |r: &Rig| {
        let _ = r.credential.send_replace(Some("snc_2".into()));
    };
    assert_eq!(done_after(0, other, |_| ()).await, 0);
}

#[tokio::test(start_paused = true)]
async fn a_minute_in_flight_forgets_what_got_done() {
    let mut r = boarded(1_400_000).await;
    // What GSX sends once the aircraft left: the airport and the gate null.
    let gone = fixtures::deboard();
    let gone = gone.lines.iter().find(|l| l.at == 354_961).unwrap();
    r.send(&gone.msg).await;
    let b = r.block();
    assert_eq!((b.get("apt"), b.get("gate")), (None, None));
    assert_eq!(r.feed().unwrap().parkings, None);
    assert_eq!(b["done"].as_object().unwrap().len(), 3);
    r.pass(59).await;
    assert_eq!(r.block()["done"].as_object().unwrap().len(), 3);
    r.pass(1).await;
    assert_eq!(r.block().get("done"), None, "with no message at all");
}

#[tokio::test(start_paused = true)]
async fn a_completion_goes_after_three_hours_with_no_message_at_all() {
    let mut r = boarded(1_400_000).await;
    assert_eq!(r.block()["done"].as_object().unwrap().len(), 3);
    for _ in 0..3 * 60 - 1 {
        advance(Duration::from_secs(60)).await;
        r.settle().await;
    }
    assert_eq!(r.block()["done"].as_object().unwrap().len(), 3);
    r.pass(60).await;
    assert_eq!(r.block().get("done"), None);
}

#[tokio::test(start_paused = true)]
async fn garbage_and_unknown_messages_change_nothing() {
    let f = fixtures::board();
    let mut r = boarded(650_000).await;
    let before = r.feed();
    for m in fixtures::garbage() {
        r.send(&m).await;
        assert_eq!(r.feed(), before, "{m}");
    }
    for raw in [
        "",
        "not json",
        "{",
        "[[[[",
        "\u{1F6EB}",
        "{\"type\":\"patch\",\"path\":",
    ] {
        r.raw(Message::text(raw));
        r.settle().await;
        assert_eq!(r.feed(), before, "{raw}");
    }
    r.raw(Message::binary(vec![0u8, 255, 1]));
    r.settle().await;
    assert_eq!(r.feed(), before);
    // Every message of the recording, with each value broken in turn.
    for l in f.lines.iter().filter(|l| l.at > 1_300_000) {
        for (k, _) in l.msg.as_object().unwrap() {
            let mut m = l.msg.clone();
            m[k] = json!({"x": [1, {"y": null}]});
            r.send(&m).await;
        }
    }
    r.patches(&f, 1_300_000, 1_320_000).await;
    assert_eq!(r.block()["cargo"], json!({"done":1,"total":2}), "still reading");
    r.posted(&[OK]).await;
}

#[tokio::test(start_paused = true)]
async fn a_null_patch_takes_away_what_it_names() {
    let mut r = boarded(650_000).await;
    r.send(&json!({"v":1,"type":"patch","path":"/handlerData","value":null}))
        .await;
    let b = r.block();
    assert_eq!((b.get("apt"), b.get("gate")), (None, None));
    assert_eq!(b["svc"].as_array().unwrap().len(), 12);
    assert_eq!(r.feed().unwrap().parkings, None);
    r.send(&json!({"v":1,"type":"patch","path":"/services","value":null}))
        .await;
    assert_eq!(r.feed(), None, "nothing left to show");
    r.send(&fixtures::board().handler_data()).await;
    assert_eq!(r.block()["gate"], "Gate H1");
    r.posted(&[OK]).await;
}

#[tokio::test(start_paused = true)]
async fn a_1_7_mb_handler_data_goes_through_the_socket() {
    let mut r = rig().await;
    r.connect(true, None).await;
    let big = fixtures::handler_data_of_real_size();
    assert!(big.to_string().len() > 1_700_000);
    r.send(&big).await;
    assert_eq!(r.block()["gate"], "Gate H1");
    assert_eq!(r.feed().unwrap().parkings.unwrap().names.len(), 284);
    // Also while a command waits for its answer.
    for _ in 0..3 {
        r.raw(Message::text(big.to_string()));
    }
    r.cmd("c1", "gsx.gate", json!({"gate":"Gate H2"})).await;
    r.last_is("c1", true, None).await;
    assert_eq!(r.block()["gate"], "Gate H1");
}

#[tokio::test(start_paused = true)]
async fn a_gate_goes_to_gsx_as_gsx_has_it_and_its_answer_comes_back() {
    let no = |code: &str| json!({"v":1,"type":"result","ok":false,"error":{"code":code,"message":"m"}});
    let mut r = boarded(60_000).await;
    r.cmd("c0", "gsx.gate", json!({"gate":"Gate H2"})).await;
    r.last_is("c0", true, None).await;
    assert_eq!(r.commands()[0]["verb"], "gate.select");
    assert_eq!(r.commands()[0]["args"], json!({"gate":" Gate H2 ","force":false}));
    let codes = [
        "ambiguous",
        "already_parked",
        "already_selected",
        "services_active",
        "assigned_to_other",
        "no_airport",
        "bad_args",
        "gsx_not_running",
    ];
    for (n, code) in codes.iter().enumerate() {
        r.brain.lock().unwrap().answers = VecDeque::from([no(code)]);
        let id = format!("c{}", n + 1);
        r.cmd(&id, "gsx.gate", json!({"gate":"Gate H2"})).await;
        r.last_is(&id, false, Some(code)).await;
    }
    assert_eq!(r.commands().len(), 1 + codes.len(), "no retries");
    r.brain.lock().unwrap().answers = VecDeque::from([no("not_found")]);
    r.cmd("t1", "gsx.gate", json!({"gate":"Gate H2"})).await;
    r.last_is("t1", true, None).await;
    let sent = r.commands();
    let gates: Vec<&Value> = sent[9..].iter().map(|c| &c["args"]["gate"]).collect();
    assert_eq!(gates, ["\u{20}Gate H2 ", "Gate H2"], "once more, trimmed");
    // Two gates have this name: GSX is not asked.
    r.cmd("t3", "gsx.gate", json!({"gate":"Gate 16"})).await;
    r.last_is("t3", false, Some("ambiguous")).await;
    assert_eq!(r.commands().len(), 11);
}

fn not_found() -> Value {
    json!({"v":1,"type":"result","ok":false,"error":{"code":"not_found","message":"m"}})
}

/// GSX's ok with the gate it took.
fn took(gate: Value) -> Value {
    json!({"v":1,"type":"result","ok":true,
        "payload":{"code":"ok","status":"prepared","gate":gate,"warnings":[]}})
}

/// handlerData at H1 in which H2 has every identifier, H3 the same `bglName`
/// and the number is as given.
fn full_parkings(number: Value) -> Value {
    let mut hd = fixtures::board().handler_data();
    for p in hd["value"]["airport"]["parkings"].as_array_mut().unwrap() {
        match p["uiGateName"].as_str().unwrap().trim() {
            "Gate H2" => (p["bglName"], p["number"]) = (json!("Stand X"), number.clone()),
            _ => p["number"] = json!(901),
        }
    }
    hd
}

const ALL_TRIES: [&str; 6] = [
    "uiGateName \" Gate H2 \"",
    "uiGateName \"Gate H2\"",
    "uiName \"H-Pier | Gate H2 \"",
    "uiName \"H-Pier | Gate H2\"",
    "bglName \"Stand X\"",
    "number 902",
];

/// A rig at H1 with [`full_parkings`] and these answers, asked for H2.
async fn asked(answers: Vec<Value>) -> Rig {
    let mut r = boarded(60_000).await;
    r.send(&full_parkings(json!(902))).await;
    r.brain.lock().unwrap().answers = VecDeque::from(answers);
    fixtures::capture_log();
    r.cmd("c1", "gsx.gate", json!({"gate":"Gate H2"})).await;
    r
}

impl Rig {
    fn gates(&self) -> Vec<Value> {
        self.commands().iter().map(|c| c["args"]["gate"].clone()).collect()
    }
}

#[tokio::test(start_paused = true)]
async fn a_gate_is_asked_for_by_every_identifier_until_gsx_finds_it() {
    let values = [
        json!(" Gate H2 "),
        json!("Gate H2"),
        json!("H-Pier | Gate H2 "),
        json!("H-Pier | Gate H2"),
        json!("Stand X"),
        json!(902),
    ];
    let h2 = json!({"uiName":"H-Pier | Gate H2 ","gate":"H2","number":902,"bglName":"Stand X"});
    for n in 0..=6 {
        let mut answers = vec![not_found(); n];
        answers.push(took(h2.clone()));
        let mut r = asked(answers).await;
        let code = (n == 6).then_some("not_found");
        r.last_is("c1", n < 6, code).await;
        assert_eq!(r.gates(), values[..(n + 1).min(6)]);
        for c in r.commands() {
            assert_eq!(c["verb"], "gate.select");
            assert_eq!(c["args"]["force"], false);
            assert_eq!(c["args"].as_object().unwrap().len(), 2, "never a revokeServices");
        }
        // The log says what was tried and what GSX said to each.
        let log = fixtures::logged();
        let of: Vec<&String> = log.iter().filter(|l| l.starts_with("gsx: gate.select ")).collect();
        for (i, l) in of.iter().enumerate() {
            let want = if i < n { "not_found" } else { "ok, code \"ok\", gate {" };
            assert!(
                l.starts_with(&format!("gsx: gate.select {}, on the ground: {want}", ALL_TRIES[i])),
                "{l}"
            );
        }
        assert_eq!(of.len(), r.gates().len(), "{log:#?}");
        if n < 6 {
            assert!(
                of[n].contains("H-Pier | Gate H2 ") && of[n].contains("902"),
                "{}",
                of[n]
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn any_other_answer_ends_the_tries() {
    for code in [
        "ambiguous",
        "services_active",
        "no_airport",
        "assigned_to_other",
        "already_selected",
    ] {
        let no = json!({"v":1,"type":"result","ok":false,"error":{"code":code}});
        let mut r = asked(vec![not_found(), not_found(), no]).await;
        r.last_is("c1", false, Some(code)).await;
        assert_eq!(r.gates().len(), 3, "{code}");
        let log = fixtures::logged();
        let want = format!("gsx: gate.select {}, on the ground: {code}", ALL_TRIES[2]);
        assert!(log.contains(&want), "{log:#?}");
    }
    // An ok to another gate, whatever it was asked by.
    for n in 0..6 {
        let mut answers = vec![not_found(); n];
        answers.push(took(json!({"uiName":"H-Pier | Gate H3 ","gate":"H3"})));
        let mut r = asked(answers).await;
        r.last_is("c1", false, Some("wrong_gate")).await;
        assert_eq!(r.gates().len(), n + 1);
        let log = fixtures::logged();
        assert!(
            log.iter().any(|l| l.contains("ok, code") && l.contains("Gate H3")),
            "{log:#?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn the_log_says_which_identifiers_there_were_and_why_gsx_was_not_asked() {
    let mut r = boarded(60_000).await;
    fixtures::capture_log();
    r.cmd("c1", "gsx.gate", json!({"gate":"Gate H2"})).await;
    r.last_is("c1", true, None).await;
    let want =
        "gsx: gsx.gate \"Gate H2\" at EHAM, on the ground: 284 parkings; bglName absent; bglName from customizedParkings has nothing for it; number absent".to_string();
    assert_eq!(fixtures::logged()[0], want);
    for (gate, code) in [("Gate 16", "ambiguous"), ("Gate XX", "unknown_gate")] {
        r.cmd("c2", "gsx.gate", json!({ "gate": gate })).await;
        r.last_is("c2", false, Some(code)).await;
        let want = format!("gsx: gsx.gate \"{gate}\" at EHAM, on the ground: GSX not asked ({code})");
        assert_eq!(fixtures::logged().last(), Some(&want));
    }
    assert_eq!(r.commands().len(), 1);
    // Reading is switched without a word to GSX.
    r.cmd("c3", "gsx.read", json!({"on":true})).await;
    r.last_is("c3", true, None).await;
    assert_eq!(r.commands().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn between_two_tries_gsx_is_heard_first() {
    // It stops, right after it did not find the gate.
    for stop in [engine(false), hello(false)] {
        let mut r = asked(vec![Value::Null]).await;
        r.until("the first try", |r| r.gates().len() == 1).await;
        r.pass(4).await;
        {
            let mut b = r.brain.lock().unwrap();
            b.answers = VecDeque::from([not_found()]);
            b.after_answer = Some(stop);
        }
        r.cmd("c2", "gsx.gate", json!({"gate":"Gate H2"})).await;
        r.until("no block", |r| r.feed().is_none()).await;
        r.settle().await;
        r.send(&engine(true)).await;
        r.send(&fixtures::board().handler_data()).await;
        r.last_is("c2", false, Some("not_reading")).await;
        assert_eq!(r.gates().len(), 2, "not tried again");
    }
    // It is at another airport, with a gate of that name.
    let mut elsewhere = full_parkings(json!(902));
    elsewhere["value"]["airport"]["icao"] = json!("EDDF");
    let mut r = asked(vec![not_found()]).await;
    r.brain.lock().unwrap().before_answer = Some(elsewhere);
    r.last_is("c1", false, Some("not_found")).await;
    assert_eq!(r.gates().len(), 1);
    // An identifier is not unique any more: it is skipped.
    let twice = full_parkings(json!(901));
    let mut r = asked(vec![not_found(); 6]).await;
    r.brain.lock().unwrap().before_answer = Some(twice);
    r.last_is("c1", false, Some("not_found")).await;
    assert_eq!(r.gates().len(), 5);
    assert!(!r.gates().contains(&json!(901)) && !r.gates().contains(&json!(902)));
}

#[tokio::test(start_paused = true)]
async fn a_slow_gsx_gets_no_new_try_after_six_seconds() {
    let mut r = asked(vec![Value::Null; 6]).await;
    let t0 = r.now();
    for n in 1..=3 {
        r.until("a try", |r| r.gates().len() == n).await;
        advance(Duration::from_millis(2_900)).await;
        let mut no = not_found();
        no["id"] = r.commands().last().unwrap()["id"].clone();
        r.send(&no).await;
        // Meanwhile another command is told so at once.
        if n < 3 {
            let id = format!("b{n}");
            r.cmd(&id, "gsx.simbrief", json!({})).await;
            r.last_is(&id, false, Some("busy")).await;
        }
    }
    r.last_is("c1", false, Some("not_found")).await;
    assert_eq!(r.gates().len(), 3);
    assert!(r.now() - t0 < 12_000, "{}", r.now() - t0);
    let log = fixtures::logged();
    assert!(log.iter().any(|l| l.contains("GSX answers too slowly")), "{log:#?}");
}

#[tokio::test(start_paused = true)]
async fn no_answer_ends_the_tries() {
    let mut r = asked(vec![not_found(), Value::Null]).await;
    r.until("the second try", |r| r.gates().len() == 2).await;
    r.pass(4).await;
    r.last_is("c1", false, Some("timeout")).await;
    assert_eq!(r.gates().len(), 2);
    let want = format!("gsx: gate.select {}, on the ground: no result (timeout)", ALL_TRIES[1]);
    let log = fixtures::logged();
    assert!(log.contains(&want), "{log:#?}");
}

#[tokio::test(start_paused = true)]
async fn the_log_says_when_gsx_has_a_gate() {
    fixtures::capture_log();
    let mut r = boarded(60_000).await;
    let gates = || {
        fixtures::logged()
            .into_iter()
            .filter(|l| l.contains("GSX's gate"))
            .collect::<Vec<_>>()
    };
    assert_eq!(gates(), ["gsx: GSX's gate: \" Gate H1 \""]);
    let mut hd = fixtures::board().handler_data();
    r.send(&hd).await;
    hd["value"]["gate"]["uiGateName"] = json!(" Gate H2 ");
    r.send(&hd).await;
    hd["value"]["gate"] = json!(null);
    r.send(&hd).await;
    r.send(&hd).await;
    let want = [
        "gsx: GSX's gate: \" Gate H1 \"",
        "gsx: GSX's gate: \" Gate H2 \"",
        "gsx: GSX's gate: none",
    ];
    assert_eq!(gates(), want);
}

#[tokio::test(start_paused = true)]
async fn every_try_says_whether_the_aircraft_is_on_the_ground() {
    for (on, want) in [
        (Some(true), "on the ground"),
        (Some(false), "in the air"),
        (None, "ground unknown"),
    ] {
        let mut r = boarded(60_000).await;
        r.on_ground.send_replace(on);
        fixtures::capture_log();
        r.cmd("c1", "gsx.gate", json!({"gate":"Gate XX"})).await;
        r.last_is("c1", false, Some("unknown_gate")).await;
        r.brain.lock().unwrap().answers = VecDeque::from([not_found(), Value::Null]);
        r.cmd("c2", "gsx.gate", json!({"gate":"Gate H2"})).await;
        r.until("two tries", |r| r.gates().len() == 2).await;
        // It lands while the second waits: that one was asked before it.
        r.on_ground.send_replace(Some(true));
        r.pass(4).await;
        r.last_is("c2", false, Some("timeout")).await;
        let log = fixtures::logged();
        let of: Vec<&String> = log
            .iter()
            .filter(|l| l.contains("gsx.gate") || l.contains("gate.select"))
            .collect();
        assert_eq!(of.len(), 4, "{log:#?}");
        assert!(of.iter().all(|l| l.contains(&format!(", {want}: "))), "{of:#?}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_ambiguous_answer_is_logged_with_its_candidates() {
    let c = |n: u32| json!({"uiName":format!("Pier {n} | Gate H2 "),"gate":"H2","number":n,"bglName":"secret"});
    let mut list: Vec<Value> = vec![c(1), json!({"gate":"H2"}), json!({"number":7}), json!(8)];
    list.extend((10..60).map(c));
    let no = json!({"v":1,"type":"result","ok":false,"error":{"code":"ambiguous","candidates":list}});
    let mut r = asked(vec![no]).await;
    r.last_is("c1", false, Some("ambiguous")).await;
    let log = fixtures::logged();
    let line = log.iter().find(|l| l.contains("candidates")).unwrap();
    let want = "gsx: gate.select uiGateName \" Gate H2 \", on the ground: ambiguous, candidates [\"Pier 1 | Gate H2 \",\"H2\",\"Pier 10";
    assert!(line.starts_with(want), "{line}");
    assert!(!line.contains("secret") && line.len() < 450, "{line}");
}

#[tokio::test(start_paused = true)]
async fn a_completion_between_two_tries_is_not_lost() {
    let refuel = |s: u8| json!({"v":1,"type":"patch","path":"/services","value":[{"id":"Refueling","stateRaw":s}]});
    for queued in [true, false] {
        let mut r = boarded(60_000).await;
        r.send(&refuel(5)).await;
        assert_eq!(r.block().get("done"), None);
        r.brain.lock().unwrap().answers = VecDeque::from([Value::Null]);
        let verb = if queued { "gsx.simbrief" } else { "gsx.gate" };
        r.cmd("c1", verb, json!({"gate":"Gate H2"})).await;
        r.until("c1 at GSX", |r| r.commands().len() == 1).await;
        let mut no = not_found();
        no["id"] = r.commands()[0]["id"].clone();
        // Completed and available again, both before GSX's answer.
        for m in [refuel(6), refuel(1), no] {
            r.raw(Message::text(m.to_string()));
        }
        let (ok, code) = if queued {
            (false, Some("not_found"))
        } else {
            (true, None)
        };
        r.last_is("c1", ok, code).await;
        assert_eq!(r.svc("Refueling")["s"], 1);
        assert!(r.block()["done"]["Refueling"].is_u64(), "{queued}");
    }
}

const AT: &str = "XAAA";
const NEXT: &str = "XBBB";

/// handlerData of this airport and its gates B1 to B3, at the gate or none.
fn at(icao: Option<&str>, gate: Option<&str>) -> Value {
    let parking = |n: u32| json!({"uiGateName":format!(" Gate B{n} "),"uiName":format!("North Pier | Gate B{n} ")});
    let list: Vec<Value> = (1..=3).map(parking).collect();
    let airport = icao.map(|i| json!({"icao":i,"parkings":list}));
    let gate = gate.map(|g| json!({"uiGateName":format!(" {g} ")}));
    json!({"v":1,"type":"patch","path":"/handlerData","value":{"airport":airport,"gate":gate}})
}

fn taxiing(icao: &str) -> Value {
    at(Some(icao), None)
}

fn parked(icao: &str, gate: &str) -> Value {
    at(Some(icao), Some(gate))
}

fn services() -> Value {
    json!({"v":1,"type":"patch","path":"/services","value":[{"id":"Boarding","stateRaw":1}]})
}

fn page(entries: &[&str]) -> Value {
    json!({"v":1,"type":"patch","path":"/menu","value":{"title":"Any","subtitle":"","entries":entries}})
}

fn gate_list() -> Value {
    page(&[" Gate B1  - Medium ", " Gate B2  - Medium ", "\u{2191} Back"])
}

fn area_list() -> Value {
    page(&[
        "Select from Map",
        "Search parking...",
        "North Pier \t(3 suitable parkings)",
    ])
}

const CHANGE_B2: &str = "Change Facility [North Pier | Gate B2 ]";

/// A rig with the time it stands at a gate as it ships.
async fn hands_rig() -> Rig {
    let timing = GsxTiming {
        gate_stands: GsxTiming::default().gate_stands,
        ..no_settle()
    };
    rig_with(timing, None, usize::MAX).await
}

/// One that saw GSX start, with this handlerData.
async fn from_the_start(hd: &Value) -> Rig {
    let mut r = hands_rig().await;
    r.connect(false, None).await;
    r.send(&engine(true)).await;
    r.send(&services()).await;
    r.send(hd).await;
    fixtures::capture_log();
    r
}

/// One that saw GSX start, at XAAA with no gate.
async fn on_the_way_in() -> Rig {
    from_the_start(&taxiing(AT)).await
}

impl Rig {
    /// Asks for B2 and says whether GSX was asked; when not, it is
    /// `already_selected`.
    async fn asks(&mut self, id: &str) -> bool {
        let before = self.commands().len();
        self.cmd(id, "gsx.gate", json!({"gate":"Gate B2"})).await;
        self.until("the result", |r| r.feed().is_some() && r.block()["last"]["id"] == id)
            .await;
        let asked = self.commands().len() > before;
        let last = &self.block()["last"];
        let want = if asked {
            json!({"id":id,"ok":true,"code":null})
        } else {
            json!({"id":id,"ok":false,"code":"already_selected"})
        };
        assert_eq!(*last, want);
        asked
    }

    /// The Connector's next connection, after `secs` at the least, to a GSX
    /// that runs or not; what it then sends is this.
    async fn again(&mut self, secs: u64, running: bool, data: &[Value]) {
        self.brain.lock().unwrap().snapshot = None;
        let before = self.count("subscribe");
        self.pass(secs).await;
        // What it dialled meanwhile got no hello and is given up.
        while self.conns.try_recv().is_ok() {}
        self.accept_within(40).await;
        self.raw(Message::text(hello(running).to_string()));
        self.until("the subscription", |r| r.count("subscribe") > before).await;
        self.settle().await;
        for m in data {
            self.send(m).await;
        }
    }

    /// The socket drops and GSX runs on.
    async fn redial(&mut self, secs: u64, hd: &Value) {
        self.close().await;
        self.again(secs, true, &[services(), hd.clone()]).await;
    }
}

fn hands_lines() -> Vec<String> {
    let is = |l: &String| l.contains("hands off") || l.contains("not asked");
    fixtures::logged().into_iter().filter(is).collect()
}

#[tokio::test(start_paused = true)]
async fn a_gate_the_pilot_chooses_is_not_overridden() {
    let mut r = on_the_way_in().await;
    for p in [page(&["XAAA Anytown at 0.50 nm"]), area_list(), page(&[])] {
        r.send(&p).await;
    }
    assert!(r.asks("c1").await, "GSX opens these by itself");
    r.send(&gate_list()).await;
    assert!(!r.asks("c2").await);
    r.send(&page(&[])).await;
    assert!(!r.asks("c3").await);
    let why = "the pilot chooses a gate in GSX's menu";
    let asked = format!("gsx: gsx.gate \"Gate B2\" at XAAA, on the ground: GSX not asked (already_selected): {why}");
    let off = format!("gsx: hands off at XAAA: {why}");
    assert_eq!(hands_lines(), [off, asked.clone(), asked]);
    // SimBrief is something else.
    r.cmd("s1", "gsx.simbrief", json!({})).await;
    r.last_is("s1", true, None).await;
    // Parked, as before.
    r.send(&parked(AT, "Gate B1")).await;
    assert!(!r.asks("c4").await);
    r.pass(21).await;
    assert!(r.asks("c5").await);
    // Another airport.
    r.send(&taxiing(NEXT)).await;
    assert!(r.asks("c6").await);
}

#[tokio::test(start_paused = true)]
async fn a_page_in_a_snapshot_counts_too() {
    let mut r = on_the_way_in().await;
    let list = gate_list()["value"].clone();
    r.send(&json!({"v":1,"type":"snapshot","menu":list})).await;
    assert!(!r.asks("c1").await);
    let mut r = on_the_way_in().await;
    r.send(&taxiing(NEXT)).await;
    let hd = taxiing(AT)["value"].clone();
    r.send(&json!({"v":1,"type":"snapshot","menu":list,"handlerData":hd}))
        .await;
    assert!(!r.asks("c1").await);
}

#[tokio::test(start_paused = true)]
async fn a_choice_between_two_tries_ends_them() {
    for (before, after) in [(Some(gate_list()), None), (None, Some(gate_list()))] {
        let mut r = on_the_way_in().await;
        {
            let mut b = r.brain.lock().unwrap();
            b.answers = VecDeque::from(vec![not_found(); 8]);
            (b.before_answer, b.after_answer) = (before, after);
        }
        r.cmd("c1", "gsx.gate", json!({"gate":"Gate B2"})).await;
        r.last_is("c1", false, Some("already_selected")).await;
        assert_eq!(r.gates().len(), 1);
        let log = fixtures::logged();
        assert!(
            log.iter().any(|l| l.contains("not tried again, the pilot chooses")),
            "{log:#?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn the_gate_gsx_took_from_us_is_no_choice_of_the_pilots() {
    for (answer, ours) in [
        (json!({"v":1,"type":"result","ok":true}), true),
        (took(json!({"uiName":"North Pier | Gate B2 ","gate":" Gate B2 "})), true),
        (
            took(json!({"uiName":"North Pier | Gate B3 ","gate":" Gate B3 "})),
            false,
        ),
        (
            json!({"v":1,"type":"result","ok":false,"error":{"code":"assigned_to_other"}}),
            false,
        ),
    ] {
        let mut r = on_the_way_in().await;
        r.brain.lock().unwrap().answers = VecDeque::from([answer]);
        r.cmd("c1", "gsx.gate", json!({"gate":"Gate B2"})).await;
        r.until("the result", |r| r.block()["last"]["id"] == "c1").await;
        r.send(&page(&[CHANGE_B2, "Request FollowMe"])).await;
        assert_eq!(r.asks("c2").await, ours);
        r.send(&page(&["Change Facility [North Pier | Gate B1 ]"])).await;
        assert!(!r.asks("c3").await);
    }
    // Found by a later identifier.
    let mut r = on_the_way_in().await;
    r.brain.lock().unwrap().answers = VecDeque::from(vec![not_found(); 4]);
    assert!(r.asks("c1").await);
    assert_eq!(r.gates().last(), Some(&json!("Gate B 2")));
    r.send(&page(&[CHANGE_B2])).await;
    assert!(r.asks("c2").await);
    // The page comes with the answer.
    let mut r = on_the_way_in().await;
    r.brain.lock().unwrap().after_answer = Some(page(&[CHANGE_B2]));
    assert!(r.asks("c1").await);
    assert!(r.asks("c2").await);
}

#[tokio::test(start_paused = true)]
async fn a_gsx_that_restarts_ends_hands_off_and_a_dropped_socket_does_not() {
    for stop in [engine(false), hello(false)] {
        let mut r = on_the_way_in().await;
        r.send(&gate_list()).await;
        assert!(!r.asks("c1").await);
        r.send(&stop).await;
        r.send(&engine(true)).await;
        r.send(&taxiing(AT)).await;
        assert!(r.asks("c2").await);
    }
    // The socket drops; GSX ran on, or it starts anew.
    for running in [true, false] {
        let mut r = on_the_way_in().await;
        r.send(&gate_list()).await;
        r.send(&page(&[])).await;
        r.close().await;
        let data = [services(), engine(true), taxiing(AT)];
        r.again(0, running, &data[usize::from(running)..]).await;
        assert_eq!(r.asks("c1").await, !running, "running {running}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_connector_that_starts_next_to_a_gsx_that_runs_keeps_its_hands_off() {
    let started = |hd: Value| async move {
        let mut r = hands_rig().await;
        r.connect(true, None).await;
        fixtures::capture_log();
        r.send(&services()).await;
        r.send(&hd).await;
        r
    };
    let mut r = started(taxiing(AT)).await;
    assert!(!r.asks("c1").await);
    let lines = hands_lines();
    assert!(
        lines[0].starts_with("gsx: hands off at XAAA: GSX ran already"),
        "{lines:#?}"
    );
    // Until the airport changes.
    r.send(&taxiing(NEXT)).await;
    assert!(r.asks("c2").await);
    // Parked at a gate it knows, after a while.
    let mut r = started(parked(AT, "Gate B1")).await;
    assert!(!r.asks("c1").await);
    r.pass(21).await;
    assert!(r.asks("c2").await);
    r.send(&taxiing(AT)).await;
    assert!(r.asks("c3").await);
    // Passing gates it is not.
    let mut r = started(parked(AT, "Gate B1")).await;
    for g in ["Gate B2", "Gate B3"] {
        r.pass(12).await;
        r.send(&parked(AT, g)).await;
    }
    assert!(!r.asks("c1").await);
    r.send(&taxiing(AT)).await;
    assert!(!r.asks("c2").await);
}

#[tokio::test(start_paused = true)]
async fn another_simulator_or_account_knows_nothing_of_before() {
    let mut r = on_the_way_in().await;
    r.send(&gate_list()).await;
    r.send(&page(&[])).await;
    let _ = r.credential.send_replace(Some("snc_2".into()));
    r.until("no block", |r| r.feed().is_none()).await;
    // Its first data has no airport: all that follows is seen.
    r.again(0, true, &[services(), at(None, None), taxiing(AT)]).await;
    assert!(r.asks("c1").await);
    // Nor goes it on with what it knew.
    let mut r = on_the_way_in().await;
    let _ = r.credential.send_replace(Some("snc_2".into()));
    r.until("no block", |r| r.feed().is_none()).await;
    r.again(0, true, &[services(), taxiing(AT)]).await;
    assert!(!r.asks("c1").await);
}

/// A flight until the end of its cruise: GSX started at the gate of XAAA, and
/// since then it was at no airport for long. A list of gates was left open at
/// the gate.
async fn in_cruise() -> Rig {
    let mut r = from_the_start(&parked(AT, "Gate B1")).await;
    r.pass(60).await;
    r.send(&gate_list()).await;
    r.send(&taxiing(AT)).await;
    r.send(&page(&[])).await;
    // Pushed back; nothing is asked for at XAAA any more.
    assert!(!r.asks("d1").await);
    let mut r = from_the_start(&parked(AT, "Gate B1")).await;
    r.pass(60).await;
    r.send(&gate_list()).await;
    r.send(&at(None, None)).await;
    r.pass(120).await;
    r
}

/// From final until it is parked: asked or not, and it ends at the gate.
async fn lands(r: &mut Rig, asked: bool) {
    assert_eq!(r.asks("f1").await, asked, "on final");
    let airports = page(&["XBBB Elsewhere at 1.00 nm", "XCCC Far at 50.00 nm"]);
    for (id, p) in [("l1", airports), ("l2", area_list()), ("l3", page(&[]))] {
        r.send(&p).await;
        assert_eq!(r.asks(id).await, asked, "what GSX opens after landing");
    }
    r.send(&parked(NEXT, "Gate B1")).await;
    r.pass(8).await;
    r.send(&parked(NEXT, "Gate B3")).await;
    r.pass(15).await;
    assert_eq!(r.asks("f3").await, asked, "gates it passes");
    r.send(&taxiing(NEXT)).await;
    r.send(&parked(NEXT, "Gate B2")).await;
    r.pass(21).await;
    assert!(r.asks("f4").await, "parked");
}

#[tokio::test(start_paused = true)]
async fn a_whole_flight_is_asked_for_its_gate_on_final() {
    let mut r = in_cruise().await;
    r.send(&taxiing(NEXT)).await;
    lands(&mut r, true).await;
}

#[tokio::test(start_paused = true)]
async fn a_whole_flight_on_which_the_pilot_chooses_is_not() {
    let mut r = in_cruise().await;
    r.send(&taxiing(NEXT)).await;
    r.send(&gate_list()).await;
    r.send(&page(&[])).await;
    lands(&mut r, false).await;
    // Before GSX said where it goes, and with many pages after it.
    let mut r = in_cruise().await;
    r.send(&gate_list()).await;
    for _ in 0..20 {
        r.send(&page(&["Yes", "No", "\u{2191} Back"])).await;
        r.send(&area_list()).await;
    }
    r.send(&page(&[])).await;
    r.send(&taxiing(NEXT)).await;
    lands(&mut r, false).await;
}

#[tokio::test(start_paused = true)]
async fn a_gate_chosen_in_cruise_is_not_forgotten_on_the_way() {
    // A long gap, and another airport GSX names.
    for redial in [true, false] {
        let mut r = in_cruise().await;
        r.send(&gate_list()).await;
        r.send(&page(&[])).await;
        if redial {
            r.redial(120, &at(None, None)).await;
        } else {
            let other = json!({"icao":"XCCC","parkings":[{"uiGateName":"Stand 7"}]});
            r.send(&json!({"v":1,"type":"patch","path":"/handlerData","value":{"airport":other}}))
                .await;
            r.pass(60).await;
        }
        r.send(&taxiing(NEXT)).await;
        lands(&mut r, false).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_whole_flight_with_a_redial_in_cruise_is_asked_for_its_gate() {
    for secs in [0, 120] {
        let mut r = in_cruise().await;
        r.redial(secs, &at(None, None)).await;
        r.pass(60).await;
        r.send(&taxiing(NEXT)).await;
        lands(&mut r, true).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_redial_on_final_is_asked_for_only_after_a_short_gap() {
    for (secs, asked) in [(0, true), (40, false)] {
        let mut r = in_cruise().await;
        r.send(&taxiing(NEXT)).await;
        r.redial(secs, &taxiing(NEXT)).await;
        lands(&mut r, asked).await;
    }
    // What the pilot chose before it stays chosen.
    let mut r = in_cruise().await;
    r.send(&taxiing(NEXT)).await;
    r.send(&gate_list()).await;
    r.redial(0, &taxiing(NEXT)).await;
    lands(&mut r, false).await;
}

#[tokio::test(start_paused = true)]
async fn a_gsx_restart_on_final_is_seen_from_its_start() {
    // On the same socket.
    let mut r = in_cruise().await;
    r.send(&taxiing(NEXT)).await;
    r.send(&gate_list()).await;
    r.send(&engine(false)).await;
    r.pass(60).await;
    r.send(&engine(true)).await;
    r.send(&services()).await;
    r.send(&taxiing(NEXT)).await;
    lands(&mut r, true).await;
    // With its socket, when it is back soon or says that it starts.
    for (secs, running, asked) in [(0, true, true), (40, true, false), (40, false, true)] {
        let mut r = in_cruise().await;
        r.send(&taxiing(NEXT)).await;
        r.send(&gate_list()).await;
        r.send(&engine(false)).await;
        r.close().await;
        let data = [engine(true), services(), taxiing(NEXT)];
        r.again(secs, running, &data[usize::from(running)..]).await;
        lands(&mut r, asked).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_pause_or_reading_off_on_final_is_no_more_than_its_gap() {
    for (secs, asked) in [(5, true), (40, false)] {
        for pause in [true, false] {
            let mut r = in_cruise().await;
            r.send(&taxiing(NEXT)).await;
            if pause {
                r.sim.send_replace(SimLink::default());
            } else {
                r.features.send_replace(Some((true, false)));
            }
            r.until("no block", |r| r.feed().is_none()).await;
            r.conn = None;
            r.pass(secs).await;
            r.sim.send_replace(SimLink::flying(SimKind::Msfs));
            r.features.send_replace(Some((true, true)));
            r.again(0, true, &[services(), taxiing(NEXT)]).await;
            lands(&mut r, asked).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_name_of_the_profile_is_asked_and_never_that_of_another_gate() {
    let mut r = hands_rig().await;
    r.connect(false, None).await;
    r.send(&engine(true)).await;
    r.send(&services()).await;
    let gate = |area: &str, n: &str| json!({"uiGateName":format!(" {n} "),"uiName":format!("{area} | {n} ")});
    let entry = |t: &str| json!([{"group":1,"template":t}]);
    let airport = json!({"icao":AT,"parkings":[gate("North", "Gate 35"), gate("East", "Gate K35")],
        "customizedParkings":{"22":{"35":entry("North | Gate # "),"None":[]},"23":{"35":entry("East | Gate K# ")}}});
    r.send(&json!({"v":1,"type":"patch","path":"/handlerData","value":{"airport":airport}}))
        .await;
    for (gate, bgl) in [("Gate K35", "Gate L 35"), ("Gate 35", "Gate K 35")] {
        let before = r.gates().len();
        r.brain.lock().unwrap().answers = VecDeque::from(vec![not_found(); 8]);
        r.cmd(gate, "gsx.gate", json!({ "gate": gate })).await;
        r.last_is(gate, false, Some("not_found")).await;
        let asked = r.gates().split_off(before);
        assert_eq!(asked.len(), 5, "{asked:?}");
        assert_eq!(asked[4], bgl);
    }
}

#[tokio::test(start_paused = true)]
async fn a_menu_page_changes_nothing_else() {
    let mut r = boarded(650_000).await;
    r.settle().await;
    let before = r.feed();
    r.out.borrow_and_update();
    for p in [
        gate_list(),
        area_list(),
        page(&[]),
        page(&[CHANGE_B2]),
        json!({"v":1,"type":"patch","path":"/menu","value":null}),
    ] {
        r.send(&p).await;
    }
    assert!(!r.out.has_changed().unwrap(), "not even published again");
    assert_eq!(r.feed(), before);
    // Before there is any data a page is no data.
    let mut r = rig().await;
    r.connect(true, None).await;
    r.send(&gate_list()).await;
    assert_eq!(r.feed(), None);
    r.send(&json!({"v":1,"type":"snapshot","menu":gate_list()["value"]}))
        .await;
    assert_eq!(r.feed(), None);
}

/// The log lines about a GSX that stops.
fn stop_lines() -> Vec<String> {
    let is = |l: &String| {
        ["GSX stopped", "last sent", "socket is done"]
            .iter()
            .any(|w| l.contains(w))
    };
    fixtures::logged().into_iter().filter(is).collect()
}

#[tokio::test(start_paused = true)]
async fn the_log_says_why_gsx_stopped_and_what_was_last_sent() {
    use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
    let restarting = json!({"type":"event","topic":"engine","gsxRunning":false,"restarting":true});
    let close = Message::Close(Some(CloseFrame {
        code: CloseCode::Away,
        reason: "bye".into(),
    }));
    let auth = json!({"type":"hello","protocol":1,"authRequired":true,"gsxRunning":true});
    let text = |v: Value| Some(Message::text(v.to_string()));
    for (what, why) in [
        (text(engine(false)), "engine event"),
        (text(restarting), "engine event, restarting"),
        (text(hello(false)), "hello"),
        (text(auth), "hello: it can no longer be read"),
        (Some(close), "socket: closed by GSX, code 1001"),
        (None, "socket: "),
    ] {
        let mut r = boarded(60_000).await;
        r.cmd("c1", "gsx.gate", json!({"gate":"Gate H2"})).await;
        r.last_is("c1", true, None).await;
        fixtures::capture_log();
        r.pass(12).await;
        match what {
            Some(m) => r.raw(m),
            None => r.conn = None,
        }
        r.until("no block", |r| r.feed().is_none()).await;
        r.until("the log", |_| stop_lines().len() >= 2).await;
        let lines = stop_lines();
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert!(lines[0].starts_with(&format!("gsx: GSX stopped ({why}")), "{lines:#?}");
        assert_eq!(lines[1], "gsx: last sent to GSX: gate.select, 12.0 s before");
    }
}

#[tokio::test(start_paused = true)]
async fn a_socket_that_goes_after_gsx_said_it_stops_is_not_a_second_stop() {
    let mut r = boarded(60_000).await;
    fixtures::capture_log();
    r.send(&engine(false)).await;
    r.conn = None;
    r.until("the log", |_| stop_lines().len() >= 3).await;
    let lines = stop_lines();
    assert_eq!(lines[0], "gsx: GSX stopped (engine event)");
    assert!(lines[1].starts_with("gsx: last sent to GSX: state.get, "), "{lines:#?}");
    assert!(lines[2].starts_with("gsx: the socket is done (socket: "), "{lines:#?}");
    assert_eq!(lines.len(), 3, "{lines:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_stop_while_a_command_waits_is_in_the_log_too() {
    let mut r = boarded(60_000).await;
    r.brain.lock().unwrap().answers = VecDeque::from([Value::Null]);
    fixtures::capture_log();
    r.cmd("c1", "gsx.simbrief", json!({})).await;
    r.until("c1 at GSX", |r| r.commands().len() == 1).await;
    r.raw(Message::text(engine(false).to_string()));
    r.until("no block", |r| r.feed().is_none()).await;
    let lines = fixtures::logged();
    let want = [
        "gsx: RELOAD_SIMBRIEF: no result (GSX stopped)",
        "gsx: GSX stopped (engine event)",
        "gsx: last sent to GSX: command.run, 0.0 s before",
    ];
    assert_eq!(lines[..3], want, "{lines:#?}");
}

#[tokio::test(start_paused = true)]
async fn the_log_has_the_outcome_of_a_simbrief_reload() {
    let mut r = boarded(60_000).await;
    fixtures::capture_log();
    r.cmd("c1", "gsx.simbrief", json!({})).await;
    r.last_is("c1", true, None).await;
    let sb = |v: Value| json!({"type":"patch","path":"/simbrief","value":v});
    for v in [
        json!({"status":"loading","gen":0}),
        json!({"status":"loading","gen":0}),
        json!({"status":"loaded","error":"","gen":1}),
        json!({"status":"loaded","error":"x","gen":1}),
        json!({"status":"s".repeat(500)}),
        json!(null),
    ] {
        r.send(&sb(v)).await;
    }
    let lines: Vec<String> = fixtures::logged();
    let of = |w: &str| lines.iter().filter(|l| l.starts_with(w)).cloned().collect::<Vec<_>>();
    assert_eq!(
        of("gsx: RELOAD_SIMBRIEF"),
        ["gsx: RELOAD_SIMBRIEF: ok, code null, gate null"]
    );
    let got = of("gsx: simbrief");
    assert_eq!(got.len(), 4, "{got:#?}");
    assert_eq!(got[0], "gsx: simbrief gen 0, status \"loading\"");
    assert_eq!(got[1], "gsx: simbrief gen 1, status \"loaded\"");
    assert!(
        got[2].starts_with("gsx: simbrief gen -, status \"sss") && got[2].len() < 150,
        "{}",
        got[2]
    );
    assert_eq!(got[3], "gsx: simbrief gone");
    // Refused and unanswered are there, too.
    r.brain.lock().unwrap().answers = VecDeque::from([not_found()]);
    r.cmd("c2", "gsx.simbrief", json!({})).await;
    r.last_is("c2", false, Some("not_found")).await;
    let last = fixtures::logged();
    assert_eq!(last.last().unwrap(), "gsx: RELOAD_SIMBRIEF: not_found");
}

#[tokio::test(start_paused = true)]
async fn an_airport_with_too_many_gates_sends_no_list_and_no_gate() {
    let mut r = boarded(60_000).await;
    let mut hd = fixtures::board().handler_data();
    let parkings = hd["value"]["airport"]["parkings"].as_array_mut().unwrap();
    let more: Vec<Value> = (0..200).map(|i| json!({"uiGateName":format!("X {i}")})).collect();
    parkings.extend(more);
    r.send(&hd).await;
    assert_eq!(r.feed().unwrap().parkings, None);
    assert_eq!(r.block()["gate"], "Gate H1", "the block goes on");
    r.cmd("c1", "gsx.gate", json!({"gate":"Gate H2"})).await;
    r.last_is("c1", false, Some("unknown_gate")).await;
    assert!(r.commands().is_empty());
    let frame = frame_json(
        &own(),
        None,
        &mut Emitter::default(),
        r.feed().as_ref(),
        std::time::Instant::now(),
    );
    assert!(!frame.contains("gsxParkings"));
}

#[tokio::test(start_paused = true)]
async fn commands_while_gsx_does_not_run_are_not_reading_and_never_sent() {
    let f = fixtures::board();
    let mut r = rig().await;
    r.connect(false, None).await;
    r.cmd("c1", "gsx.simbrief", json!({})).await;
    r.settle().await;
    assert_eq!(r.feed(), None);
    r.patches(&f, 0, 60_000).await;
    r.cmd("c2", "gsx.gate", json!({"gate":"Gate H2"})).await;
    r.settle().await;
    r.send(&engine(true)).await;
    // The refusal is on the first block.
    r.last_is("c2", false, Some("not_reading")).await;
    r.cmd("c3", "gsx.gate", json!({"gate":"Gate H2"})).await;
    r.last_is("c3", true, None).await;
    r.send(&engine(false)).await;
    r.cmd("c4", "gsx.simbrief", json!({})).await;
    r.settle().await;
    assert_eq!(r.commands().len(), 1, "only c3");
}

#[tokio::test(start_paused = true)]
async fn the_health_follows_gsx_after_the_settle_time() {
    let mut r = rig_with(GsxTiming::default(), None, usize::MAX).await;
    r.connect(false, None).await;
    r.pass(89).await;
    real_ms(50).await;
    assert!(r.posts().await.is_empty(), "GSX may still be starting");
    r.pass(1).await;
    r.posted(&[NOT_RUNNING]).await;
    r.brain.lock().unwrap().snapshot = Some(fixtures::board().snapshot_at(60_000));
    r.send(&engine(true)).await;
    assert!(r.feed().is_some(), "reading starts at once");
    r.only_posted(4, &[NOT_RUNNING]).await;
    r.pass(1).await;
    r.posted(&[NOT_RUNNING, OK]).await;
    r.send(&engine(true)).await;
    r.only_posted(10, &[NOT_RUNNING, OK]).await;
    r.send(&engine(false)).await;
    assert_eq!(r.feed(), None, "and stops at once");
    r.only_posted(4, &[NOT_RUNNING, OK]).await;
    r.pass(1).await;
    r.posted(&[NOT_RUNNING, OK, NOT_RUNNING]).await;
    r.send(&engine(false)).await;
    r.only_posted(60, &[NOT_RUNNING, OK, NOT_RUNNING]).await;
}

#[tokio::test(start_paused = true)]
async fn a_flip_that_does_not_hold_for_5_s_is_not_posted() {
    let mut r = rig_with(GsxTiming::default(), None, usize::MAX).await;
    r.connect(true, Some(fixtures::board().snapshot_at(60_000))).await;
    r.posted(&[OK]).await;
    r.pass(120).await;
    for _ in 0..10 {
        r.send(&engine(false)).await;
        r.pass(4).await;
        r.send(&engine(true)).await;
        r.pass(4).await;
    }
    r.only_posted(60, &[OK]).await;
    // A redial in time is no flip either.
    r.close().await;
    r.accept_within(4).await;
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    r.only_posted(60, &[OK]).await;
    // Nor does one that does not hold start the 5 s of the next.
    r.send(&engine(false)).await;
    r.pass(3).await;
    r.send(&engine(true)).await;
    r.pass(1).await;
    r.send(&engine(false)).await;
    r.only_posted(4, &[OK]).await;
    r.pass(1).await;
    r.posted(&[OK, NOT_RUNNING]).await;
}

#[tokio::test(start_paused = true)]
async fn a_flip_is_posted_also_while_the_port_refuses() {
    let mut r = rig_with(GsxTiming::default(), None, 1).await;
    r.connect(true, Some(fixtures::board().snapshot_at(60_000))).await;
    r.posted(&[OK]).await;
    r.pass(120).await;
    r.close().await;
    // Dials at 2, 6, 14 s: what the first one found has held after 7 s.
    for _ in 0..12 {
        real_ms(20).await;
        advance(Duration::from_secs(1)).await;
    }
    r.posted(&[OK, NOT_RUNNING]).await;
}

#[tokio::test(start_paused = true)]
async fn gsx_that_starts_within_the_settle_time_posts_ok_only() {
    let mut r = rig_with(GsxTiming::default(), None, usize::MAX).await;
    r.connect(false, None).await;
    r.pass(40).await;
    r.brain.lock().unwrap().snapshot = Some(fixtures::board().snapshot_at(60_000));
    r.send(&engine(true)).await;
    r.posted(&[OK]).await;
}

#[tokio::test(start_paused = true)]
async fn a_port_that_is_closed_for_a_restart_is_not_a_missing_api() {
    // Couatl's L:var still reads 1 while GSX restarts; the port refuses.
    let mut r = rig_with(GsxTiming::default(), Some(true), 1).await;
    r.connect(true, Some(fixtures::board().snapshot_at(60_000))).await;
    r.posted(&[OK]).await;
    r.pass(120).await;
    r.close().await;
    // It keeps refusing, longer than a restart takes: no API after all.
    for _ in 0..180 {
        real_ms(25).await;
        if r.posts().await.len() > 2 {
            break;
        }
        advance(Duration::from_secs(1)).await;
    }
    let posts = r.posts().await;
    assert_eq!(posts.len(), 3);
    assert_eq!(posts[1], ("GSX_NOT_RUNNING".to_string(), false));
    assert_eq!(posts[2], ("GSX_NO_API".to_string(), false));
}

#[tokio::test(start_paused = true)]
async fn a_port_that_is_closed_after_a_restart_was_announced_is_not_a_missing_api() {
    // `restarting`: GSX said so before its port closed; without it the port
    // that closes is one without the API at once.
    for (restarting, first) in [(true, "GSX_NOT_RUNNING"), (false, "GSX_NO_API")] {
        let mut r = rig_with(no_settle(), Some(true), 1).await;
        r.connect(true, Some(fixtures::board().snapshot_at(60_000))).await;
        r.posted(&[OK]).await;
        let mut stop = engine(false);
        stop["restarting"] = json!(restarting);
        r.send(&stop).await;
        r.posted(&[OK, NOT_RUNNING]).await;
        let t0 = r.now();
        // MSFS without a flight for a moment, which forgets the drop.
        let _ = r.sim.send_replace(SimLink::default());
        real_ms(20).await;
        r.conn = None;
        let _ = r.sim.send_replace(SimLink::flying(SimKind::Msfs));
        real_ms(50).await;
        assert_eq!(r.dials.lock().unwrap().len(), 2, "it looked again");
        let mut at = None;
        for _ in 0..200 {
            let posts = r.posts().await;
            if posts.last().unwrap().0 == "GSX_NO_API" {
                at = Some((r.now() - t0) / 1_000);
                break;
            }
            assert_eq!(posts.last().unwrap().0, "GSX_NOT_RUNNING");
            advance(Duration::from_secs(1)).await;
            real_ms(10).await;
        }
        // It looks every 30 s.
        let want = if first == "GSX_NO_API" { 0..=2 } else { 90..=122 };
        assert!(at.is_some_and(|s| want.contains(&s)), "{at:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_port_that_refuses_after_a_drop_is_redialled_for_two_minutes() {
    let mut r = rig_with(GsxTiming::default(), None, 1).await;
    r.connect(true, Some(fixtures::board().snapshot_at(60_000))).await;
    r.pass(120).await;
    r.close().await;
    real_ms(50).await;
    let t0 = r.t0.elapsed().as_secs();
    let before = r.dials.lock().unwrap().len();
    for _ in 0..300 {
        advance(Duration::from_secs(1)).await;
        real_ms(5).await;
    }
    let at: Vec<u64> = r.dials.lock().unwrap()[before..].iter().map(|t| t - t0).collect();
    let gaps: Vec<u64> = at.windows(2).map(|w| w[1] - w[0]).collect();
    // 2, then 4, 8, 16, 30, 30: at 2, 6, 14, 30, 60, 90 and 120 s. A dial
    // itself may take 2 s (Windows), and the clock moves by whole seconds.
    assert!((2..=3).contains(&at[0]), "{at:?}");
    for (gap, want) in gaps.iter().zip([4, 8, 16, 30, 30, 30, 30, 30]) {
        assert!((want..=want + 4).contains(gap), "{gap} for {want}: {at:?}");
    }
    assert!(gaps.len() >= 7, "{at:?}");
}

#[tokio::test(start_paused = true)]
async fn a_hello_that_asks_for_a_code_ends_the_session() {
    let mut r = boarded(60_000).await;
    let mut h = hello(true);
    h["authRequired"] = json!(true);
    r.raw(Message::text(h.to_string()));
    r.until("no block", |r| r.feed().is_none()).await;
    r.conn = None;
    r.accept_within(4).await;
    r.raw(Message::text(h.to_string()));
    r.posted(&[OK, ("GSX_AUTH", false)]).await;
    assert_eq!(r.count("subscribe"), 1);
}

#[tokio::test(start_paused = true)]
async fn the_cargo_percent_of_the_sim_rides_on_a_running_boarding() {
    let f = fixtures::board();
    let mut r = boarded(60_000).await;
    r.extras.send_replace(SimExtras {
        cargo_pct: Some(35),
        ..SimExtras::default()
    });
    r.settle().await;
    assert_eq!(r.block().get("cargoPct"), None, "boarding does not run");
    r.patches(&f, 60_000, 700_000).await;
    assert_eq!(r.block()["cargoPct"], 35);
    r.extras.send_replace(SimExtras {
        cargo_pct: Some(36),
        ..SimExtras::default()
    });
    r.settle().await;
    assert_eq!(r.block()["cargoPct"], 36, "without a message of GSX");
    r.patches(&f, 700_000, 1_384_000).await;
    assert_eq!(r.svc("Boarding")["s"], 6);
    assert_eq!(r.block().get("cargoPct"), None);
}

#[tokio::test(start_paused = true)]
async fn with_reading_off_a_gsx_that_does_not_run_is_only_detected() {
    let mut r = rig().await;
    r.features.send_replace(Some((true, false)));
    r.accept().await;
    r.raw(Message::text(hello(false).to_string()));
    r.posted(&[NOT_RUNNING]).await;
    r.conn = None;
    r.accept_within(32).await;
    r.raw(Message::text(hello(true).to_string()));
    r.posted(&[NOT_RUNNING, ("GSX_OK", false)]).await;
    assert!(r.got().is_empty(), "nothing is sent");
    assert_eq!(r.feed(), None);
}

// The gate probe: parked at H1, GSX asked for H1 once by what it is known by.

const GATE_PATH: &str = "/api/connector/gsx-gate";

/// The recording's snapshot at H1, parked with every service quiet, and GSX
/// saying that its menu is not shown.
fn parked_at_h1() -> Value {
    let mut snap = fixtures::board().snapshot_at(60_000);
    assert_eq!(
        (&snap["state"], &snap["parking"]),
        (&json!(5), &json!("H-Pier | Gate H1 "))
    );
    snap["menuShown"] = json!(false);
    snap
}

fn already_parked() -> Value {
    json!({"v":1,"type":"result","ok":false,"error":{"code":"already_parked","message":"m",
        "gate":{"uiName":"H-Pier | Gate H1 ","bglName":"GATE_H 1","number":1}}})
}

/// A rig parked at H1 whose SkyNexus takes gate probes with `answer`.
async fn probe_rig(answer: ResponseTemplate, answers: Vec<Value>) -> Rig {
    let mut r = rig().await;
    Mock::given(method("POST"))
        .and(path(GATE_PATH))
        .respond_with(answer)
        .mount(&r.app)
        .await;
    r.brain.lock().unwrap().answers = VecDeque::from(answers);
    fixtures::capture_log();
    r.connect(true, Some(parked_at_h1())).await;
    r.posted(&[OK]).await;
    r
}

impl Rig {
    async fn gate_posts(&self) -> Vec<wiremock::Request> {
        let reqs = self.app.received_requests().await.unwrap();
        reqs.into_iter().filter(|r| r.url.path() == GATE_PATH).collect()
    }

    /// Waits for `n` gate probe posts; their bodies.
    async fn probes_posted(&mut self, n: usize) -> Vec<Value> {
        for _ in 0..5_000 {
            if self.gate_posts().await.len() >= n {
                break;
            }
            real_ms(2).await;
        }
        let got = self.gate_posts().await;
        assert_eq!(got.len(), n);
        got.iter().map(|r| serde_json::from_slice(&r.body).unwrap()).collect()
    }

    fn probe_lines(&self) -> Vec<String> {
        let log = fixtures::logged();
        log.into_iter().filter(|l| l.starts_with("gsx: gate probe")).collect()
    }
}

#[tokio::test(start_paused = true)]
async fn parked_at_a_gate_gsx_is_asked_for_it_once_and_what_it_said_is_posted() {
    let mut r = probe_rig(ResponseTemplate::new(204), vec![not_found(), already_parked()]).await;
    r.pass(19).await;
    assert!(r.commands().is_empty(), "not before it held for 20 s");
    r.pass(3).await;
    let posted = r.probes_posted(1).await;
    let want = json!({
        "v": 1, "ver": env!("CARGO_PKG_VERSION"), "apt": "EHAM", "parkings": 284,
        "profile": "5335ed044181a3c6", "gate": "Gate H1", "ui": "H-Pier | Gate H1",
        "tries": [
            {"f": "uiGateName", "v": " Gate H1 ", "c": "not_found"},
            {"f": "uiGateName", "v": "Gate H1", "c": "already_parked"},
        ],
        "found": {"bgl": "GATE_H 1", "n": 1},
    });
    assert_eq!(posted[0], want);
    let req = &r.gate_posts().await[0];
    assert_eq!(req.headers.get("authorization").unwrap(), "Bearer snc_1");
    assert!(req.body.len() <= 4_096);
    // Only gate.select, never forced, at least 300 ms apart.
    let sent = r.commands();
    assert_eq!(sent.len(), 2);
    for c in &sent {
        assert_eq!(c["verb"], "gate.select");
        assert_eq!(c["args"].as_object().unwrap().len(), 2, "{c}");
        assert_eq!(c["args"]["force"], false);
    }
    // Never the EFB's result.
    assert_eq!(r.block().get("last"), None);
    let lines = r.probe_lines();
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(
        lines[0].contains("found bglName \"GATE_H 1\", number 1"),
        "{}",
        lines[0]
    );
    // Not again for this gate, also not on another socket.
    r.pass(30).await;
    r.close().await;
    r.accept_within(4).await;
    r.raw(Message::text(hello(true).to_string()));
    r.until("a block", |r| r.feed().is_some()).await;
    r.settle().await;
    r.pass(30).await;
    assert_eq!(r.commands().len(), 2);
    // Another gate is another probe.
    let mut snap = parked_at_h1();
    snap["handlerData"]["gate"]["uiGateName"] = json!(" Gate H2 ");
    snap["parking"] = json!("H-Pier | Gate H2 ");
    r.brain.lock().unwrap().answers = VecDeque::from([already_parked()]);
    r.send(&json!({"type":"patch","path":"/handlerData","value":snap["handlerData"]}))
        .await;
    r.send(&json!({"type":"patch","path":"/parking","value":snap["parking"]}))
        .await;
    r.pass(21).await;
    let posted = r.probes_posted(2).await;
    assert_eq!(posted[1]["gate"], "Gate H2");
    assert_eq!(r.commands().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn an_efb_command_during_the_probe_is_busy_and_runs_after_it() {
    // GSX does not answer the second try.
    let mut r = probe_rig(ResponseTemplate::new(204), vec![not_found(), Value::Null]).await;
    r.pass(20).await;
    r.until("the first try", |r| r.commands().len() == 1).await;
    real_ms(50).await;
    r.settle().await;
    assert_eq!(r.commands().len(), 1, "300 ms between two messages");
    advance(Duration::from_millis(400)).await;
    r.settle().await;
    r.until("the second try", |r| r.commands().len() == 2).await;
    r.cmd("c1", "gsx.gate", json!({"gate":"Gate H2"})).await;
    r.last_is("c1", false, Some("busy")).await;
    r.pass(4).await;
    let posted = r.probes_posted(1).await;
    let codes: Vec<&Value> = posted[0]["tries"].as_array().unwrap().iter().map(|t| &t["c"]).collect();
    assert_eq!(codes, ["not_found", "timeout"]);
    assert_eq!(posted[0]["found"], Value::Null);
    r.last_is("c1", false, Some("busy")).await;
    // After it the EFB is GSX's again.
    r.cmd("c2", "gsx.gate", json!({"gate":"Gate H2"})).await;
    r.last_is("c2", true, None).await;
    assert_eq!(r.commands()[2]["args"]["gate"], " Gate H2 ");
}

#[tokio::test(start_paused = true)]
async fn what_gsx_says_between_two_tries_can_stop_the_probe() {
    for (path, v) in [
        ("/state", json!(8)),
        ("/menuShown", json!(true)),
        ("/parking", json!(null)),
        ("/services", json!([{"id":"Boarding","stateRaw":4}])),
    ] {
        let mut r = probe_rig(ResponseTemplate::new(204), vec![not_found()]).await;
        r.brain.lock().unwrap().after_answer = Some(json!({"v":1,"type":"patch","path":path,"value":v}));
        r.pass(22).await;
        let posted = r.probes_posted(1).await;
        let tries = posted[0]["tries"].as_array().unwrap();
        assert_eq!(tries.len(), 1, "{path}");
        assert_eq!(r.commands().len(), 1, "{path}");
        let lines = r.probe_lines();
        assert!(lines[0].contains("; stopped: "), "{path}: {}", lines[0]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_menu_or_a_command_restarts_the_20_s() {
    let mut r = probe_rig(ResponseTemplate::new(204), vec![]).await;
    r.pass(15).await;
    r.send(&json!({"v":1,"type":"patch","path":"/menuShown","value":true}))
        .await;
    r.send(&json!({"v":1,"type":"patch","path":"/menuShown","value":false}))
        .await;
    r.pass(15).await;
    r.cmd("c1", "gsx.simbrief", json!({})).await;
    r.last_is("c1", true, None).await;
    r.brain.lock().unwrap().answers = VecDeque::from([already_parked()]);
    r.pass(15).await;
    assert_eq!(r.commands().len(), 1, "only the EFB's");
    r.pass(6).await;
    r.probes_posted(1).await;
    assert_eq!(r.commands().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn an_ok_stops_the_probe_at_once_and_says_so() {
    let h1 = json!({"uiName":"H-Pier | Gate H1 ","gate":"H1"});
    let mut r = probe_rig(ResponseTemplate::new(204), vec![took(h1), not_found()]).await;
    r.pass(22).await;
    let posted = r.probes_posted(1).await;
    assert_eq!(posted[0]["tries"], json!([{"f":"uiGateName","v":" Gate H1 ","c":"ok"}]));
    assert_eq!(posted[0]["found"], Value::Null);
    assert_eq!(r.commands().len(), 1);
    let lines = r.probe_lines();
    let ok = lines
        .iter()
        .find(|l| l.contains("GSX answered ok"))
        .expect("the ok in the log");
    assert!(ok.contains("prepared a gate"), "{ok}");
    assert!(
        ok.contains(r#"GSX took {"gate":"H1","uiName":"H-Pier | Gate H1 "}"#),
        "{ok}"
    );
    assert_eq!(r.block().get("last"), None);
}

#[tokio::test(start_paused = true)]
async fn a_404_stops_probing_for_the_run_and_reading_goes_on() {
    let mut r = probe_rig(ResponseTemplate::new(404), vec![already_parked(), already_parked()]).await;
    r.pass(22).await;
    r.probes_posted(1).await;
    real_ms(20).await;
    r.send(&json!({"type":"patch","path":"/parking","value":"H-Pier | Gate H2 "}))
        .await;
    let mut hd = fixtures::board().handler_data();
    hd["value"]["gate"]["uiGateName"] = json!(" Gate H2 ");
    r.send(&hd).await;
    r.pass(40).await;
    assert_eq!(r.commands().len(), 1, "no second probe");
    assert_eq!(r.gate_posts().await.len(), 1, "and no retry");
    assert_eq!(r.block()["gate"], "Gate H2", "still reading");
}

#[tokio::test(start_paused = true)]
async fn a_hello_forgets_what_gsx_said_of_the_aircraft_and_its_menu() {
    let mut r = probe_rig(ResponseTemplate::new(204), vec![already_parked()]).await;
    r.pass(10).await;
    // GSX starts over on the same socket; its new snapshot does not say
    // whether a menu is shown.
    r.brain.lock().unwrap().snapshot = Some(fixtures::board().snapshot_at(60_000));
    r.send(&hello(true)).await;
    r.until("a new subscription", |r| r.count("subscribe") == 2).await;
    r.settle().await;
    r.pass(30).await;
    assert!(r.commands().is_empty(), "{:?}", r.commands());
    r.send(&json!({"v":1,"type":"patch","path":"/menuShown","value":false}))
        .await;
    r.pass(21).await;
    r.probes_posted(1).await;
}

#[tokio::test(start_paused = true)]
async fn an_efb_command_that_waits_when_the_probe_is_due_runs_first() {
    let mut r = probe_rig(ResponseTemplate::new(204), vec![]).await;
    r.pass(19).await;
    r.cmd("c1", "gsx.simbrief", json!({})).await;
    advance(Duration::from_millis(1_500)).await;
    r.settle().await;
    r.last_is("c1", true, None).await;
    assert_eq!(r.commands()[0]["verb"], "command.run", "{:?}", r.commands());
    // The probe comes after it, 20 s later.
    r.brain.lock().unwrap().answers = VecDeque::from([already_parked()]);
    r.pass(21).await;
    r.probes_posted(1).await;
    let verbs: Vec<Value> = r.commands().iter().map(|c| c["verb"].clone()).collect();
    assert_eq!(verbs, ["command.run", "gate.select"]);
}

#[tokio::test(start_paused = true)]
async fn an_efb_command_between_two_tries_ends_the_probe_and_runs() {
    let mut r = probe_rig(ResponseTemplate::new(204), vec![not_found()]).await;
    r.pass(20).await;
    r.until("the first try", |r| r.commands().len() == 1).await;
    r.cmd("c1", "gsx.simbrief", json!({})).await;
    r.last_is("c1", true, None).await;
    let verbs: Vec<Value> = r.commands().iter().map(|c| c["verb"].clone()).collect();
    assert_eq!(verbs, ["gate.select", "command.run"]);
    let posted = r.probes_posted(1).await;
    assert_eq!(posted[0]["tries"].as_array().unwrap().len(), 1);
    let lines = r.probe_lines();
    assert!(lines[0].ends_with("stopped: an EFB command came"), "{}", lines[0]);
    // Not again for this gate.
    r.pass(30).await;
    assert_eq!(r.commands().len(), 2);
}
