//! The real program with `--gsx-gate-test`, in a home of its own. The
//! scenarios against a fake GSX run at the shipping speed (up to 80 s each,
//! all at once) and only when asked for:
//! `cargo test --test gsx_gate_test -- --include-ignored`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Home(PathBuf);

impl Home {
    fn new(name: &str, port: u16) -> Home {
        let dir = std::env::temp_dir().join(format!("snx-gate-bin-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Virtuali")).unwrap();
        std::fs::write(
            dir.join("Virtuali").join("CouatlAddons.ini"),
            format!("[couatl]\nremote_server_port={port}\n"),
        )
        .unwrap();
        Home(dir)
    }

    fn logs(&self) -> PathBuf {
        let id = "nl.skynexus.connector";
        if cfg!(windows) {
            self.0.join(id).join("logs")
        } else if cfg!(target_os = "macos") {
            self.0.join("Library/Logs").join(id)
        } else {
            self.0.join(".local/share").join(id).join("logs")
        }
    }

    fn report(&self) -> String {
        std::fs::read_to_string(self.0.join("report.txt")).unwrap_or_default()
    }

    fn start(&self, args: &[&str]) -> Child {
        Command::new(env!("CARGO_BIN_EXE_skynexus-connector"))
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("APPDATA", &self.0)
            .env("LOCALAPPDATA", &self.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn closed_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn wait(mut child: Child, secs: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if child.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

/// The log of the tray app that runs meanwhile.
fn big_log(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let log = dir.join("connector.log");
    std::fs::write(&log, vec![b'x'; 6 * 1024 * 1024]).unwrap();
    log
}

/// Neither the log nor the marker of the tray app's run is written, rotated
/// or removed: not by a run that ends, fails, or is killed.
#[test]
fn the_log_and_the_marker_of_the_tray_app_are_not_touched() {
    let marker = "0.1.8 2026-11-30T20:40:52Z\n";
    for with_marker in [true, false] {
        let home = Home::new(if with_marker { "log" } else { "log2" }, closed_port());
        let log = big_log(&home.logs());
        let path = home.logs().join("running.txt");
        if with_marker {
            std::fs::write(&path, marker).unwrap();
        }
        assert!(wait(home.start(&["--gsx-gate-test", "report.txt"]), 30));
        assert!(home.report().contains("MISSING: nothing answers"), "{}", home.report());
        // A file that cannot be written: both end with an error.
        assert!(wait(home.start(&["--gsx-gate-test", "no/such/folder/x.txt"]), 30));
        assert!(wait(home.start(&["--gsx-record", "no/such/folder/x.jsonl"]), 30));
        let mut record = home.start(&["--gsx-record", "record.jsonl"]);
        std::thread::sleep(Duration::from_millis(1_500));
        let _ = record.kill();
        let _ = record.wait();
        let mut names: Vec<_> = std::fs::read_dir(home.logs())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        let want: &[&str] = if with_marker {
            &["connector.log", "running.txt"]
        } else {
            &["connector.log"]
        };
        assert_eq!(names, want);
        assert_eq!(std::fs::metadata(log).unwrap().len(), 6 * 1024 * 1024, "not written to");
        if with_marker {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), marker);
        }
    }
}

#[cfg(unix)]
mod scenarios {
    use std::sync::{Arc, Mutex};

    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    /// What the fake GSX says when; ms after the moment.
    #[derive(Clone)]
    struct Fake {
        state: i64,
        shown: bool,
        /// After the state.
        at_state: Vec<(u64, Value)>,
        parking: &'static str,
        /// When so many gates were asked for.
        at_gate: Vec<(usize, u64, Value)>,
        at_open: Vec<(u64, Value)>,
        /// The first gate with the menu open gets its ok after so long.
        late_ok: Option<u64>,
        drop_in_menu: bool,
    }

    fn fake() -> Fake {
        Fake {
            state: 5,
            shown: false,
            at_state: vec![],
            parking: "H-Pier | Gate H1 ",
            at_gate: vec![],
            at_open: vec![],
            late_ok: None,
            drop_in_menu: false,
        }
    }

    fn patch(k: &str, v: Value) -> Value {
        json!({"type":"patch","path":format!("/{k}"),"value":v})
    }

    fn menu(title: &str, entries: &[&str]) -> Value {
        patch("menu", json!({"title":title,"subtitle":"","entries":entries}))
    }

    type Got = Arc<Mutex<Vec<(Instant, Value)>>>;

    async fn serve(f: Fake) -> (u16, Got) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let got = Got::default();
        let g = got.clone();
        tokio::spawn(async move {
            let (c, _) = l.accept().await.unwrap();
            let (mut sink, mut stream) = tokio_tungstenite::accept_async(c).await.unwrap().split();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
            let writer = tokio::spawn(async move {
                while let Some(v) = rx.recv().await {
                    let _ = sink.send(Message::text(v.to_string())).await;
                }
            });
            let send = |ms: u64, v: Value| {
                let tx = tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    let _ = tx.send(v);
                });
            };
            let _ = tx.send(json!({"type":"hello","protocol":1,"gsxRunning":true,"capabilities":["gate"]}));
            let gate =
                |n: u32| json!({"uiGateName":format!(" Gate H{n} "),"uiName":format!("H-Pier | Gate H{n} "),"index":n});
            let list: Vec<Value> = (1..=12).map(gate).collect();
            let (mut gates, mut open, mut in_menu) = (0, false, 0);
            while let Some(Ok(m)) = stream.next().await {
                let Message::Text(t) = m else { continue };
                let v: Value = serde_json::from_str(&t).unwrap();
                g.lock().unwrap().push((Instant::now(), v.clone()));
                let ok = json!({"type":"result","id":v["id"],"ok":true});
                match v["verb"].as_str().unwrap_or("") {
                    "state.get" => {
                        let _ = tx.send(ok);
                        let _ = tx.send(
                            json!({"type":"snapshot","state":f.state,"parking":f.parking,"menuShown":f.shown,
                        "services":[{"id":"Boarding","stateRaw":1}],
                        "handlerData":{"airport":{"icao":"EHAM","parkings":list},"gate":list[0]}}),
                        );
                        f.at_state.iter().for_each(|(d, m)| send(*d, m.clone()));
                    }
                    "menu.open" | "menu.close" => {
                        open = v["verb"] == "menu.open";
                        let _ = tx.send(ok);
                        let _ = tx.send(patch("menuShown", json!(open)));
                        let _ = tx.send(if open {
                            menu("Activate Services", &["Boarding"])
                        } else {
                            menu("", &[])
                        });
                        if open {
                            f.at_open.iter().for_each(|(d, m)| send(*d, m.clone()));
                        }
                    }
                    "gate.select" => {
                        gates += 1;
                        in_menu += usize::from(open);
                        if open && f.drop_in_menu {
                            writer.abort();
                            return;
                        }
                        match f.late_ok.filter(|_| open) {
                            Some(d) if in_menu == 1 => send(d, ok),
                            Some(_) => {}
                            None => {
                                let e = json!({"code":"not_found","message":"no"});
                                let _ = tx.send(json!({"type":"result","id":v["id"],"ok":false,"error":e}));
                            }
                        }
                        let due = f.at_gate.iter().filter(|(n, ..)| *n == gates);
                        due.for_each(|(_, d, m)| send(*d, m.clone()));
                    }
                    _ => {
                        let _ = tx.send(ok);
                    }
                }
            }
        });
        (port, got)
    }

    struct Run {
        text: String,
        verbs: Vec<String>,
        took: Duration,
    }

    impl Run {
        fn gates(&self) -> usize {
            self.times("gate.select")
        }

        fn times(&self, verb: &str) -> usize {
            self.verbs.iter().filter(|v| *v == verb).count()
        }
    }

    /// Runs the program against this GSX. `int`: Ctrl+C so many ms after the
    /// first gate with the menu open, or once it watches.
    async fn run(name: &str, f: Fake, watch: bool, int: Option<u64>) -> Run {
        let (port, got) = serve(f).await;
        let home = Home::new(name, port);
        let marker = home.logs().join("running.txt");
        std::fs::create_dir_all(home.logs()).unwrap();
        std::fs::write(&marker, "of the tray app").unwrap();
        let started = Instant::now();
        let mut args = vec!["--gsx-gate-test", "report.txt"];
        args.extend(watch.then_some("--watch"));
        let mut child = home.start(&args);
        let mut sent = false;
        let done = loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if child.try_wait().unwrap().is_some() {
                break true;
            }
            if started.elapsed() > Duration::from_secs(120) {
                break false;
            }
            let opened = {
                let got = got.lock().unwrap();
                let at = got.iter().position(|(_, v)| v["verb"] == "menu.open");
                at.and_then(|i| got.get(i + 1)).map(|(t, _)| *t)
            };
            let after = opened
                .zip(int)
                .is_some_and(|(t, ms)| t.elapsed() >= Duration::from_millis(ms));
            let watches = home.report().contains("watching: pick");
            if !sent && (after || (watches && int.is_none())) {
                sent = true;
                // Only this child.
                let pid = child.id().to_string();
                assert!(Command::new("kill").args(["-INT", &pid]).status().unwrap().success());
            }
        };
        if !done {
            let _ = child.kill();
            let _ = child.wait();
        }
        let text = home.report();
        assert!(done, "it did not end\n{text}");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "of the tray app");
        assert_eq!(std::fs::read_dir(home.logs()).unwrap().count(), 1, "no log either");
        let got = got.lock().unwrap();
        for w in got.windows(2) {
            assert!(w[1].0 - w[0].0 >= Duration::from_millis(250), "too close\n{text}");
        }
        let mut verbs = vec![];
        for (_, v) in got.iter() {
            let verb = v["verb"].as_str().unwrap_or("subscribe").to_string();
            assert!(["subscribe", "state.get", "gate.select", "menu.open", "menu.close"].contains(&verb.as_str()));
            if verb == "gate.select" {
                assert_eq!(v["args"]["force"], false);
                assert_eq!(v["args"].as_object().unwrap().len(), 2);
            }
            verbs.push(verb);
        }
        Run {
            text,
            verbs,
            took: started.elapsed(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "runs for a minute"]
    async fn the_program_against_a_fake_gsx() {
        let shown = |on: bool| patch("menuShown", json!(on));
        let with = |change: &dyn Fn(&mut Fake)| {
            let mut f = fake();
            change(&mut f);
            f
        };
        let parked = run("parked", fake(), true, None);
        let state6 = run("state6", with(&|f| f.state = 6), true, None);
        let state8 = run("state8", with(&|f| f.state = 8), false, None);
        let push = with(&|f| f.at_gate = vec![(4, 0, patch("state", json!(6)))]);
        let push = run("push", push, false, None);
        let planned = with(&|f| (f.state, f.parking) = (3, "H-Pier | Gate H2 "));
        let planned = run("planned", planned, false, None);
        let late = with(&|f| f.late_ok = Some(250));
        let late = run("late", late, true, Some(60));
        let pilot = with(&|f| {
            let question = menu("Request FollowMe?", &["Yes", "No"]);
            f.at_open = vec![(3_500, shown(false)), (3_600, shown(true)), (3_601, question)]
        });
        let pilot = run("pilot", pilot, false, None);
        let silent = with(&|f| f.at_open = vec![(3_500, menu("Request FollowMe?", &["Yes", "No"]))]);
        let silent = run("silent", silent, false, None);
        let redraw = with(&|f| {
            let one = |t: u64| {
                let own = menu("Activate Services", &["Boarding"]);
                [
                    (t, shown(false)),
                    (t + 9, menu("", &[])),
                    (t + 10, shown(true)),
                    (t + 63, own),
                ]
            };
            f.at_open = [2_600, 3_300, 4_500].into_iter().flat_map(one).collect();
        });
        let redraw = run("redraw", redraw, false, None);
        // The pilot picks a gate in a menu of his own.
        let pick = |at: usize| {
            with(&move |f| {
                let question = menu("Select Position", &["A", "B"]);
                f.at_gate = vec![
                    (at, 20, patch("menuShown", json!(true))),
                    (at, 25, question),
                    (at, 160, patch("menuShown", json!(false))),
                    (at, 165, menu("", &[])),
                ];
            })
        };
        let pick1 = run("pick1", pick(3), true, None);
        let pick3 = run("pick3", pick(2 * 13 + 3), false, None);
        // A question that is drawn anew all the time.
        let redraws = with(&|f| {
            f.shown = true;
            f.at_state = (0..40)
                .flat_map(|k| [(k * 200, shown(false)), (k * 200 + 60, shown(true))])
                .collect();
        });
        let overredraw = run("overredraw", redraws, false, None);
        // A question takes the place of the test's menu, then Ctrl+C.
        let lostint = with(&|f| f.at_open = vec![(2_060, menu("Request FollowMe?", &["Yes", "No"]))]);
        let lostint = run("lostint", lostint, true, Some(250));
        let drop = run("drop", with(&|f| f.drop_in_menu = true), false, None);
        let (
            parked,
            state6,
            state8,
            push,
            planned,
            late,
            pilot,
            drop,
            silent,
            redraw,
            pick1,
            pick3,
            overredraw,
            lostint,
        ) = tokio::join!(
            parked, state6, state8, push, planned, late, pilot, drop, silent, redraw, pick1, pick3, overredraw, lostint
        );

        let n = parked.gates() / 3;
        assert!(n > 10 && parked.gates() == 3 * n, "{}", parked.text);
        assert_eq!((parked.times("menu.open"), parked.times("menu.close")), (1, 1));
        assert!(parked.took < Duration::from_secs(90), "{:?}", parked.took);
        assert!(
            parked.text.contains("watching: pick") && parked.text.contains("stopped by you"),
            "{}",
            parked.text
        );
        for r in [&state6, &state8, &planned] {
            assert_eq!(r.verbs, ["subscribe", "state.get"], "{}", r.text);
            assert!(r.text.contains("NOT PARKED"), "{}", r.text);
        }
        assert!(state6.text.contains("watching: pick"), "{}", state6.text);
        assert_eq!((push.gates(), push.times("menu.open")), (4, 0), "{}", push.text);
        assert_eq!((late.gates(), late.times("menu.close")), (n + 1, 1), "{}", late.text);
        assert!(late.text.trim_end().ends_with("BEFORE YOU GO ON."), "{}", late.text);
        assert_eq!(
            (pilot.times("menu.open"), pilot.times("menu.close")),
            (1, 0),
            "{}",
            pilot.text
        );
        assert_eq!(n, 13, "{}", parked.text);
        assert_eq!((pick1.gates(), pick1.times("menu.open")), (3, 0), "{}", pick1.text);
        assert!(pick1.text.contains("watching: pick"), "{}", pick1.text);
        let of = |r: &Run| (r.gates(), r.times("menu.open"), r.times("menu.close"));
        assert_eq!(of(&pick3), (2 * n + 3, 1, 1), "{}", pick3.text);
        assert_eq!(of(&overredraw), (0, 0, 0), "{}", overredraw.text);
        assert_eq!(of(&lostint), (n + 1, 1, 0), "{}", lostint.text);
        for r in [&lostint, &pilot, &silent] {
            assert!(r.text.contains("A GSX MENU IS STILL OPEN"), "{}", r.text);
        }
        assert!(lostint.text.contains("stopped by you"), "{}", lostint.text);
        assert!(silent.gates() > n && silent.gates() < 2 * n, "{}", silent.text);
        assert_eq!(silent.times("menu.close"), 0, "{}", silent.text);
        assert_eq!(
            (redraw.gates(), redraw.times("menu.close")),
            (3 * n, 1),
            "{}",
            redraw.text
        );
        assert!(!redraw.text.contains("menu of the test is gone"), "{}", redraw.text);
        assert!(pilot.gates() > n && pilot.gates() < 2 * n, "{}", pilot.text);
        assert_eq!((drop.gates(), drop.times("menu.close")), (n + 1, 0), "{}", drop.text);
        assert!(drop.text.contains("THE GSX MENU MAY STILL BE OPEN"), "{}", drop.text);
        for (name, r) in [
            ("parked", &parked),
            ("state6", &state6),
            ("state8", &state8),
            ("push", &push),
            ("planned", &planned),
            ("late", &late),
            ("pilot", &pilot),
            ("drop", &drop),
            ("silent", &silent),
            ("redraw", &redraw),
            ("pick1", &pick1),
            ("pick3", &pick3),
            ("overredraw", &overredraw),
            ("lostint", &lostint),
        ] {
            let last = r.text.trim_end().lines().last().unwrap_or("");
            println!(
                "{name}: {:.0} s, {} gates, {} open, {} close; {}",
                r.took.as_secs_f32(),
                r.gates(),
                r.times("menu.open"),
                r.times("menu.close"),
                last.trim()
            );
        }
    }
}
