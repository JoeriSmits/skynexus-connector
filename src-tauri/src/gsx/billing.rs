//! The bills GSX is making (`/billing.builders`), cut down on arrival: GSX
//! sends all of it again every second while a timer runs. A builder has a
//! subtotal in dollars, that grows, and the rate to the airport's currency is
//! beside it. It is gone when GSX is done with it, and its last amount stays.
//! The receipt of the same service, when there is one, takes its place: never
//! both. Which turnaround a builder is of, and when it was first seen, is kept
//! here ([`Builders`], part of [`super::receipt::Bills`], which the runner
//! owns), so that a dropped socket changes neither.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use serde_json::Value;
use tokio::time::Instant;

use super::block::icao;
use super::latch::{moved, performs};
use super::msg::{active, clean, Change};
use super::receipt::{is_code, GsxBill, MAX_KIND, MAX_OPERATOR};
use super::state::GsxState;

/// The most of a billing that is kept, and of each text.
const MAX_BUILDERS: usize = 16;
const MAX_OPERATORS: usize = 16;
const MAX_LINE: usize = 64;
/// The bills kept to know the receipt of one by.
const MAX_OPEN: usize = 64;
/// The most the EFB takes, in hundredths.
const MAX_CENTS: f64 = 1e9;
/// GSX takes the operators away for a moment and gives them again.
const OPERATORS_GAP: Duration = Duration::from_secs(5);
/// A bill that grows is in the log this often.
const LOG_EVERY: Duration = Duration::from_secs(60);

const DOLLAR: &str = "USD";

/// What each operator does ("handling", "catering"), and its name.
pub type Operators = BTreeMap<String, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Builder {
    /// What it is for, as the bill has it.
    pub k: String,
    /// What it is for, as GSX has it.
    pub name: String,
    /// The subtotal as GSX has it, in millionths of a dollar.
    pub micro: u64,
    /// The subtotal in `cur` (a code), in hundredths; 0 when there is none to send.
    pub cents: u64,
    pub cur: String,
    /// What its first line is about.
    pub line: Option<String>,
}

/// The payload of `/billing`, without its timers. Builders that are for the
/// same are one.
pub fn parse(v: &Value) -> Change<Vec<Builder>> {
    if v.is_null() {
        return Some(None);
    }
    let list = match v.as_object()?.get("builders") {
        None | Some(Value::Null) => &[][..],
        Some(list) => list.as_array()?,
    };
    let rate = rate(v.get("fxSnapshot"));
    let mut out: Vec<Builder> = vec![];
    for b in list.iter().filter_map(|b| builder(b, rate.as_ref())) {
        if let Some(same) = out.iter_mut().find(|o| o.k == b.k) {
            same.micro = same.micro.saturating_add(b.micro);
            same.cents = same.cents.saturating_add(b.cents);
        } else if out.len() < MAX_BUILDERS {
            out.push(b);
        }
    }
    Some(Some(out))
}

fn builder(v: &Value, rate: Option<&(String, f64)>) -> Option<Builder> {
    let name = single_spaced(v.get("friendly")?.as_str()?);
    let k = clean(&name.to_uppercase(), MAX_KIND)?;
    let usd = v.get("subtotal").and_then(Value::as_f64).unwrap_or(0.0).max(0.0);
    let cents = |(_, rate): &(String, f64)| (usd * rate * 100.0).round();
    let cents = rate.map(cents).filter(|c| *c <= MAX_CENTS);
    Some(Builder {
        k,
        name: clean(&name, MAX_OPERATOR)?,
        micro: (usd * 1e6).round() as u64,
        cents: cents.unwrap_or(0.0) as u64,
        cur: rate.map_or(String::new(), |(cur, _)| cur.clone()),
        line: v
            .pointer("/lines/0/description")
            .and_then(Value::as_str)
            .and_then(|t| clean(t, MAX_LINE)),
    })
}

/// What the dollars are sent in, and for how much of it one goes. None when
/// GSX's amounts are in something else: what they are is not known then.
fn rate(fx: Option<&Value>) -> Option<(String, f64)> {
    let of = |k: &str| fx.and_then(|f| f.get(k)).filter(|v| !v.is_null());
    let text = |k: &str| of(k).and_then(Value::as_str).map(str::trim);
    if of("canonicalCurrency").is_some() && !matches!(text("canonicalCurrency"), Some("" | "USD")) {
        return None;
    }
    let local = text("localCurrency").filter(|c| is_code(c));
    let rate = of("fxRate").and_then(Value::as_f64).filter(|r| *r > 0.0);
    let local = local.zip(rate).map(|(cur, rate)| (cur.to_string(), rate));
    Some(local.unwrap_or((DOLLAR.into(), 1.0)))
}

/// The payload of `/operators`.
pub fn operators(v: &Value) -> Change<Box<Operators>> {
    if v.is_null() {
        return Some(None);
    }
    let all = v.as_object()?.iter();
    let named = all.filter_map(|(k, v)| Some((words(k), clean(v.as_str()?, MAX_OPERATOR)?)));
    Some(Some(Box::new(named.take(MAX_OPERATORS).collect())))
}

fn single_spaced(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What a kind is known by: its words, in capitals.
fn words(s: &str) -> String {
    let up = s.to_uppercase();
    let words = up.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty());
    words.collect::<Vec<_>>().join(" ")
}

/// What the turnaround before a builder's ended with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Turn {
    /// Nothing: it is of this one.
    This,
    /// Another boarding or deboarding at the same airport.
    Before,
    Elsewhere,
}

/// What a bill is known by.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Key {
    at: u64,
    k: String,
    op: String,
    apt: String,
}

impl Key {
    fn is(&self, b: &GsxBill) -> bool {
        (self.at, &self.k, &self.op) == (b.at, &b.k, &b.op)
    }
}

#[derive(Debug)]
struct Running {
    is: Builder,
    at: u64,
    /// GSX has it now.
    here: bool,
    turn: Turn,
    /// Its bill, once there is one.
    key: Option<Key>,
    /// A receipt took its place.
    receipt: bool,
    /// What the log last had of it, and when.
    told: Option<(u64, Instant)>,
}

/// Which bill a receipt takes the place of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Takes {
    /// None.
    NoPlace,
    /// The one with this index.
    The(usize),
    /// One that does not go out any more.
    Gone,
}

/// An amount for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Told {
    pub k: String,
    pub cur: String,
    pub cents: u64,
}

impl Running {
    /// `b` is this one, of before, and not one that has begun since.
    fn goes_on(&self, b: &Builder) -> bool {
        let unchanged = (b.micro, &b.line) == (self.is.micro, &self.is.line);
        match self.turn {
            Turn::This => true,
            Turn::Before => b.line == self.is.line,
            Turn::Elsewhere => unchanged,
        }
    }

    fn tell(&mut self, now: Instant) -> Told {
        self.told = Some((self.is.cents, now));
        Told {
            k: self.is.k.clone(),
            cur: self.is.cur.clone(),
            cents: self.is.cents,
        }
    }

    /// It is gone: its last amount, when the log does not have it.
    fn ends(&mut self, now: Instant) -> Option<Told> {
        self.here = false;
        let differs = self.told.is_some_and(|(cents, _)| cents != self.is.cents);
        (differs && !self.receipt).then(|| self.tell(now))
    }
}

/// The bills of which GSX still makes up the amount, or did.
#[derive(Debug, Default)]
pub struct Builders {
    running: Vec<Running>,
    /// The last bills no receipt took the place of.
    open: Vec<Key>,
    /// What there was a receipt for in this turnaround without a bill, and
    /// where.
    receipts: Vec<(String, String)>,
    /// The last state seen of boarding and deboarding, and whether one ended
    /// in this turnaround.
    seen: HashMap<&'static str, u8>,
    ended: bool,
    airport: Option<String>,
    operators: Operators,
    no_operators_since: Option<Instant>,
}

impl Builders {
    /// Takes the state of a GSX that runs, after every message, and puts what
    /// changed in `bills`. What is new of it, for the log.
    pub fn observe(&mut self, bills: &mut Vec<GsxBill>, st: &GsxState, now: Instant, epoch_ms: u64) -> Vec<Told> {
        self.see_turn(st);
        self.see_operators(st, now);
        let Some(all) = st.billing() else { return vec![] };
        let mut told = vec![];
        for r in &mut self.running {
            let b = all.iter().find(|b| b.k == r.is.k);
            if b.is_none_or(|b| !r.goes_on(b)) {
                told.extend(r.ends(now));
            }
        }
        // One that is gone can come back, but only in the same turnaround.
        self.running.retain(|r| r.here || r.turn == Turn::This);
        for b in all {
            let at = self.running.iter().position(|r| r.is.k == b.k);
            let i = at.unwrap_or_else(|| {
                self.running.push(Running {
                    is: b.clone(),
                    at: epoch_ms,
                    here: true,
                    turn: Turn::This,
                    key: None,
                    receipt: false,
                    told: None,
                });
                self.running.len() - 1
            });
            let r = &mut self.running[i];
            r.here = true;
            // Its rate may be that of the next airport already.
            if r.turn == Turn::This || b.micro != r.is.micro {
                // Without an amount the last one stays.
                if b.cents > 0 || r.key.is_none() {
                    r.is = b.clone();
                }
                told.extend(self.bill(i, bills, st.airport(), now));
            }
        }
        told
    }

    /// Puts the bill of `running[i]` in `bills`, or its amount of now. One of
    /// nowhere waits for an airport.
    fn bill(&mut self, i: usize, bills: &mut Vec<GsxBill>, airport: Option<&str>, now: Instant) -> Option<Told> {
        let r = &self.running[i];
        if r.receipt || r.is.cents == 0 {
            return None;
        }
        let amt = r.is.cents as f64 / 100.0;
        if let Some(key) = &r.key {
            let b = bills.iter_mut().find(|b| key.is(b))?;
            (b.amt, b.cur) = (amt, r.is.cur.clone());
        } else {
            let apt = airport.and_then(icao)?;
            let what = (words(&r.is.k), apt.clone());
            if self.receipts.contains(&what) {
                self.running[i].receipt = true;
                return None;
            }
            let key = Key {
                at: r.at,
                k: r.is.k.clone(),
                op: self.operator(&r.is.name),
                apt,
            };
            super::receipt::put(
                bills,
                GsxBill {
                    at: key.at,
                    apt: key.apt.clone(),
                    k: key.k.clone(),
                    op: key.op.clone(),
                    cur: r.is.cur.clone(),
                    amt,
                },
            );
            self.open.push(key.clone());
            if self.open.len() > MAX_OPEN {
                self.open.remove(0);
            }
            self.running[i].key = Some(key);
        }
        let r = &mut self.running[i];
        let due = |(cents, at): (u64, Instant)| cents != r.is.cents && now.saturating_duration_since(at) >= LOG_EVERY;
        r.told.is_none_or(due).then(|| r.tell(now))
    }

    /// A receipt of `kind` at `apt`: the bill it takes the place of. Without
    /// one there is none to come either.
    pub fn receipt(&mut self, kind: &str, apt: &str, bills: &[GsxBill]) -> Takes {
        let kind = words(kind);
        let of = |k: &Key| words(&k.k) == kind && k.apt == apt;
        let Some(i) = self.open.iter().rposition(of) else {
            let what = (kind, apt.to_string());
            if !self.receipts.contains(&what) {
                self.receipts.push(what);
            }
            return Takes::NoPlace;
        };
        let key = self.open.remove(i);
        for r in self.running.iter_mut().filter(|r| r.key.as_ref() == Some(&key)) {
            r.receipt = true;
        }
        let at = bills.iter().position(|b| key.is(b));
        at.map_or(Takes::Gone, Takes::The)
    }

    /// GSX stopped: what it was making up is done.
    pub fn stopped(&mut self, now: Instant) -> Vec<Told> {
        self.running.iter_mut().filter_map(|r| r.ends(now)).collect()
    }

    /// A boarding or deboarding that is asked for after one ended is another
    /// turnaround, and so is another airport.
    fn see_turn(&mut self, st: &GsxState) {
        let elsewhere = moved(&mut self.airport, st.airport().and_then(icao).as_deref());
        let mut asked = false;
        for id in ["Deboarding", "Boarding"] {
            let Some(s) = st.service(id).map(|s| s.state).filter(|s| *s > 0) else {
                continue;
            };
            let Some(before) = self.seen.insert(id, s) else {
                continue;
            };
            // From completed to performing it goes on: GSX says completed
            // while it waits for a door.
            let anew = (s == 4 && !active(before)) || (performs(s) && matches!(before, 1..=3));
            asked |= anew && self.ended;
            self.ended |= before != s && (s == 6 || (performs(before) && !active(s)));
        }
        if !asked && !elsewhere {
            return;
        }
        self.ended = false;
        self.receipts.clear();
        let turn = if elsewhere { Turn::Elsewhere } else { Turn::Before };
        for r in &mut self.running {
            r.turn = r.turn.max(turn);
        }
    }

    fn see_operators(&mut self, st: &GsxState, now: Instant) {
        if let Some(o) = st.operators() {
            (self.operators, self.no_operators_since) = (o.clone(), None);
            return;
        }
        let since = *self.no_operators_since.get_or_insert(now);
        if now.saturating_duration_since(since) > OPERATORS_GAP {
            self.operators.clear();
        }
    }

    /// Who a builder of this name is of.
    fn operator(&self, name: &str) -> String {
        let kind = words(name);
        let kind = if kind == "GROUND HANDLING" { "HANDLING" } else { &kind };
        self.operators.get(kind).cloned().unwrap_or_else(|| name.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::super::msg::Msg;
    use super::super::receipt::{Added, Bills, Read};
    use super::*;
    use serde_json::json;

    fn fx(local: &str, rate: f64) -> Value {
        json!({"localCurrency":local,"fxRate":rate,"fxProvider":"x","canonicalCurrency":null,"canonicalUsdRate":null})
    }

    fn builder(friendly: &str, subtotal: f64) -> Value {
        json!({"friendly":friendly,"subtotal":subtotal,"lines":[{"amount":subtotal,"description":"a line"}]})
    }

    /// The only builder of a billing.
    fn one(b: Value, fx: Value) -> Builder {
        let got = parse(&json!({"builders":[b],"fxSnapshot":fx,"timers":[{"amount":1.5}]}));
        let mut all = got.unwrap().unwrap();
        assert_eq!(all.len(), 1);
        all.remove(0)
    }

    #[test]
    fn a_builder_keeps_what_it_is_for_and_its_subtotal_in_the_local_currency() {
        let got = one(builder(" Cabin  Cleaning ", 20.0), fx("EUR", 0.75));
        let want = Builder {
            k: "CABIN CLEANING".into(),
            name: "Cabin Cleaning".into(),
            micro: 20_000_000,
            cents: 1_500,
            cur: "EUR".into(),
            line: Some("a line".into()),
        };
        assert_eq!(got, want);
        let long = one(builder(&"Caf\u{e9} ".repeat(20), 1.0), fx("EUR", 1.0));
        assert_eq!(long.k, "CAF\u{c9} CAF\u{c9} CAF\u{c9} C");
        assert_eq!(long.name.chars().count(), MAX_OPERATOR);
        for (usd, rate, cents) in [
            (10.0, 0.333, 333),
            (12.344_000_01, 1.0, 1_234),
            (12.346, 1.0, 1_235),
            (0.004, 1.0, 0),
            (0.006, 1.0, 1),
            (1e7, 1.0, 1_000_000_000),
            (1e7, 1.01, 0),
            (1e300, 1.0, 0),
            (-4.0, 1.0, 0),
        ] {
            assert_eq!(one(builder("a", usd), fx("EUR", rate)).cents, cents, "{usd}");
        }
        for odd in [json!("12"), json!(null), json!([1])] {
            let b = one(json!({"friendly":"a","subtotal":odd}), fx("EUR", 1.0));
            assert_eq!((b.cents, b.line), (0, None));
        }
    }

    #[test]
    fn the_dollars_go_to_the_local_currency_and_stay_dollars_without_one() {
        let of = |fx: Value| {
            let b = one(builder("a", 10.0), fx);
            (b.cur, b.cents)
        };
        let usd = || ("USD".to_string(), 1_000);
        for (code, cur) in [
            ("EUR", "EUR"),
            ("GBP", "GBP"),
            ("USD", "USD"),
            ("SEK", "SEK"),
            (" CHF ", "CHF"),
        ] {
            assert_eq!(of(fx(code, 0.5)), (cur.to_string(), 500));
        }
        for code in ["eur", "EURO", "XXX", "", "€"] {
            assert_eq!(of(fx(code, 0.5)), usd(), "{code}");
        }
        for rate in [0.0, -0.5] {
            assert_eq!(of(fx("EUR", rate)), usd(), "{rate}");
        }
        for odd in [
            json!(null),
            json!("EUR"),
            json!({}),
            json!({"localCurrency":"EUR"}),
            json!({"localCurrency":"EUR","fxRate":null}),
            json!({"localCurrency":"EUR","fxRate":"0.5"}),
            json!({"localCurrency":null,"fxRate":0.5}),
            json!({"localCurrency":7,"fxRate":0.5}),
            json!({"fxRate":0.5}),
        ] {
            assert_eq!(of(odd.clone()), usd(), "{odd}");
        }
        let canonical = |c: Value| of(json!({"localCurrency":"EUR","fxRate":0.5,"canonicalCurrency":c}));
        for dollars in [json!(null), json!("USD"), json!(" USD "), json!("")] {
            assert_eq!(canonical(dollars.clone()), ("EUR".to_string(), 500), "{dollars}");
        }
        for other in [json!("EUR"), json!("usd"), json!(1), json!({})] {
            assert_eq!(canonical(other.clone()), (String::new(), 0), "{other}");
        }
    }

    #[test]
    fn a_billing_is_cut_down_and_one_of_the_wrong_type_is_not_sent() {
        assert_eq!(parse(&json!(null)), Some(None));
        for none in [
            json!({}),
            json!({"timers":[]}),
            json!({"builders":null}),
            json!({"builders":[]}),
        ] {
            assert_eq!(parse(&none), Some(Some(vec![])), "{none}");
        }
        for wrong in [
            json!("x"),
            json!([1]),
            json!(1),
            json!({"builders":"x"}),
            json!({"builders":{"a":1}}),
        ] {
            assert_eq!(parse(&wrong), None, "{wrong}");
        }
        let odd = json!({"builders":[
            1, null, {}, {"friendly":7,"subtotal":1}, {"friendly":" ","subtotal":1}, {"subtotal":1}]});
        assert_eq!(parse(&odd), Some(Some(vec![])));
        // Two that are for the same are one.
        let v = json!({"builders":[builder("Fuel", 1.5), builder("a", 1.0), builder("FUEL ", 2.0)]});
        let got = parse(&v).unwrap().unwrap();
        let got: Vec<_> = got.iter().map(|b| (b.k.as_str(), b.cents, b.micro)).collect();
        assert_eq!(got, [("FUEL", 350, 3_500_000), ("A", 100, 1_000_000)]);
        let many: Vec<Value> = (0..200).map(|i| builder(&format!("n{i}"), 1.0)).collect();
        let line = json!({"friendly":"x".repeat(1_000_000),"lines":[{"description":"x".repeat(1_000_000)}]});
        let all = [vec![line], many].concat();
        let got = parse(&json!({"builders":all})).unwrap().unwrap();
        assert_eq!(got.len(), MAX_BUILDERS);
        assert!(format!("{got:?}").len() < 4_000);
    }

    #[test]
    fn operators_are_texts_by_what_they_do() {
        assert_eq!(operators(&json!(null)), Some(None));
        assert_eq!(operators(&json!("x")), None);
        assert_eq!(operators(&json!(["x"])), None);
        let got = operators(&json!({"handling":" Acme  Ground ","catering":7,"fuel":"","x":"a".repeat(99)}));
        let got = got.unwrap().unwrap();
        let want = [
            ("HANDLING", "Acme  Ground".to_string()),
            ("X", "a".repeat(MAX_OPERATOR)),
        ];
        let want: Operators = want.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        assert_eq!(*got, want);
    }

    /// GSX at an airport, with a clock in seconds.
    struct T {
        bills: Bills,
        st: GsxState,
        t0: Instant,
        now: u64,
        told: Vec<(String, u64)>,
    }

    /// The moment the clock starts at.
    const AT: u64 = 1_000_000_000_000;

    impl T {
        fn new() -> T {
            let mut t = T {
                bills: Bills::default(),
                st: GsxState::default(),
                t0: Instant::now(),
                now: 0,
                told: vec![],
            };
            t.airport(Some("XAAA"));
            t.services(1, 1);
            t.put("/operators", json!({"handling":"Acme Ground","fuel":"Acme Fuels"}));
            t
        }

        fn look(&mut self) {
            let now = self.t0 + Duration::from_secs(self.now);
            let told = self.bills.observe(&self.st, now, AT + self.now);
            self.told.extend(told.into_iter().map(|t| (t.k, t.cents)));
        }

        fn msg(&mut self, v: Value) {
            match Msg::parse(&v) {
                Msg::Update(u) => self.st.apply(u),
                other => panic!("{other:?}"),
            }
            self.look();
        }

        fn put(&mut self, path: &str, value: Value) {
            self.msg(json!({"type":"patch","path":path,"value":value}));
        }

        fn airport(&mut self, icao: Option<&str>) {
            self.put("/handlerData", json!({"airport":{"icao":icao}}));
        }

        fn services(&mut self, boarding: u8, deboarding: u8) {
            let s = |id: &str, s: u8| json!({"id":id,"stateRaw":s});
            self.put(
                "/services",
                json!([s("Boarding", boarding), s("Deboarding", deboarding)]),
            );
        }

        /// GSX makes these bills now, in dollars at the rate 1; a second passes.
        fn makes(&mut self, builders: &[(&str, f64)]) -> Vec<(u64, f64)> {
            let all: Vec<Value> = builders.iter().map(|(k, usd)| builder(k, *usd)).collect();
            self.billing(json!({"builders":all,"timers":[{"amount":self.now}]}))
        }

        fn billing(&mut self, v: Value) -> Vec<(u64, f64)> {
            self.now += 1;
            self.put("/billing", v);
            self.sent()
        }

        fn gone(&mut self) -> Vec<(u64, f64)> {
            self.billing(json!(null))
        }

        /// What goes out: the seconds and the amount.
        fn sent(&self) -> Vec<(u64, f64)> {
            self.bills.list().iter().map(|b| (b.at - AT, b.amt)).collect()
        }

        fn receipt(&mut self, kind: &str, number: &str, milli: u64) -> Added {
            self.now += 1;
            let r = Read {
                number: Some(number.into()),
                kind: kind.into(),
                operator: "Acme Other".into(),
                currency: "€".into(),
                milli,
            };
            let apt = self.st.airport().map(str::to_string);
            self.bills.add(r, apt.as_deref(), AT + self.now)
        }

        /// The state of a new connection.
        fn redials(&mut self) {
            self.st = GsxState::default();
        }
    }

    const GH: &str = "Ground Handling";

    #[test]
    fn a_builder_is_a_bill_that_keeps_its_key_while_its_amount_changes() {
        let mut t = T::new();
        assert!(t.billing(json!({"timers":[{"amount":0}]})).is_empty());
        t.makes(&[(GH, 12.5)]);
        let want = |amt: f64| json!([{"at":AT + 2,"apt":"XAAA","k":"GROUND HANDLING","op":"Acme Ground","cur":"USD","amt":amt}]);
        assert_eq!(json!(t.bills.list()), want(12.5));
        t.makes(&[(GH, 12.5)]);
        assert_eq!(json!(t.bills.list()), want(12.5));
        t.makes(&[(GH, 30.0)]);
        assert_eq!(json!(t.bills.list()), want(30.0));
        // It goes, and its last amount stays, for as long as it takes.
        t.gone();
        assert_eq!(json!(t.bills.list()), want(30.0));
        t.now += 7_200;
        t.gone();
        assert_eq!(json!(t.bills.list()), want(30.0));
        // Back in the same turnaround it is the same one.
        t.makes(&[(GH, 31.0)]);
        assert_eq!(json!(t.bills.list()), want(31.0));
        t.bills.reset();
        t.look();
        assert_eq!(t.sent(), [(t.now, 31.0)]);
    }

    #[test]
    fn it_is_first_seen_when_gsx_has_it_also_without_an_amount() {
        let mut t = T::new();
        assert!(t.makes(&[("Fuel", 0.0)]).is_empty());
        assert_eq!(t.makes(&[("Fuel", 2.0)]), [(1, 2.0)]);
        // An amount that is none, or no amount we know, is no change.
        assert_eq!(t.makes(&[("Fuel", 0.0)]), [(1, 2.0)]);
        let mut v = json!({"builders":[builder("Fuel", 9.0)],"fxSnapshot":fx("EUR", 0.5)});
        assert_eq!(t.billing(v.clone()), [(1, 4.5)]);
        assert_eq!(t.bills.list()[0].cur, "EUR");
        v["fxSnapshot"]["canonicalCurrency"] = json!("GBP");
        v["builders"][0]["subtotal"] = json!(11.0);
        assert_eq!(t.billing(v), [(1, 4.5)]);
        // The log has the last amount that was one.
        t.told.clear();
        t.gone();
        assert_eq!(t.told, [("FUEL".to_string(), 450)]);
        // Before there is a bill what it was does not count.
        let mut t = T::new();
        t.airport(None);
        t.makes(&[("Fuel", 3.0)]);
        t.makes(&[("Fuel", 0.0)]);
        t.airport(Some("XAAA"));
        assert!(t.sent().is_empty());
    }

    #[test]
    fn in_a_turnaround_no_change_of_amount_currency_or_rate_is_a_new_bill() {
        let mut t = T::new();
        for (usd, line, cur, rate) in [
            (10.0, "a", "EUR", 0.5),
            (10.0, "a", "EUR", 0.6),
            (10.0, "a", "SEK", 9.0),
            (4.0, "a", "", 0.0),
            (40.0, "b", "EUR", 0.5),
        ] {
            let b = json!({"friendly":GH,"subtotal":usd,"lines":[{"description":line}]});
            assert_eq!(t.billing(json!({"builders":[b],"fxSnapshot":fx(cur, rate)})).len(), 1);
            assert_eq!(t.sent()[0].0, 1);
            let want = if rate == 0.0 { "USD" } else { cur };
            assert_eq!(t.bills.list()[0].cur, want);
        }
        assert_eq!(t.sent(), [(1, 20.0)]);
    }

    #[test]
    fn each_kind_is_a_bill_of_its_own_with_its_operator() {
        let mut t = T::new();
        let sent = t.makes(&[
            (GH, 1.0),
            ("Fuel", 2.0),
            ("Handling", 3.0),
            ("Catering", 4.0),
            ("De-Icing", 5.0),
        ]);
        assert_eq!(sent.len(), 5);
        let got: Vec<_> = t.bills.list().iter().map(|b| (b.k.as_str(), b.op.as_str())).collect();
        let want = [
            ("GROUND HANDLING", "Acme Ground"),
            ("FUEL", "Acme Fuels"),
            ("HANDLING", "Acme Ground"),
            ("CATERING", "Catering"),
            ("DE-ICING", "De-Icing"),
        ];
        assert_eq!(got, want);
        // Who it was when it went out stays.
        t.put("/operators", json!({"handling":"Acme Two"}));
        t.makes(&[(GH, 7.0)]);
        assert_eq!(t.bills.list()[0].op, "Acme Ground");
        assert_eq!(t.bills.list()[0].amt, 7.0);
        assert_eq!(t.bills.list()[1].amt, 2.0, "the one that went keeps its last");
    }

    #[test]
    fn operators_that_are_away_for_a_moment_are_still_there() {
        for (secs, op) in [(0, "Acme Ground"), (5, "Acme Ground"), (6, GH)] {
            let mut t = T::new();
            t.put("/operators", json!(null));
            t.now += secs;
            // No second of its own.
            t.put("/billing", json!({"builders":[builder(GH, 1.0)]}));
            assert_eq!(t.bills.list()[0].op, op, "{secs}");
        }
        let mut t = T::new();
        t.put("/operators", json!(null));
        t.now += 4;
        t.put("/operators", json!({"handling":"Acme Two"}));
        t.put("/operators", json!(null));
        t.now += 4;
        t.put("/billing", json!({"builders":[builder(GH, 1.0)]}));
        assert_eq!(t.bills.list()[0].op, "Acme Two", "each time anew");
    }

    #[test]
    fn nowhere_there_is_no_bill_until_there_is_an_airport() {
        for none in [None, Some("XA"), Some("")] {
            let mut t = T::new();
            t.airport(none);
            assert!(t.makes(&[(GH, 1.0)]).is_empty(), "{none:?}");
            t.now += 9;
            t.airport(Some(" xaaa "));
            assert_eq!(t.sent(), [(1, 1.0)], "of when it was first seen");
            assert_eq!(t.bills.list()[0].apt, "XAAA");
        }
    }

    #[test]
    fn a_boarding_or_deboarding_after_one_ended_starts_a_new_bill() {
        // What they were and what is asked for, and whether it is another one.
        let steps: [(&[(u8, u8)], bool); 18] = [
            (&[(1, 4), (1, 5), (1, 6), (1, 1), (4, 1)], true),
            (&[(4, 1), (5, 1), (6, 1), (1, 1), (1, 4)], true),
            (&[(4, 1), (5, 1), (6, 1), (1, 1), (4, 1)], true),
            (&[(4, 1), (5, 1), (1, 1), (4, 1)], true),
            (&[(4, 1), (5, 1), (3, 1), (1, 4)], true),
            (&[(1, 5), (4, 6)], true),
            (&[(1, 7), (4, 1)], true),
            (&[(1, 4), (1, 6), (1, 1), (5, 1)], true),
            (&[(1, 5), (1, 6), (1, 1), (7, 1)], true),
            (&[(5, 1), (6, 1), (4, 1)], true),
            // The first one of a turnaround, and a request that flickers.
            (&[(1, 4), (1, 5)], false),
            (&[(4, 1), (1, 1), (4, 1), (1, 1), (4, 1)], false),
            // Completed over a door, and on.
            (&[(5, 1), (6, 1), (5, 1), (6, 1), (7, 1)], false),
            // Nothing is asked for again.
            (&[(5, 1), (6, 1), (1, 1), (3, 3)], false),
            (&[(5, 1), (1, 1), (0, 0), (1, 1)], false),
            // The other one was asked for already.
            (&[(5, 4), (6, 4), (6, 5)], false),
            (&[(5, 4), (6, 4), (6, 4)], false),
            // Unreadable for a moment is no end.
            (&[(5, 1), (0, 1), (5, 1), (5, 4)], false),
        ];
        for (steps, another) in steps {
            let mut t = T::new();
            t.makes(&[(GH, 10.0)]);
            t.gone();
            for (b, d) in steps {
                t.services(*b, *d);
            }
            let sent = t.makes(&[(GH, 12.0)]);
            let want = if another {
                vec![(1, 10.0), (3, 12.0)]
            } else {
                vec![(1, 12.0)]
            };
            assert_eq!(sent, want, "{steps:?}");
        }
    }

    #[test]
    fn each_turnaround_is_a_new_one_once() {
        let mut t = T::new();
        for (b, d) in [(1, 5), (1, 6)] {
            t.services(b, d);
        }
        t.services(4, 6);
        t.makes(&[(GH, 10.0)]);
        // Deboarding still says completed, and boarding flickers.
        for (b, d) in [(1, 6), (4, 6), (1, 1), (4, 1), (5, 1)] {
            t.services(b, d);
            assert_eq!(t.makes(&[(GH, 10.0)]), [(1, 10.0)]);
        }
        t.gone();
        assert_eq!(t.makes(&[(GH, 11.0)]), [(1, 11.0)]);
    }

    #[test]
    fn another_airport_starts_a_new_bill_and_none_does_not() {
        let mut t = T::new();
        t.makes(&[(GH, 10.0)]);
        t.gone();
        t.airport(None);
        t.airport(Some("XAAA"));
        assert_eq!(t.makes(&[(GH, 11.0)]), [(1, 11.0)]);
        t.gone();
        t.airport(None);
        t.airport(Some("XBBB"));
        assert_eq!(t.sent(), [(1, 11.0)]);
        assert_eq!(t.makes(&[(GH, 3.0)]), [(1, 11.0), (5, 3.0)]);
        assert_eq!(t.bills.list()[1].apt, "XBBB");
    }

    #[test]
    fn a_builder_that_is_still_there_is_not_counted_twice() {
        let line = |usd: f64, d: &str| json!({"builders":[{"friendly":GH,"subtotal":usd,"lines":[{"description":d}]}]});
        let anew = || {
            let mut t = T::new();
            t.billing(line(10.0, "a"));
            for (b, d) in [(1, 5), (1, 6), (4, 1)] {
                t.services(b, d);
            }
            assert_eq!(t.sent(), [(1, 10.0)]);
            t
        };
        // The same bill that goes on.
        let mut t = anew();
        assert_eq!(t.billing(line(10.0, "a")), [(1, 10.0)]);
        assert_eq!(t.billing(line(15.0, "a")), [(1, 15.0)]);
        assert_eq!(anew().billing(line(4.0, "a")), [(1, 4.0)]);
        let mut v = line(12.0, "a");
        v["fxSnapshot"] = fx("EUR", 0.5);
        assert_eq!(anew().billing(v), [(1, 6.0)]);
        // One that is about something else has begun since.
        assert_eq!(anew().billing(line(15.0, "b")), [(1, 10.0), (2, 15.0)]);
        // Once it has gone the next one is a new one.
        let mut t = anew();
        t.gone();
        assert_eq!(t.billing(line(15.0, "a")), [(1, 10.0), (3, 15.0)]);
        // In a turnaround a subtotal may go down.
        let mut t = T::new();
        t.billing(line(10.0, "a"));
        assert_eq!(t.billing(line(4.0, "b")), [(1, 4.0)]);

        // At another airport every change is a new one, the rate is none.
        let there = || {
            let mut t = T::new();
            t.billing(line(10.0, "a"));
            t.airport(Some("XBBB"));
            t.services(1, 4);
            t
        };
        let mut v = line(10.0, "a");
        v["fxSnapshot"] = fx("EUR", 0.5);
        assert_eq!(there().billing(v), [(1, 10.0)]);
        assert_eq!(there().billing(line(15.0, "a")), [(1, 10.0), (2, 15.0)]);
        assert_eq!(there().billing(line(4.0, "a")), [(1, 10.0), (2, 4.0)]);
        // Also when a boarding there follows.
        let mut t = there();
        for (b, d) in [(1, 5), (1, 6), (4, 1)] {
            t.services(b, d);
        }
        assert_eq!(t.billing(line(15.0, "a")), [(1, 10.0), (2, 15.0)]);
    }

    #[test]
    fn a_receipt_takes_the_place_of_the_bill_of_the_same_words() {
        for kind in ["GROUND HANDLING", "Ground Handling", "GROUND-HANDLING"] {
            let mut t = T::new();
            t.makes(&[(GH, 10.0), ("Fuel", 5.0)]);
            assert_eq!(t.receipt(kind, "A-1", 12_100), Added::New);
            let want = json!({"at":AT + 1,"apt":"XAAA","k":"GROUND HANDLING","op":"Acme Ground","cur":"€","amt":12.1});
            assert_eq!(json!(t.bills.list()[0]), want);
            assert_eq!(t.bills.list().len(), 2, "never both");
            // Whatever the builder does.
            t.makes(&[(GH, 11.0), ("Fuel", 6.0)]);
            t.gone();
            t.makes(&[(GH, 13.0)]);
            let amts: Vec<f64> = t.bills.list().iter().map(|b| b.amt).collect();
            assert_eq!(amts, [12.1, 6.0]);
            // The same receipt again is none, another one is a bill of its own.
            assert_eq!(t.receipt(kind, "A-1", 99_000), Added::Same);
            assert_eq!(t.receipt(kind, "A-2", 2_000), Added::New);
            let amts: Vec<f64> = t.bills.list().iter().map(|b| b.amt).collect();
            assert_eq!(amts, [12.1, 6.0, 2.0]);
        }
    }

    #[test]
    fn a_receipt_of_something_else_or_of_elsewhere_takes_no_place() {
        for (kind, number) in [
            ("GROUND", "A-1"),
            ("HANDLING", "A-1"),
            ("Service", "A-1"),
            ("GROUND HANDLING", "GSX-20260102T030405Z-XBBB"),
        ] {
            let mut t = T::new();
            t.makes(&[(GH, 10.0)]);
            t.receipt(kind, number, 1_000);
            assert_eq!(t.sent().len(), 2, "{kind} {number}");
            let amts = t.makes(&[(GH, 11.0)]);
            assert!(amts.contains(&(1, 11.0)), "{amts:?}");
        }
    }

    #[test]
    fn a_late_receipt_is_of_the_last_bill_without_one() {
        let mut t = T::new();
        t.makes(&[(GH, 10.0)]);
        t.gone();
        for (b, d) in [(1, 5), (1, 6), (4, 1)] {
            t.services(b, d);
        }
        // The next turnaround has none yet: it is of the one before.
        t.receipt(GH, "A-1", 12_000);
        assert_eq!(t.sent(), [(1, 12.0)]);
        let first = t.now + 1;
        assert_eq!(
            t.makes(&[(GH, 4.0)]),
            [(1, 12.0), (first, 4.0)],
            "and takes nothing from this one"
        );
        t.receipt(GH, "A-2", 5_000);
        assert_eq!(t.sent(), [(1, 12.0), (first, 5.0)]);
    }

    #[test]
    fn after_a_receipt_there_is_no_bill_of_the_same_in_this_turnaround() {
        let mut t = T::new();
        t.receipt("FUEL", "A-1", 12_000);
        t.receipt("FUEL", "A-2", 13_000);
        assert_eq!(t.makes(&[("Fuel", 10.0)]).len(), 2);
        assert_eq!(t.makes(&[("Fuel", 11.0), (GH, 1.0)]).len(), 3, "what else there is");
        assert_eq!(t.told, [("GROUND HANDLING".to_string(), 100)]);
        t.gone();
        for (b, d) in [(1, 5), (1, 6), (4, 1)] {
            t.services(b, d);
        }
        assert_eq!(t.makes(&[("Fuel", 3.0)]).len(), 4, "the next one has");
        // One without an amount yet, too; a receipt of elsewhere says nothing.
        let mut t = T::new();
        t.makes(&[("Fuel", 0.0)]);
        t.receipt("FUEL", "A-1", 12_000);
        assert_eq!(t.makes(&[("Fuel", 10.0)]).len(), 1);
        let mut t = T::new();
        t.receipt("FUEL", "GSX-20260102T030405Z-XBBB", 12_000);
        assert_eq!(t.makes(&[("Fuel", 10.0)]).len(), 2);
    }

    #[test]
    fn a_dropped_socket_and_a_gsx_that_stops_keep_the_bill() {
        let mut t = T::new();
        t.makes(&[(GH, 10.0)]);
        t.services(5, 1);
        t.redials();
        t.now += 60;
        // The first data may not have it yet.
        t.services(5, 1);
        t.airport(Some("XAAA"));
        assert_eq!(t.sent(), [(1, 10.0)]);
        t.put("/operators", json!({"handling":"Acme Two"}));
        assert_eq!(t.makes(&[(GH, 12.0)]), [(1, 12.0)]);
        let list = t.bills.list().to_vec();
        let mut snap = json!({"type":"snapshot","services":[{"id":"Boarding","stateRaw":5}],
            "handlerData":{"airport":{"icao":"XAAA"}}});
        snap["billing"] = json!({"builders":[builder(GH, 12.0)]});
        t.redials();
        t.msg(snap);
        assert_eq!(t.bills.list(), list, "all of it in a snapshot");
        // A GSX that stopped is done with it; it starts with nothing.
        let now = t.t0 + Duration::from_secs(t.now);
        t.bills.stopped(now);
        t.redials();
        for s in [1, 4] {
            t.services(s, 1);
        }
        t.airport(Some("XAAA"));
        assert_eq!(t.sent(), [(1, 12.0)]);
        let second = t.now + 1;
        assert_eq!(t.makes(&[(GH, 2.0)]), [(1, 12.0), (second, 2.0)]);
    }

    #[test]
    fn at_most_eight_go_out_and_one_that_is_out_does_not_come_back() {
        let mut t = T::new();
        t.makes(&[(GH, 1.0)]);
        for i in 0..8 {
            t.receipt("X", &format!("A-{i}"), 1_000);
        }
        assert_eq!(t.sent().len(), 8);
        assert_eq!(t.sent()[0].0, 2);
        let list = t.bills.list().to_vec();
        t.makes(&[(GH, 2.0)]);
        assert_eq!(t.bills.list(), list);
        t.receipt(GH, "B-1", 5_000);
        assert_eq!(t.bills.list(), list, "nor by its receipt: the EFB has its bill");
        for i in 0..200 {
            t.airport(Some(["XBBB", "XAAA"][i % 2]));
            t.gone();
            t.makes(&[(GH, 1.0 + i as f64)]);
        }
        assert_eq!(t.sent().len(), 8);
        let keys = format!("{:?}", t.bills).matches("Key {").count();
        assert!((MAX_OPEN..=MAX_OPEN + 2).contains(&keys), "{keys}");
    }

    #[test]
    fn the_log_has_the_first_amount_one_a_minute_and_the_last() {
        let mut t = T::new();
        let gh = |cents| ("GROUND HANDLING".to_string(), cents);
        for s in 0..=61u64 {
            t.makes(&[(GH, 1.0 + s as f64), ("Fuel", 5.0)]);
        }
        assert_eq!(t.told, [gh(100), ("FUEL".to_string(), 500), gh(6_100)]);
        t.told.clear();
        t.gone();
        t.gone();
        assert_eq!(t.told, [gh(6_200)], "the last one, and only of what changed");
        t.told.clear();
        // A GSX that stops, and a turnaround that ends, are the last too.
        t.makes(&[(GH, 70.0)]);
        t.makes(&[(GH, 71.0)]);
        let now = t.t0 + Duration::from_secs(t.now);
        let told: Vec<u64> = t.bills.stopped(now).into_iter().map(|t| t.cents).collect();
        assert_eq!((t.told.len(), told), (0, vec![7_100]));
        assert!(t.bills.stopped(now).is_empty());
        t.makes(&[(GH, 72.0)]);
        for (b, d) in [(1, 5), (1, 6), (4, 1)] {
            t.services(b, d);
        }
        t.told.clear();
        let mut other = builder(GH, 2.0);
        other["lines"][0]["description"] = json!("another");
        t.billing(json!({"builders":[other]}));
        assert_eq!(t.told, [gh(7_200), gh(200)]);
        // The receipt has a line of its own.
        t.makes(&[(GH, 3.0)]);
        t.told.clear();
        t.receipt(GH, "A-1", 5_000);
        t.makes(&[(GH, 4.0)]);
        t.gone();
        assert!(t.told.is_empty(), "{:?}", t.told);
    }
}
