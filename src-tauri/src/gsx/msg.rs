//! The Remote API's messages (wire protocol 1), cut down on arrival to the
//! few fields SkyNexus uses: one handlerData patch is 1.7 MB, so nothing of
//! a raw message is kept. Lenient by design: unknown types and keys are
//! ignored, and a payload of the wrong type counts as not sent, so it can
//! never clear good state.

use serde_json::Value;

use super::bgl::BglList;
use super::billing::{self, Builder, Operators};
use super::detect::Hello;
use super::hands::GateNames;
use super::message::{self, Shown};
use super::receipt::{self, Receipt};

/// The most of a menu page that is kept.
const MENU_ENTRIES: usize = 64;
const MENU_TEXT: usize = 160;
/// The most texts of one service that waits for the pilot, and of each.
const WAITS: usize = 4;
const WAIT_TEXT: usize = 48;
/// The most of what GSX says of a SimBrief plan it does not take.
const PLAN_TEXT: usize = 120;
/// No news: every turnaround starts with it.
const NO_PLAN: &str = "No SimBrief plan loaded";

/// `None`: the message did not carry it. `Some(None)`: GSX removed it
/// (`null`). `Some(Some(_))`: its new value, the whole payload.
pub type Change<T> = Option<Option<T>>;

/// How far something is: passengers or ULDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Count {
    pub done: u32,
    pub total: u32,
}

impl Count {
    pub fn full(self) -> bool {
        self.done >= self.total
    }
}

/// The cargo of a service: the sum over its holds. None when one of them
/// cannot be read, and then it is not full either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cargo {
    pub sum: Option<Count>,
    /// Every hold is full.
    pub full: bool,
}

/// GSX raw states in which a service runs: requested, performing, completing.
pub fn active(state: u8) -> bool {
    matches!(state, 4 | 5 | 7)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub id: String,
    /// GSX raw state: 1 available, 2 unavailable, 3 bypassed, 4 requested,
    /// 5 performing, 6 completed, 7 completing. 0 when unreadable.
    pub state: u8,
    pub can_trigger: bool,
    pub pax: Option<Count>,
    pub cargo: Option<Cargo>,
    pub phase: Option<String>,
    /// What it waits for the pilot to do (`waitConditions`), as texts for the
    /// block. `waitingFor`, another vehicle, is not kept.
    pub waits: Vec<String>,
}

/// One of the airport's parkings: what it can be asked for by, as GSX has it
/// (padded). Which of these are there differs per airport.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parking {
    /// `uiGateName`, the name the gate list carries.
    pub gate_name: Option<String>,
    /// `uiName`, the area and the name.
    pub name: Option<String>,
    /// `uiNameWithParkingSystem`, which menu pages name a parking by.
    pub name_ps: Option<String>,
    /// `bglName`.
    pub bgl: Option<String>,
    pub number: Option<u32>,
    /// The largest wingspan it takes, in whole metres; 0 when that is unknown
    /// or no limit (GSX's 999).
    pub span: u8,
}

impl Parking {
    /// `name` is its gate name, trimmed.
    pub fn is_called(&self, name: &str) -> bool {
        self.gate_name.as_deref().is_some_and(|n| n.trim() == name)
    }
}

/// `handlerData`: where the aircraft is, and what it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Handler {
    /// The airport's ICAO code; None away from an airport GSX handles.
    pub airport: Option<String>,
    /// Every parking that can be told from nothing, so that a value only one
    /// of them has is known to be unique.
    pub parkings: Vec<Parking>,
    /// What the airport's profile says of their BGL names.
    pub bgl: BglList,
    /// What menu pages call them.
    pub names: GateNames,
    pub gate: Option<String>,
    pub gate_type: Option<String>,
    /// The aircraft's ICAO type.
    pub aircraft: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Simbrief {
    pub status: Option<String>,
    pub gen: Option<u64>,
    /// Why GSX does not take the plan, while that is its status.
    pub error: Option<String>,
}

/// What a snapshot or a patch changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Update {
    pub services: Change<Vec<Service>>,
    pub handler: Change<Box<Handler>>,
    pub simbrief: Change<Simbrief>,
    /// The entries of the menu page GSX shows; none when no menu is open.
    pub menu: Change<Vec<String>>,
    /// The bills GSX is making, and the operators.
    pub billing: Change<Vec<Builder>>,
    pub operators: Change<Box<Operators>>,
    /// The message GSX shows; none when it shows nothing.
    pub message: Change<Box<Shown>>,
    /// A receipt GSX has; it is never removed.
    pub receipt: Option<Receipt>,
    /// GSX's `state` of the aircraft, its `parking` key and `menuShown`;
    /// none when the message carries none of them.
    pub spot: Option<Box<SpotUpdate>>,
}

/// What a message says of the aircraft and the menu ([`super::parked::Spot`]).
/// A value that is not understood is none: what GSX does not say clearly
/// counts as not parked, and as a menu shown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpotUpdate {
    pub state: Change<i64>,
    pub parking: Change<String>,
    pub menu_shown: Change<bool>,
}

impl SpotUpdate {
    fn boxed(self) -> Option<Box<SpotUpdate>> {
        (self != SpotUpdate::default()).then(|| Box::new(self))
    }
}

// A message lives only until it is applied (the client keeps at most 256
// while a command waits), so an `Update` of some 200 bytes is not boxed.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    /// Also sent again on an open connection, when GSX attaches to the sim.
    Hello(Hello),
    Update(Update),
    /// `event {topic: "engine"}`: whether GSX runs, and whether it says it
    /// restarts.
    Engine {
        on: bool,
        restarting: bool,
    },
    /// Nothing SkyNexus uses.
    Other,
}

impl Msg {
    /// It says GSX does not run, or can no longer be read.
    pub fn stops(&self) -> bool {
        match self {
            Msg::Engine { on, .. } => !on,
            Msg::Hello(h) => h.open() != Some(true),
            _ => false,
        }
    }

    pub fn parse(v: &Value) -> Msg {
        let of = |k: &str| v.get(k).and_then(Value::as_str);
        match of("type") {
            Some("hello") => parse_hello(v).map_or(Msg::Other, Msg::Hello),
            Some("snapshot") => snapshot(v),
            Some("patch") => patch(v),
            Some("event") if of("topic") == Some("engine") => {
                let flag = |k: &str| v.get(k).and_then(Value::as_bool);
                let restarting = flag("restarting").unwrap_or(false);
                flag("gsxRunning").map_or(Msg::Other, |on| Msg::Engine { on, restarting })
            }
            _ => Msg::Other,
        }
    }
}

/// Parses a `hello` message; None when it is not one we understand. Without
/// `gsxRunning` GSX counts as running.
pub fn parse_hello(v: &Value) -> Option<Hello> {
    if v.get("type")?.as_str()? != "hello" {
        return None;
    }
    // A number, or the same number as a digit string.
    let protocol = match v.get("protocol")? {
        Value::Number(n) => u32::try_from(n.as_u64()?).ok()?,
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => s.parse().ok()?,
        _ => return None,
    };
    let flag = |k: &str| v.get(k).and_then(Value::as_bool);
    Some(Hello::Valid {
        protocol,
        auth_required: flag("authRequired").unwrap_or(false),
        gsx_running: flag("gsxRunning").unwrap_or(true),
    })
}

/// The payloads are top-level keys of the message. One without services and
/// handlerData is empty (GSX sends it before it runs) and says nothing.
fn snapshot(v: &Value) -> Msg {
    let u = Update {
        services: v.get("services").and_then(services),
        handler: v.get("handlerData").and_then(handler),
        simbrief: v.get("simbrief").and_then(simbrief),
        menu: v.get("menu").and_then(menu),
        billing: v.get("billing").and_then(billing::parse),
        operators: v.get("operators").and_then(billing::operators),
        message: v.get("message").and_then(message::parse),
        receipt: v.get("receipt").and_then(receipt::parse),
        spot: SpotUpdate {
            state: v.get("state").map(aircraft_state),
            parking: v.get("parking").map(parking_key),
            menu_shown: v.get("menuShown").map(menu_shown),
        }
        .boxed(),
    };
    if u.services.is_some() || u.handler.is_some() {
        return Msg::Update(u);
    }
    if u.menu.is_none() && u.receipt.is_none() && u.message.is_none() {
        return Msg::Other;
    }
    Msg::Update(Update {
        simbrief: None,
        billing: None,
        operators: None,
        ..u
    })
}

/// `{path, value}`: the new value of one whole top-level key.
fn patch(v: &Value) -> Msg {
    let (Some(path), Some(value)) = (v.get("path").and_then(Value::as_str), v.get("value")) else {
        return Msg::Other;
    };
    let mut u = Update::default();
    match path {
        "/services" => u.services = services(value),
        "/handlerData" => u.handler = handler(value),
        "/simbrief" => u.simbrief = simbrief(value),
        "/menu" => u.menu = menu(value),
        "/billing" => u.billing = billing::parse(value),
        "/operators" => u.operators = billing::operators(value),
        "/message" => u.message = message::parse(value),
        "/receipt" => u.receipt = receipt::parse(value),
        "/state" | "/parking" | "/menuShown" => {
            let mut spot = SpotUpdate::default();
            match path {
                "/state" => spot.state = Some(aircraft_state(value)),
                "/parking" => spot.parking = Some(parking_key(value)),
                _ => spot.menu_shown = Some(menu_shown(value)),
            }
            u.spot = spot.boxed();
        }
        _ => {}
    }
    if u == Update::default() {
        return Msg::Other;
    }
    Msg::Update(u)
}

/// Trimmed, at most `max` UTF-16 code units (the EFB measures JavaScript
/// string length), and None for empty text or control chars.
pub fn clean(s: &str, max: usize) -> Option<String> {
    let t = s.trim();
    if t.is_empty() || t.chars().any(|c| c.is_control()) {
        return None;
    }
    let mut units = 0;
    let cut: String = t
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= max
        })
        .collect();
    Some(cut.trim_end().to_string()).filter(|s| !s.is_empty())
}

/// GSX's `state` of the aircraft: a whole number, or none.
fn aircraft_state(v: &Value) -> Option<i64> {
    v.as_i64()
}

/// The `parking` key: text with something in it, as GSX has it, or none.
fn parking_key(v: &Value) -> Option<String> {
    text(Some(v))
}

fn menu_shown(v: &Value) -> Option<bool> {
    v.as_bool()
}

/// A whole number of 0 or more.
fn num(v: Option<&Value>) -> Option<u32> {
    let v = v?;
    let n = match v.as_u64() {
        Some(n) => n,
        None => v.as_f64().filter(|f| *f >= 0.0 && f.fract() == 0.0)? as u64,
    };
    u32::try_from(n).ok()
}

/// Text with something in it, as GSX has it (not trimmed).
fn text(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?;
    (!s.trim().is_empty()).then(|| s.to_string())
}

fn count(v: &Value) -> Option<Count> {
    Some(Count {
        done: num(v.get("done"))?,
        total: num(v.get("total"))?,
    })
}

fn cargo(v: &Value) -> Option<Cargo> {
    if v.is_null() || v.as_array().is_some_and(Vec::is_empty) {
        return None;
    }
    let holds: Option<Vec<Count>> = v.as_array().and_then(|a| a.iter().map(count).collect());
    let Some(holds) = holds else {
        return Some(Cargo { sum: None, full: false });
    };
    let sum = |f: fn(&Count) -> u32| holds.iter().map(f).fold(0u32, u32::saturating_add);
    Some(Cargo {
        sum: Some(Count {
            done: sum(|c| c.done),
            total: sum(|c| c.total),
        }),
        full: holds.iter().all(|c| c.full()),
    })
}

/// The texts of `waitConditions`, each once; none when it is no list.
fn waits(v: Option<&Value>) -> Vec<String> {
    let list = v.and_then(Value::as_array);
    let texts = list.into_iter().flatten().filter_map(Value::as_str);
    let mut out: Vec<String> = vec![];
    for t in texts.filter_map(|t| clean(t, WAIT_TEXT)) {
        if out.len() < WAITS && !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

fn service(v: &Value) -> Option<Service> {
    let detail = v.get("detail");
    let of = |k: &str| detail.and_then(|d| d.get(k));
    Some(Service {
        id: v.get("id")?.as_str()?.to_string(),
        state: num(v.get("stateRaw")).and_then(|n| u8::try_from(n).ok()).unwrap_or(0),
        can_trigger: v.get("canTrigger").and_then(Value::as_bool).unwrap_or(false),
        pax: of("pax").and_then(count),
        cargo: of("cargo").and_then(cargo),
        phase: text(of("phase")),
        waits: waits(of("waitConditions")),
    })
}

fn services(v: &Value) -> Change<Vec<Service>> {
    if v.is_null() {
        return Some(None);
    }
    let list = v.as_array()?;
    let got: Vec<Service> = list.iter().filter_map(service).collect();
    // A list of which nothing can be read is not an empty list.
    (list.is_empty() || !got.is_empty()).then_some(Some(got))
}

/// The texts of the page's entries, the start of them.
fn menu(v: &Value) -> Change<Vec<String>> {
    if v.is_null() {
        return Some(None);
    }
    let entries = v.get("entries")?.as_array()?;
    let texts = entries.iter().filter_map(Value::as_str);
    let start = |s: &str| s.chars().take(MENU_TEXT).collect();
    Some(Some(texts.take(MENU_ENTRIES).map(start).collect()))
}

/// A wingspan of 200 m and up is no limit.
fn span(v: Option<&Value>) -> u8 {
    let m = v.and_then(Value::as_f64).map_or(0.0, f64::round);
    if (1.0..200.0).contains(&m) {
        m as u8
    } else {
        0
    }
}

pub fn parking(v: &Value) -> Option<Parking> {
    let p = Parking {
        gate_name: text(v.get("uiGateName")),
        name: text(v.get("uiName")),
        name_ps: text(v.get("uiNameWithParkingSystem")),
        bgl: text(v.get("bglName")),
        number: num(v.get("number")),
        span: span(v.get("maxWingspan")),
    };
    let without = Parking { span: 0, ..p.clone() };
    (without != Parking::default()).then_some(p)
}

fn handler(v: &Value) -> Change<Box<Handler>> {
    if v.is_null() {
        return Some(None);
    }
    v.as_object()?;
    let at = |p: &str| v.pointer(p);
    let parkings = at("/airport/parkings").and_then(Value::as_array);
    let parkings: Vec<Parking> = parkings.into_iter().flatten().filter_map(parking).collect();
    Some(Some(Box::new(Handler {
        airport: text(at("/airport/icao")),
        bgl: BglList::parse(at("/airport/customizedParkings"), &parkings),
        names: GateNames::of(&parkings),
        parkings,
        gate: text(at("/gate/uiGateName")),
        gate_type: text(at("/gate/uiType")),
        aircraft: text(at("/aircraft/icaoType")),
    })))
}

fn simbrief(v: &Value) -> Change<Simbrief> {
    if v.is_null() {
        return Some(None);
    }
    v.as_object()?;
    let status = text(v.get("status"));
    let error = v.get("error").and_then(Value::as_str);
    let error = error.filter(|e| status.as_deref() == Some("error") && e.trim() != NO_PLAN);
    Some(Some(Simbrief {
        error: error.and_then(|e| clean(e, PLAN_TEXT)),
        gen: v.get("gen").and_then(Value::as_u64),
        status,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn update(v: Value) -> Update {
        match Msg::parse(&v) {
            Msg::Update(u) => u,
            other => panic!("{other:?}"),
        }
    }

    fn one(svc: Value) -> Service {
        let u = update(json!({"type":"patch","path":"/services","value":[svc]}));
        u.services.unwrap().unwrap().remove(0)
    }

    #[test]
    fn the_profiles_names_come_with_the_handler_data() {
        let list = json!({"22":{"35":[{"group":1,"template":"North | Gate # "}]}});
        let of = |airport: Value| {
            let u = update(json!({"type":"patch","path":"/handlerData","value":{"airport":airport}}));
            u.handler.unwrap().unwrap().bgl
        };
        let p = json!([{"uiName":"North | Gate 35 "}]);
        let all = vec![parking(&p[0]).unwrap()];
        let got = of(json!({"customizedParkings":list,"parkings":p}));
        assert_eq!(got, BglList::parse(Some(&list), &all));
        assert_ne!(got, BglList::default());
        assert_eq!(of(json!({"icao":"XAAA"})), BglList::default());
    }

    #[test]
    fn a_hello_without_gsx_running_counts_as_running() {
        let hello = |v: Value| parse_hello(&v);
        let want = |gsx_running| {
            Some(Hello::Valid {
                protocol: 1,
                auth_required: false,
                gsx_running,
            })
        };
        assert_eq!(hello(json!({"type":"hello","protocol":1})), want(true));
        assert_eq!(
            hello(json!({"type":"hello","protocol":1,"gsxRunning":false})),
            want(false)
        );
        assert_eq!(hello(json!({"type":"hello","protocol":1,"gsxRunning":"x"})), want(true));
    }

    #[test]
    fn the_protocol_may_be_a_digit_string() {
        let cases = [
            (json!("1"), Some(1)),
            (json!("12"), Some(12)),
            (json!(1), Some(1)),
            (json!("2a"), None),
            (json!("-1"), None),
            (json!(""), None),
            (json!(2.5), None),
            (json!(null), None),
        ];
        for (p, want) in cases {
            let got = match parse_hello(&json!({"type":"hello","protocol":p})) {
                Some(Hello::Valid { protocol, .. }) => Some(protocol),
                _ => None,
            };
            assert_eq!(got, want, "{p}");
        }
    }

    #[test]
    fn null_removes_and_the_wrong_type_is_not_sent() {
        for path in ["/services", "/handlerData", "/simbrief"] {
            let u = update(json!({"type":"patch","path":path,"value":null}));
            let removed = [
                u.services == Some(None),
                u.handler == Some(None),
                u.simbrief == Some(None),
            ];
            assert_eq!(removed.iter().filter(|r| **r).count(), 1, "{path}");
            let wrong = Msg::parse(&json!({"type":"patch","path":path,"value":"nope"}));
            assert_eq!(wrong, Msg::Other, "{path}");
        }
        let junk = json!({"type":"patch","path":"/services","value":[1, {"x":2}, null]});
        assert_eq!(Msg::parse(&junk), Msg::Other, "nothing readable in the list");
        let deep = json!({"type":"patch","path":"/services/0/stateRaw","value":5});
        assert_eq!(Msg::parse(&deep), Msg::Other, "only whole top-level keys");
    }

    #[test]
    fn state_parking_and_menu_shown_are_read_and_what_is_unclear_is_none() {
        let of = |path: &str, v: Value| *update(json!({"type":"patch","path":path,"value":v})).spot.unwrap();
        assert_eq!(of("/state", json!(5)).state, Some(Some(5)));
        let key = of("/parking", json!("H-Pier | Gate H1 ")).parking;
        assert_eq!(key, Some(Some("H-Pier | Gate H1 ".into())));
        assert_eq!(of("/menuShown", json!(false)).menu_shown, Some(Some(false)));
        for v in [json!(null), json!("5"), json!(5.5), json!([5])] {
            assert_eq!(
                of("/state", v.clone()),
                SpotUpdate {
                    state: Some(None),
                    ..SpotUpdate::default()
                },
                "{v}"
            );
        }
        for v in [json!(null), json!("  "), json!(7)] {
            assert_eq!(of("/parking", v.clone()).parking, Some(None), "{v}");
        }
        for v in [json!(null), json!("false"), json!(0)] {
            assert_eq!(of("/menuShown", v.clone()).menu_shown, Some(None), "{v}");
        }
        let snap = json!({"type":"snapshot","services":[],"state":5,"parking":"Gate H1","menuShown":true});
        let u = *update(snap).spot.unwrap();
        let got = (u.state, u.parking, u.menu_shown);
        assert_eq!(got, (Some(Some(5)), Some(Some("Gate H1".into())), Some(Some(true))));
        let u = update(json!({"type":"snapshot","services":[]}));
        assert_eq!(u.spot, None, "not said");
    }

    #[test]
    fn a_snapshot_without_services_and_handler_data_is_empty() {
        assert_eq!(Msg::parse(&json!({"v":1,"type":"snapshot","ts":1})), Msg::Other);
        let sb = json!({"type":"snapshot","state":3,"simbrief":{"status":"ok","gen":1}});
        assert_eq!(Msg::parse(&sb), Msg::Other);
        // No numeric `state` needed.
        let u = update(json!({"type":"snapshot","services":[]}));
        assert_eq!((u.services, u.handler), (Some(Some(vec![])), None));
    }

    #[test]
    fn cargo_is_the_sum_over_the_holds() {
        let hold = |done: u32, total: u32| json!({"hold":"x","done":done,"total":total,"unit":"ULDs"});
        let s = one(json!({"id":"Boarding","stateRaw":5,"detail":{
            "pax":{"done":4,"total":11},"cargo":[hold(1, 1), hold(2, 5)]}}));
        assert_eq!(s.pax, Some(Count { done: 4, total: 11 }));
        let want = Count { done: 3, total: 6 };
        let sum = Some(want);
        assert_eq!(s.cargo, Some(Cargo { sum, full: false }));
        // One hold over its total does not make up for the other.
        let s = one(json!({"id":"Boarding","stateRaw":5,"detail":{"cargo":[hold(4, 2), hold(1, 2)]}}));
        assert!(!s.cargo.unwrap().full);
        for none in [json!([]), json!(null)] {
            let s = one(json!({"id":"Boarding","stateRaw":5,"detail":{"cargo":none}}));
            assert_eq!(s.cargo, None);
        }
    }

    #[test]
    fn a_hold_that_cannot_be_read_gives_no_sum_and_is_not_full() {
        let full = json!({"hold":"front","done":1,"total":1});
        let odd = [
            json!([full, {"hold":"rear","done":-1,"total":1}]),
            json!([full, {"hold":"rear","done":1}]),
            json!([full, {"hold":"rear","done":"1","total":1}]),
            json!([full, 7]),
            json!([null]),
            json!("x"),
            json!({"front":full}),
        ];
        for cargo in odd {
            let s = one(json!({"id":"Boarding","stateRaw":5,"detail":{"cargo":cargo}}));
            let c = s.cargo.unwrap_or_else(|| panic!("{cargo}: as if never given"));
            assert_eq!((c.sum, c.full), (None, false), "{cargo}");
        }
    }

    #[test]
    fn odd_service_fields_read_as_absent() {
        let s = one(json!({"id":"Boarding","stateRaw":"5","canTrigger":1,"detail":[]}));
        let want = Service {
            id: "Boarding".into(),
            state: 0,
            can_trigger: false,
            pax: None,
            cargo: None,
            phase: None,
            waits: vec![],
        };
        assert_eq!(s, want);
        assert_eq!(one(json!({"id":"GPU","stateRaw":300})).state, 0);
        assert_eq!(one(json!({"id":"GPU","stateRaw":5.0})).state, 5);
        let s = one(json!({"id":"GPU","stateRaw":5,"detail":{"pax":{"done":1.5,"total":2}}}));
        assert_eq!(s.pax, None);
    }

    #[test]
    fn of_a_wait_only_what_the_pilot_must_do_is_kept() {
        let of = |detail: Value| one(json!({"id":"Boarding","stateRaw":5,"detail":detail})).waits;
        let both = json!({"waitConditions":[" open 1L ","open 2L"],"waitingFor":["a truck to leave"]});
        assert_eq!(of(both), ["open 1L", "open 2L"]);
        for none in [
            json!({"waitConditions":null,"waitingFor":["a truck to leave"]}),
            json!({"waitingFor":["a truck to leave"]}),
            json!({"waitConditions":[]}),
            json!({"waitConditions":"open 1L"}),
            json!({"waitConditions":{"0":"open 1L"}}),
            json!({"waitConditions":[1, null, " ", "open\n1L"]}),
            json!({}),
        ] {
            assert!(of(none.clone()).is_empty(), "{none}");
        }
        // Bounded, as the EFB measures it, and each once.
        let plane = "\u{1F6EB}".repeat(30);
        let got = of(json!({"waitConditions":["a", "a ", plane, "x".repeat(1_000_000), "b", "c"]}));
        assert_eq!(got.len(), WAITS);
        assert_eq!((got[0].as_str(), got[3].as_str()), ("a", "b"));
        assert!(
            got[1..3].iter().all(|t| t.encode_utf16().count() == WAIT_TEXT),
            "{got:?}"
        );
    }

    #[test]
    fn a_plan_gsx_does_not_take_says_why() {
        let of = |v: Value| {
            let u = update(json!({"type":"patch","path":"/simbrief","value":v}));
            u.simbrief.unwrap().unwrap().error
        };
        let err = |e: Value| of(json!({"status":"error","error":e,"gen":1}));
        let other = "SimBrief aircraft XX1A is not the one here";
        assert_eq!(err(json!(format!(" {other} "))).as_deref(), Some(other));
        for none in [
            json!("No SimBrief plan loaded"),
            json!(" No SimBrief plan loaded "),
            json!(""),
            json!("two\nlines"),
            json!(null),
            json!(7),
            json!({"text":other}),
        ] {
            assert_eq!(err(none.clone()), None, "{none}");
        }
        for status in [json!("ok"), json!("loading"), json!("ERROR"), json!(null), json!(1)] {
            assert_eq!(of(json!({"status":status,"error":other})), None, "{status}");
        }
        assert_eq!(of(json!({"error":other})), None, "no status");
        assert_eq!(err(json!("\u{e9}".repeat(120))).unwrap().chars().count(), 120);
        assert_eq!(err(json!("\u{e9}".repeat(5_000))).unwrap().chars().count(), 120);
        assert_eq!(err(json!("\u{1F6EB}".repeat(90))).unwrap().encode_utf16().count(), 120);
    }

    #[test]
    fn a_parking_keeps_what_it_can_be_asked_for_by() {
        let of = |list: Value| {
            let u = update(json!({"type":"patch","path":"/handlerData","value":{"airport":{"parkings":list}}}));
            u.handler.unwrap().unwrap().parkings
        };
        let got = of(json!([
            {"uiGateName":" Gate 16 ","uiName":"Gates N/A | Gate 16 ","bglName":"Gate","number":16,
             "index":4,"uiType":"Gate Medium","uiNameWithParkingSystem":"Gates   Gate 16 "},
            {"uiGateName":" Gate 17 ","uiName":null,"index":5},
            {"uiName":"Apron","uiGateName":" "},
            {"number":0},
            {"index":7,"uiType":"Ramp"},
            7,
        ]));
        let t = |s: &str| Some(s.to_string());
        let want = [
            Parking {
                gate_name: t(" Gate 16 "),
                name: t("Gates N/A | Gate 16 "),
                name_ps: t("Gates   Gate 16 "),
                bgl: t("Gate"),
                number: Some(16),
                span: 0,
            },
            Parking {
                gate_name: t(" Gate 17 "),
                ..Parking::default()
            },
            Parking {
                name: t("Apron"),
                ..Parking::default()
            },
            Parking {
                number: Some(0),
                ..Parking::default()
            },
        ];
        assert_eq!(got, want);
        let spans = |v: Value| of(json!([{"uiName":"x","maxWingspan":v}]))[0].span;
        for (v, want) in [
            (json!(36), 36),
            (json!(28.4), 28),
            (json!(28.5), 29),
            (json!(0.6), 1),
            (json!(199.4), 199),
            (json!(199.6), 0),
            (json!(200), 0),
            (json!(999.0), 0),
            (json!(0), 0),
            (json!(-36), 0),
            (json!("36"), 0),
            (json!(null), 0),
        ] {
            assert_eq!(spans(v.clone()), want, "{v}");
        }
        assert!(of(json!([{"maxWingspan":36}])).is_empty(), "nothing to tell it by");
        for odd in [json!("16"), json!(-1), json!(1.5), json!(null), json!([16])] {
            assert_eq!(of(json!([{"uiName":"x","number":odd}]))[0].number, None, "{odd}");
        }
    }

    #[test]
    fn of_a_menu_the_texts_of_its_entries_are_kept_bounded() {
        let of = |v: Value| match Msg::parse(&json!({"type":"patch","path":"/menu","value":v})) {
            Msg::Update(u) => {
                assert_eq!((&u.services, &u.handler, &u.simbrief), (&None, &None, &None));
                u.menu
            }
            other => {
                assert_eq!(other, Msg::Other);
                None
            }
        };
        let page = json!({"title":"t","subtitle":"s","entries":[" Gate H1 ", "Back"],"icons":["x"]});
        assert_eq!(of(page.clone()), Some(Some(vec![" Gate H1 ".into(), "Back".into()])));
        assert_eq!(of(json!({"entries":[]})), Some(Some(vec![])));
        assert_eq!(of(json!(null)), Some(None));
        for odd in [json!("x"), json!(1), json!({}), json!({"entries":"x"}), json!([1])] {
            assert_eq!(of(odd.clone()), None, "{odd}");
        }
        // What is no text in it is left out.
        assert_eq!(of(json!({"entries":[1, "a", null]})), Some(Some(vec!["a".into()])));
        let big = json!({"entries":vec!["\u{e9}".repeat(5_000); 5_000]});
        let got = of(big).unwrap().unwrap();
        assert_eq!((got.len(), got[0].chars().count()), (MENU_ENTRIES, MENU_TEXT));
        // In a snapshot too, also in one with nothing else.
        let u = update(json!({"type":"snapshot","services":[],"menu":page}));
        assert!(u.menu.is_some() && u.services.is_some());
        let only = update(json!({"type":"snapshot","menu":{"entries":["a"]},"simbrief":{"gen":1}}));
        assert_eq!((only.menu, only.simbrief), (Some(Some(vec!["a".into()])), None));
    }

    #[test]
    fn a_message_comes_in_a_patch_or_a_snapshot() {
        let v = json!({"text":"Please wait","visible":true});
        let want = message::parse(&v);
        assert!(matches!(want, Some(Some(_))));
        let u = update(json!({"type":"patch","path":"/message","value":v}));
        assert_eq!((&u.message, u.services, u.menu), (&want, None, None));
        assert_eq!(update(json!({"type":"snapshot","message":v})).message, want);
        let u = update(json!({"type":"snapshot","services":[],"message":v}));
        assert_eq!((u.message, u.services), (want, Some(Some(vec![]))));
        let off = json!({"text":"","visible":false});
        let u = update(json!({"type":"patch","path":"/message","value":off}));
        assert_eq!(u.message, Some(None));
        let wrong = json!({"type":"patch","path":"/message","value":{"text":"Please wait"}});
        assert_eq!(Msg::parse(&wrong), Msg::Other);
    }

    #[test]
    fn billing_and_operators_come_in_a_patch_or_a_snapshot() {
        let bill = json!({"builders":[{"friendly":"Fuel","subtotal":1.5}],"timers":[1]});
        let ops = json!({"fuel":"Acme Fuels"});
        let (b, o) = (billing::parse(&bill), billing::operators(&ops));
        assert!(matches!((&b, &o), (Some(Some(_)), Some(Some(_)))));
        let u = update(json!({"type":"patch","path":"/billing","value":bill}));
        assert_eq!((&u.billing, &u.operators), (&b, &None));
        let u = update(json!({"type":"patch","path":"/operators","value":ops}));
        assert_eq!((&u.billing, &u.operators), (&None, &o));
        let u = update(json!({"type":"snapshot","services":[],"billing":bill,"operators":ops}));
        assert_eq!((u.billing, u.operators), (b, o));
        // One without services and handlerData says nothing of them.
        let only = json!({"type":"snapshot","billing":bill,"operators":ops});
        assert_eq!(Msg::parse(&only), Msg::Other);
        let u = update(json!({"type":"snapshot","menu":{"entries":["a"]},"billing":bill,"operators":ops}));
        assert_eq!((u.billing, u.operators), (None, None));
        for path in ["/billing", "/operators"] {
            let u = update(json!({"type":"patch","path":path,"value":null}));
            assert_eq!(u.billing.is_some(), path == "/billing");
            assert_eq!(u.operators.is_some(), path == "/operators");
            let wrong = json!({"type":"patch","path":path,"value":"x"});
            assert_eq!(Msg::parse(&wrong), Msg::Other);
        }
    }

    #[test]
    fn a_receipt_comes_in_a_patch_or_a_snapshot_already_read() {
        let html = "<title>FUEL RECEIPT</title><tr><td>Total</td><td>€5.00</td></tr>";
        let v = json!({"operator":"Acme Fuel","html":html,"logo":"x".repeat(1_000)});
        let want = receipt::parse(&v);
        assert!(matches!(want, Some(Receipt::Read(_))));
        let patch = json!({"type":"patch","path":"/receipt","value":v});
        let u = update(patch);
        assert_eq!((&u.receipt, u.services, u.menu), (&want, None, None));
        assert_eq!(update(json!({"type":"snapshot","receipt":v})).receipt, want);
        assert_eq!(
            update(json!({"type":"snapshot","services":[],"receipt":v})).receipt,
            want
        );
        for none in [json!(null), json!("x"), json!({"operator":"Acme Fuel","html":null})] {
            let patch = json!({"type":"patch","path":"/receipt","value":none});
            assert_eq!(Msg::parse(&patch), Msg::Other, "{none}");
        }
        let u = update(json!({"type":"patch","path":"/receipt","value":{"html":html}}));
        assert!(matches!(u.receipt, Some(Receipt::Unread(_))));
    }

    #[test]
    fn only_an_engine_event_with_a_bool_says_whether_gsx_runs() {
        let ev = |topic: &str, r: Value| Msg::parse(&json!({"type":"event","topic":topic,"gsxRunning":r}));
        let engine = |on, restarting| Msg::Engine { on, restarting };
        assert_eq!(ev("engine", json!(true)), engine(true, false));
        assert_eq!(ev("engine", json!(false)), engine(false, false));
        let m = json!({"type":"event","topic":"engine","gsxRunning":false,"restarting":true});
        assert_eq!(Msg::parse(&m), engine(false, true));
        assert_eq!(ev("engine", json!("yes")), Msg::Other);
        assert_eq!(ev("menu", json!(true)), Msg::Other);
        assert_eq!(Msg::parse(&json!({"type":"event","topic":"engine"})), Msg::Other);
    }
}
