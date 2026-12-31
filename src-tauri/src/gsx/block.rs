//! The compact `gsx` block and `gsxParkings` list on the relay frames, and
//! the emitter that decides when each one goes out. The wire shape and its
//! caps follow the EFB parser (`src/lib/gsx/wire.ts`): a block over 1500
//! bytes would be dropped there, a gate list over 8 KB rejected, so a block
//! is trimmed here, and a list that is too big is not sent.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::latch::Done;
use super::msg::{active, clean, Count, Parking};
use super::receipt::GsxBill;
use super::state::GsxState;
use crate::sim::SimExtras;

pub const BLOCK_MAX_BYTES: usize = 1500;
pub const PARKINGS_MAX_NAMES: usize = 400;
pub const PARKINGS_MAX_BYTES: usize = 8 * 1024;
const MAX_TEXT: usize = 24;
const MAX_ID: usize = 32;
/// The most passengers or ULDs the EFB accepts.
const COUNT_MAX: u32 = 1000;

/// A changed block goes out at most this often.
const CHANGE_EVERY: Duration = Duration::from_secs(1);
/// An unchanged block still goes out this often, so a viewer that joins
/// late (or a relay that restarted) catches up within 5 s. Under 5 s so the
/// parked aircraft's 5 s frame heartbeat carries it every time.
const HEARTBEAT: Duration = Duration::from_millis(4500);
/// The gate list is re-sent this often while GSX is read.
const PARKINGS_EVERY: Duration = Duration::from_secs(60);
/// The receipts likewise, when they did not change.
const BILLS_EVERY: Duration = Duration::from_secs(60);
/// After the block went away, `null` is repeated on the heartbeat this
/// long (the relay's frame slot may replace a frame before it is sent),
/// then the field is left off.
const NULL_FOR: Duration = Duration::from_secs(15);

/// The services the EFB knows. Anything else is dropped.
pub const SERVICE_IDS: [&str; 12] = [
    "Boarding",
    "Deboarding",
    "Refueling",
    "Catering",
    "Departure",
    "OperateJetways",
    "OperateStairs",
    "GPU",
    "DeIce",
    "Lavatory",
    "Water",
    "Cleaning",
];

/// The outcome of the last command, echoed to the EFB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdResult {
    pub id: String,
    pub ok: bool,
    pub code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GsxSvc {
    pub id: String,
    pub s: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GsxPax {
    pub board: u32,
    pub total: u32,
}

/// Boarding's cargo: the sum over the holds, in what GSX counts (ULDs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GsxCount {
    pub done: u32,
    pub total: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GsxLast {
    pub id: String,
    pub ok: bool,
    /// Always on the wire: `null` when there is no code.
    pub code: Option<String>,
}

/// What a service waits for the pilot to do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GsxWait {
    pub id: String,
    /// GSX's own words.
    pub t: String,
    /// Epoch ms, when it was first seen.
    pub at: u64,
}

/// What GSX asks the pilot, in a message it shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GsxMsg {
    /// GSX's own words.
    pub t: String,
    /// Epoch ms, when it was first seen.
    pub at: u64,
}

/// That the aircraft was de-iced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GsxDeice {
    /// Epoch ms, when it was completed.
    pub at: u64,
    /// The fluid, 1 to 4, when the sim had it.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<u8>,
}

/// What the runner keeps of GSX for longer than GSX says it.
#[derive(Debug, Clone, Default)]
pub struct Kept {
    pub done: Done,
    pub waits: Vec<GsxWait>,
    pub deice: Option<GsxDeice>,
    pub msg: Option<GsxMsg>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GsxBlock {
    pub v: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_type: Option<String>,
    pub svc: Vec<GsxSvc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pax: Option<GsxPax>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo: Option<GsxCount>,
    /// How far GSX's cargo loading is, 1..100, from the sim. An L:var that
    /// nobody set reads 0, so 0 is left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_pct: Option<u8>,
    /// Service id to the epoch ms it was completed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub done: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<GsxLast>,
    /// The oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wait: Vec<GsxWait>,
    /// Why GSX does not take the SimBrief plan, in its own words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_err: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deice: Option<GsxDeice>,
    /// The last message that asks for something, for a minute after GSX
    /// showed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg: Option<GsxMsg>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GsxParkings {
    pub apt: String,
    pub names: Vec<String>,
    /// Beside `names`: the largest wingspan in whole metres, 0 when unknown.
    /// Left out when all are, or when the list has no room for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spans: Option<Vec<u8>>,
}

/// Serde for `Option<Option<T>>`: absent (outer None), `null` (Some(None))
/// or the value. Pair with `default` and `skip_serializing_if = "Option::is_none"`.
pub mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T: Serialize, S: Serializer>(v: &Option<Option<T>>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(inner) => inner.serialize(s),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<Option<T>>, D::Error> {
        Option::<T>::deserialize(d).map(Some)
    }
}

pub fn icao(s: &str) -> Option<String> {
    let u = s.trim().to_ascii_uppercase();
    (u.len() == 4 && u.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())).then_some(u)
}

fn valid(c: Count) -> Option<Count> {
    (c.done <= c.total && c.total <= COUNT_MAX).then_some(c)
}

fn size(b: &GsxBlock) -> usize {
    serde_json::to_string(b).map(|s| s.len()).unwrap_or(usize::MAX)
}

/// Builds the block from the GSX state and what is kept of it.
/// Boarding's passengers come from its detail, else from the sim's L:vars
/// while it runs; the cargo percent only exists as an L:var. GSX's progress
/// text switches unit and is never used. A block over 1500 bytes is trimmed:
/// the plan's error, the message, waits from the last, cargo percent, gate
/// type, services from the end (Boarding stays), then `last` and the gate.
pub fn block(state: &GsxState, extras: &SimExtras, last: Option<CmdResult>, kept: &Kept) -> GsxBlock {
    let mut svc: Vec<GsxSvc> = Vec::new();
    for s in state.services() {
        if !SERVICE_IDS.contains(&s.id.as_str()) || svc.iter().any(|e| e.id == s.id) {
            continue;
        }
        if !(1..=7).contains(&s.state) {
            continue;
        }
        svc.push(GsxSvc {
            id: s.id.clone(),
            s: s.state,
            c: Some(s.can_trigger),
        });
    }
    let boarding = state.service("Boarding");
    let boards = boarding.is_some_and(|b| active(b.state));
    let l_pax = match (extras.pax_board, extras.pax_total) {
        (Some(done), Some(total)) if boards => Some(Count { done, total }),
        _ => None,
    };
    let pax = boarding.and_then(|b| b.pax).and_then(valid).or(l_pax.and_then(valid));
    let cargo = boarding.and_then(|b| b.cargo).and_then(|c| c.sum).and_then(valid);
    let last = last.and_then(|r| {
        let ok_id = r.id.chars().count() <= MAX_ID && r.id.chars().all(|c| (' '..='~').contains(&c));
        (!r.id.trim().is_empty() && ok_id).then(|| GsxLast {
            id: r.id,
            ok: r.ok,
            code: r.code.as_deref().and_then(|c| clean(c, MAX_ID)),
        })
    });
    let mut b = GsxBlock {
        v: 1,
        apt: state.airport().and_then(icao),
        gate: state.gate().and_then(|g| clean(g, MAX_TEXT)),
        gate_type: state.gate_type().and_then(|g| clean(g, MAX_TEXT)),
        svc,
        pax: pax.map(|p| GsxPax {
            board: p.done,
            total: p.total,
        }),
        cargo: cargo.map(|c| GsxCount {
            done: c.done,
            total: c.total,
        }),
        cargo_pct: extras.cargo_pct.filter(|p| boards && *p > 0).map(|p| p.min(100)),
        done: kept.done.iter().map(|(id, at)| (id.to_string(), *at)).collect(),
        last,
        wait: kept.waits.clone(),
        plan_err: state.simbrief().and_then(|s| s.error.clone()),
        deice: kept.deice.clone(),
        msg: kept.msg.clone(),
    };
    trim(&mut b);
    b
}

fn trim(b: &mut GsxBlock) {
    let over = |b: &GsxBlock| size(b) > BLOCK_MAX_BYTES;
    if over(b) {
        b.plan_err = None;
    }
    if over(b) {
        b.msg = None;
    }
    while over(b) && b.wait.pop().is_some() {}
    if over(b) {
        b.cargo_pct = None;
    }
    if over(b) {
        b.gate_type = None;
    }
    while over(b) {
        match b.svc.iter().rposition(|s| s.id != "Boarding") {
            Some(i) => drop(b.svc.remove(i)),
            None => break,
        }
    }
    if over(b) {
        b.last = None;
    }
    if over(b) {
        b.gate = None;
    }
}

/// A gate name trimmed (GSX may pad it, Any2GSX trims it too), or None.
/// Never cut: the EFB sends the name back and only an exact match is
/// selected (by GSX's own identifiers of it, [`super::commands::plan`]).
fn gate_name(s: &str) -> Option<String> {
    let t = s.trim();
    let ok = !t.is_empty() && t.encode_utf16().count() <= MAX_TEXT && !t.chars().any(char::is_control);
    ok.then(|| t.to_string())
}

/// What there is to send of GSX's gates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateList {
    /// No valid airport, or no gate.
    Nothing,
    List(GsxParkings),
    /// More than the EFB accepts. Nothing is sent then: from a part of the
    /// list the EFB could take the wrong gate for the only match.
    TooBig {
        apt: String,
        names: usize,
    },
}

/// The gate names of GSX's airport, trimmed, each as often as GSX has it, so
/// the EFB sees a name that is ambiguous. A name over 24 UTF-16 units after
/// trimming is left out, not cut.
pub fn gate_list(state: &GsxState) -> GateList {
    let Some(apt) = state.airport().and_then(icao) else {
        return GateList::Nothing;
    };
    let (names, spans): (Vec<String>, Vec<u8>) = {
        let named = |p: &Parking| Some((gate_name(p.gate_name.as_deref()?)?, p.span));
        state.parkings().iter().filter_map(named).unzip()
    };
    if names.is_empty() {
        return GateList::Nothing;
    }
    let spans = spans.iter().any(|s| *s > 0).then_some(spans);
    let mut p = GsxParkings { apt, names, spans };
    let fits = |p: &GsxParkings| serde_json::to_string(p).is_ok_and(|s| s.len() <= PARKINGS_MAX_BYTES);
    // The names go before: without the wingspans the list is still whole.
    if !fits(&p) {
        p.spans = None;
    }
    if p.names.len() > PARKINGS_MAX_NAMES || !fits(&p) {
        return GateList::TooBig {
            names: p.names.len(),
            apt: p.apt,
        };
    }
    GateList::List(p)
}

/// The gate list, when there is one to send.
pub fn parkings(state: &GsxState) -> Option<GsxParkings> {
    match gate_list(state) {
        GateList::List(p) => Some(p),
        GateList::Nothing | GateList::TooBig { .. } => None,
    }
}

/// Decides when the block and the gate list go on a frame.
#[derive(Debug, Default)]
pub struct Emitter {
    sent: Option<GsxBlock>,
    sent_at: Option<Instant>,
    parkings: Option<(String, Instant)>,
    bills: Option<(Vec<GsxBill>, Instant)>,
    /// When the block went away, and when `null` last went out.
    gone: Option<(Instant, Instant)>,
}

impl Emitter {
    /// `None`: leave the field off this frame. `Some(Some(b))`: send the
    /// block. `Some(None)`: send `null` (GSX went away): at once, then on
    /// the heartbeat for 15 s, then nothing.
    pub fn on_frame(&mut self, now: Instant, current: Option<GsxBlock>) -> Option<Option<GsxBlock>> {
        let Some(cur) = current else {
            self.sent_at = None;
            self.parkings = None;
            self.bills = None;
            if self.sent.take().is_some() {
                self.gone = Some((now, now));
                return Some(None);
            }
            let (since, last) = self.gone?;
            if now.saturating_duration_since(since) >= NULL_FOR {
                self.gone = None;
                return None;
            }
            if now.saturating_duration_since(last) < HEARTBEAT {
                return None;
            }
            self.gone = Some((since, now));
            return Some(None);
        };
        self.gone = None;
        let age = self.sent_at.map(|t| now.saturating_duration_since(t));
        let due = match (&self.sent, age) {
            (None, _) | (_, None) => true,
            (Some(prev), Some(age)) if *prev == cur => age >= HEARTBEAT,
            (Some(_), Some(age)) => age >= CHANGE_EVERY,
        };
        if !due {
            return None;
        }
        self.sent = Some(cur.clone());
        self.sent_at = Some(now);
        Some(Some(cur))
    }

    /// True when the receipts should go on this frame: they changed, or 60 s
    /// passed. Never without one.
    pub fn bills_due(&mut self, bills: &[GsxBill], now: Instant) -> bool {
        if bills.is_empty() {
            return false;
        }
        let due = match &self.bills {
            Some((sent, at)) if sent == bills => now.saturating_duration_since(*at) >= BILLS_EVERY,
            _ => true,
        };
        if due {
            self.bills = Some((bills.to_vec(), now));
        }
        due
    }

    /// True when the gate list of `apt` should go on this frame: the
    /// airport changed, or 60 s passed since the last send for it.
    pub fn parkings_due(&mut self, apt: &str, now: Instant) -> bool {
        let due = match &self.parkings {
            Some((a, at)) if a == apt => now.saturating_duration_since(*at) >= PARKINGS_EVERY,
            _ => true,
        };
        if due {
            self.parkings = Some((apt.to_string(), now));
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixtures;
    use super::super::msg::Msg;
    use super::*;
    use serde_json::{json, Value};

    fn put(st: &mut GsxState, v: &Value) {
        if let Msg::Update(u) = Msg::parse(v) {
            st.apply(u);
        }
    }

    fn state_with(services: Value, parkings: Vec<String>) -> GsxState {
        let mut st = GsxState::default();
        let pk: Vec<Value> = parkings.iter().map(|n| json!({"uiGateName": n})).collect();
        put(
            &mut st,
            &json!({"type":"snapshot","services":services,"handlerData":{
                "airport":{"icao":"EHAM","parkings":pk},
                "gate":{"uiName":"H-Pier | Gate H1 ","uiGateName":" Gate H1 ","uiType":"Gate Medium"}}}),
        );
        st
    }

    fn svc(id: &str, state: u8) -> Value {
        json!({"id":id,"stateRaw":state,"canTrigger":true,"progressText":"3/3"})
    }

    /// Boarding in `state` with a detail.
    fn boarding(state: u8, detail: Value) -> GsxState {
        let mut s = svc("Boarding", state);
        s["detail"] = detail;
        state_with(json!([s]), vec![])
    }

    fn plain(st: &GsxState, ex: &SimExtras) -> GsxBlock {
        block(st, ex, None, &Kept::default())
    }

    fn wait(id: &str, t: &str, at: u64) -> GsxWait {
        let (id, t) = (id.into(), t.into());
        GsxWait { id, t, at }
    }

    fn blk(gate: &str) -> GsxBlock {
        GsxBlock {
            v: 1,
            apt: None,
            gate: Some(gate.into()),
            gate_type: None,
            svc: vec![],
            pax: None,
            cargo: None,
            cargo_pct: None,
            done: BTreeMap::new(),
            last: None,
            wait: vec![],
            plan_err: None,
            deice: None,
            msg: None,
        }
    }

    #[test]
    fn block_has_the_wire_shape() {
        let mut st = GsxState::default();
        for m in fixtures::board().lines.iter().filter(|l| l.at <= 1_312_311) {
            put(&mut st, &m.msg);
        }
        let last = CmdResult {
            id: "c1".into(),
            ok: false,
            code: None,
        };
        let ex = SimExtras {
            cargo_pct: Some(54),
            ..SimExtras::default()
        };
        let kept = Kept {
            done: Done::from([("Catering", 1_796_000_444_305)]),
            waits: vec![wait("Boarding", "open the nose hold", 1_796_000_444_306)],
            deice: Some(GsxDeice {
                at: 1_796_000_444_307,
                kind: Some(4),
            }),
            msg: Some(GsxMsg {
                t: "Please set the parking brake".into(),
                at: 1_796_000_444_308,
            }),
        };
        let other = "SimBrief aircraft XX1A is not the one here";
        let sb = json!({"status":"error","error":other,"gen":1});
        put(&mut st, &json!({"type":"patch","path":"/simbrief","value":sb}));
        let v: Value = serde_json::to_value(block(&st, &ex, Some(last), &kept)).unwrap();
        assert_eq!(v["svc"].as_array().unwrap().len(), 12);
        assert_eq!(v["svc"][3], json!({"id":"Boarding","s":5,"c":false}));
        let mut rest = v.clone();
        rest.as_object_mut().unwrap().remove("svc");
        let want = json!({
            "v":1, "apt":"EHAM", "gate":"Gate H1", "gateType":"Gate Medium",
            "pax":{"board":11,"total":11}, "cargo":{"done":1,"total":2}, "cargoPct":54,
            "done":{"Catering":1_796_000_444_305u64},
            "last":{"id":"c1","ok":false,"code":null},
            "wait":[{"id":"Boarding","t":"open the nose hold","at":1_796_000_444_306u64}],
            "planErr":"SimBrief aircraft XX1A is not the one here",
            "deice":{"at":1_796_000_444_307u64,"type":4},
            "msg":{"t":"Please set the parking brake","at":1_796_000_444_308u64},
        });
        assert_eq!(rest, want, "no ver, no progress text");
    }

    #[test]
    fn pax_falls_back_to_the_l_vars_only_while_boarding_runs() {
        let ex = |board, total| SimExtras {
            pax_board: Some(board),
            pax_total: Some(total),
            ..SimExtras::default()
        };
        for state in 1..=7 {
            let st = boarding(state, json!({}));
            let want = matches!(state, 4 | 5 | 7).then_some(GsxPax { board: 10, total: 150 });
            assert_eq!(plain(&st, &ex(10, 150)).pax, want, "{state}");
        }
        let st = boarding(5, json!({}));
        assert_eq!(plain(&st, &ex(20, 10)).pax, None, "board above total");
        assert_eq!(plain(&st, &ex(0, 5000)).pax, None, "above 1000");
        let st = boarding(5, json!({"pax":{"done":4,"total":11}}));
        let want = Some(GsxPax { board: 4, total: 11 });
        assert_eq!(plain(&st, &ex(10, 150)).pax, want, "GSX's own detail first");
        let st = boarding(5, json!({"pax":{"done":12,"total":11}}));
        let want = Some(GsxPax { board: 10, total: 150 });
        assert_eq!(plain(&st, &ex(10, 150)).pax, want, "a bad detail is no detail");
    }

    #[test]
    fn cargo_is_summed_and_validated() {
        let hold = |done: u32, total: u32| json!({"hold":"x","done":done,"total":total});
        let cargo = |holds: Value| plain(&boarding(5, json!({"cargo":holds})), &SimExtras::default()).cargo;
        let want = Some(GsxCount { done: 3, total: 6 });
        assert_eq!(cargo(json!([hold(1, 1), hold(2, 5)])), want);
        assert_eq!(cargo(json!([hold(3, 2)])), None, "more than there is");
        assert_eq!(cargo(json!([hold(1, 900), hold(1, 101)])), None, "above 1000");
        assert_eq!(cargo(json!([])), None);
        assert_eq!(cargo(json!([hold(u32::MAX, u32::MAX), hold(5, u32::MAX)])), None);
    }

    #[test]
    fn the_cargo_percent_only_goes_out_while_boarding_runs() {
        for state in 1..=7 {
            let ex = |p| SimExtras {
                cargo_pct: p,
                ..SimExtras::default()
            };
            let st = boarding(state, json!({}));
            let want = matches!(state, 4 | 5 | 7).then_some(35);
            assert_eq!(plain(&st, &ex(Some(35))).cargo_pct, want, "{state}");
            assert_eq!(plain(&st, &ex(None)).cargo_pct, None);
            assert_eq!(plain(&st, &ex(Some(0))).cargo_pct, None, "an L:var nobody set reads 0");
            assert_eq!(plain(&st, &ex(Some(1))).cargo_pct, want.map(|_| 1));
            assert_eq!(plain(&st, &ex(Some(255))).cargo_pct, want.map(|_| 100));
        }
        let st = state_with(json!([]), vec![]);
        let ex = SimExtras {
            cargo_pct: Some(35),
            ..SimExtras::default()
        };
        assert_eq!(plain(&st, &ex).cargo_pct, None, "no Boarding at all");
    }

    #[test]
    fn states_1_to_7_pass_and_the_others_drop_the_service() {
        for state in 0..=9u8 {
            let b = plain(&state_with(json!([svc("GPU", state)]), vec![]), &SimExtras::default());
            assert_eq!(b.svc.len(), usize::from((1..=7).contains(&state)), "{state}");
        }
    }

    #[test]
    fn thirteen_services_are_capped_to_the_twelve_known_ids() {
        let mut list: Vec<Value> = SERVICE_IDS.iter().map(|i| svc(i, 1)).collect();
        list.push(svc("Pushback", 1));
        list.push(svc("GPU", 5));
        let b = plain(&state_with(json!(list), vec![]), &SimExtras::default());
        assert_eq!(b.svc.len(), 12);
        assert!(b.svc.iter().all(|s| s.id != "Pushback"));
    }

    #[test]
    fn the_fullest_real_block_fits_the_budget() {
        let list: Vec<Value> = SERVICE_IDS.iter().map(|i| svc(i, 7)).collect();
        let mut st = state_with(json!(list), vec![]);
        let gate = json!({"uiGateName":"\u{e4}".repeat(24),"uiType":"\u{e4}".repeat(24)});
        let hd = json!({"airport":{"icao":"EHAM"},"gate":gate});
        put(&mut st, &json!({"type":"patch","path":"/handlerData","value":hd}));
        let ex = SimExtras {
            pax_board: Some(999),
            pax_total: Some(1000),
            cargo_pct: Some(100),
            ..SimExtras::default()
        };
        let done = Done::from([("Boarding", u64::MAX), ("Catering", u64::MAX), ("Refueling", u64::MAX)]);
        let last = CmdResult {
            id: "i".repeat(32),
            ok: false,
            code: Some("c".repeat(32)),
        };
        // Every field at its longest, in letters of one, two and three bytes.
        for (letter, plan_err, msg, waits) in [
            ("e", true, true, 3),
            ("\u{e4}", false, false, 3),
            ("\u{20ac}", false, false, 3),
        ] {
            let text = |n: usize| letter.repeat(n);
            let deice = Some(GsxDeice {
                at: u64::MAX,
                kind: Some(4),
            });
            let kept = Kept {
                done: done.clone(),
                waits: (0..3).map(|_| wait("OperateJetways", &text(48), u64::MAX)).collect(),
                deice,
                msg: Some(GsxMsg {
                    t: text(100),
                    at: u64::MAX,
                }),
            };
            let sb = json!({"status":"error","error":text(120)});
            put(&mut st, &json!({"type":"patch","path":"/simbrief","value":sb}));
            let b = block(&st, &ex, Some(last.clone()), &kept);
            assert!(size(&b) <= BLOCK_MAX_BYTES, "{}", size(&b));
            assert_eq!(b.svc.len(), 12);
            let got = (b.plan_err.is_some(), b.msg.is_some(), b.wait.len());
            assert_eq!(got, (plan_err, msg, waits), "{letter}: {}", size(&b));
            assert_eq!((b.deice.is_some(), b.done.len()), (true, 3));
            assert!(b.cargo_pct.is_some() && b.gate_type.is_some() && b.last.is_some());
        }
    }

    #[test]
    fn an_oversized_block_is_trimmed_in_order_and_keeps_done_and_boarding() {
        let full = |services: usize, code: usize| {
            let mut b = blk("A1");
            b.gate_type = Some("Gate Medium".into());
            b.cargo_pct = Some(35);
            b.done = BTreeMap::from([("Boarding".to_string(), 1)]);
            b.svc = (0..services)
                .map(|i| GsxSvc {
                    id: if i == 1 { "Boarding".into() } else { format!("S{i}") },
                    s: 5,
                    c: Some(true),
                })
                .collect();
            let code = Some("c".repeat(code));
            b.last = Some(GsxLast {
                id: "c1".into(),
                ok: true,
                code,
            });
            b
        };
        // A `last` that leaves exactly `spare` bytes too few.
        let over_by = |n: usize| {
            let base = size(&full(12, 0));
            full(12, BLOCK_MAX_BYTES - base + n)
        };
        let mut b = over_by(0);
        trim(&mut b);
        assert_eq!(b, over_by(0), "fits: untouched");
        // What the EFB misses least goes first: the plan's error, then the
        // message, then the waits from the last, before anything else.
        let message = Some(GsxMsg {
            t: "Please wait".into(),
            at: 3,
        });
        let with = |b: GsxBlock| GsxBlock {
            plan_err: Some("another plan".into()),
            msg: message.clone(),
            wait: vec![wait("Boarding", "a", 1), wait("Boarding", "b", 2)],
            ..b
        };
        let of = |b: GsxBlock| size(&b) - size(&blk("A1"));
        let err = of(GsxBlock {
            plan_err: Some("another plan".into()),
            ..blk("A1")
        });
        let msg = of(GsxBlock {
            msg: message.clone(),
            ..blk("A1")
        });
        let both = of(GsxBlock {
            wait: with(blk("A1")).wait,
            ..blk("A1")
        });
        let last = both
            - of(GsxBlock {
                wait: vec![wait("Boarding", "a", 1)],
                ..blk("A1")
            });
        let trimmed = |n: usize| {
            let base = size(&with(full(12, 0)));
            let mut b = with(full(12, BLOCK_MAX_BYTES - base + n));
            trim(&mut b);
            let rest = GsxBlock {
                plan_err: None,
                msg: None,
                wait: vec![],
                ..b.clone()
            };
            assert!(size(&b) <= BLOCK_MAX_BYTES);
            let texts = (b.plan_err.is_some(), b.msg.is_some(), b.wait.len());
            (texts, rest.cargo_pct.is_some())
        };
        assert_eq!(trimmed(0), ((true, true, 2), true));
        assert_eq!(trimmed(1), ((false, true, 2), true));
        assert_eq!(trimmed(err), ((false, true, 2), true));
        assert_eq!(trimmed(err + 1), ((false, false, 2), true));
        let err = err + msg;
        assert_eq!(trimmed(err), ((false, false, 2), true));
        assert_eq!(trimmed(err + 1), ((false, false, 1), true));
        assert_eq!(trimmed(err + last), ((false, false, 1), true));
        assert_eq!(trimmed(err + last + 1), ((false, false, 0), true));
        assert_eq!(trimmed(err + both), ((false, false, 0), true));
        assert_eq!(
            trimmed(err + both + 1),
            ((false, false, 0), false),
            "then what went first before"
        );

        let mut b = over_by(1);
        trim(&mut b);
        assert!(
            b.cargo_pct.is_none() && b.gate_type.is_some(),
            "the cargo percent goes first"
        );
        let mut b = over_by(20);
        trim(&mut b);
        assert!(b.gate_type.is_none(), "then the gate type");
        assert_eq!(b.svc.len(), 12);
        let mut b = over_by(100);
        trim(&mut b);
        assert!(
            b.svc.len() < 12 && b.svc[1].id == "Boarding",
            "then services from the end"
        );
        assert!(b.last.is_some());
        let mut b = full(12, 3000);
        trim(&mut b);
        let ids: Vec<&str> = b.svc.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["Boarding"]);
        assert!(b.last.is_none() && b.gate.is_some(), "then last");
        assert_eq!(b.done.len(), 1);
        let mut b = blk(&"g".repeat(3000));
        b.done = BTreeMap::from([("Boarding".to_string(), 1)]);
        trim(&mut b);
        assert!(b.gate.is_none() && b.done.len() == 1, "then the gate");
    }

    #[test]
    fn the_recordings_gate_list_has_every_name_as_often_as_gsx() {
        let mut st = GsxState::default();
        put(&mut st, &fixtures::board().handler_data());
        assert_eq!(st.parkings().len(), 284);
        let p = parkings(&st).unwrap();
        let want: Vec<&str> = st
            .parkings()
            .iter()
            .map(|p| p.gate_name.as_deref().unwrap().trim())
            .collect();
        assert_eq!(p.names, want, "in GSX's order");
        let times = |n: &str| p.names.iter().filter(|x| *x == n).count();
        assert_eq!((times("Gate H1"), times("Gate 16")), (1, 2));
        assert!(p.names.iter().all(|n| n == n.trim()));
        assert!(serde_json::to_string(&p).unwrap().len() <= PARKINGS_MAX_BYTES);
    }

    #[test]
    fn a_name_twice_is_listed_twice_however_it_is_padded() {
        let names = [" D 7 ", "D 7", "D 8", "d 8"].map(String::from).to_vec();
        let p = parkings(&state_with(json!([]), names)).unwrap();
        assert_eq!(p.names, ["D 7", "D 7", "D 8", "d 8"]);
    }

    /// Gates of this name and wingspan, in GSX's handlerData.
    fn spanned(gates: &[(&str, Value)]) -> Option<GsxParkings> {
        let of = |(n, s): &(&str, Value)| json!({"uiGateName":n,"maxWingspan":s});
        let pk: Vec<Value> = gates.iter().map(of).collect();
        let mut st = GsxState::default();
        let hd = json!({"airport":{"icao":"XAAA","parkings":pk}});
        put(&mut st, &json!({"type":"snapshot","handlerData":hd}));
        parkings(&st)
    }

    #[test]
    fn the_wingspans_are_beside_the_names() {
        let long = "x".repeat(25);
        let p = spanned(&[
            (" D 7 ", json!(36)),
            (&long, json!(24)),
            ("D 8", json!(999.0)),
            ("", json!(24)),
            ("D 9", json!(79.6)),
        ]);
        let v = serde_json::to_value(p.unwrap()).unwrap();
        let want = json!({"apt":"XAAA","names":["D 7","D 8","D 9"],"spans":[36, 0, 80]});
        assert_eq!(v, want, "of the names that are sent only");
        let p = spanned(&[("D 7", json!(999.0)), ("D 8", json!(null)), (&long, json!(24))]);
        assert!(!serde_json::to_string(&p).unwrap().contains("spans"), "all unknown");
    }

    #[test]
    fn a_list_that_is_too_big_with_the_wingspans_goes_without() {
        let list = |n: usize, last: usize| {
            let names: Vec<String> = (0..n)
                .map(|i| format!("{i:03}{}", "y".repeat(if i == 0 { last } else { 21 })))
                .collect();
            let gates: Vec<(&str, Value)> = names.iter().map(|n| (n.as_str(), json!(36))).collect();
            spanned(&gates)
        };
        // Each of 24 is 27 bytes as a name and 3 as a wingspan; with the frame
        // of both 25 + 11 bytes, less a comma each.
        let p = list(271, 21).unwrap();
        let bytes = serde_json::to_string(&p).unwrap().len();
        assert_eq!((p.spans.map(|s| s.len()), bytes), (Some(271), 25 + 11 + 271 * 30 - 2));
        assert!(bytes <= PARKINGS_MAX_BYTES && bytes + 30 > PARKINGS_MAX_BYTES);
        assert!(list(272, 19).unwrap().spans.is_some(), "8192 bytes");
        assert!(list(272, 20).unwrap().spans.is_none(), "8193");
        for n in [272, 302] {
            let p = list(n, 21).unwrap();
            assert_eq!((p.names.len(), p.spans), (n, None));
        }
        assert_eq!(list(303, 21), None, "as before");
    }

    #[test]
    fn a_bad_airport_is_left_out() {
        let mut st = GsxState::default();
        put(
            &mut st,
            &json!({"type":"snapshot","handlerData":{"airport":{"icao":"AMS"}}}),
        );
        assert_eq!(plain(&st, &SimExtras::default()).apt, None);
        assert_eq!(parkings(&st), None);
    }

    #[test]
    fn unchanged_block_goes_out_at_0_and_4_5_s_only() {
        let (mut e, t0) = (Emitter::default(), Instant::now());
        let b = blk("A1");
        let mut sent = vec![];
        for i in 0..=12u64 {
            let now = t0 + Duration::from_millis(i * 500);
            if e.on_frame(now, Some(b.clone())).is_some() {
                sent.push(i * 500);
            }
        }
        assert_eq!(sent, vec![0, 4500]);
    }

    #[test]
    fn a_parked_5_s_heartbeat_carries_the_block_every_time() {
        let (mut e, t0) = (Emitter::default(), Instant::now());
        let b = blk("A1");
        for i in 0..6u64 {
            let now = t0 + Duration::from_secs(i * 5);
            assert!(e.on_frame(now, Some(b.clone())).is_some(), "{i}");
        }
    }

    #[test]
    fn clean_counts_utf16_units_like_the_efb() {
        // U+1F6EB is two UTF-16 code units.
        let plane = "\u{1F6EB}";
        let s = clean(&plane.repeat(30), 48).unwrap();
        assert_eq!(s.encode_utf16().count(), 48);
        assert_eq!(s.chars().count(), 24);
        assert_eq!(clean(&format!("a{plane}"), 2).as_deref(), Some("a"));
        assert_eq!(clean("abc", 2).as_deref(), Some("ab"));
        assert_eq!(clean(plane, 1), None, "nothing fits");
    }

    #[test]
    fn a_change_waits_for_the_one_second_gap() {
        let (mut e, t0) = (Emitter::default(), Instant::now());
        assert!(e.on_frame(t0, Some(blk("A1"))).is_some());
        let at = |ms| t0 + Duration::from_millis(ms);
        assert_eq!(e.on_frame(at(400), Some(blk("A2"))), None);
        assert_eq!(e.on_frame(at(500), Some(blk("A2"))), None);
        assert_eq!(e.on_frame(at(1000), Some(blk("A2"))), Some(Some(blk("A2"))));
    }

    #[test]
    fn gone_gives_one_null_and_a_restart_gives_null_then_a_full_block() {
        let (mut e, t0) = (Emitter::default(), Instant::now());
        let at = |ms| t0 + Duration::from_millis(ms);
        assert!(e.on_frame(at(0), Some(blk("A1"))).is_some());
        assert_eq!(e.on_frame(at(100), None), Some(None));
        assert_eq!(e.on_frame(at(200), None), None);
        assert_eq!(e.on_frame(at(300), None), None);
        assert_eq!(e.on_frame(at(400), Some(blk("A1"))), Some(Some(blk("A1"))));
        assert_eq!(e.on_frame(at(500), None), Some(None), "restart: null first");
    }

    #[test]
    fn null_repeats_on_the_heartbeat_for_15_s_then_goes_absent() {
        let (mut e, t0) = (Emitter::default(), Instant::now());
        assert!(e.on_frame(t0, Some(blk("A1"))).is_some());
        let mut nulls = vec![];
        for i in 1..=50u64 {
            let ms = i * 500;
            let got = e.on_frame(t0 + Duration::from_millis(ms), None);
            assert!(matches!(got, None | Some(None)), "{ms}");
            if got.is_some() {
                nulls.push(ms);
            }
        }
        // Gone at 500 ms: null then, every 4.5 s, and nothing from 15.5 s.
        assert_eq!(nulls, vec![500, 5000, 9500, 14000]);
    }

    #[test]
    fn a_block_that_comes_back_stops_the_nulls() {
        let (mut e, t0) = (Emitter::default(), Instant::now());
        let at = |ms| t0 + Duration::from_millis(ms);
        assert!(e.on_frame(at(0), Some(blk("A1"))).is_some());
        assert_eq!(e.on_frame(at(500), None), Some(None));
        assert_eq!(e.on_frame(at(1000), Some(blk("A1"))), Some(Some(blk("A1"))));
        assert_eq!(e.on_frame(at(1500), Some(blk("A1"))), None);
        assert_eq!(e.on_frame(at(2000), None), Some(None));
        assert_eq!(e.on_frame(at(5000), None), None);
        assert_eq!(e.on_frame(at(6500), None), Some(None), "4.5 s after the new gone");
    }

    #[test]
    fn parkings_go_out_on_change_and_every_60_s() {
        let (mut e, t0) = (Emitter::default(), Instant::now());
        let at = |s| t0 + Duration::from_secs(s);
        assert!(e.parkings_due("EHAM", at(0)));
        assert!(!e.parkings_due("EHAM", at(1)));
        assert!(!e.parkings_due("EHAM", at(59)));
        assert!(e.parkings_due("EHAM", at(60)));
        assert!(!e.parkings_due("EHAM", at(61)));
        assert!(e.parkings_due("EGLL", at(62)), "airport changed");
    }

    fn bill(op: &str, at: u64) -> GsxBill {
        GsxBill {
            at,
            apt: "XAAA".into(),
            k: "CATERING".into(),
            op: op.into(),
            cur: "€".into(),
            amt: 47.25,
        }
    }

    #[test]
    fn receipts_go_out_on_change_and_every_60_s() {
        let (mut e, t0) = (Emitter::default(), Instant::now());
        let at = |s| t0 + Duration::from_secs(s);
        let one = [bill("Acme", 1)];
        let two = [bill("Acme", 1), bill("Acme", 2)];
        assert!(!e.bills_due(&[], at(0)));
        assert!(e.bills_due(&one, at(1)));
        assert!(!e.bills_due(&one, at(2)));
        assert!(!e.bills_due(&one, at(60)));
        assert!(e.bills_due(&one, at(61)));
        assert!(e.bills_due(&two, at(62)), "another one");
        assert!(!e.bills_due(&two, at(63)));
        assert!(!e.bills_due(&[], at(64)));
        // GSX was away: a viewer may have joined.
        assert_eq!(e.on_frame(at(65), None), None);
        assert!(e.bills_due(&two, at(66)));
    }

    #[test]
    fn a_list_too_big_for_the_efb_is_no_list() {
        let list = |n: usize, len: usize| {
            let names: Vec<String> = (0..n).map(|i| format!("{i:03}{}", "y".repeat(len - 3))).collect();
            let p = parkings(&state_with(json!([]), names));
            if let Some(p) = &p {
                assert_eq!(p.names.len(), n, "never a part of it");
                assert!(serde_json::to_string(p).unwrap().len() <= PARKINGS_MAX_BYTES);
            }
            p.is_some()
        };
        assert!(list(400, 10));
        assert!(!list(401, 10), "over 400 names");
        // `{"apt":"EHAM","names":[]}` is 25 bytes, each name 24 + 3, one comma less.
        assert!(list(302, 24));
        assert!(!list(303, 24), "over 8 KB");
        // Names that are left out do not count.
        let mut names: Vec<String> = (0..400).map(|i| format!("D {i}")).collect();
        names.extend((0..50).map(|_| "x".repeat(25)));
        assert_eq!(parkings(&state_with(json!([]), names)).unwrap().names.len(), 400);
    }

    #[test]
    fn gate_names_over_24_units_are_dropped_not_cut() {
        let plane = "\u{1F6EB}";
        let names = vec![
            "D 7".to_string(),
            "x".repeat(24),
            "x".repeat(25),
            plane.repeat(12),
            plane.repeat(13),
            " D 8 ".to_string(),
            format!("  {}  ", "y".repeat(24)),
            format!(" {} ", "z".repeat(25)),
        ];
        let p = parkings(&state_with(json!([]), names)).unwrap();
        let want = [
            "D 7".into(),
            "x".repeat(24),
            plane.repeat(12),
            "D 8".into(),
            "y".repeat(24),
        ];
        assert_eq!(p.names, want, "trimmed; over 24 after the trim dropped");
    }

    fn frame() -> crate::frame::Frame {
        use crate::frame::*;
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

    #[test]
    fn frame_serialises_gsx_absent_null_or_object() {
        let mut f = frame();
        assert!(!f.to_json().contains("gsx"));
        f.gsx = Some(None);
        assert!(f.to_json().contains("\"gsx\":null"));
        assert!(f.to_json_with_tl(Some("0123456789ab")).contains("\"gsx\":null"));
        let back: crate::frame::Frame = serde_json::from_str(&f.to_json()).unwrap();
        assert_eq!(back.gsx, Some(None));
        f.gsx = Some(Some(blk("A1")));
        let v: Value = serde_json::from_str(&f.to_json()).unwrap();
        assert_eq!(v["gsx"]["gate"], "A1");
        let v: Value = serde_json::from_str(&f.to_json_with_tl(Some("0123456789ab"))).unwrap();
        assert_eq!(v["gsx"]["gate"], "A1");
        assert_eq!(v["own"]["tl"], "0123456789ab");
        let back: crate::frame::Frame = serde_json::from_str(&f.to_json()).unwrap();
        assert_eq!(back.gsx, Some(Some(blk("A1"))));
    }

    #[test]
    fn traffic_is_dropped_before_the_gsx_blocks() {
        use crate::frame::*;
        let list: Vec<Value> = SERVICE_IDS.iter().map(|i| svc(i, 5)).collect();
        let names: Vec<String> = (0..400).map(|i| format!("Stand {i:03} North")).collect();
        let st = state_with(json!(list), names);
        let mut f = frame();
        f.gsx = Some(Some(plain(&st, &SimExtras::default())));
        f.gsx_parkings = parkings(&st);
        f.traffic = Some(
            (0..150)
                .map(|i| Traffic {
                    id: format!("t{i}"),
                    callsign: Some(format!("TST{i:03}")),
                    lat: 52.3 + i as f64 * 0.001,
                    lon: 4.7,
                    alt_ft: 3000.0,
                    gs_kt: 180.0,
                    hdg: 70.0,
                    on_ground: Some(false),
                    kind: None,
                    from: None,
                    to: None,
                })
                .collect(),
        );
        let before = f.gsx.clone();
        let parkings_before = f.gsx_parkings.clone();
        f.gsx_bills = Some((0..8).map(|i| bill(&"\u{20ac}".repeat(24), u64::MAX - i)).collect());
        let bills = f.gsx_bills.clone();
        let f = f.fit_to_budget();
        assert!(f.to_json().len() <= MAX_FRAME_BYTES);
        assert!(f.to_json().contains("\"gsxParkings\":{\"apt\":\"EHAM\""));
        assert!(f.to_json_with_tl(Some("0123456789ab")).contains("\"gsxParkings\""));
        assert_eq!(f.gsx, before);
        assert_eq!(f.gsx_parkings, parkings_before);
        assert_eq!(f.gsx_bills, bills);
        let v: Value = serde_json::from_str(&f.to_json_with_tl(Some("0123456789ab"))).unwrap();
        assert_eq!(v["gsxBills"][7]["amt"], 47.25);
        assert!(f.traffic.as_ref().is_some_and(|t| t.len() < 150), "traffic trimmed");
    }
}
