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
//! picked in GSX is not overridden, and services are never revoked. GSX is
//! asked by one identifier of the gate after the other ([`plan`]), the next
//! only when it did not find the one before (`not_found`): `uiGateName` as
//! GSX has it (padded) and trimmed, `uiName` the same two ways, `bglName` or,
//! when GSX does not say one, that of the airport's profile ([`BglList`]),
//! `number`, a BGL name derived from `uiGateName` ([`Spaced`]) when the
//! profile says nothing of the gate and does not have that name already, and
//! last the digits of `uiGateName` as a number. An
//! identifier that GSX could take for another parking too is
//! left out. GSX's own codes are passed on: `not_found`, `ambiguous`,
//! `already_parked`, `already_selected`, `services_active`,
//! `assigned_to_other`, `no_airport`, `bad_args`, `gsx_not_running`.
//! An ok whose result names another gate than the one asked for is
//! `wrong_gate`, whatever it was asked by. Every try is in the local log,
//! with its value and GSX's answer.
//! `RELOAD_SIMBRIEF` follows Any2GSX's client (`CommandRun`). Anything else, `gsx.service` and `gsx.push`
//! included, is ignored: SkyNexus does not call services or push back.

use serde_json::{json, Value};

use super::bgl::{BglList, Says};
use super::block::CmdResult;
use super::client::{CommandError, CommandResult, GsxClient};
use super::msg::Parking;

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
/// GSX's code for a gate that is prepared already. Also ours, where the pilot
/// chooses one in GSX and it is not asked ([`super::hands`]).
pub const ALREADY_SELECTED: &str = "already_selected";
/// GSX said ok, but to another gate than the one asked for.
pub const WRONG_GATE: &str = "wrong_gate";
/// The field of a BGL name that nothing said, [`Spaced`].
const BGL_DERIVED: &str = "bglName from uiGateName";
/// The field of a BGL name that the airport's profile says ([`BglList`]).
const BGL_LISTED: &str = "bglName from customizedParkings";
/// The number in `uiGateName`, sent as a number: GSX knows a parking by its
/// number when it does not say it (seen at LPPT: `number` null, 116 found).
const DIGITS: &str = "the digits of uiGateName";
const RELOAD_SIMBRIEF: &str = "RELOAD_SIMBRIEF";
/// GSX's code for a gate it does not know by that name.
pub const NOT_FOUND: &str = "not_found";

const MAX_ID: usize = 32;
const MAX_GATE: usize = 24;
/// Why a field of a parking is not used.
const ABSENT: &str = "absent";
const NOT_UNIQUE: &str = "not unique";
/// The most of a value, and of the gate in a result, that goes in the log.
pub const LOG_VALUE: usize = 80;
pub const LOG_GATE: usize = 300;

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

/// One way to ask GSX for a gate: a field of its parking, and the value as it
/// is sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Try {
    pub field: &'static str,
    pub value: Value,
}

/// How GSX is asked for a gate: in this order, and which fields are not used
/// and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub tries: Vec<Try>,
    pub unused: Vec<(&'static str, &'static str)>,
}

impl Plan {
    fn add(&mut self, field: &'static str, value: Value) {
        if !self.tries.iter().any(|t| t.value == value) {
            self.tries.push(Try { field, value });
        }
    }

    /// What is not used and why, for the log.
    pub fn unused_text(&self) -> String {
        let of = |(f, why): &(&str, &str)| format!("; {f} {why}");
        self.unused.iter().map(of).collect()
    }
}

/// The ways to ask GSX for `gate`, which must be exactly one of `shown` (the
/// trimmed gate list the block carries, [`super::block::parkings`]): none of
/// them is `Err(unknown_gate)`, more than one `Err(ambiguous)`. `all` are
/// GSX's parkings as it sent them, and `bgl` what the airport's profile says
/// of them. A value that could also be another of them is not used, nor one
/// GSX would read as a pattern; nothing left to ask by is `Err(ambiguous)`
/// too.
pub fn plan(gate: &str, shown: Option<&[String]>, all: &[Parking], bgl: &BglList) -> Result<Plan, &'static str> {
    match shown.map_or(0, |n| n.iter().filter(|n| *n == gate).count()) {
        0 => return Err(UNKNOWN_GATE),
        1 => {}
        _ => return Err(AMBIGUOUS),
    }
    let Some((i, p)) = all.iter().enumerate().find(|(_, p)| p.is_called(gate)) else {
        return Err(UNKNOWN_GATE);
    };
    let others: Vec<&Parking> = all.iter().filter(|q| !std::ptr::eq(*q, p)).collect();
    let mut out = Plan {
        tries: vec![],
        unused: vec![],
    };
    let texts = [
        ("uiGateName", &p.gate_name, true),
        ("uiName", &p.name, true),
        ("bglName", &p.bgl, false),
    ];
    for (field, value, also_trimmed) in texts {
        let Some(v) = value.as_deref() else {
            out.unused.push((field, ABSENT));
            continue;
        };
        // GSX has the exact gate name before anything else it could match.
        let derived = field != "uiGateName";
        if v.contains(['*', '?']) {
            out.unused.push((field, "a pattern"));
        } else if bgl.names_another(v, i)
            || others
                .iter()
                .any(|q| answers_to(q, v, derived) || (derived && digits_mean(q, v)))
        {
            out.unused.push((field, NOT_UNIQUE));
        } else {
            out.add(field, json!(v));
            if also_trimmed {
                out.add(field, json!(v.trim()));
            }
        }
    }
    let says = bgl.of(i);
    match &says {
        Says::Nothing => out.unused.push((BGL_LISTED, "has nothing for it")),
        Says::Unclear => out.unused.push((BGL_LISTED, "is not clear")),
        Says::Names(_) if p.bgl.is_some() => out.unused.push((BGL_LISTED, "not needed")),
        Says::Names(forms) => {
            let mut none = None;
            let same = (0..all.len()).any(|j| j != i && bgl.of(j) == says);
            for v in forms {
                if same || others.iter().any(|q| answers_to(q, v, true)) {
                    none = Some((BGL_LISTED, NOT_UNIQUE));
                } else {
                    out.add(BGL_LISTED, json!(v));
                }
            }
            out.unused.extend(none);
        }
    }
    match p.number {
        None | Some(0) => out.unused.push(("number", ABSENT)),
        Some(n) if others.iter().any(|q| may_have_number(q, n)) => out.unused.push(("number", NOT_UNIQUE)),
        Some(n) => out.add("number", json!(n)),
    }
    let spaced = match (&p.bgl, &says, p.gate_name.as_deref()) {
        (None, Says::Unclear | Says::Nothing, Some(n)) => Spaced::parse(n),
        _ => None,
    };
    let mut none = ABSENT;
    if let Some(g) = spaced {
        let taken = says != Says::Nothing || bgl.may_be_another(&g.terminal, &g.number, i);
        for v in g.forms() {
            if taken || others.iter().any(|q| answers_to(q, &v, true) || derives(q, &v)) {
                none = NOT_UNIQUE;
            } else if v.contains(['*', '?']) {
                none = "a pattern";
            } else {
                out.add(BGL_DERIVED, json!(v));
            }
        }
    }
    if !out.tries.iter().any(|t| t.field == BGL_DERIVED) {
        out.unused.push((BGL_DERIVED, none));
    }
    // Last, and only where GSX says neither its BGL name nor its number: GSX
    // may also take a number for a parking that is not named by it.
    // Said in the log only when there are such digits.
    let says = p.bgl.is_some() || p.number.is_some_and(|n| n != 0);
    match p.gate_name.as_deref().and_then(digits_in) {
        Some(_) if says => {}
        Some(n) if others.iter().any(|q| may_have_number(q, n)) => out.unused.push((DIGITS, NOT_UNIQUE)),
        Some(n) => out.add(DIGITS, json!(n)),
        None => {}
    }
    if out.tries.is_empty() {
        return Err(AMBIGUOUS);
    }
    Ok(out)
}

/// A gate name with terminal letters: "Gate H2", in its parts.
struct Spaced {
    before: String,
    terminal: String,
    number: String,
    suffix: String,
}

impl Spaced {
    /// None for a name of another shape.
    fn parse(gate_name: &str) -> Option<Spaced> {
        let mut words: Vec<&str> = gate_name.split_whitespace().collect();
        let last = words.pop()?;
        let letters = |s: &str| s.chars().take_while(char::is_ascii_alphabetic).count();
        let (terminal, rest) = last.split_at(letters(last));
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        let (number, suffix) = rest.split_at(digits);
        let shape = (1..=2).contains(&terminal.len()) && !number.is_empty() && suffix.len() <= 2;
        let word = words.iter().any(|w| w.chars().any(char::is_alphabetic));
        let fits = shape && word && letters(suffix) == suffix.len();
        fits.then(|| Spaced {
            before: words.join(" "),
            terminal: terminal.into(),
            number: number.into(),
            suffix: suffix.into(),
        })
    }

    /// The BGL name such a gate may have: "Gate H 2". GSX knows its parkings
    /// by that name first, but at an airport with a profile it need not say
    /// it (seen once: of "Gate H2" only "Gate H 2" was found). With a letter
    /// behind the number that letter may stand apart, too.
    fn forms(&self) -> Vec<String> {
        let (g, s) = (
            format!("{} {} {}", self.before, self.terminal, self.number),
            &self.suffix,
        );
        let mut out = vec![format!("{g}{s}")];
        if !s.is_empty() {
            out.push(format!("{g} {s}"));
        }
        out
    }
}

/// Whether the derived BGL name `v` is also one of `p`, or the end of one.
fn derives(p: &Parking, v: &str) -> bool {
    let of = p.gate_name.as_deref().and_then(Spaced::parse);
    of.iter()
        .flat_map(Spaced::forms)
        .any(|d| d.to_lowercase().ends_with(&v.to_lowercase()))
}

/// Whether GSX could take `p` when it is asked for the text `v`: by one of
/// its names, by `bglName` and number together, or (`tail`, when GSX may not
/// know `v` itself) because its gate name ends in it.
pub fn answers_to(p: &Parking, v: &str, tail: bool) -> bool {
    let fold = |s: &str| s.trim().to_lowercase();
    let v = fold(v);
    let names = [&p.gate_name, &p.name, &p.bgl].map(|n| n.as_deref().map(fold));
    if names.iter().flatten().any(|n| *n == v) {
        return true;
    }
    if let (Some(b), Some(n)) = (&names[2], p.number) {
        // A `bglName` that ends in its number is the whole name already, as is
        // one that ends in any when the number is 0 (none).
        let last = b.rsplit(|c: char| !c.is_ascii_digit()).next();
        let whole = last.is_some_and(|d| !d.is_empty() && (n == 0 || d.parse() == Ok(n)));
        if !whole && (v == format!("{b}{n}") || v == format!("{b} {n}")) {
            return true;
        }
    }
    tail && names[0].as_deref().is_some_and(|n| n.ends_with(&v))
}

/// Whether the text `v` is only digits, and those may be the number of `p`.
pub fn digits_mean(p: &Parking, v: &str) -> bool {
    v.trim().parse().is_ok_and(|n| may_have_number(p, n))
}

/// The number of a gate name that has one word of digits and no other digit
/// ("Stand 142"), not 0. Not of "Gate K35": a profile may give its letter
/// another number ([`super::bgl`]), and of those there is a BGL name to try.
fn digits_in(name: &str) -> Option<u32> {
    let mut with = name
        .split_whitespace()
        .filter(|w| w.chars().any(|c| c.is_ascii_digit()));
    match (with.next(), with.next()) {
        (Some(w), None) if w.chars().all(|c| c.is_ascii_digit()) => w.parse().ok().filter(|n| *n != 0),
        _ => None,
    }
}

/// Whether `p` has the number `n`, or does not say its number and has `n` in
/// one of its names (the area before the name does not count).
pub fn may_have_number(p: &Parking, n: u32) -> bool {
    let named = |t: &String| {
        let name = t.rsplit('|').next().unwrap_or(t);
        let mut runs = name.split(|c: char| !c.is_ascii_digit());
        runs.any(|run| run.parse() == Ok(n))
    };
    // A number of 0 is none.
    match p.number {
        Some(other) if other != 0 => other == n,
        _ => [&p.gate_name, &p.name, &p.bgl].into_iter().flatten().any(named),
    }
}

/// The start of a value as JSON, which escapes what would break the line.
pub fn brief(v: &Value, max: usize) -> String {
    v.to_string().chars().take(max).collect()
}

/// The names of the parkings a refusal says it could be.
fn candidates(result: &Value) -> Option<Value> {
    let list = result.get("error")?.get("candidates")?.as_array()?;
    let name = |c: &Value| {
        ["uiName", "gate"]
            .iter()
            .find_map(|k| c.get(*k)?.as_str().map(String::from))
    };
    Some(json!(list.iter().filter_map(name).collect::<Vec<_>>()))
}

/// GSX's answer to `what`, in the log: of an ok its code and its gate.
fn log_answer(what: &str, r: &Result<CommandResult, CommandError>) {
    match r {
        Ok(r) if r.ok => {
            let of = |k: &str| r.raw.get("payload").and_then(|p| p.get(k)).unwrap_or(&Value::Null);
            let (code, gate) = (brief(of("code"), LOG_VALUE), brief(of("gate"), LOG_GATE));
            log::info!("gsx: {what}: ok, code {code}, gate {gate}");
        }
        Ok(r) => {
            let code = r.code.as_deref().unwrap_or("refused without a code");
            let of = match candidates(&r.raw) {
                Some(names) => format!(", candidates {}", brief(&names, LOG_GATE)),
                None => String::new(),
            };
            log::info!("gsx: {what}: {code}{of}");
        }
        Err(e) => log::info!("gsx: {what}: no result ({e})"),
    }
}

/// The result for the EFB, before an ok is judged.
fn answer(id: &str, r: &Result<CommandResult, CommandError>) -> CmdResult {
    let code = match r {
        Ok(r) if r.ok => None,
        Ok(r) => r.code.clone(),
        Err(CommandError::Timeout) => Some(TIMEOUT.into()),
        Err(CommandError::Stopped | CommandError::Closed | CommandError::Send(_)) => Some(NOT_READING.into()),
    };
    CmdResult {
        id: id.to_string(),
        ok: r.as_ref().is_ok_and(|r| r.ok),
        code,
    }
}

/// GSX's verb that prepares a gate.
pub const GATE_SELECT: &str = "gate.select";

/// What `gate.select` is sent with: the value, and never `force` (nor
/// `revokeServices`), so a gate the pilot picked in GSX is not overridden.
pub fn select_args(value: &Value) -> Value {
    json!({ "gate": value, "force": false })
}

/// Asks GSX once for `gate` and waits for its result (3 s). GSX's own error
/// code is passed on; no answer in time is `timeout`, a GSX that stopped or a
/// socket that failed meanwhile `not_reading`. `ground` goes in the log.
pub async fn select(client: &mut GsxClient, id: &str, gate: &str, t: &Try, ground: &str) -> CmdResult {
    let r = client.command(GATE_SELECT, select_args(&t.value)).await;
    log_answer(
        &format!("gate.select {} {}, {ground}", t.field, brief(&t.value, LOG_VALUE)),
        &r,
    );
    if let Ok(r) = r.as_ref().map_err(|_| ()) {
        match judge(&r.raw, gate) {
            _ if !r.ok => {}
            Judged::Same => {}
            Judged::Unknown => log::info!("gsx: the gate.select result names no gate ({})", fields(&r.raw)),
            Judged::Other => {
                log::info!("gsx: GSX took another gate than asked ({})", fields(&r.raw));
                return refused(id.to_string(), WRONG_GATE);
            }
        }
    }
    answer(id, &r)
}

/// Lets GSX load the latest SimBrief plan; the result as in [`select`].
pub async fn reload_simbrief(client: &mut GsxClient, id: &str) -> CmdResult {
    let r = client
        .command("command.run", json!({ "command": RELOAD_SIMBRIEF }))
        .await;
    log_answer(RELOAD_SIMBRIEF, &r);
    answer(id, &r)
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
        || ui.is_some_and(|n| tail(n, asked, "| ") || tail(n, asked, "   "));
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

    /// GSX's parkings, each `{uiGateName, uiName, bglName, number}`.
    fn gates(list: Value) -> Vec<Parking> {
        let v = json!({"type":"patch","path":"/handlerData","value":{"airport":{"parkings":list}}});
        match super::super::msg::Msg::parse(&v) {
            super::super::msg::Msg::Update(u) => u.handler.unwrap().unwrap().parkings,
            other => panic!("{other:?}"),
        }
    }

    fn shown(all: &[Parking]) -> Vec<String> {
        let names = all.iter().filter_map(|p| p.gate_name.as_deref());
        names.map(|n| n.trim().to_string()).collect()
    }

    /// What GSX is asked by for `gate`, or why it is not asked.
    fn asks(gate: &str, list: Value) -> Result<Vec<(&'static str, Value)>, &'static str> {
        asks_by(gate, list, json!(null))
    }

    /// The same, with the profile's list.
    fn asks_by(gate: &str, list: Value, profile: Value) -> Result<Vec<(&'static str, Value)>, &'static str> {
        let all = gates(list);
        let p = plan(gate, Some(&shown(&all)), &all, &BglList::parse(Some(&profile), &all))?;
        Ok(p.tries.into_iter().map(|t| (t.field, t.value)).collect())
    }

    #[test]
    fn only_a_gate_on_the_list_is_selected() {
        let list = json!([{"uiGateName":"D 7"},{"uiGateName":"D 8"}]);
        assert_eq!(
            asks("D 8", list.clone()),
            Ok(vec![("uiGateName", json!("D 8")), (DIGITS, json!(8))])
        );
        for g in ["d 8", "D8", "D 8 ", "Gate 14"] {
            assert_eq!(asks(g, list.clone()), Err(UNKNOWN_GATE), "{g}");
        }
        assert_eq!(
            plan("D 8", None, &gates(list), &BglList::default()),
            Err(UNKNOWN_GATE),
            "no list yet"
        );
    }

    #[test]
    fn a_name_two_gates_have_is_ambiguous() {
        let list = json!([{"uiGateName":" Gate 1 "},{"uiGateName":"Gate 1 "},{"uiGateName":" Parking 1 "}]);
        assert_eq!(asks("Gate 1", list.clone()), Err("ambiguous"));
        assert!(asks("Parking 1", list).is_ok());
    }

    #[test]
    fn every_identifier_is_tried_as_gsx_has_it_and_trimmed() {
        let all = json!([
            {"uiGateName":" Gate 16 ","uiName":"Gates N/A | Gate 16 ","bglName":"Stand X","number":16},
            {"uiGateName":" Gate 17 ","uiName":"Gates N/A | Gate 17 ","bglName":"Stand Y","number":17},
        ]);
        let want = vec![
            ("uiGateName", json!(" Gate 16 ")),
            ("uiGateName", json!("Gate 16")),
            ("uiName", json!("Gates N/A | Gate 16 ")),
            ("uiName", json!("Gates N/A | Gate 16")),
            ("bglName", json!("Stand X")),
            ("number", json!(16)),
        ];
        assert_eq!(asks("Gate 16", all), Ok(want));
        // What is the same is asked once, what is absent not at all.
        let same = json!([{"uiGateName":"Gate 16","uiName":"Gate 16","bglName":"Gate 16"}]);
        assert_eq!(asks("Gate 16", same), Ok(vec![("uiGateName", json!("Gate 16"))]));
        let eham = json!([{"uiGateName":" Gate 16 ","uiName":null}]);
        assert_eq!(asks("Gate 16", eham).unwrap().len(), 3);
        // GSX may take a number of 0 for none: then its digits are sent instead.
        let zero = json!([{"uiGateName":"Gate 16","number":0}]);
        assert_eq!(
            asks("Gate 16", zero),
            Ok(vec![("uiGateName", json!("Gate 16")), (DIGITS, json!(16))])
        );
    }

    /// The fields GSX is asked by for "Gate 16" next to this other parking.
    fn next_to(other: Value) -> Vec<&'static str> {
        let own = json!({"uiGateName":"Gate 16","uiName":"North | Gate 16","bglName":"Stand X","number":16});
        let mut got: Vec<_> = asks("Gate 16", json!([other, own])).unwrap_or_default();
        got.dedup_by_key(|(f, _)| *f);
        got.into_iter().map(|(f, _)| f).collect()
    }

    #[test]
    fn what_another_parking_also_answers_to_is_never_asked() {
        let all = ["uiGateName", "uiName", "bglName", "number"];
        assert_eq!(
            next_to(json!({"uiGateName":"Gate 17","uiName":"North | Gate 17","number":17})),
            all
        );
        let without = |f: &str| all.iter().copied().filter(|a| *a != f).collect::<Vec<_>>();
        for (other, f) in [
            // Not unique in its own field.
            (json!({"uiName":"North | Gate 16","number":1}), "uiName"),
            (json!({"uiName":" north | gate 16 ","number":1}), "uiName"),
            (json!({"bglName":"Stand X ","number":1}), "bglName"),
            (json!({"number":16}), "number"),
            // Another field of another parking.
            (json!({"bglName":"Gate 16","number":1}), "uiGateName"),
            (json!({"bglName":"Gate","number":16}), "uiGateName"),
            (json!({"bglName":"Gate 1","number":6}), "uiGateName"),
            (json!({"bglName":"North | Gate 16","number":1}), "uiName"),
            (json!({"uiGateName":"Stand X","number":1}), "bglName"),
            // GSX also matches the end of a gate name.
            (json!({"uiGateName":"North Stand X","number":1}), "bglName"),
            // A parking that does not say its number may have this one.
            (json!({"uiGateName":"Ramp 16"}), "number"),
            (json!({"uiName":"16 West"}), "number"),
        ] {
            let mut want = without(f);
            if other == json!({"bglName":"Gate","number":16}) {
                want.retain(|w| *w != "number");
            }
            assert_eq!(next_to(other.clone()), want, "{other}");
        }
        assert_eq!(
            next_to(json!({"uiGateName":"Cargo Gate 16","number":1})),
            all,
            "GSX has the exact name"
        );
        assert_eq!(next_to(json!({"uiGateName":"Ramp 161"})), all, "another number");
    }

    #[test]
    fn a_name_only_another_field_shares_leaves_nothing_to_ask_by() {
        let list = json!([{"uiGateName":" Gate 16 "},{"uiName":"Gate 16"}]);
        assert_eq!(asks("Gate 16", list), Err(AMBIGUOUS));
    }

    /// How many of these parkings can be asked for.
    fn asked_of(list: Vec<Value>) -> usize {
        let all = gates(json!(list));
        let names = shown(&all);
        names
            .iter()
            .filter(|n| plan(n, Some(&names), &all, &BglList::default()).is_ok())
            .count()
    }

    #[test]
    fn a_bgl_name_that_has_its_number_is_not_glued_to_it_again() {
        for with_ui in [true, false] {
            let of = |kind: &str, n: u32| {
                let name = format!("{kind} {n}");
                let mut p = json!({"uiGateName":format!(" {name} "),"bglName":name,"number":n});
                if with_ui {
                    p["uiName"] = json!(format!("Apron {} | {name} ", n % 4));
                }
                p
            };
            let list = ["Gate", "Parking"].iter().flat_map(|k| (1..=40).map(move |n| of(k, n)));
            assert_eq!(asked_of(list.collect()), 80, "{with_ui}");
        }
        let zero = |n: u32| json!({"uiGateName":format!("Gate {n}"),"bglName":format!("Gate {n}"),"number":0});
        assert_eq!(asked_of((1..=15).map(zero).collect()), 15);
        let padded = |n: u32| json!({"uiGateName":format!("Gate {n:02}"),"bglName":format!("Gate {n:02}"),"number":n});
        assert_eq!(asked_of((1..=40).map(padded).collect()), 40);
        // Without a digit at its end a number 0 is put behind it, too.
        let list = json!([{"uiGateName":"Gate 0"},{"uiGateName":"x","bglName":"Gate","number":0}]);
        assert_eq!(asks("Gate 0", list), Err(AMBIGUOUS));
        // Its last digit is not its number: GSX may put it behind it. Only
        // 111 itself, a number no other parking has, is left.
        let list = json!([{"uiGateName":"Gate 111"},{"uiGateName":"x","bglName":"Gate 11","number":1}]);
        assert_eq!(asks("Gate 111", list), Ok(vec![(DIGITS, json!(111))]));
    }

    #[test]
    fn the_digits_of_a_gate_go_out_as_its_number_last_when_no_other_parking_may_have_it() {
        // LPPT as Ramon has it: no BGL name nor number, an area glued to the name.
        let stand = |n: u32| json!({"uiGateName":format!(" Stand {n}"),"uiName":format!("Apron 14| Stand {n}")});
        let lppt = json!([stand(141), stand(142), stand(143)]);
        let got = asks("Stand 142", lppt).unwrap();
        assert_eq!(got.last(), Some(&(DIGITS, json!(142))));
        assert_eq!(got.iter().filter(|(f, _)| *f == DIGITS).count(), 1);
        // Not where another parking may have that number, by its own or in a name.
        for o in [
            json!({"uiGateName":"Remote","number":142}),
            json!({"uiGateName":"Stand 142A"}),
            json!({"uiGateName":"Cargo 0142"}),
        ] {
            let got = asks("Stand 142", json!([stand(142), o.clone()])).unwrap();
            assert!(got.iter().all(|(f, _)| *f != DIGITS), "{o}");
        }
        // A number of 0 is none: the name says it. An area glued to the name is no part of it.
        let zero = asks("Stand 142", json!([stand(142), {"uiGateName":"Gate 142","number":0}])).unwrap();
        assert!(zero.iter().all(|(f, _)| *f != DIGITS));
        let area = asks("Stand 14", json!([{"uiGateName":"Stand 14"}, stand(141)])).unwrap();
        assert_eq!(area.last(), Some(&(DIGITS, json!(14))));
        // Nor of a name with no digits, two runs of them, or 0.
        for g in [
            "Remote",
            "Stand 1 West 2",
            "Stand 0",
            "Gate K35",
            "Gate 4A",
            "T1|Gate 4",
        ] {
            let got = asks(g, json!([{"uiGateName":g}])).unwrap();
            assert!(got.iter().all(|(f, _)| *f != DIGITS), "{g}");
        }
        // Not where GSX says its number or BGL name, a number of 0 being none.
        let said = asks("Gate 16", json!([{"uiGateName":"Gate 16","number":16}])).unwrap();
        assert_eq!(said, [("uiGateName", json!("Gate 16")), ("number", json!(16))]);
        let named = asks("Gate 16", json!([{"uiGateName":"Gate 16","bglName":"Parking 7"}])).unwrap();
        assert!(named.iter().all(|(f, _)| *f != DIGITS));
        let zero = asks("Gate 16", json!([{"uiGateName":"Gate 16","number":0}])).unwrap();
        assert_eq!(zero.last(), Some(&(DIGITS, json!(16))));
        // Why it is not used goes in the log.
        let all = gates(json!([stand(142), {"uiGateName":"Remote","number":142}]));
        let p = plan("Stand 142", Some(&shown(&all)), &all, &BglList::default()).unwrap();
        assert!(
            p.unused_text().contains("; the digits of uiGateName not unique"),
            "{}",
            p.unused_text()
        );
    }

    #[test]
    fn digits_alone_are_not_sent_when_they_could_be_another_parkings_number() {
        let other = |o: Value| {
            asks(
                "16",
                json!([{"uiGateName":" 16 ","uiName":"North | 16","bglName":"016"}, o]),
            )
        };
        let fields = |r: Result<Vec<(&'static str, Value)>, _>| {
            let mut f: Vec<_> = r.unwrap().into_iter().map(|(f, _)| f).collect();
            f.dedup();
            f
        };
        assert_eq!(
            fields(other(json!({"uiGateName":"17","number":17}))),
            ["uiGateName", "uiName", "bglName"]
        );
        for o in [json!({"uiGateName":"B","number":16}), json!({"uiGateName":"Ramp 16"})] {
            assert_eq!(fields(other(o.clone())), ["uiGateName", "uiName"], "{o}");
        }
        // The number in an area's name is not the parking's.
        let o = json!({"uiGateName":"17","uiName":"Apron 16 | 17"});
        assert_eq!(fields(other(o)), ["uiGateName", "uiName", "bglName"]);
        let stands = |n: u32| json!({"uiGateName":format!("{n}"),"uiName":format!("Apron {} | {n}", n % 4)});
        assert_eq!(asked_of((1..=40).map(stands).collect()), 40);
        // "1" next to "1A" is GSX's own exact name.
        let pairs = |n: u32| {
            [
                json!({"uiGateName":format!("{n}")}),
                json!({"uiGateName":format!("{n}A")}),
            ]
        };
        assert_eq!(asked_of((1..=20).flat_map(pairs).collect()), 40);
        let numbered = |n: u32| {
            let p = |name: String| json!({"uiGateName":name,"bglName":name,"number":n});
            [p(format!("{n}")), p(format!("{n}A"))]
        };
        assert_eq!(asked_of((1..=20).flat_map(numbered).collect()), 40);
        // And GSX's answer is judged as any other.
        let alone = json!([{"uiGateName":"16","number":16}]);
        assert_eq!(
            asks("16", alone),
            Ok(vec![("uiGateName", json!("16")), ("number", json!(16))])
        );
        assert_eq!(judge(&took(json!({"uiGateName":"Gate 17"})), "16"), Judged::Other);
    }

    /// What is asked by a derived BGL name for `gate` next to these parkings.
    fn derived(gate: &str, others: Value) -> Vec<String> {
        let mut list = vec![json!({ "uiGateName": gate })];
        list.extend(others.as_array().unwrap().clone());
        let got = asks(gate.trim(), json!(list)).unwrap_or_default();
        let of = got.into_iter().filter(|(f, _)| *f == BGL_DERIVED);
        of.map(|(_, v)| v.as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn the_bgl_name_is_derived_from_the_gate_name() {
        for (name, want) in [
            (" Gate H2 ", vec!["Gate H 2"]),
            ("Gate H2A", vec!["Gate H 2A", "Gate H 2 A"]),
            ("Gate AB12", vec!["Gate AB 12"]),
            ("Gate h2", vec!["Gate h 2"]),
            ("Gate Small  D04", vec!["Gate Small D 04"]),
            ("Stand C7LR", vec!["Stand C 7LR", "Stand C 7 LR"]),
            // No such shape.
            ("Gate 16", vec![]),
            ("Gate 16A", vec![]),
            ("Gate H 2", vec![]),
            ("H2", vec![]),
            ("Gate ABC2", vec![]),
            ("Gate H2ABC", vec![]),
            ("Gate H2-3", vec![]),
            ("Gate H2 left", vec![]),
            ("Gate H", vec![]),
            ("GateH2", vec![]),
            ("7 H2", vec![]),
            ("Gate \u{c9}2", vec![]),
        ] {
            assert_eq!(derived(name, json!([])), want, "{name}");
        }
        // Last, and only when GSX does not say its BGL name.
        let list = json!([{"uiGateName":" Gate H2 ","uiName":"North | Gate H2 ","number":2}]);
        let got = asks("Gate H2", list).unwrap();
        assert_eq!(got.last(), Some(&("bglName from uiGateName", json!("Gate H 2"))));
        assert_eq!(got.len(), 6);
        let list = json!([{"uiGateName":"Gate H2","bglName":"Gate X"}]);
        assert!(asks("Gate H2", list).unwrap().iter().all(|(f, _)| *f != BGL_DERIVED));
        // A pattern is never sent, however it came about.
        assert_eq!(derived("Ga?e H2", json!([{"uiGateName":"x"}])).len(), 0);
    }

    #[test]
    fn a_derived_name_another_parking_could_have_is_not_sent() {
        let one = |o: Value| derived("Gate H2", json!([o]));
        for o in [
            json!({"uiGateName":"Gate H 2"}),
            json!({"uiName":"gate h 2"}),
            json!({"bglName":"GATE H 2"}),
            json!({"bglName":"Gate H","number":2}),
            json!({"uiGateName":"South Gate H 2"}),
            // The same derived name, also of one that says another BGL name.
            json!({"uiGateName":"Gate h2"}),
            json!({"uiGateName":"gate  H2"}),
            json!({"uiGateName":"GATE H2","bglName":"x"}),
            json!({"uiGateName":"South Gate H2"}),
        ] {
            assert_eq!(one(o.clone()), [""; 0], "{o}");
        }
        for o in [
            json!({"uiGateName":"Gate H12"}),
            json!({"uiGateName":"Gate H2A"}),
            json!({"uiGateName":"Gate G2"}),
            json!({"uiGateName":"Gate HH2"}),
            json!({"uiGateName":"Gate 2"}),
            json!({"uiGateName":"Parking H2"}),
        ] {
            assert_eq!(one(o.clone()), ["Gate H 2"], "{o}");
        }
        // Only what is not unique goes.
        let o = json!([{"uiGateName":"Gate H 2 A"}]);
        assert_eq!(derived("Gate H2A", o), ["Gate H 2A"]);
        let all = gates(json!([{"uiGateName":"Gate H2"},{"uiGateName":"Gate H 2"}]));
        let p = plan("Gate H2", Some(&shown(&all)), &all, &BglList::default()).unwrap();
        assert_eq!(p.unused.last(), Some(&(BGL_DERIVED, NOT_UNIQUE)));
        let all = gates(json!([{"uiGateName":"Gate 2"}]));
        let p = plan("Gate 2", Some(&shown(&all)), &all, &BglList::default()).unwrap();
        assert_eq!(p.unused.last(), Some(&(BGL_DERIVED, ABSENT)));
    }

    fn entry(template: &str) -> Value {
        json!([{ "template": template }])
    }

    fn values(r: Result<Vec<(&'static str, Value)>, &'static str>) -> Vec<String> {
        let got = r.unwrap_or_default().into_iter();
        got.map(|(_, v)| v.as_str().map_or(v.to_string(), |s| s.to_lowercase()))
            .collect()
    }

    #[test]
    fn the_profile_says_the_bgl_name() {
        // "Gate 35" is the sim's "Gate K 35", and "Gate K35" its "Gate L 35".
        let list = json!([
            {"uiGateName":" Gate 35 ","uiName":"North | Gate 35 "},
            {"uiGateName":" Gate K35 ","uiName":"East | Gate K35 "},
        ]);
        let profile = json!({"22":{"35":entry("North | Gate # ")},"23":{"35":entry("East | Gate K# ")}});
        let k35 = asks_by("Gate K35", list.clone(), profile.clone());
        assert!(k35.as_ref().unwrap().contains(&(BGL_LISTED, json!("Gate L 35"))));
        assert!(!values(k35).contains(&"gate k 35".into()), "that is Gate 35");
        let g35 = asks_by("Gate 35", list.clone(), profile);
        assert_eq!(
            g35.unwrap(),
            [
                ("uiGateName", json!(" Gate 35 ")),
                ("uiGateName", json!("Gate 35")),
                ("uiName", json!("North | Gate 35 ")),
                ("uiName", json!("North | Gate 35")),
                (BGL_LISTED, json!("Gate K 35")),
            ]
        );
        // Without the entry of the gate itself the other is still known.
        let profile = json!({"22":{"35":entry("North | Gate # ")}});
        assert!(!values(asks_by("Gate K35", list.clone(), profile)).contains(&"gate k 35".into()));
        // In the place of the BGL name, which GSX itself says first.
        let own = json!([{"uiGateName":"Gate 35","uiName":"Gate 35","bglName":"Gate X","number":35}]);
        let profile = json!({"22":{"35":entry("Gate #")}});
        let got: Vec<_> = asks_by("Gate 35", own, profile.clone()).unwrap();
        assert_eq!(
            got.iter().map(|g| g.0).collect::<Vec<_>>(),
            ["uiGateName", "bglName", "number"]
        );
        let own = json!([{"uiGateName":"Gate 35","uiName":"Gate 35","number":35}]);
        let got: Vec<_> = asks_by("Gate 35", own, profile).unwrap();
        assert_eq!(
            got.iter().map(|g| g.0).collect::<Vec<_>>(),
            ["uiGateName", BGL_LISTED, "number"]
        );
    }

    #[test]
    fn a_listed_name_another_parking_could_have_is_not_sent() {
        let one = |o: Value| {
            let list = json!([{"uiGateName":"Gate 35","uiName":"Gate 35"}, o]);
            let got = asks_by("Gate 35", list, json!({"22":{"35":entry("Gate #")}})).unwrap();
            got.iter().any(|(f, _)| *f == BGL_LISTED)
        };
        assert!(one(json!({"uiGateName":"Gate 36"})));
        for o in [
            json!({"uiGateName":"Gate K 35"}),
            json!({"uiName":"gate k 35"}),
            json!({"bglName":"Gate K","number":35}),
            json!({"uiGateName":"South Gate K 35"}),
            // The list could mean it as well.
            json!({"uiGateName":"gate 0","uiName":"Gate  35"}),
        ] {
            assert!(!one(o.clone()), "{o}");
        }
    }

    #[test]
    fn a_derived_name_goes_only_where_the_profile_leaves_room_for_it() {
        let goes = |profile: Value| {
            let list = json!([{"uiGateName":"Gate K35","uiName":"Gate K35"}]);
            let got = values(asks_by("Gate K35", list, profile.clone()));
            let listed = got.iter().filter(|v| v.contains("l 35")).count();
            assert_eq!(listed, 0, "{profile}");
            got.contains(&"gate k 35".into())
        };
        for none in [
            json!(null),
            json!({}),
            json!({"22":{"None":[]}}),
            json!({"22":{"36":entry("Gate K#")}}),
            json!({"23":{"35":entry("Gate L#")}}),
            json!({"23":{"x":[1]}}),
            json!({"22":{"35":entry("Gate K#")}}),
        ] {
            assert!(goes(none.clone()), "{none}");
        }
        for taken in [
            json!({"22":{"35":entry("Gate 7")}}),
            json!({"22":{"35":[1]}}),
            json!({"22":{"x":[1]}}),
            json!({"22":"x"}),
            json!({"x":{"1":[1]}}),
            json!("x"),
            // It says more than one, or one without a letter.
            json!({"23":{"1":entry("Gate K35")},"24":{"1":entry("Gate K35")}}),
            json!({"10":{"35":entry("Gate K#")}}),
        ] {
            assert!(!goes(taken.clone()), "{taken}");
        }
        // With letters behind the number, the list may have it without them.
        let with = |profile: Value| {
            asks_by(
                "Gate K35A",
                json!([{"uiGateName":"Gate K35A","uiName":"Gate K35A"}]),
                profile,
            )
        };
        assert_eq!(values(with(json!(null))).len(), 3);
        assert_eq!(values(with(json!({"22":{"35":entry("Gate 7")}}))).len(), 1);
        // Two letters are none of the list's.
        let two = asks_by(
            "Gate AK35",
            json!([{"uiGateName":"Gate AK35"}]),
            json!({"22":{"35":entry("Gate 7")}}),
        );
        assert!(values(two).contains(&"gate ak 35".into()));
    }

    #[test]
    fn a_name_that_is_the_bgl_name_of_another_gate_is_not_sent() {
        let list = json!([{"uiGateName":" Gate K 35 ","uiName":"East | Gate K 35"},{"uiGateName":"Gate 35","uiName":"Gate 35"}]);
        let profile = json!({"22":{"35":entry("Gate #")},"23":{"35":entry("East | Gate K #")}});
        let got = asks_by("Gate K 35", list.clone(), profile).unwrap();
        assert_eq!(got.iter().map(|g| g.0).collect::<Vec<_>>(), ["uiName", BGL_LISTED]);
        let got = asks_by("Gate K 35", list, json!({"22":{"35":entry("East | Gate K #")}})).unwrap();
        assert_eq!(got.iter().filter(|g| g.0 == "uiGateName").count(), 2, "its own");
        let list = json!([{"uiGateName":"Gate 1","bglName":"Gate K 35"},{"uiGateName":"Gate 35","uiName":"Gate 35"}]);
        let got = asks_by("Gate 1", list, json!({"22":{"35":entry("Gate 35")}})).unwrap();
        assert_eq!(got.iter().map(|g| g.0).collect::<Vec<_>>(), ["uiGateName"]);
    }

    /// A parking with this area and name, as GSX has it.
    fn named(area: &str, gate: &str) -> Value {
        json!({"uiGateName":format!(" {gate} "),"uiName":format!("{area} | {gate} ")})
    }

    /// The BGL names GSX is asked by: those of the profile, and derived ones.
    fn bgl_names(gate: &str, list: &Value, profile: &Value) -> Vec<String> {
        let got = asks_by(gate, list.clone(), profile.clone()).unwrap_or_default();
        let of = |f: &str| f == BGL_LISTED || f == BGL_DERIVED;
        got.into_iter()
            .filter(|(f, _)| of(f))
            .map(|(_, v)| v.as_str().unwrap().into())
            .collect()
    }

    fn tried_by(gate: &str, list: &Value, profile: &Value) -> Vec<&'static str> {
        let mut got: Vec<_> = asks_by(gate, list.clone(), profile.clone())
            .unwrap_or_default()
            .into_iter()
            .map(|(f, _)| f)
            .collect();
        got.dedup();
        got
    }

    #[test]
    fn a_profile_as_the_guide_writes_it_holds_no_gate_back() {
        let list = json!([
            named("Terminal 1", "Gate 3"),
            named("Terminal 1", "Gate 4"),
            named("Terminal 1", "Gate 4A")
        ]);
        let t = entry("Terminal 1|Gate #§");
        for profile in [
            json!({"10":{"None":t}}),
            json!({"10":{"3":t,"4":t}}),
            json!({"10":{"3":entry("Terminal 1|Gate #"),"4":t}}),
            json!({"0":{"None":t}}),
            json!({"10":{"None":entry("function")}}),
            json!({"10":{"3":entry("function"),"4":entry("function")}}),
            json!({"10":{"3":["AlternativeStopPositions"]}}),
        ] {
            for gate in ["Gate 3", "Gate 4", "Gate 4A"] {
                // Of "Gate 4" the 4 is also "Gate 4A"'s.
                let want: &[&str] = match gate {
                    "Gate 3" => &["uiGateName", "uiName", DIGITS],
                    _ => &["uiGateName", "uiName"],
                };
                assert_eq!(tried_by(gate, &list, &profile), want, "{gate} {profile}");
            }
        }
        // A letter the sim has, in its own name: the gate itself.
        let list = json!([named("T", "Gate K 3"), named("T", "Gate K 4"), named("T", "Gate K 4A")]);
        for profile in [
            json!({"22":{"3":entry("function"),"4":entry("function")}}),
            json!({"22":{"None":entry("function")}}),
            json!({"22":{"3":entry("T|Gate K # #")}}),
            json!({"22":{"3":entry("T|Another")}}),
        ] {
            for gate in ["Gate K 3", "Gate K 4", "Gate K 4A"] {
                assert_eq!(
                    tried_by(gate, &list, &profile)[..2],
                    ["uiGateName", "uiName"],
                    "{gate} {profile}"
                );
            }
        }
    }

    #[test]
    fn a_rule_of_a_whole_letter_names_its_gates() {
        let list = json!([
            named("Terminal 1", "Gate 1"),
            named("Terminal 1", "Gate 2A"),
            named("Terminal 1", "Heavy Gate 54 (A380-specific)"),
            named("Terminal 1", "Gate 54"),
            named("Terminal 2", "Gate 7"),
            named("Terminal 3", "Gate 8"),
        ]);
        let heavy = entry("Terminal 1|Heavy Gate # (A380-specific)");
        let profile = json!({
            "12": {"None": entry("Terminal 1|Gate #§"), "54": heavy},
            "13": {"None": entry("Terminal 2|Gate #§")},
        });
        for (gate, want) in [
            ("Gate 1", vec!["Gate A 1"]),
            ("Gate 2A", vec!["Gate A 2A", "Gate A 2 A"]),
            ("Heavy Gate 54 (A380-specific)", vec!["Gate A 54"]),
            // The exception is not named by the rule.
            ("Gate 54", vec![]),
            ("Gate 7", vec!["Gate B 7"]),
            ("Gate 8", vec![]),
        ] {
            assert_eq!(bgl_names(gate, &list, &profile), want, "{gate}");
        }
        // An entry with a suffix letter, too.
        let one = json!({"12":{"2":entry("Terminal 1|Gate #§")}});
        assert_eq!(bgl_names("Gate 2A", &list, &one), ["Gate A 2A", "Gate A 2 A"]);
        // Two letters in one terminal: not known which.
        let both = json!({"12":{"None":entry("Terminal 1|Gate #")},"13":{"None":entry("Terminal 1|Gate #")}});
        assert_eq!(bgl_names("Gate 1", &list, &both), [""; 0]);
        // Without an area only the name behind it is another.
        let bare = json!({"12":{"None":entry("Gate #")}});
        assert_eq!(bgl_names("Gate 7", &list, &bare), ["Gate A 7"]);
        // No number: which of them it is, is not known.
        let same = json!({"12":{"None":entry("Terminal 1|Gate 1")}});
        assert_eq!(bgl_names("Gate 1", &list, &same), [""; 0]);
        // Numbers are written as GSX writes them.
        let zero = json!([named("Terminal 1", "Gate 01"), named("Terminal 1", "Gate 99999999999")]);
        assert_eq!(bgl_names("Gate 01", &zero, &profile), [""; 0]);
        assert_eq!(bgl_names("Gate 99999999999", &zero, &profile), [""; 0]);
    }

    #[test]
    fn a_rule_is_a_source_under_the_same_checks() {
        // Where the letter is, "Gate K35" is the sim's L 35 by the rule of L.
        let list = json!([named("North", "Gate 35"), named("East", "Gate K35")]);
        let profile = json!({"22":{"None":entry("North|Gate #§")},"23":{"None":entry("East|Gate K#§")}});
        assert_eq!(bgl_names("Gate K35", &list, &profile), ["Gate L 35"]);
        assert_eq!(bgl_names("Gate 35", &list, &profile), ["Gate K 35"]);
        // Only the other's rule is known: what it gives is taken.
        let profile = json!({"22":{"None":entry("North|Gate #§")}});
        assert_eq!(bgl_names("Gate K35", &list, &profile), [""; 0]);
        // Nor is a name sent that a rule gives to another gate.
        let list = json!([named("North", "Gate 35"), named("East", "Gate K 35")]);
        assert_eq!(tried_by("Gate K 35", &list, &profile), ["uiName"]);
        // Another parking answers to it.
        let list = json!([named("North", "Gate 35"), {"uiGateName":"South Gate K 35"}]);
        assert_eq!(bgl_names("Gate 35", &list, &profile), [""; 0]);
    }

    #[test]
    fn a_rule_that_is_not_understood_blocks_the_derived_names_of_its_letter() {
        for rule in [
            entry("function"),
            json!(["f"]),
            json!("x"),
            entry("No Such|Gate #§"),
            entry("T|# #"),
        ] {
            let profile = json!({"22":{"None":rule}});
            // A function that renumbers: K 34 may be "Gate K35", and K 35 "Gate K36".
            let others = [
                vec![],
                vec![named("East", "Gate K36")],
                vec![named("North", "Gate 35")],
                vec![json!({"uiGateName":"Cargo"})],
            ];
            for other in others {
                let list = json!([vec![named("East", "Gate K35")], other.clone()].concat());
                assert_eq!(bgl_names("Gate K35", &list, &profile), [""; 0], "{rule} {other:?}");
                // What GSX itself calls it is still sent.
                assert_eq!(
                    tried_by("Gate K35", &list, &profile),
                    ["uiGateName", "uiName"],
                    "{rule}"
                );
            }
            // Another letter has nothing to do with it.
            let list = json!([named("East", "Gate L35"), named("North", "Gate 35")]);
            assert_eq!(bgl_names("Gate L35", &list, &profile), ["Gate L 35"], "{rule}");
        }
        // Nor is an entry, whatever that gate is called.
        let list = json!([named("East", "Gate K35"), named("North", "Gate 35")]);
        let profile = json!({"22":{"35":entry("function")}});
        assert_eq!(bgl_names("Gate K35", &list, &profile), [""; 0]);
    }

    #[test]
    fn a_parking_without_its_whole_name_is_not_found_in_the_profile() {
        let list = json!([{"uiGateName":"Gate 35"},{"uiGateName":"Gate K36"}]);
        let profile = json!({"22":{"35":entry("North|Gate #")},"23":{"36":entry("Gate K#")}});
        assert_eq!(bgl_names("Gate 35", &list, &profile), [""; 0]);
        assert_eq!(bgl_names("Gate K36", &list, &profile), ["Gate K 36"], "derived");
    }

    #[test]
    fn the_spaces_around_the_bar_do_not_count() {
        for t in ["North|Gate #", " North  |Gate  # ", "North| Gate #", "North |Gate #"] {
            for ui in ["North|Gate 35", "North | Gate 35 ", " North| Gate  35"] {
                let list = json!([{"uiGateName":"Gate 35","uiName":ui}]);
                let got = bgl_names("Gate 35", &list, &json!({"22":{"35":entry(t)}}));
                assert_eq!(got, ["Gate K 35"], "{t} {ui}");
            }
        }
    }

    #[test]
    fn the_log_says_whether_the_profile_has_nothing_or_is_not_clear() {
        let why = |list: Value, profile: Value| {
            let all = gates(list);
            let p = plan(
                "Gate 1",
                Some(&shown(&all)),
                &all,
                &BglList::parse(Some(&profile), &all),
            )
            .unwrap();
            p.unused.into_iter().find(|(f, _)| *f == BGL_LISTED).map(|(_, w)| w)
        };
        let list = || json!([named("T", "Gate 1")]);
        assert_eq!(why(list(), json!(null)), Some("has nothing for it"));
        assert_eq!(
            why(list(), json!({"12":{"2":entry("T|Gate #")}})),
            Some("has nothing for it")
        );
        let both = json!({"12":{"None":entry("T|Gate #")},"13":{"None":entry("T|Gate #")}});
        assert_eq!(why(list(), both), Some("is not clear"));
        assert_eq!(
            why(list(), json!({"10":{"None":entry("T|Gate #")}})),
            Some("is not clear")
        );
        assert_eq!(why(list(), json!({"12":{"1":entry("T|Gate #")}})), None);
        let own = json!([{"uiGateName":"Gate 1","uiName":"T | Gate 1","bglName":"Gate X"}]);
        assert_eq!(why(own, json!({"12":{"1":entry("T|Gate #")}})), Some("not needed"));
        // What is derived is not looked for then.
        let all = gates(json!([named("T", "Gate K1")]));
        let bgl = BglList::parse(Some(&json!({"22":{"1":entry("T|Gate K#")}})), &all);
        let p = plan("Gate K1", Some(&shown(&all)), &all, &bgl).unwrap();
        assert_eq!(p.unused.last(), Some(&(BGL_DERIVED, ABSENT)));
        let twice = json!([named("T", "Gate 1"), {"uiGateName":"Gate A 1"}]);
        assert_eq!(why(twice, json!({"12":{"1":entry("T|Gate #")}})), Some(NOT_UNIQUE));
    }

    #[test]
    fn every_derived_name_of_the_recording_is_of_one_parking() {
        let list = fixtures::board().handler_data()["value"]["airport"]["parkings"].take();
        let all = gates(list);
        let names = shown(&all);
        let mut seen = std::collections::HashSet::new();
        for n in &names {
            let Ok(p) = plan(n, Some(&names), &all, &BglList::default()) else {
                continue;
            };
            for t in p.tries.iter().filter(|t| t.field == BGL_DERIVED) {
                assert!(seen.insert(t.value.as_str().unwrap().to_lowercase()), "{t:?}");
            }
        }
        assert!(seen.len() > 150, "{}", seen.len());
        assert!(seen.contains("gate h 2"));
    }

    #[test]
    fn the_gate_gsx_names_after_a_derived_name_is_judged() {
        let g = |n: u8| {
            json!({"bglName":format!("Gate H {n}"),"gate":format!(" Gate H{n} "),"number":n,
                "uiName":format!("North | Gate H{n} ")})
        };
        assert_eq!(judge(&took(g(2)), "Gate H2"), Judged::Same);
        assert_eq!(judge(&took(g(3)), "Gate H2"), Judged::Other);
    }

    #[test]
    fn a_wildcard_is_never_sent() {
        for name in ["Gate *", "Gate 1?", "*"] {
            assert_eq!(asks(name, json!([{"uiGateName":name}])), Err(AMBIGUOUS), "{name}");
        }
        let list = json!([{"uiGateName":"Gate ?","uiName":"North | Gate 9"}]);
        assert_eq!(asks("Gate ?", list), Ok(vec![("uiName", json!("North | Gate 9"))]));
    }

    #[test]
    fn the_plan_says_why_a_field_is_not_used() {
        let all = gates(json!([
            {"uiGateName":"Gate 16","number":16},
            {"uiGateName":"Gate 17","uiName":"x","bglName":"y","number":16},
        ]));
        let p = plan("Gate 16", Some(&shown(&all)), &all, &BglList::default()).unwrap();
        let want = [
            ("uiName", "absent"),
            ("bglName", "absent"),
            ("bglName from customizedParkings", "has nothing for it"),
            ("number", "not unique"),
            ("bglName from uiGateName", "absent"),
        ];
        assert_eq!(p.unused, want);
    }

    #[test]
    fn every_recorded_gate_is_asked_for_by_values_no_other_parking_has() {
        let all = gates(fixtures::board().handler_data()["value"]["airport"]["parkings"].take());
        let shown = shown(&all);
        let mut asked = 0;
        for (i, p) in all.iter().enumerate() {
            let Ok(plan) = plan(&shown[i], Some(&shown), &all, &BglList::default()) else {
                continue;
            };
            asked += 1;
            for t in plan.tries.into_iter().filter(|t| t.field != BGL_DERIVED) {
                if t.field == DIGITS {
                    let n = t.value.as_u64().unwrap() as u32;
                    assert!(
                        !all.iter().any(|q| !std::ptr::eq(q, p) && may_have_number(q, n)),
                        "{t:?}"
                    );
                    continue;
                }
                let v = t.value.as_str().unwrap().trim().to_string();
                let has = |q: &&Parking| {
                    [&q.gate_name, &q.name]
                        .iter()
                        .any(|n| n.as_deref().is_some_and(|n| n.trim() == v))
                };
                assert_eq!(all.iter().filter(has).collect::<Vec<_>>(), [p], "{t:?}");
            }
        }
        assert!(asked > 250, "{asked}");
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

    fn by_name(v: &str) -> Try {
        Try {
            field: "uiGateName",
            value: json!(v),
        }
    }

    /// Asks this GSX for Gate H1 by its padded name.
    async fn run(answers: Vec<Value>) -> (CmdResult, Arc<Mutex<Vec<Value>>>) {
        let (port, got) = gsx(answers).await;
        let mut c = client(port).await;
        (select(&mut c, "c1", "Gate H1", &by_name(" Gate H1 "), "x").await, got)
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
            let (r, got) = run(vec![ok()]).await;
            assert_eq!(r, done());
            assert_eq!(got.lock().unwrap()[0]["verb"], "gate.select");
            // Exactly these: never a revokeServices.
            assert_eq!(args(&got), [json!({"gate":" Gate H1 ","force":false})]);
        })
        .await;
    }

    #[tokio::test]
    async fn a_number_goes_out_as_a_number() {
        fixtures::limit(async {
            let (port, got) = gsx(vec![ok()]).await;
            let t = Try {
                field: "number",
                value: json!(16),
            };
            let r = select(&mut client(port).await, "c1", "Gate 16", &t, "x").await;
            assert_eq!(r, done());
            assert_eq!(args(&got), [json!({"gate":16,"force":false})]);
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
        let glued = json!({"uiName":"Apron 14| Stand 142"});
        assert_eq!(judge(&took(glued), " Stand 142"), Judged::Same);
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
            let (r, _) = run(vec![h(1)]).await;
            assert_eq!(r, done());
            let (r, got) = run(vec![h(2)]).await;
            assert_eq!(r, refused("c1".into(), "wrong_gate"));
            assert_eq!(args(&got).len(), 1, "and it is not asked for again");
            let (r, _) = run(vec![ok()]).await;
            assert_eq!(r, done(), "without a name there is nothing to judge");
            let (r, _) = run(vec![took(json!({"uiName":"H-Pier   Gate H1 "}))]).await;
            assert_eq!(r, done(), "the three-space form names the same gate");
            let (r, _) = run(vec![no("not_found")]).await;
            assert_eq!(r, refused("c1".into(), "not_found"));
            // Whatever it was asked by, it is compared with the gate's name.
            for (n, want) in [(1, done()), (2, refused("c1".into(), "wrong_gate"))] {
                for value in [json!("H-Pier | Gate H1"), json!("Stand X"), json!(1)] {
                    let (port, _got) = gsx(vec![h(n)]).await;
                    let t = Try { field: "x", value };
                    let r = select(&mut client(port).await, "c1", "Gate H1", &t, "x").await;
                    assert_eq!(r, want, "{t:?}");
                }
            }
        })
        .await;
    }

    #[tokio::test]
    async fn the_other_gate_codes_are_passed_on() {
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
                let (r, got) = run(vec![no(code)]).await;
                assert_eq!(r, refused("c1".into(), code));
                assert_eq!(args(&got).len(), 1, "{code}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn simbrief_runs_reload_simbrief() {
        fixtures::limit(async {
            for (answer, want) in [(ok(), done()), (no("not_found"), refused("c1".into(), "not_found"))] {
                let (port, got) = gsx(vec![answer]).await;
                let r = reload_simbrief(&mut client(port).await, "c1").await;
                assert_eq!(r, want);
                assert_eq!(got.lock().unwrap()[0]["verb"], "command.run");
                assert_eq!(args(&got), [json!({"command":"RELOAD_SIMBRIEF"})]);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn no_result_in_time_is_timeout() {
        fixtures::limit(async {
            let (port, _got) = gsx(vec![]).await;
            let mut c = client(port).await;
            c.set_result_timeout(Duration::from_millis(100));
            let r = reload_simbrief(&mut c, "c4").await;
            assert_eq!(r, refused("c4".into(), TIMEOUT));
        })
        .await;
    }
}
