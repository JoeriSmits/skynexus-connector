//! The EFB's writes to GSX. The relay delivers `{type:"cmd", id, verb,
//! args}` from the account's viewers; only the SkyNexus allowlist is
//! known, and each verb is translated here, never passed through to GSX:
//!
//! | SkyNexus verb  | Args            | GSX                                          |
//! |----------------|-----------------|----------------------------------------------|
//! | `gsx.gate`     | `{gate}` 1..24  | `gate.select {gate, force: false}`           |
//! | `gsx.simbrief` | none            | `command.run {command: "RELOAD_SIMBRIEF"}`   |
//! | `gsx.read`     | `{on}`          | nothing: the runner flips the read switch    |
//!
//! `gate.select` only prepares a gate. `force` is false so a gate the pilot
//! picked in GSX is not overridden, and services are never revoked. It gets
//! the name as GSX has it (padded), and on `not_found` once more trimmed.
//! GSX's own codes are passed on: `not_found`, `ambiguous`,
//! `already_parked`, `already_selected`, `services_active`,
//! `assigned_to_other`, `no_airport`, `bad_args`, `gsx_not_running`.
//! An ok whose result names another gate than the one asked for is
//! `wrong_gate`; the log then has the result's field names.
//! `RELOAD_SIMBRIEF` follows Any2GSX's client (`CommandRun`). Anything else, `gsx.service` and `gsx.push`
//! included, is ignored: SkyNexus does not call services or push back.

use serde_json::{json, Value};

use super::block::CmdResult;
use super::client::{CommandError, GsxClient};

/// The command was not run: GSX is not being read (switched off, not
/// running, or not `GSX_OK`).
pub const NOT_READING: &str = "not_reading";
/// The command was not run: another one was still waiting for GSX.
pub const BUSY: &str = "busy";
/// GSX did not answer in time.
pub const TIMEOUT: &str = "timeout";
/// The gate is not one of GSX's parkings for its airport; GSX was not asked.
pub const UNKNOWN_GATE: &str = "unknown_gate";

/// More than one gate has this name; GSX was not asked. GSX's own code too.
pub const AMBIGUOUS: &str = "ambiguous";
/// GSX said ok, but to another gate than the one asked for.
pub const WRONG_GATE: &str = "wrong_gate";
/// GSX's code for a gate it does not know by that name.
const NOT_FOUND: &str = "not_found";

const MAX_ID: usize = 32;
const MAX_GATE: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// Select this gate in GSX.
    Gate(String),
    /// Let GSX load the latest SimBrief plan.
    Simbrief,
    /// Read GSX or not, until the next ticket says otherwise.
    Read(bool),
}

impl Cmd {
    /// The SkyNexus verb, for the log.
    pub fn verb(&self) -> &'static str {
        match self {
            Cmd::Gate(_) => "gsx.gate",
            Cmd::Simbrief => "gsx.simbrief",
            Cmd::Read(_) => "gsx.read",
        }
    }
}

fn valid_id(id: &str) -> bool {
    (1..=MAX_ID).contains(&id.len()) && id.chars().all(|c| (' '..='~').contains(&c))
}

/// A `cmd` message the Connector knows, with its id; None for anything
/// else (other types, unknown verbs, bad ids or args).
pub fn parse_cmd(v: &Value) -> Option<(String, Cmd)> {
    if v.get("type")?.as_str()? != "cmd" {
        return None;
    }
    let id = v.get("id")?.as_str()?;
    if !valid_id(id) {
        return None;
    }
    let args = v.get("args");
    let cmd = match v.get("verb")?.as_str()? {
        "gsx.gate" => {
            let gate = args?.get("gate")?.as_str()?;
            let n = gate.encode_utf16().count();
            if gate.trim().is_empty() || n > MAX_GATE || gate.chars().any(char::is_control) {
                return None;
            }
            Cmd::Gate(gate.to_string())
        }
        "gsx.simbrief" => Cmd::Simbrief,
        "gsx.read" => Cmd::Read(args?.get("on")?.as_bool()?),
        _ => return None,
    };
    Some((id.to_string(), cmd))
}

/// A result the Connector decided itself (`not_reading`, `busy`).
pub fn refused(id: String, code: &str) -> CmdResult {
    CmdResult {
        id,
        ok: false,
        code: Some(code.to_string()),
    }
}

/// A `gsx.gate` must be exactly one of `shown` (the trimmed gate list the
/// block carries, [`super::block::parkings`]), else `Err(unknown_gate)`; a
/// name more than one of them has is `Err(ambiguous)`.
/// The gate GSX is asked for is its own, untrimmed name from `raw`
/// (GSX's parkings as it sent them). Other commands pass through.
pub fn resolve_gate(id: &str, cmd: Cmd, shown: Option<&[String]>, raw: &[String]) -> Result<Cmd, CmdResult> {
    let Cmd::Gate(gate) = cmd else { return Ok(cmd) };
    match shown.map_or(0, |n| n.iter().filter(|n| **n == gate).count()) {
        0 => return Err(refused(id.to_string(), UNKNOWN_GATE)),
        1 => {}
        _ => return Err(refused(id.to_string(), AMBIGUOUS)),
    }
    let original = raw.iter().find(|r| r.trim() == gate).cloned();
    Ok(Cmd::Gate(original.unwrap_or(gate)))
}

/// The GSX verb and args for a command; None for `Read`, which GSX never sees.
fn gsx_call(cmd: &Cmd) -> Option<(&'static str, Value)> {
    match cmd {
        Cmd::Gate(gate) => Some(("gate.select", json!({ "gate": gate, "force": false }))),
        Cmd::Simbrief => Some(("command.run", json!({ "command": "RELOAD_SIMBRIEF" }))),
        Cmd::Read(_) => None,
    }
}

/// Runs one command on GSX and waits for its result (3 s). A gate GSX does
/// not find is asked for once more by its trimmed name. GSX's own error code
/// is passed on; no answer in time is `timeout`, a GSX that stopped or a
/// socket that failed meanwhile `not_reading`. `Read` sends nothing and is ok.
pub async fn execute(client: &mut GsxClient, id: String, cmd: Cmd) -> CmdResult {
    let r = call(client, &id, &cmd).await;
    match &cmd {
        Cmd::Gate(gate) if gate.trim() != gate && r.code.as_deref() == Some(NOT_FOUND) => {
            call(client, &id, &Cmd::Gate(gate.trim().to_string())).await
        }
        _ => r,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Judged {
    Same,
    Other,
    /// The result names no gate.
    Unknown,
}

/// Whether the gate GSX's result names is the one asked for. GSX matches
/// what it gets as its own gate search does, so it may take another gate.
/// `uiName` may carry the area before the name ("Pier | Gate", or three
/// spaces as in GSX's `uiNameWithParkingSystem`). The short
/// `gate` ("H1" of "Gate H1") only counts when there is no fuller name.
fn judge(result: &Value, asked: &str) -> Judged {
    let asked = asked.trim();
    let payload = result.get("payload");
    let name = |k: &str| {
        let inner = payload.and_then(|p| p.get("gate")).and_then(|g| g.get(k));
        let v = inner.or(payload.and_then(|p| p.get(k)));
        v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
    };
    let (ui_gate, ui, short) = (name("uiGateName"), name("uiName"), name("gate"));
    let tail = |n: &str, t: &str, sep: &str| n.strip_suffix(t).is_some_and(|rest| rest.ends_with(sep));
    let full = [ui_gate, ui, short].contains(&Some(asked))
        || ui.is_some_and(|n| tail(n, asked, " | ") || tail(n, asked, "   "));
    let by_short = ui_gate.is_none() && ui.is_none() && short.is_some_and(|n| tail(asked, n, " "));
    match (ui_gate, ui, short) {
        (None, None, None) => Judged::Unknown,
        _ if full || by_short => Judged::Same,
        _ => Judged::Other,
    }
}

/// The field names of a result, for the log: no values.
fn fields(result: &Value) -> String {
    fn walk(v: &Value, at: &str, out: &mut Vec<String>) {
        let Some(m) = v.as_object() else { return };
        for (k, v) in m {
            let name = if at.is_empty() { k.clone() } else { format!("{at}.{k}") };
            walk(v, &name, out);
            out.push(name);
        }
    }
    let mut out = vec![];
    walk(result, "", &mut out);
    out.sort();
    out.truncate(40);
    out.join(" ")
}

async fn call(client: &mut GsxClient, id: &str, cmd: &Cmd) -> CmdResult {
    let ok = CmdResult {
        id: id.to_string(),
        ok: true,
        code: None,
    };
    let Some((verb, args)) = gsx_call(cmd) else {
        return ok;
    };
    match client.command(verb, args).await {
        Ok(r) if r.ok => {
            let Cmd::Gate(asked) = cmd else { return ok };
            match judge(&r.raw, asked) {
                Judged::Same => ok,
                Judged::Unknown => {
                    log::info!("gsx: the gate.select result names no gate ({})", fields(&r.raw));
                    ok
                }
                Judged::Other => {
                    log::info!("gsx: GSX took another gate than asked ({})", fields(&r.raw));
                    refused(id.to_string(), WRONG_GATE)
                }
            }
        }
        Ok(r) => {
            log::info!(
                "gsx: {} refused by GSX ({})",
                cmd.verb(),
                r.code.as_deref().unwrap_or("-")
            );
            CmdResult {
                ok: false,
                code: r.code,
                ..ok
            }
        }
        Err(e) => {
            log::info!("gsx: {} got no result ({e})", cmd.verb());
            let code = match e {
                CommandError::Timeout => TIMEOUT,
                CommandError::Stopped | CommandError::Closed | CommandError::Send(_) => NOT_READING,
            };
            refused(id.to_string(), code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixtures;
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    type ServerWs = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    const HELLO: &str = r#"{"v":1,"type":"hello","protocol":1,"engine":"couatl","gsxRunning":true}"#;

    fn cmd(verb: &str, args: Value) -> Value {
        json!({"type":"cmd","id":"c1","verb":verb,"args":args})
    }

    #[test]
    fn the_three_verbs_parse() {
        let gate = cmd("gsx.gate", json!({"gate":"Gate 14"}));
        assert_eq!(parse_cmd(&gate), Some(("c1".into(), Cmd::Gate("Gate 14".into()))));
        let sb = cmd("gsx.simbrief", json!({}));
        assert_eq!(parse_cmd(&sb), Some(("c1".into(), Cmd::Simbrief)));
        let off = cmd("gsx.read", json!({"on":false}));
        assert_eq!(parse_cmd(&off), Some(("c1".into(), Cmd::Read(false))));
    }

    #[test]
    fn services_pushback_and_strangers_are_ignored() {
        let svc = cmd("gsx.service", json!({"service":"Boarding"}));
        assert_eq!(parse_cmd(&svc), None);
        assert_eq!(parse_cmd(&cmd("gsx.push", json!({}))), None);
        assert_eq!(parse_cmd(&cmd("gate.select", json!({"gate":"A"}))), None);
        let frame = json!({"type":"status","id":"c1","verb":"gsx.simbrief"});
        assert_eq!(parse_cmd(&frame), None);
    }

    #[test]
    fn bad_ids_and_args_are_ignored() {
        let with_id = |id: Value| json!({"type":"cmd","id":id,"verb":"gsx.simbrief"});
        assert!(parse_cmd(&with_id(json!("x".repeat(32)))).is_some());
        for id in [json!(""), json!("x".repeat(33)), json!("caf\u{e9}"), json!(7)] {
            assert_eq!(parse_cmd(&with_id(id.clone())), None, "{id}");
        }
        let gate = |g: Value| cmd("gsx.gate", json!({ "gate": g }));
        assert!(parse_cmd(&gate(json!("G".repeat(24)))).is_some());
        for g in [json!(""), json!("  "), json!("G".repeat(25)), json!("A\n1"), json!(14)] {
            assert_eq!(parse_cmd(&gate(g.clone())), None, "{g}");
        }
        assert_eq!(parse_cmd(&cmd("gsx.gate", json!({}))), None);
        assert_eq!(parse_cmd(&cmd("gsx.read", json!({"on":"yes"}))), None);
        assert_eq!(parse_cmd(&json!({"type":"cmd","id":"c","verb":"gsx.read"})), None);
    }

    #[test]
    fn only_a_gate_on_the_list_is_selected() {
        let names = ["D 7".to_string(), "D 8".to_string()];
        let gate = |g: &str| Cmd::Gate(g.into());
        let ok = resolve_gate("c1", gate("D 8"), Some(&names), &names);
        assert_eq!(ok, Ok(gate("D 8")));
        let unknown = Err(refused("c1".into(), UNKNOWN_GATE));
        for g in ["d 8", "D8", "D 8 ", "Gate 14"] {
            assert_eq!(resolve_gate("c1", gate(g), Some(&names), &names), unknown, "{g}");
        }
        assert_eq!(resolve_gate("c1", gate("D 8"), None, &[]), unknown, "no list yet");
        assert_eq!(resolve_gate("c1", Cmd::Simbrief, None, &[]), Ok(Cmd::Simbrief));
    }

    #[test]
    fn a_padded_gsx_name_is_matched_trimmed_and_sent_as_gsx_has_it() {
        let shown = ["D 7".to_string(), "D 8".to_string()];
        let raw = [" D 7 ".to_string(), "D 8".to_string()];
        let got = resolve_gate("c1", Cmd::Gate("D 7".into()), Some(&shown), &raw);
        assert_eq!(got, Ok(Cmd::Gate(" D 7 ".into())));
        let got = resolve_gate("c1", Cmd::Gate("D 8".into()), Some(&shown), &raw);
        assert_eq!(got, Ok(Cmd::Gate("D 8".into())));
    }

    #[test]
    fn a_name_two_gates_have_is_ambiguous() {
        let raw = [" Gate 1 ", "Gate 1 ", " Parking 1 "].map(String::from);
        let shown = ["Gate 1", "Gate 1", "Parking 1"].map(String::from);
        let ask = |g: &str| resolve_gate("c1", Cmd::Gate(g.into()), Some(&shown), &raw);
        assert_eq!(ask("Gate 1"), Err(refused("c1".into(), "ambiguous")));
        assert_eq!(ask("Parking 1"), Ok(Cmd::Gate(" Parking 1 ".into())));
    }

    /// A GSX that answers each command with the next of `answers` (then the
    /// last one again; none at all means never), and what it got.
    async fn gsx(answers: Vec<Value>) -> (u16, Arc<Mutex<Vec<Value>>>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let mut ws: ServerWs = tokio_tungstenite::accept_async(s).await.unwrap();
            ws.send(Message::text(HELLO)).await.unwrap();
            while let Some(Ok(m)) = ws.next().await {
                let Message::Text(t) = m else { continue };
                let v: Value = serde_json::from_str(&t).unwrap();
                let n = g.lock().unwrap().len();
                g.lock().unwrap().push(v.clone());
                if let Some(mut a) = answers.get(n).or(answers.last()).cloned() {
                    a["id"] = v["id"].clone();
                    ws.send(Message::text(a.to_string())).await.unwrap();
                }
            }
        });
        (port, got)
    }

    fn no(code: &str) -> Value {
        json!({"type":"result","ok":false,"error":{"code":code,"message":"m"}})
    }

    fn args(got: &Mutex<Vec<Value>>) -> Vec<Value> {
        got.lock().unwrap().iter().map(|v| v["args"].clone()).collect()
    }

    async fn client(port: u16) -> GsxClient {
        GsxClient::connect(port).await.unwrap_or_else(|_| panic!("refused")).0
    }

    fn ok() -> Value {
        json!({"type":"result","ok":true})
    }

    async fn run(answers: Vec<Value>, cmd: Cmd) -> (CmdResult, Arc<Mutex<Vec<Value>>>) {
        let (port, got) = gsx(answers).await;
        let mut c = client(port).await;
        (execute(&mut c, "c1".into(), cmd).await, got)
    }

    fn done() -> CmdResult {
        CmdResult {
            id: "c1".into(),
            ok: true,
            code: None,
        }
    }

    #[tokio::test]
    async fn a_gate_selects_that_gate_as_gsx_has_it() {
        fixtures::limit(async {
            let (r, got) = run(vec![ok()], Cmd::Gate(" Gate H1 ".into())).await;
            assert_eq!(r, done());
            assert_eq!(got.lock().unwrap()[0]["verb"], "gate.select");
            // Exactly these: never a revokeServices.
            assert_eq!(args(&got), [json!({"gate":" Gate H1 ","force":false})]);
        })
        .await;
    }

    #[tokio::test]
    async fn a_gate_not_found_is_asked_for_once_more_trimmed() {
        fixtures::limit(async {
            let (r, got) = run(vec![no("not_found"), ok()], Cmd::Gate(" Gate H1 ".into())).await;
            assert_eq!(r, done());
            let want = [" Gate H1 ", "Gate H1"].map(|g| json!({"gate":g,"force":false}));
            assert_eq!(args(&got), want);
            let (r, got) = run(vec![no("not_found")], Cmd::Gate(" Gate H1 ".into())).await;
            assert_eq!(r, refused("c1".into(), "not_found"));
            assert_eq!(args(&got).len(), 2, "once more, not for ever");
            let (r, got) = run(vec![no("not_found"), no("ambiguous")], Cmd::Gate(" Gate 16 ".into())).await;
            assert_eq!(r, refused("c1".into(), "ambiguous"));
            assert_eq!(args(&got).len(), 2);
            let (_, got) = run(vec![no("not_found")], Cmd::Gate("Gate H1".into())).await;
            assert_eq!(args(&got).len(), 1, "trimmed already");
        })
        .await;
    }

    /// GSX's ok with the gate it took, as its result carries it.
    fn took(gate: Value) -> Value {
        json!({"v":1,"type":"result","ok":true,
            "payload":{"code":"ok","status":"prepared","gate":gate,"warnings":[]}})
    }

    #[test]
    fn the_gate_gsx_took_is_compared_by_whichever_name_is_there() {
        let same = [
            json!({"uiName":"H-Pier | Gate H1 ","gate":"H1","number":1,"bglName":"x"}),
            json!({"uiName":"Gate H1","gate":"H1"}),
            json!({"uiName":" Gate H1 "}),
            json!({"uiGateName":" Gate H1 "}),
            json!({"uiGateName":"Gate H1","uiName":"something else"}),
            json!({"gate":"Gate H1"}),
            json!({"gate":"H1"}),
        ];
        for g in same {
            assert_eq!(judge(&took(g.clone()), " Gate H1 "), Judged::Same, "{g}");
        }
        let other = [
            json!({"uiName":"H-Pier | Gate H2 ","gate":"H2"}),
            json!({"uiName":"H-Pier | Gate H12 "}),
            json!({"uiName":"Gate H1 | Gate H2"}),
            json!({"uiName":"H-Pier | Cargo Gate H1 "}),
            json!({"uiName":"NorthGate H1"}),
            json!({"uiGateName":" Gate H2 "}),
            json!({"gate":"H2"}),
            json!({"gate":"Gate H2"}),
            // The short name alone is the same, the full one is not.
            json!({"uiName":"Parking H1","gate":"H1"}),
            json!({"uiName":"North | Parking H1 ","gate":"H1"}),
            json!({"uiName":"H1"}),
        ];
        for g in other {
            assert_eq!(judge(&took(g.clone()), "Gate H1"), Judged::Other, "{g}");
        }
        let silent = [
            took(json!({"number":1,"bglName":"x"})),
            took(json!({"uiName":"","gate":" ","uiGateName":7})),
            took(json!(null)),
            json!({"type":"result","ok":true,"payload":{"code":"ok"}}),
            json!({"type":"result","ok":true}),
            json!({"type":"result","ok":true,"payload":"ok"}),
        ];
        for v in silent {
            assert_eq!(judge(&v, "Gate H1"), Judged::Unknown, "{v}");
        }
        // The names one level up, in case.
        let flat = |g: Value| json!({"type":"result","ok":true,"payload":g});
        assert_eq!(judge(&flat(json!({"gate":" Gate H1 "})), "Gate H1"), Judged::Same);
        assert_eq!(judge(&flat(json!({"uiGateName":"Gate H2"})), "Gate H1"), Judged::Other);
    }

    #[test]
    fn every_recorded_gate_is_told_from_the_others_by_its_ui_name() {
        let hd = fixtures::board().handler_data();
        let list = hd["value"]["airport"]["parkings"].as_array().unwrap().clone();
        let name = |p: &Value, k: &str| p[k].as_str().unwrap().to_string();
        let named: Vec<&Value> = list.iter().filter(|p| p["uiName"].is_string()).collect();
        assert!(named.len() > 200, "{}", named.len());
        for p in named {
            let result = took(json!({"uiName": p["uiName"]}));
            for q in list.iter().step_by(7).chain([p]) {
                let same = name(p, "uiGateName").trim() == name(q, "uiGateName").trim();
                let want = if same { Judged::Same } else { Judged::Other };
                assert_eq!(judge(&result, &name(q, "uiGateName")), want, "{p} {q}");
            }
        }
    }

    #[test]
    fn the_log_has_field_names_of_the_result_only() {
        let v = took(json!({"uiName":"H-Pier | Gate H2 ","gate":"H2","number":2}));
        let f = fields(&v);
        for want in ["payload.gate.uiName", "payload.gate.number", "payload.status"] {
            assert!(f.split(' ').any(|x| x == want), "{f}");
        }
        assert!(
            !f.contains("H2") && !f.contains("Pier") && !f.contains("prepared"),
            "{f}"
        );
    }

    #[tokio::test]
    async fn a_gate_that_is_not_the_one_asked_for_is_wrong_gate() {
        fixtures::limit(async {
            let h = |n: u8| took(json!({"uiName":format!("H-Pier | Gate H{n} "),"gate":format!("H{n}")}));
            let ask = || Cmd::Gate(" Gate H1 ".into());
            let (r, _) = run(vec![h(1)], ask()).await;
            assert_eq!(r, done());
            let (r, got) = run(vec![h(2)], ask()).await;
            assert_eq!(r, refused("c1".into(), "wrong_gate"));
            assert_eq!(args(&got).len(), 1, "and it is not asked for again");
            let (r, _) = run(vec![ok()], ask()).await;
            assert_eq!(r, done(), "without a name there is nothing to judge");
            let (r, _) = run(vec![took(json!({"uiName":"H-Pier   Gate H1 "}))], ask()).await;
            assert_eq!(r, done(), "the three-space form names the same gate");
            // The trimmed retry is judged the same way.
            let (r, got) = run(vec![no("not_found"), h(1)], ask()).await;
            assert_eq!((r, args(&got).len()), (done(), 2));
            let (r, got) = run(vec![no("not_found"), h(2)], ask()).await;
            assert_eq!((r, args(&got).len()), (refused("c1".into(), "wrong_gate"), 2));
        })
        .await;
    }

    #[tokio::test]
    async fn the_other_gate_codes_are_passed_on_without_a_retry() {
        fixtures::limit(async {
            for code in [
                "ambiguous",
                "already_parked",
                "already_selected",
                "services_active",
                "assigned_to_other",
                "no_airport",
                "bad_args",
                "gsx_not_running",
            ] {
                let (r, got) = run(vec![no(code)], Cmd::Gate(" Gate H1 ".into())).await;
                assert_eq!(r, refused("c1".into(), code));
                assert_eq!(args(&got).len(), 1, "{code}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn simbrief_runs_reload_simbrief() {
        fixtures::limit(async {
            let (r, got) = run(vec![ok()], Cmd::Simbrief).await;
            assert_eq!(r, done());
            assert_eq!(got.lock().unwrap()[0]["verb"], "command.run");
            assert_eq!(args(&got), [json!({"command":"RELOAD_SIMBRIEF"})]);
            let (r, got) = run(vec![no("not_found")], Cmd::Simbrief).await;
            assert_eq!(r, refused("c1".into(), "not_found"));
            assert_eq!(args(&got).len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn no_result_in_time_is_timeout() {
        fixtures::limit(async {
            let (port, _got) = gsx(vec![]).await;
            let mut c = client(port).await;
            c.set_result_timeout(Duration::from_millis(100));
            let r = execute(&mut c, "c4".into(), Cmd::Simbrief).await;
            assert_eq!(r, refused("c4".into(), TIMEOUT));
        })
        .await;
    }

    #[tokio::test]
    async fn read_sends_nothing_to_gsx() {
        fixtures::limit(async {
            let (r, got) = run(vec![ok()], Cmd::Read(true)).await;
            assert!(r.ok);
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(got.lock().unwrap().is_empty());
        })
        .await;
    }
}
