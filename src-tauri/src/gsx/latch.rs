//! What got done at this gate, and when. GSX shows a service as completed
//! for only 10 s and then as available again, so the moment is kept here:
//! Boarding, Refueling and Catering, for the measured READY in SkyNexus. So is
//! when the aircraft was de-iced, and with which fluid; that goes on over the
//! push. The runner owns it, so a dropped socket, a restarted GSX or a visit to
//! the menus of MSFS keeps it; an MSFS that crashed does not.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use tokio::time::Instant;

use super::block::GsxDeice;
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
const DEICE: &str = "DeIce";

#[derive(Debug, Default)]
pub struct Latch {
    done: BTreeMap<&'static str, (u64, Instant)>,
    /// The last state seen of each service it looks at.
    seen: HashMap<&'static str, u8>,
    /// Whether the last passenger and cargo detail of this boarding was
    /// full; None when GSX never gave it.
    pax_full: Option<bool>,
    cargo_full: Option<bool>,
    deiced: Option<(GsxDeice, Instant)>,
    /// The fluid the sim had while the de-icing that runs was performed.
    fluid: Option<u8>,
    airport: Option<String>,
    gate: Option<String>,
    aircraft: Option<String>,
    no_airport_since: Option<Instant>,
}

/// GSX raw states in which a service is being performed, not only requested.
pub(super) fn performs(state: u8) -> bool {
    matches!(state, 5 | 7)
}

/// Takes over a value that is known; true when it was another one before.
pub(super) fn moved(kept: &mut Option<String>, now: Option<&str>) -> bool {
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

    /// When the aircraft was de-iced, and with what.
    pub fn deice(&self) -> Option<GsxDeice> {
        self.deiced.as_ref().map(|(d, _)| d.clone())
    }

    /// Forgets everything: MSFS is gone for good, or it is another account.
    pub fn reset(&mut self) {
        *self = Latch::default();
    }

    /// GSX stopped, or its socket dropped: the time without an airport only
    /// counts while GSX runs. A de-icing that ran may not run any more when it
    /// is back, and that is no completion.
    pub fn pause(&mut self) {
        self.no_airport_since = None;
        if self.seen.get(DEICE).is_some_and(|s| performs(*s)) {
            self.seen.remove(DEICE);
        }
    }

    /// When something goes if nothing happens: all of it if no airport
    /// comes back, or a completion that gets too old.
    pub fn deadline(&self) -> Option<Instant> {
        let deiced = self.deiced.iter().map(|(_, t)| *t);
        let oldest = self.done.values().map(|(_, t)| *t).chain(deiced).min()? + KEEP_FOR;
        let away = self.no_airport_since.map(|t| t + NO_AIRPORT_FOR);
        Some(away.map_or(oldest, |a| a.min(oldest)))
    }

    /// Takes the state of a GSX that runs, after every message and at
    /// [`Latch::deadline`]. `epoch_ms` is the time now, `fluid` the de-icing
    /// fluid the sim has.
    pub fn observe(&mut self, st: &GsxState, now: Instant, epoch_ms: u64, fluid: Option<u8>) {
        // All three are looked at, also when the first already moved.
        let [airport, gate, aircraft] = [
            moved(&mut self.airport, st.airport()),
            moved(&mut self.gate, st.gate()),
            moved(&mut self.aircraft, st.aircraft()),
        ];
        if airport || gate || aircraft {
            self.done.clear();
        }
        // Not the gate: it goes with the push, and de-icing has stands.
        if airport || aircraft {
            self.deiced = None;
        }
        if st.airport().is_some() {
            self.no_airport_since = None;
        } else {
            let since = *self.no_airport_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= NO_AIRPORT_FOR {
                self.done.clear();
                self.deiced = None;
            }
        }
        self.deiced
            .take_if(|(_, t)| now.saturating_duration_since(*t) >= KEEP_FOR);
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
            // Not on requested either: GSX flickers between that and available.
            if id == BOARDING && performs(s.state) && !performs(before) {
                self.deiced = None;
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
        self.see_deice(st, now, epoch_ms, fluid);
    }

    /// GSX may show its end as completed, or only as available again after
    /// completing. From performing to available it was cancelled, or reloaded.
    fn see_deice(&mut self, st: &GsxState, now: Instant, epoch_ms: u64, fluid: Option<u8>) {
        let Some(s) = st.service(DEICE) else { return };
        let before = self.seen.insert(DEICE, s.state).unwrap_or(0);
        if performs(s.state) {
            self.fluid = fluid.or(self.fluid.filter(|_| performs(before)));
        }
        let completed = s.state == 6 && before != 6;
        if completed || (s.state == 1 && before == 7) {
            let kind = fluid.or(self.fluid.filter(|_| performs(before)));
            self.deiced = Some((GsxDeice { at: epoch_ms, kind }, now));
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
        fluid: Option<u8>,
    }

    impl T {
        fn new() -> T {
            let mut t = T {
                latch: Latch::default(),
                st: GsxState::default(),
                t0: Instant::now(),
                now: 0,
                fluid: None,
            };
            t.put(&fixtures::board().handler_data());
            t
        }

        fn look(&mut self) {
            let now = self.t0 + Duration::from_secs(self.now);
            self.latch.observe(&self.st, now, self.now * 1000, self.fluid);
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

    /// De-iced with type 4, at the gate, after a full turnaround.
    fn deiced() -> T {
        let mut t = T::full();
        t.fluid = Some(4);
        for s in [4, 5, 6, 1] {
            t.at("DeIce", s);
        }
        assert!(t.latch.deice().is_some());
        t
    }

    fn deice(at: u64, kind: Option<u8>) -> Option<GsxDeice> {
        Some(GsxDeice { at: at * 1000, kind })
    }

    #[test]
    fn de_icing_is_done_at_completed_or_when_it_falls_back_to_available() {
        for (states, want) in [
            (vec![4, 5, 6], true),
            (vec![5, 7, 6], true),
            (vec![6], true),
            (vec![5, 1], false),
            (vec![5, 1, 5, 1], false),
            (vec![5, 7, 1], true),
            (vec![7, 1], true),
            (vec![4, 1], false),
            (vec![5, 2], false),
            (vec![7, 2], false),
            (vec![7, 4], false),
            (vec![7, 5], false),
            (vec![5, 3], false),
            (vec![4, 5, 7], false),
            (vec![1, 4], false),
            (vec![0, 1], false),
        ] {
            let mut t = T::new();
            t.fluid = Some(2);
            for s in &states {
                t.at("DeIce", *s);
            }
            let got = t.latch.deice();
            assert_eq!(got, deice(t.now, Some(2)).filter(|_| want), "{states:?}");
        }
        // The moment it was first completed, also after it is available again.
        let mut t = T::new();
        t.at("DeIce", 5);
        t.at("DeIce", 6);
        let at = t.now;
        for s in [6, 6, 1, 1] {
            t.at("DeIce", s);
            assert_eq!(t.latch.deice(), deice(at, None));
        }
        // Again is another time.
        t.at("DeIce", 5);
        t.at("DeIce", 6);
        assert_eq!(t.latch.deice(), deice(t.now, None));
        assert!(t.keys().is_empty(), "it is no service of the turnaround");
    }

    #[test]
    fn the_fluid_is_that_of_then_or_of_the_de_icing_that_ran() {
        let of = |steps: &[(u8, Option<u8>)]| {
            let mut t = T::new();
            for (s, fluid) in steps {
                t.fluid = *fluid;
                t.at("DeIce", *s);
            }
            t.latch.deice().unwrap().kind
        };
        assert_eq!(of(&[(5, Some(1)), (6, Some(4))]), Some(4));
        assert_eq!(
            of(&[(5, Some(3)), (5, None), (6, None)]),
            Some(3),
            "set back with the end"
        );
        assert_eq!(of(&[(4, Some(3)), (5, None), (6, None)]), None, "of the one before");
        assert_eq!(of(&[(5, Some(3)), (6, Some(3)), (1, None), (5, None), (6, None)]), None);
        assert_eq!(of(&[(5, Some(2)), (4, None), (6, None)]), None);
    }

    #[test]
    fn de_iced_stays_over_the_push_and_goes_with_a_new_boarding() {
        for s in [4, 5, 6, 7] {
            let mut t = deiced();
            let want = t.latch.deice();
            t.at("Departure", s);
            assert_eq!(t.latch.deice(), want, "{s}");
            t.gate(|v| v["gate"] = json!(null));
            assert_eq!(t.latch.deice(), want, "away from the gate");
            t.gate(|v| v["gate"]["uiGateName"] = json!(" Deice pad 3 "));
            assert_eq!(t.latch.deice(), want);
        }
        let mut t = deiced();
        let want = t.latch.deice();
        for s in [6, 1, 4, 1, 4] {
            t.at("Boarding", s);
            assert_eq!(t.latch.deice(), want, "{s}");
        }
        t.at("Boarding", 5);
        assert_eq!(t.latch.deice(), None);
        let mut t = deiced();
        t.at("Boarding", 7);
        assert_eq!(t.latch.deice(), None, "its start was not seen");
        // While boarding runs it is not a new one.
        let mut t = T::new();
        t.at("Boarding", 5);
        t.at("DeIce", 6);
        t.at("Boarding", 7);
        t.at("Boarding", 5);
        assert!(t.latch.deice().is_some());
    }

    #[test]
    fn de_iced_goes_with_the_airport_the_aircraft_msfs_and_after_three_hours() {
        let mut t = deiced();
        t.gate(|v| v["airport"]["icao"] = json!("EDDF"));
        assert_eq!(t.latch.deice(), None);
        let mut t = deiced();
        t.gate(|v| v["aircraft"]["icaoType"] = json!("B738"));
        assert_eq!(t.latch.deice(), None);
        let mut t = deiced();
        t.at("Departure", 5);
        let at = t.latch.deice().unwrap().at / 1000;
        assert_eq!(t.latch.deadline(), Some(t.t0 + Duration::from_secs(at + 3 * 3_600)));
        t.gate(|v| v["airport"] = json!(null));
        let gone = t.now;
        assert_eq!(t.latch.deadline(), Some(t.t0 + Duration::from_secs(gone + 60)));
        t.now = gone + 59;
        t.look();
        assert!(t.latch.deice().is_some(), "GSX loses the airport for a moment");
        t.now = gone + 60;
        t.look();
        assert_eq!((t.latch.deice(), t.latch.deadline()), (None, None));
        let mut t = deiced();
        let at = t.latch.deice().unwrap().at / 1000;
        t.now = at + 3 * 3_600 - 1;
        t.look();
        assert!(t.latch.deice().is_some());
        t.now += 1;
        t.look();
        assert_eq!(t.latch.deice(), None);
        let mut t = deiced();
        t.latch.reset();
        assert_eq!(t.latch.deice(), None);
    }

    #[test]
    fn a_gsx_that_restarts_while_it_de_ices_did_not_complete_it() {
        for s in [5, 7] {
            let mut t = T::new();
            t.at("DeIce", s);
            t.latch.pause();
            t.at("DeIce", 1);
            assert_eq!(t.latch.deice(), None, "{s}");
        }
        // But one that is completed when it is back, is.
        let mut t = T::new();
        t.at("DeIce", 5);
        t.latch.pause();
        t.at("DeIce", 6);
        assert_eq!(t.latch.deice(), deice(t.now, None));
        let want = t.latch.deice();
        t.latch.pause();
        t.at("DeIce", 6);
        assert_eq!(t.latch.deice(), want, "the same completion");
        t.latch.pause();
        t.at("DeIce", 1);
        assert_eq!(t.latch.deice(), want);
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
