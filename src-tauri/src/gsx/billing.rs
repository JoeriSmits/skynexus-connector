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
/// The builders that are followed in one turnaround.
const MAX_MADE: usize = 32;
/// A builder that went and is back within this long may be the one it was.
const BACK_WITHIN: Duration = Duration::from_secs(10 * 60);
/// A receipt is of a turnaround from this long before its first bill, until
/// this long after it ended.
const EARLY_MS: u64 = 10 * 60_000;
const LATE_MS: u64 = 30 * 60_000;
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
    for b in out.iter_mut().filter(|b| b.cents as f64 > MAX_CENTS) {
        b.cents = 0;
    }
    Some(Some(out))
}

fn builder(v: &Value, rate: Option<&(String, f64)>) -> Option<Builder> {
    let name = single_spaced(v.get("friendly")?.as_str()?);
    let k = clean(&name.to_uppercase(), MAX_KIND)?;
    let usd = v.get("subtotal").and_then(Value::as_f64).unwrap_or(0.0).max(0.0);
    let cents = |(_, rate): &(String, f64)| (usd * rate * 100.0).round();
    // Too much stays too much in a sum, which then is not sent.
    let cents = rate
        .map(cents)
        .map(|c| if c <= MAX_CENTS { c as u64 } else { u64::MAX });
    Some(Builder {
        k,
        name: clean(&name, MAX_OPERATOR)?,
        micro: (usd * 1e6).round() as u64,
        cents: cents.unwrap_or(0),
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

/// What a bill is for, to compare: its words, of what is sent of it.
fn kind(s: &str) -> String {
    words(&clean(&s.to_uppercase(), MAX_KIND).unwrap_or_default())
}

/// The words, in capitals.
fn words(s: &str) -> String {
    let up = s.to_uppercase();
    let words = up.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty());
    words.collect::<Vec<_>>().join(" ")
}

/// Which turnaround a builder is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Of {
    This,
    /// One before, at the same airport.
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

/// A turnaround, in epoch ms.
#[derive(Debug, Default)]
struct Turn {
    begin: u64,
    /// When its first bill is of.
    first: Option<u64>,
    end: Option<u64>,
}

/// A bill no receipt took the place of.
#[derive(Debug)]
struct Open {
    key: Key,
    turn: u64,
    /// GSX went on with it after that turnaround.
    goes_on: bool,
}

#[derive(Debug)]
struct Running {
    is: Builder,
    at: u64,
    /// GSX has it now.
    here: bool,
    /// Since when it is gone, or nowhere.
    gone: Option<Instant>,
    of: Of,
    /// Its bill, once there is one.
    key: Option<Key>,
    /// A receipt took its place.
    receipt: bool,
}

/// News of the bills, for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Told {
    Amount {
        k: String,
        cur: String,
        cents: u64,
    },
    /// GSX makes more of them than are kept.
    TooMany,
}

/// What a line of the log is about: when the bill is of, its amount and its
/// currency.
type Line = (u64, u64, String);

/// What the log has of a kind, and what it should.
#[derive(Debug)]
struct Logged {
    has: Option<Line>,
    wants: Line,
    at: Instant,
}

impl Logged {
    fn due(&self) -> Option<Instant> {
        let new = self.has.as_ref() != Some(&self.wants);
        new.then(|| self.has.as_ref().map_or(self.at, |_| self.at + LOG_EVERY))
    }
}

impl Running {
    /// `b` is this one, and not one that has begun in this turnaround.
    fn goes_on(&self, b: &Builder) -> bool {
        match self.of {
            Of::This => true,
            Of::Before => b.line == self.is.line,
            Of::Elsewhere => (b.micro, &b.line) == (self.is.micro, &self.is.line),
        }
    }

    /// `b`, after it was gone, is this one.
    fn is_back(&self, b: &Builder, now: Instant) -> bool {
        let soon = |t| now.saturating_duration_since(t) <= BACK_WITHIN;
        self.gone.is_none_or(soon) && b.micro >= self.is.micro
    }
}

/// The bills of which GSX still makes up the amount, or did.
#[derive(Debug, Default)]
pub struct Builders {
    running: Vec<Running>,
    /// How many builders there were in this turnaround.
    made: usize,
    /// The last bills no receipt took the place of.
    open: Vec<Open>,
    /// The turnarounds there are open bills of and the one that runs, the last.
    turns: BTreeMap<u64, Turn>,
    turn: u64,
    /// What there was a receipt for in this turnaround without a bill, and
    /// where.
    receipts: Vec<(String, String)>,
    /// By kind.
    logged: BTreeMap<String, Logged>,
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
        self.see_turn(st, epoch_ms);
        self.see_operators(st, now);
        let mut told = vec![];
        if let Some(all) = st.billing() {
            let apt = st.airport().and_then(icao);
            for r in &mut self.running {
                if !all.iter().any(|b| b.k == r.is.k) {
                    r.here = false;
                    r.gone.get_or_insert(now);
                }
            }
            self.running.retain(|r| r.here || r.of != Of::Elsewhere);
            for b in all {
                if !self.builder(b, bills, apt.as_deref(), now, epoch_ms) {
                    told.extend((self.made == MAX_MADE).then_some(Told::TooMany));
                    self.made = MAX_MADE + 1;
                }
            }
        }
        told.extend(self.due(now));
        told
    }

    /// A builder GSX has; false when there are too many.
    fn builder(&mut self, b: &Builder, bills: &mut Vec<GsxBill>, apt: Option<&str>, now: Instant, epoch: u64) -> bool {
        let mut at = self.running.iter().position(|r| r.is.k == b.k);
        if let Some(i) = at {
            let r = &self.running[i];
            let back = apt.is_none() || r.of == Of::Elsewhere || r.gone.is_none() || r.is_back(b, now);
            if !r.goes_on(b) || !back {
                self.running.remove(i);
                at = None;
            }
        }
        if at.is_none() {
            if self.made >= MAX_MADE {
                return false;
            }
            self.made += 1;
            self.running.push(Running {
                is: b.clone(),
                at: epoch,
                here: true,
                gone: None,
                of: Of::This,
                key: None,
                receipt: false,
            });
        }
        let i = at.unwrap_or(self.running.len() - 1);
        let r = &mut self.running[i];
        r.here = true;
        // Its rate may be that of the next airport already.
        if r.of == Of::Elsewhere {
            return true;
        }
        if apt.is_none() && r.key.is_some() {
            r.gone.get_or_insert(now);
            return true;
        }
        r.gone = None;
        let of = |o: &&mut Open| Some(&o.key) == r.key.as_ref();
        self.open.iter_mut().filter(of).for_each(|o| o.goes_on = true);
        // Without an amount the last one stays.
        if b.cents > 0 || r.key.is_none() {
            r.is = b.clone();
        }
        self.bill(i, bills, apt, now);
        true
    }

    /// Puts the bill of `running[i]` in `bills`, or its amount of now. One of
    /// nowhere waits for an airport.
    fn bill(&mut self, i: usize, bills: &mut Vec<GsxBill>, apt: Option<&str>, now: Instant) {
        let r = &self.running[i];
        if r.receipt || r.is.cents == 0 {
            return;
        }
        let amt = r.is.cents as f64 / 100.0;
        if let Some(key) = &r.key {
            let Some(b) = bills.iter_mut().find(|b| key.is(b)) else {
                return;
            };
            (b.amt, b.cur) = (amt, r.is.cur.clone());
        } else {
            let Some(apt) = apt.map(str::to_string) else { return };
            if self.receipts.contains(&(kind(&r.is.k), apt.clone())) {
                self.running[i].receipt = true;
                return;
            }
            let mut key = Key {
                at: r.at,
                k: r.is.k.clone(),
                op: self.operator(&r.is.name),
                apt,
            };
            // In the same moment as the one before: they are two.
            while bills.iter().any(|b| key.is(b)) {
                key.at += 1;
            }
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
            let turn = self.turns.entry(self.turn).or_default();
            turn.first = Some(turn.first.map_or(key.at, |t| t.min(key.at)));
            self.open.push(Open {
                key: key.clone(),
                turn: self.turn,
                goes_on: false,
            });
            if self.open.len() > MAX_OPEN {
                self.open.remove(0);
            }

            self.running[i].key = Some(key);
        }
        let r = &self.running[i];
        let at = r.key.as_ref().map_or(r.at, |k| k.at);
        let wants = (at, r.is.cents, r.is.cur.clone());
        match self.logged.get_mut(&r.is.k) {
            Some(l) => l.wants = wants,
            None => {
                let (has, at) = (None, now);
                self.logged.insert(r.is.k.clone(), Logged { has, wants, at });
            }
        }
    }

    /// The amounts to log now: of each kind at most one a minute, and the
    /// last one when it is time.
    pub fn due(&mut self, now: Instant) -> Vec<Told> {
        let due = self
            .logged
            .iter_mut()
            .filter(|(_, l)| l.due().is_some_and(|t| now >= t));
        let tell = |(k, l): (&String, &mut Logged)| {
            (l.has, l.at) = (Some(l.wants.clone()), now);
            let (_, cents, cur) = l.wants.clone();
            Told::Amount {
                k: k.clone(),
                cur,
                cents,
            }
        };
        let told = due.map(tell).collect();
        self.logged.retain(|_, l| {
            now.saturating_duration_since(l.at) < LOG_EVERY
                || self
                    .running
                    .iter()
                    .any(|r| r.key.as_ref().is_some_and(|k| k.at == l.wants.0))
        });
        told
    }

    /// When there is an amount to log with no message.
    pub fn deadline(&self) -> Option<Instant> {
        self.logged.values().filter_map(Logged::due).min()
    }

    /// A receipt for `what` at `apt`, with the time in its number: the index
    /// of the bill it takes the place of. That is one of the turnaround that
    /// runs, or of the one that time falls in. Without one there is none to
    /// come in this turnaround either.
    pub fn receipt(
        &mut self,
        what: &str,
        apt: &str,
        time: Option<u64>,
        epoch_ms: u64,
        bills: &[GsxBill],
    ) -> Option<usize> {
        self.begins(epoch_ms);
        let what = kind(what);
        // GSX's clock may be the sim's, hours from ours: a time that fits no
        // turnaround that ended says nothing, and the receipt is of this one.
        let of_one_that_ended = |time: u64| {
            self.turns.iter().any(|(n, t)| {
                let from = t.begin.saturating_sub(EARLY_MS);
                let ends = t.end.unwrap_or(u64::MAX).saturating_add(LATE_MS);
                *n != self.turn && from <= time && time <= ends
            })
        };
        // Of two the one whose turnaround it was then by its time, that was
        // there then, and the last; else one of this turnaround.
        let fits = |(i, o): (usize, &Open)| {
            let t = self.turns.get(&o.turn)?;
            let runs = o.turn == self.turn || o.goes_on;
            let Some(time) = time else {
                return runs.then_some((true, true, true, i));
            };
            let from = t.first.unwrap_or(o.key.at).min(o.key.at).saturating_sub(EARLY_MS);
            let ends = t.end.filter(|_| !o.goes_on).unwrap_or(u64::MAX);
            let in_it = from <= time && time <= ends.saturating_add(LATE_MS);
            if !in_it {
                return (runs && !of_one_that_ended(time)).then_some((false, false, false, i));
            }
            Some((true, t.begin <= time && time < ends, o.key.at <= time, i))
        };
        let same = |(_, o): &(usize, &Open)| kind(&o.key.k) == what && o.key.apt == apt;
        let Some((.., i)) = self.open.iter().enumerate().filter(same).filter_map(fits).max() else {
            let now = self
                .turns
                .get(&self.turn)
                .is_some_and(|t| time.is_none_or(|at| at >= t.begin || !of_one_that_ended(at)));
            let one = (what, apt.to_string());
            if now && !self.receipts.contains(&one) {
                self.receipts.push(one);
            }
            return None;
        };
        let key = self.open.remove(i).key;
        for r in self.running.iter_mut().filter(|r| r.key.as_ref() == Some(&key)) {
            r.receipt = true;
        }
        // The receipt has a line of its own.
        if let Some(l) = self.logged.get_mut(&key.k).filter(|l| l.wants.0 == key.at) {
            l.has = Some(l.wants.clone());
        }
        bills.iter().position(|b| key.is(b))
    }

    /// GSX stopped. What it makes when it is back may be what it made, and a
    /// boarding that it cut short did not end.
    pub fn stopped(&mut self, now: Instant) {
        self.seen.clear();
        for r in &mut self.running {
            r.here = false;
            r.gone.get_or_insert(now);
        }
    }

    /// The first turnaround began some time before it was looked at.
    fn begins(&mut self, epoch_ms: u64) {
        let begin = epoch_ms.saturating_sub(EARLY_MS);
        self.turns.entry(self.turn).or_insert(Turn {
            begin,
            ..Turn::default()
        });
    }

    /// A boarding or deboarding that is asked for after one ended is another
    /// turnaround, and so is another airport.
    fn see_turn(&mut self, st: &GsxState, epoch_ms: u64) {
        self.begins(epoch_ms);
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
        self.made = 0;
        self.receipts.clear();
        for o in self.open.iter_mut().filter(|o| o.goes_on) {
            (o.turn, o.goes_on) = (self.turn, false);
        }
        self.turns.entry(self.turn).or_default().end = Some(epoch_ms);
        // The one that ended is kept to tell a late receipt of it.
        let ended = self.turn;
        self.turns
            .retain(|id, _| *id == ended || self.open.iter().any(|o| o.turn == *id));
        // What it made goes with the turnaround, unless GSX still has it.
        self.running.retain(|r| r.here);
        let of = if elsewhere { Of::Elsewhere } else { Of::Before };
        for r in &mut self.running {
            r.of = r.of.max(of);
        }
        self.turn += 1;
        let begin = epoch_ms;
        self.turns.insert(
            self.turn,
            Turn {
                begin,
                ..Turn::default()
            },
        );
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
        // One that is too much makes the sum of the same too much.
        for over in [[2e7, 1.0], [1.0, 2e7]] {
            let v = json!({"builders":[builder("a", over[0]), builder("A", over[1])],"fxSnapshot":fx("EUR", 1.0)});
            assert_eq!(parse(&v).unwrap().unwrap()[0].cents, 0, "{over:?}");
        }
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
            let told = self.bills.observe(&self.st, now, AT + self.now * 1_000);
            self.told.extend(told.into_iter().map(|t| match t {
                Told::Amount { k, cents, .. } => (k, cents),
                Told::TooMany => ("TOO MANY".into(), 0),
            }));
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
            self.bills
                .list()
                .iter()
                .map(|b| (b.at.saturating_sub(AT) / 1_000, b.amt))
                .collect()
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
            self.bills.add(r, apt.as_deref(), AT + self.now * 1_000)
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
        let want = |amt: f64| json!([{"at":AT + 2_000,"apt":"XAAA","k":"GROUND HANDLING","op":"Acme Ground","cur":"USD","amt":amt}]);
        assert_eq!(json!(t.bills.list()), want(12.5));
        t.makes(&[(GH, 12.5)]);
        assert_eq!(json!(t.bills.list()), want(12.5));
        t.makes(&[(GH, 30.0)]);
        assert_eq!(json!(t.bills.list()), want(30.0));
        // It goes, and its last amount stays, for as long as it takes.
        t.gone();
        assert_eq!(json!(t.bills.list()), want(30.0));
        t.now += 590;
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
        t.now += 60;
        t.look();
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
        let mut t = T::new();
        for (b, d) in [(1, 5), (1, 6), (4, 6)] {
            t.services(b, d);
        }
        t.makes(&[(GH, 10.0)]);
        t.gone();
        for b in [1, 4] {
            t.services(b, 6);
        }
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
            let want =
                json!({"at":AT + 1_000,"apt":"XAAA","k":"GROUND HANDLING","op":"Acme Ground","cur":"€","amt":12.1});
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

    /// Deboarding ends and boarding is asked for.
    fn next_turnaround(t: &mut T) {
        for (b, d) in [(1, 5), (1, 6), (4, 1)] {
            t.services(b, d);
        }
    }

    /// A receipt's number, of the second on the clock.
    fn number(second: i64) -> String {
        let at = chrono::DateTime::from_timestamp(AT as i64 / 1_000 + second, 0).unwrap();
        format!("GSX-{}-XAAA", at.format("%Y%m%dT%H%M%SZ"))
    }

    #[test]
    fn a_bill_of_a_turnaround_that_ended_is_closed_to_a_receipt_without_its_time() {
        let mut t = T::new();
        t.makes(&[(GH, 10.0)]);
        t.gone();
        next_turnaround(&mut t);
        let first = t.now + 1;
        t.receipt(GH, "A-1", 12_000);
        assert_eq!(t.sent(), [(1, 10.0), (first, 12.0)], "of its own");
        assert_eq!(t.makes(&[(GH, 4.0)]).len(), 2, "and there is none to come");
        assert_eq!(t.bills.list()[1].op, "Acme Other");
        // It takes the place of the one of the turnaround that runs.
        let mut t = T::new();
        t.makes(&[(GH, 10.0)]);
        t.gone();
        next_turnaround(&mut t);
        let first = t.now + 1;
        t.makes(&[(GH, 4.0)]);
        t.receipt(GH, "A-1", 5_000);
        assert_eq!(t.sent(), [(1, 10.0), (first, 5.0)]);
        // At another airport, the one that came back to it.
        let mut t = T::new();
        t.makes(&[(GH, 10.0)]);
        for apt in ["XBBB", "XAAA"] {
            t.gone();
            t.airport(Some(apt));
        }
        t.receipt(GH, "A-1", 12_000);
        assert_eq!(t.sent().len(), 2);
    }

    #[test]
    fn by_its_time_a_receipt_is_of_the_turnaround_it_was_made_in() {
        // The first bill is of 1000, the turnaround ended at 3000; the next
        // one has its first at 6000. Now it is 6100.
        let both = || {
            let mut t = T::new();
            t.now = 999;
            t.makes(&[(GH, 10.0)]);
            t.now = 3_000;
            t.gone();
            t.now = 3_000;
            next_turnaround(&mut t);
            t.now = 5_999;
            t.makes(&[(GH, 20.0)]);
            t.now = 6_100;
            assert_eq!(t.sent(), [(1_000, 10.0), (6_000, 20.0)]);
            t
        };
        let (old, new) = (
            || vec![(1_000, 1.0), (6_000, 20.0)],
            || vec![(1_000, 10.0), (6_000, 1.0)],
        );
        for (at, want) in [
            (399, None),
            (400, Some(old())),
            (1_000, Some(old())),
            (3_000, Some(old())),
            (3_001, Some(old())),
            (4_800, Some(old())),
            (4_801, Some(new())),
            (5_399, Some(new())),
            (5_400, Some(new())),
            (6_000, Some(new())),
            (6_100, Some(new())),
            (9_000, Some(new())),
        ] {
            let mut t = both();
            t.receipt(GH, &number(at), 1_000);
            match want {
                Some(want) => assert_eq!(t.sent(), want, "{at}"),
                None => assert_eq!(t.sent().len(), 3, "{at}: of its own"),
            }
        }
        // A time of another day is none.
        let mut t = both();
        t.receipt(GH, &number(-90_000), 1_000);
        assert_eq!(t.sent(), new());
        // The turnaround has the time of its first bill, whatever that is for.
        let mut t = T::new();
        t.now = 999;
        t.makes(&[("Fuel", 1.0)]);
        t.now = 2_999;
        t.makes(&[("Fuel", 1.0), (GH, 10.0)]);
        t.receipt(GH, &number(400), 2_000);
        assert_eq!(t.sent(), [(1_000, 1.0), (3_000, 2.0)]);
    }

    #[test]
    fn a_receipt_that_could_be_of_two_is_of_the_one_it_was_made_in() {
        let two = || {
            let mut t = T::new();
            t.now = 999;
            t.makes(&[(GH, 10.0)]);
            t.now = 1_500;
            t.gone();
            next_turnaround(&mut t);
            t.now = 1_599;
            t.makes(&[(GH, 20.0)]);
            t.now = 1_700;
            assert_eq!(t.sent(), [(1_000, 10.0), (1_600, 20.0)]);
            t
        };
        for (at, of) in [(1_100, 0), (1_500, 0), (1_501, 1), (1_550, 1), (1_650, 1)] {
            let mut t = two();
            t.receipt(GH, &number(at), 1_000);
            assert_eq!(t.sent()[of].1, 1.0, "{at}");
            assert_eq!(t.sent().len(), 2);
            // The next one is of the other.
            t.receipt(GH, &number(at + 5), 2_000);
            assert_eq!(t.sent()[1 - of].1, 2.0, "{at}");
            // And then there is none left.
            t.receipt(GH, &number(at + 6), 3_000);
            assert_eq!(t.sent().len(), 3, "{at}");
        }
        // Before the first bill of either, too.
        let mut t = T::new();
        t.now = 999;
        t.makes(&[(GH, 10.0)]);
        t.gone();
        next_turnaround(&mut t);
        t.now = 1_099;
        t.makes(&[(GH, 20.0)]);
        t.receipt(GH, &number(950), 1_000);
        assert_eq!(t.sent(), [(1_000, 1.0), (1_100, 20.0)]);
        // Of two in one turnaround the last that was there then.
        for (at, of) in [(1_100, 0), (1_250, 1), (900, 1)] {
            let mut t = T::new();
            t.now = 999;
            t.makes(&[(GH, 10.0)]);
            t.now = 1_199;
            t.gone();
            t.makes(&[(GH, 4.0)]);
            assert_eq!(t.sent(), [(1_000, 10.0), (1_201, 4.0)]);
            t.receipt(GH, &number(at), 1_000);
            assert_eq!(t.sent()[of].1, 1.0, "{at}");
        }
    }

    #[test]
    fn a_time_that_fits_no_turnaround_is_of_the_one_that_runs() {
        // GSX's clock may be the sim's, hours from ours.
        for at in [410, 3_000, 8_000, -30_000, 30_000] {
            let mut t = T::new();
            t.now = 3_998;
            t.makes(&[(GH, 11.0)]);
            t.makes(&[(GH, 11.0)]);
            t.receipt(GH, &number(at), 12_000);
            assert_eq!(t.sent(), [(3_999, 12.0)], "{at}");
            assert_eq!(t.makes(&[(GH, 13.0)]), [(3_999, 12.0)], "{at}: no more");
        }
        // Before its builder, too.
        for at in [-30_000, 30_000] {
            let mut t = T::new();
            t.now = 1_000;
            next_turnaround(&mut t);
            t.now = 1_100;
            t.receipt(GH, &number(at), 12_000);
            assert_eq!(t.makes(&[(GH, 13.0)]).len(), 1, "{at}");
        }
        // A time that fits an ended one is still of that one.
        let mut t = T::new();
        t.now = 999;
        t.makes(&[(GH, 10.0)]);
        t.now = 3_000;
        t.gone();
        next_turnaround(&mut t);
        t.now = 5_999;
        t.makes(&[(GH, 20.0)]);
        t.receipt(GH, &number(1_500), 1_000);
        assert_eq!(t.sent(), [(1_000, 1.0), (6_000, 20.0)]);
        // Also once its bill has its receipt: then it is one of its own.
        t.receipt(GH, &number(4_000), 2_000);
        assert_eq!(t.sent(), [(1_000, 1.0), (4_000, 2.0), (6_000, 20.0)]);
    }

    #[test]
    fn a_bill_that_goes_on_is_open_until_its_turnaround_ends() {
        let mut t = T::new();
        t.makes(&[(GH, 10.0)]);
        next_turnaround(&mut t);
        t.now = 4_000;
        t.makes(&[(GH, 15.0)]);
        assert_eq!(t.sent(), [(1, 15.0)]);
        t.receipt(GH, "A-1", 20_000);
        assert_eq!(t.sent(), [(1, 20.0)]);
        // The same by its time, and after it ended no more.
        for (wait, n) in [(0, 1), (1_700, 1), (1_900, 2)] {
            let mut t = T::new();
            t.makes(&[(GH, 10.0)]);
            next_turnaround(&mut t);
            t.now = 4_000;
            t.makes(&[(GH, 15.0)]);
            if wait > 0 {
                t.gone();
                next_turnaround(&mut t);
            }
            t.now += wait;
            let at = t.now as i64;
            t.receipt(GH, &number(at), 20_000);
            assert_eq!(t.sent().len(), n, "{wait}");
        }
    }

    #[test]
    fn a_receipt_of_before_says_nothing_of_this_turnaround() {
        let mut t = T::new();
        t.now = 1_000;
        next_turnaround(&mut t);
        t.now = 1_100;
        t.receipt("FUEL", &number(999), 1_000);
        assert_eq!(t.makes(&[("Fuel", 2.0)]).len(), 2, "that one is of before");
        let mut t = T::new();
        t.now = 1_000;
        next_turnaround(&mut t);
        t.now = 1_100;
        t.receipt("FUEL", &number(1_000), 1_000);
        assert_eq!(t.makes(&[("Fuel", 2.0)]).len(), 1);
        // Before the first turnaround that was looked at is of this one.
        for (at, n) in [(-30_000, 1), (-601, 1), (-600, 1)] {
            let mut t = T::new();
            t.receipt("FUEL", &number(at), 1_000);
            assert_eq!(t.makes(&[("Fuel", 2.0)]).len(), n, "{at}");
        }
        // Also when the receipt is the first thing there is.
        let mut t = T::new();
        t.bills.reset();
        t.receipt("FUEL", &number(-500), 1_000);
        assert_eq!(t.makes(&[("Fuel", 2.0)]).len(), 1);
    }

    #[test]
    fn a_builder_that_went_and_is_back_with_less_or_late_is_another_bill() {
        // How long it is gone, its amount then, and whether it is the same.
        let cases = [
            (1, 10.0, true),
            (1, 12.0, true),
            (1, 9.99, false),
            (600, 10.0, true),
            (601, 12.0, false),
        ];
        for (secs, usd, same) in cases {
            for how in ["null", "another", "stop", "nowhere"] {
                let mut t = T::new();
                t.makes(&[(GH, 10.0)]);
                let away = t.now;
                match how {
                    "null" => t.put("/billing", json!(null)),
                    "another" => t.put("/billing", json!({"builders":[builder("Fuel", 0.0)]})),
                    "stop" => {
                        let now = t.t0 + Duration::from_secs(t.now);
                        t.bills.stopped(now);
                        t.redials();
                    }
                    _ => t.airport(None),
                }
                t.now = away + secs - 1;
                if how == "stop" {
                    t.airport(Some("XAAA"));
                    t.services(1, 1);
                }
                if how == "nowhere" {
                    t.makes(&[(GH, 50.0)]);
                    assert_eq!(t.sent(), [(1, 10.0)], "what it is there does not count");
                    t.now = away + secs;
                    t.put("/billing", json!({"builders":[builder(GH, usd)]}));
                    t.airport(Some("XAAA"));
                } else {
                    t.makes(&[(GH, usd)]);
                }
                let want = if same {
                    vec![(1, usd)]
                } else {
                    vec![(1, 10.0), (away + secs, usd)]
                };
                assert_eq!(t.sent(), want, "{how} {secs} {usd}");
            }
        }
        // Gone is from when it went, and back it is there again.
        let mut t = T::new();
        t.makes(&[(GH, 10.0)]);
        t.gone();
        t.now += 400;
        t.gone();
        t.now += 300;
        let late = t.now + 1;
        assert_eq!(t.makes(&[(GH, 10.0)]), [(1, 10.0), (late, 10.0)]);
        let mut t = T::new();
        t.makes(&[(GH, 10.0)]);
        t.gone();
        assert_eq!(t.makes(&[(GH, 10.0)]), [(1, 10.0)]);
        t.now += 5_000;
        assert_eq!(t.makes(&[(GH, 9.0)]), [(1, 9.0)], "it was there all the time");
        // The one that is back late is one of its own from then on.
        t.gone();
        assert_eq!(t.makes(&[(GH, 2.0)]).len(), 2);
        assert_eq!(t.makes(&[(GH, 3.0)])[1].1, 3.0);
        assert_eq!(t.sent()[0].1, 9.0);
        // A receipt took the place of the first, not of the second.
        let mut t = T::new();
        t.makes(&[(GH, 10.0)]);
        t.receipt(GH, "A-1", 12_000);
        t.gone();
        assert_eq!(t.makes(&[(GH, 4.0)]).len(), 2);
    }

    #[test]
    fn a_boarding_that_a_restart_cut_short_did_not_end() {
        let mut t = T::new();
        t.services(5, 1);
        t.makes(&[(GH, 10.0)]);
        let now = t.t0 + Duration::from_secs(t.now);
        t.bills.stopped(now);
        t.redials();
        t.airport(Some("XAAA"));
        for s in [1, 4, 5] {
            t.services(s, 1);
        }
        assert_eq!(t.makes(&[(GH, 11.0)]), [(1, 11.0)]);
        // One that ended before it did.
        let mut t = T::new();
        t.services(5, 1);
        t.services(6, 1);
        t.makes(&[(GH, 10.0)]);
        let now = t.t0 + Duration::from_secs(t.now);
        t.bills.stopped(now);
        t.redials();
        t.airport(Some("XAAA"));
        for d in [1, 4] {
            t.services(1, d);
        }
        assert_eq!(t.makes(&[(GH, 11.0)]).len(), 2);
    }

    #[test]
    fn one_that_goes_on_may_go_and_be_back_too() {
        let line = |usd: f64, d: &str| json!({"builders":[{"friendly":GH,"subtotal":usd,"lines":[{"description":d}]}]});
        for (usd, d, n) in [(12.0, "a", 1), (9.0, "a", 2), (12.0, "b", 2)] {
            let mut t = T::new();
            t.billing(line(10.0, "a"));
            next_turnaround(&mut t);
            t.billing(line(10.0, "a"));
            t.gone();
            assert_eq!(t.billing(line(usd, d)).len(), n, "{usd} {d}");
        }
        // Nowhere in between, at the next airport what is still there is not new.
        let mut t = T::new();
        t.billing(line(10.0, "a"));
        t.airport(None);
        t.now += 3_600;
        t.airport(Some("XBBB"));
        assert_eq!(t.billing(line(10.0, "a")), [(1, 10.0)]);
        assert_eq!(t.billing(line(11.0, "a")).len(), 2);
        // Gone there, it is.
        let mut t = T::new();
        t.billing(line(10.0, "a"));
        t.airport(Some("XBBB"));
        t.gone();
        assert_eq!(t.billing(line(10.0, "a")).len(), 2);
        // One that was gone and back goes on over the next turnaround too.
        let mut t = T::new();
        t.billing(line(10.0, "a"));
        t.gone();
        t.billing(line(10.0, "a"));
        next_turnaround(&mut t);
        assert_eq!(t.billing(line(11.0, "a")), [(1, 11.0)]);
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
        // Its receipt is one of its own.
        t.receipt(GH, "B-1", 5_000);
        assert_eq!(t.sent().last(), Some(&(t.now, 5.0)));
        assert_eq!(t.bills.list()[7].op, "Acme Other");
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
        for s in 0..=60u64 {
            t.makes(&[(GH, 1.0 + s as f64), ("Fuel", 5.0)]);
        }
        assert_eq!(t.told, [("FUEL".to_string(), 500), gh(100), gh(6_100)]);
        t.told.clear();
        let at = |t: &T, s: u64| t.t0 + Duration::from_secs(s);
        assert_eq!(t.bills.deadline(), None, "nothing new");
        // The last one when the minute is over, with no message, also of a
        // GSX that stopped, and once.
        t.makes(&[(GH, 62.0)]);
        t.gone();
        assert!(t.told.is_empty());
        let due = at(&t, 61 + 60);
        assert_eq!(t.bills.deadline(), Some(due));
        let now = at(&t, t.now);
        t.bills.stopped(now);
        assert!(t.bills.due(due - Duration::from_millis(1)).is_empty());
        let cur = "USD".to_string();
        let last = Told::Amount {
            k: "GROUND HANDLING".into(),
            cur,
            cents: 6_200,
        };
        assert_eq!(t.bills.due(due), [last]);
        assert!(t.bills.due(due + LOG_EVERY).is_empty());
        assert_eq!(t.bills.deadline(), None);

        // The same amount in another currency is another line.
        let mut t = T::new();
        t.makes(&[(GH, 1.0)]);
        t.now += 100;
        t.billing(json!({"builders":[builder(GH, 1.0)],"fxSnapshot":fx("EUR", 1.0)}));
        assert_eq!(t.told, [gh(100), gh(100)]);
        t.now += 100;
        t.look();
        t.look();
        assert_eq!(t.told.len(), 2, "what did not change is in it once");
        // The receipt has a line of its own.
        t.makes(&[(GH, 2.0)]);
        t.makes(&[(GH, 3.0)]);
        t.receipt(GH, "A-1", 5_000);
        t.told.clear();
        t.now += 100;
        t.makes(&[(GH, 4.0)]);
        assert!(t.told.is_empty(), "{:?}", t.told);
    }

    #[test]
    fn a_kind_that_flaps_is_in_the_log_once_a_minute_at_most() {
        let mut t = T::new();
        // Each time with less: each time a new bill.
        for i in 0..10u64 {
            t.makes(&[(GH, 100.0 - i as f64)]);
            t.gone();
        }
        assert_eq!(t.bills.list().len(), 8);
        assert_eq!(t.told.len(), 1);
        t.now += 60;
        t.look();
        assert_eq!(t.told[1..], [("GROUND HANDLING".to_string(), 9_100)]);
        // Also over turnarounds, and when what is logged is let go.
        for _ in 0..10 {
            t.makes(&[(GH, 100.0)]);
            t.gone();
            next_turnaround(&mut t);
            t.services(6, 1);
        }
        assert_eq!(t.told.len(), 2);
    }

    #[test]
    fn at_most_32_builders_a_turnaround_are_followed() {
        let mut t = T::new();
        let many = |from: usize| -> Vec<Value> { (from..from + 16).map(|i| builder(&format!("n{i}"), 1.0)).collect() };
        for from in [0, 16] {
            t.billing(json!({"builders":many(from)}));
        }
        assert_eq!(t.told.len(), 32);
        t.told.clear();
        for from in [32, 48, 64] {
            t.billing(json!({"builders":many(from)}));
        }
        assert_eq!(t.told, [("TOO MANY".to_string(), 0)]);
        assert_eq!(t.bills.list().last().unwrap().k, "N31");
        let size = format!("{:?}", t.bills).matches("Running {").count();
        assert_eq!(size, 32);
        // Those it follows go on, and the next turnaround begins anew.
        t.billing(json!({"builders":[builder("n31", 2.0)]}));
        assert_eq!(t.bills.list().last().unwrap().amt, 2.0);
        t.now += 60;
        t.look();
        assert_eq!(t.told.len(), 2);
        next_turnaround(&mut t);
        t.billing(json!({"builders":many(64)}));
        assert_eq!(t.bills.list().last().unwrap().k, "N79");
        // One that flaps is as many.
        let mut t = T::new();
        for i in 0..100u64 {
            t.makes(&[(GH, 1_000.0 - i as f64)]);
            t.gone();
        }
        assert_eq!(t.bills.list().last().unwrap().amt, 969.0);
        assert_eq!(t.told.iter().filter(|t| t.0 == "TOO MANY").count(), 1);
        // What is kept to log goes when it is in the log and over.
        let mut t = T::new();
        for turn in 0..20 {
            let all: Vec<Value> = (0..4).map(|i| builder(&format!("t{turn} {i}"), 1.0)).collect();
            t.billing(json!({"builders":all}));
            t.gone();
            t.now += 100;
            next_turnaround(&mut t);
            t.services(6, 1);
        }
        let kept = format!("{:?}", t.bills);
        assert!(
            kept.matches("Logged {").count() <= 4 && kept.matches("Turn {").count() <= 22,
            "{kept}"
        );
    }

    #[test]
    fn kinds_are_compared_as_they_are_sent() {
        for (name, kind) in [
            // "ß" is two capitals: what is cut off is not the same.
            ("Straßenreinigung Nord", "Straßenreinigung"),
            ("Straßenreinigung Nord", "STRASSENREINIGUN"),
            ("Aircraft cleaning service", "Aircraft cleanin"),
            ("Fuß", "fuß"),
        ] {
            let mut t = T::new();
            t.makes(&[(name, 10.0)]);
            t.receipt(kind, "A-1", 5_000);
            assert_eq!(t.sent(), [(1, 5.0)], "{name} {kind}");
            let mut t = T::new();
            t.receipt(kind, "A-1", 5_000);
            assert_eq!(t.makes(&[(name, 10.0)]).len(), 1, "{name} {kind}");
        }
    }

    #[test]
    fn a_sum_the_efb_does_not_take_is_not_sent() {
        let of = |usd: &[f64]| {
            let all: Vec<Value> = usd.iter().map(|u| builder("a", *u)).collect();
            parse(&json!({"builders":all})).unwrap().unwrap()[0].cents
        };
        assert_eq!(of(&[6e6, 4e6]), 1_000_000_000);
        assert_eq!(of(&[6e6, 4_000_000.01]), 0);
        assert_eq!(of(&[6e6, 6e6, 1.0]), 0);
        let mut t = T::new();
        t.makes(&[("a", 1.0)]);
        assert_eq!(t.makes(&[("a", 9e6), ("A", 9e6)]), [(1, 1.0)]);
    }
}
