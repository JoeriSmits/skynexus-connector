//! What got done at this gate, and when. GSX shows a service as completed
//! for only 10 s and then as available again, so the moment is kept here:
//! Boarding, Refueling and Catering, for the measured READY in SkyNexus. The
//! runner owns it, so a dropped socket, a restarted GSX or a visit to the
//! menus of MSFS keeps it; an MSFS that crashed does not.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use tokio::time::Instant;

use super::msg::active;
use super::state::GsxState;

/// Without an airport for this long while GSX runs the flight has left.
const NO_AIRPORT_FOR: Duration = Duration::from_secs(60);
/// A completion this old says nothing about the turnaround now.
const KEEP_FOR: Duration = Duration::from_secs(3 * 3_600);

/// Service id to the epoch ms it was completed.
pub type Done = BTreeMap<&'static str, u64>;

const BOARDING: &str = "Boarding";
const DEBOARDING: &str = "Deboarding";
const REFUELING: &str = "Refueling";
const CATERING: &str = "Catering";
const DEPARTURE: &str = "Departure";

#[derive(Debug, Default)]
pub struct Latch {
    done: BTreeMap<&'static str, (u64, Instant)>,
    /// The last state seen of each service it looks at.
    seen: HashMap<&'static str, u8>,
    /// Whether the last passenger and cargo detail of this boarding was
    /// full; None when GSX never gave it.
    pax_full: Option<bool>,
    cargo_full: Option<bool>,
    airport: Option<String>,
    gate: Option<String>,
    aircraft: Option<String>,
    no_airport_since: Option<Instant>,
}

/// Takes over a value that is known; true when it was another one before.
fn moved(kept: &mut Option<String>, now: Option<&str>) -> bool {
    let Some(now) = now.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let other = kept.as_deref().is_some_and(|k| k != now);
    *kept = Some(now.to_string());
    other
}

impl Latch {
    pub fn done(&self) -> Done {
        self.done.iter().map(|(id, (at, _))| (*id, *at)).collect()
    }

    /// Forgets everything: MSFS is gone for good, or it is another account.
    pub fn reset(&mut self) {
        *self = Latch::default();
    }

    /// GSX stopped, or its socket dropped: the time without an airport only
    /// counts while GSX runs.
    pub fn pause(&mut self) {
        self.no_airport_since = None;
    }

    /// When something goes if nothing happens: all of it if no airport
    /// comes back, or a completion that gets too old.
    pub fn deadline(&self) -> Option<Instant> {
        let oldest = self.done.values().map(|(_, t)| *t).min()? + KEEP_FOR;
        let away = self.no_airport_since.map(|t| t + NO_AIRPORT_FOR);
        Some(away.map_or(oldest, |a| a.min(oldest)))
    }

    /// Takes the state of a GSX that runs, after every message and at
    /// [`Latch::deadline`]. `epoch_ms` is the time now.
    pub fn observe(&mut self, st: &GsxState, now: Instant, epoch_ms: u64) {
        // All three are looked at, also when the first already moved.
        let elsewhere = [
            moved(&mut self.airport, st.airport()),
            moved(&mut self.gate, st.gate()),
            moved(&mut self.aircraft, st.aircraft()),
        ];
        if elsewhere.contains(&true) {
            self.done.clear();
        }
        if st.airport().is_some() {
            self.no_airport_since = None;
        } else {
            let since = *self.no_airport_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= NO_AIRPORT_FOR {
                self.done.clear();
            }
        }
        self.done
            .retain(|_, (_, t)| now.saturating_duration_since(*t) < KEEP_FOR);
        // Deboarding first: it ends the turnaround before. Departure last: it
        // ends this one.
        for id in [DEBOARDING, BOARDING, REFUELING, CATERING, DEPARTURE] {
            let Some(s) = st.service(id) else { continue };
            let before = self.seen.insert(id, s.state).unwrap_or(0);
            let starts = matches!(s.state, 4 | 5) && !active(before);
            let leaves = matches!(s.state, 5..=7) && !matches!(before, 5..=7);
            if (id == DEBOARDING && starts) || (id == DEPARTURE && leaves) {
                self.done.clear();
            }
            if id == BOARDING {
                if active(s.state) && !active(before) {
                    (self.pax_full, self.cargo_full) = (None, None);
                }
                // The message that says completed still carries the detail.
                if active(s.state) || s.state == 6 {
                    self.pax_full = s.pax.map(|p| p.full()).or(self.pax_full);
                    self.cargo_full = s.cargo.map(|c| c.full).or(self.cargo_full);
                }
            }
            // Not on requested: GSX flickers between that and available.
            if matches!(id, BOARDING | REFUELING | CATERING) && s.state == 5 {
                self.done.remove(id);
            }
            let completed = s.state == 6 && before != 6;
            let full = id != BOARDING || (self.pax_full != Some(false) && self.cargo_full != Some(false));
            if completed && full && !matches!(id, DEBOARDING | DEPARTURE) {
                self.done.insert(id, (epoch_ms, now));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixtures;
    use super::super::msg::Msg;
    use super::*;
    use serde_json::{json, Value};

    /// A latch at H1 in the recording's handlerData, with a clock in seconds.
    struct T {
        latch: Latch,
        st: GsxState,
        t0: Instant,
        now: u64,
    }

    impl T {
        fn new() -> T {
            let mut t = T {
                latch: Latch::default(),
                st: GsxState::default(),
                t0: Instant::now(),
                now: 0,
            };
            t.put(&fixtures::board().handler_data());
            t
        }

        fn look(&mut self) {
            let now = self.t0 + Duration::from_secs(self.now);
            self.latch.observe(&self.st, now, self.now * 1000);
        }

        fn put(&mut self, m: &Value) {
            match Msg::parse(m) {
                Msg::Update(u) => self.st.apply(u),
                other => panic!("{other:?}"),
            }
            self.look();
        }

        fn svc(&mut self, list: Value) -> Vec<&'static str> {
            self.now += 1;
            self.put(&json!({"type":"patch","path":"/services","value":list}));
            self.keys()
        }

        /// One service in `state`, the other services gone from the list.
        fn at(&mut self, id: &str, state: u8) -> Vec<&'static str> {
            self.svc(json!([{"id":id,"stateRaw":state}]))
        }

        fn boarding(&mut self, state: u8, pax: u32, cargo: u32) -> Vec<&'static str> {
            self.svc(json!([{"id":"Boarding","stateRaw":state,"detail":{
                "pax":{"done":pax,"total":11},
                "cargo":[{"hold":"front","done":cargo,"total":1}]}}]))
        }

        fn gate(&mut self, f: impl Fn(&mut Value)) -> Vec<&'static str> {
            let mut m = fixtures::board().handler_data();
            f(&mut m["value"]);
            self.put(&m);
            self.keys()
        }

        fn keys(&self) -> Vec<&'static str> {
            self.latch.done().keys().copied().collect()
        }

        fn full() -> T {
            let mut t = T::new();
            for id in ["Refueling", "Catering"] {
                t.at(id, 5);
                t.at(id, 6);
                t.at(id, 1);
            }
            t.boarding(5, 11, 1);
            t.boarding(6, 11, 1);
            assert_eq!(t.keys(), ["Boarding", "Catering", "Refueling"]);
            t
        }
    }

    #[test]
    fn completed_keeps_its_time_after_it_falls_back_to_available() {
        let mut t = T::new();
        t.boarding(4, 0, 0);
        t.boarding(5, 11, 1);
        t.boarding(6, 11, 1);
        let at = t.latch.done()["Boarding"];
        assert_eq!(at, t.now * 1000);
        t.boarding(6, 11, 1);
        assert_eq!(t.at("Boarding", 1), ["Boarding"]);
        assert_eq!(t.latch.done()["Boarding"], at);
        // Seen as completed again (a redialled socket): the same completion
        // is only counted once while it stays there.
        t.at("Boarding", 1);
        assert_eq!(t.latch.done()["Boarding"], at);
    }

    #[test]
    fn boarding_counts_only_when_passengers_and_cargo_were_full() {
        for (pax, cargo, want) in [(11, 1, true), (10, 1, false), (11, 0, false)] {
            let mut t = T::new();
            t.boarding(5, pax, cargo);
            t.at("Boarding", 7);
            let got = t.at("Boarding", 6);
            assert_eq!(!got.is_empty(), want, "{pax} {cargo}");
        }
        let mut t = T::new();
        t.at("Boarding", 5);
        assert_eq!(t.at("Boarding", 6), ["Boarding"], "detail never given");
    }

    #[test]
    fn a_hold_that_cannot_be_read_is_not_full() {
        let mut t = T::new();
        let b = |state: u8| {
            json!([{"id":"Boarding","stateRaw":state,"detail":{
            "cargo":[{"done":1,"total":1},{"done":null,"total":1}]}}])
        };
        t.svc(b(5));
        assert!(t.svc(b(6)).is_empty());
    }

    #[test]
    fn the_last_detail_may_come_with_completed() {
        let mut t = T::new();
        t.boarding(5, 10, 0);
        assert_eq!(t.boarding(6, 11, 1), ["Boarding"]);
    }

    #[test]
    fn a_new_boarding_forgets_the_detail_of_the_last_one() {
        let mut t = T::new();
        t.boarding(5, 3, 0);
        t.at("Boarding", 1);
        t.at("Boarding", 5);
        assert_eq!(t.at("Boarding", 6), ["Boarding"]);
    }

    #[test]
    fn boarding_again_clears_boarding_only() {
        let mut t = T::full();
        for _ in 0..30 {
            assert_eq!(t.boarding(4, 0, 0).len(), 3, "a flicker loses nothing");
            assert_eq!(t.at("Boarding", 1).len(), 3);
        }
        t.boarding(4, 0, 0);
        assert_eq!(t.boarding(5, 0, 0), ["Catering", "Refueling"]);
    }

    #[test]
    fn a_refuel_flicker_clears_nothing_but_performing_does() {
        let mut t = T::full();
        for _ in 0..30 {
            t.at("Refueling", 4);
            t.at("Refueling", 1);
        }
        assert_eq!(t.keys(), ["Boarding", "Catering", "Refueling"]);
        assert_eq!(t.at("Refueling", 5), ["Boarding", "Catering"]);
        assert_eq!(t.at("Catering", 5), ["Boarding"]);
    }

    #[test]
    fn deboarding_clears_all_when_it_starts_and_not_while_it_runs() {
        for state in [4, 5] {
            let mut t = T::full();
            assert!(t.at("Deboarding", state).is_empty());
        }
        let mut t = T::new();
        let both = |refuel: u8| json!([{"id":"Deboarding","stateRaw":5},{"id":"Refueling","stateRaw":refuel}]);
        t.svc(both(5));
        assert_eq!(t.svc(both(6)), ["Refueling"]);
        assert_eq!(t.svc(both(1)), ["Refueling"]);
    }

    #[test]
    fn a_departure_that_moves_clears_all_and_one_requested_does_not() {
        for state in [5, 6, 7] {
            let mut t = T::full();
            assert_eq!(t.at("Departure", 4).len(), 3, "requested");
            assert!(t.at("Departure", state).is_empty(), "{state}");
        }
        // Only when it enters: what completes after that is of the next one.
        let mut t = T::full();
        t.at("Departure", 5);
        let both = |cat: u8| json!([{"id":"Departure","stateRaw":5},{"id":"Catering","stateRaw":cat}]);
        t.svc(both(5));
        assert_eq!(t.svc(both(6)), ["Catering"]);
        assert_eq!(t.at("Departure", 1), ["Catering"]);
        // In one message with a completion, the departure wins.
        let mut t = T::new();
        t.at("Boarding", 5);
        let last = json!([{"id":"Departure","stateRaw":5},{"id":"Boarding","stateRaw":6}]);
        assert!(t.svc(last).is_empty());
    }

    #[test]
    fn another_airport_gate_or_aircraft_clears_all() {
        let mut t = T::full();
        assert_eq!(t.gate(|_| ()).len(), 3, "the same again");
        assert_eq!(t.gate(|v| v["gate"] = json!(null)).len(), 3, "no gate for a moment");
        assert_eq!(t.gate(|_| ()).len(), 3, "and back");
        assert!(t.gate(|v| v["gate"]["uiGateName"] = json!(" Gate H2 ")).is_empty());
        let mut t = T::full();
        assert!(t.gate(|v| v["airport"]["icao"] = json!("EDDF")).is_empty());
        let mut t = T::full();
        assert!(t.gate(|v| v["aircraft"]["icaoType"] = json!("B738")).is_empty());
    }

    #[test]
    fn sixty_seconds_without_an_airport_clears_all_while_gsx_runs() {
        let mut t = T::full();
        t.gate(|v| v["airport"] = json!(null));
        let gone = t.now;
        assert_eq!(t.latch.deadline(), Some(t.t0 + Duration::from_secs(gone + 60)));
        t.now = gone + 59;
        t.look();
        assert_eq!(t.keys().len(), 3);
        t.now = gone + 60;
        t.look();
        assert!(t.keys().is_empty());
        assert_eq!(t.latch.deadline(), None);
        // GSX stopped in between: the time does not count.
        let mut t = T::full();
        t.gate(|v| v["airport"] = json!(null));
        t.now += 50;
        t.latch.pause();
        t.now += 50;
        t.look();
        assert_eq!(t.keys().len(), 3);
    }

    #[test]
    fn a_completion_is_dropped_after_three_hours() {
        let mut t = T::full();
        t.at("Catering", 5);
        t.now = 3_600;
        t.at("Catering", 6);
        let refueled = t.latch.done()["Refueling"] / 1000;
        let boarded = t.latch.done()["Boarding"] / 1000;
        let due = |s: u64| t.t0 + Duration::from_secs(s + 3 * 3_600);
        assert_eq!(t.latch.deadline(), Some(due(refueled)));
        t.now = refueled + 3 * 3_600 - 1;
        t.look();
        assert_eq!(t.keys().len(), 3);
        t.now = boarded + 3 * 3_600;
        t.look();
        assert_eq!(t.keys(), ["Catering"]);
        // A GSX that still says completed does not bring it back.
        t.at("Catering", 6);
        t.now = 5 * 3_600;
        t.look();
        assert!(t.keys().is_empty());
        assert_eq!(t.latch.deadline(), None);
    }

    #[test]
    fn a_restart_at_the_same_gate_keeps_it() {
        let mut t = T::full();
        let now = t.now;
        t.latch.pause();
        t.st.clear();
        t.now = now + 120;
        t.gate(|v| v["gate"] = json!(null));
        t.gate(|_| ());
        assert_eq!(t.at("Boarding", 1), ["Boarding", "Catering", "Refueling"]);
    }

    #[test]
    fn msfs_gone_forgets_all() {
        let mut t = T::full();
        t.at("Boarding", 1);
        t.latch.reset();
        assert!(t.keys().is_empty());
        assert!(t.gate(|v| v["airport"]["icao"] = json!("EDDF")).is_empty());
    }
}
