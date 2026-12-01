//! Hands off: where the pilot chooses a gate in GSX, SkyNexus does not ask
//! for one. GSX does not say which gate it prepares while the aircraft taxies
//! (`handlerData.gate` is the one it stands at), but its menu pages show that
//! one is being chosen: a page that lists parkings, or names one in brackets
//! ("Change Facility [H-Pier   Gate H6 ]"). The area list GSX opens by itself
//! after every landing is no such page, and no title is looked at.
//!
//! - From such a page on, at no gate, `gsx.gate` is refused at that airport.
//! - A page that names the gate GSX answered ok to from us is no choice.
//! - A socket to a GSX that ran already may have missed pages: an airport
//!   without a gate in its first data is hands off, too.
//! - It ends when GSX has another airport or none (not for a moment, as
//!   [`FLICK`]), and when GSX stops: what was chosen went with it. The runner
//!   owns it, so a dropped socket does not end it.
//! - On the way in GSX names the gates the aircraft passes. So after it was
//!   at none, it is at a gate only once GSX named one for [`STANDS`].
//!
//! A gate picked on GSX's map has no page that says so. In the recordings
//! only the page after every choice follows, whose entries are fixed texts,
//! state 4 when the pilot takes a follow-me car, and (late, with the next
//! `handlerData`, and for good) `lcs` and `preferredCodes` of that parking.
//! That is not covered.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::Instant;

use super::msg::Parking;
use super::state::GsxState;

/// GSX may have another airport or none this long without it being over.
const FLICK: Duration = Duration::from_secs(10);
/// A gate GSX named this long is where the aircraft is.
const STANDS: Duration = Duration::from_secs(20);
/// Pages kept until the airport's parkings are known.
const UNJUDGED_MAX: usize = 8;

/// Why hands are off, for the log.
const CHOOSES: &str = "the pilot chooses a gate in GSX's menu";
const UNKNOWN: &str = "GSX ran already, and what was chosen in it is not known";

/// What is known of an airport, and since when GSX has another one or none.
#[derive(Debug)]
struct Of<T> {
    airport: String,
    left: Option<Instant>,
    what: T,
}

impl<T> Of<T> {
    fn new(airport: &str, what: T) -> Of<T> {
        Of {
            airport: airport.to_string(),
            left: None,
            what,
        }
    }
}

/// GSX has this airport now: what is of another one is left, what is of this
/// one comes back if it was left for a moment only.
fn follow<T>(of: &mut Option<Of<T>>, airport: Option<&str>, now: Instant) {
    let Some(o) = of else { return };
    if airport != Some(o.airport.as_str()) {
        o.left.get_or_insert(now);
    } else if o.left.take().is_some_and(|t| now.saturating_duration_since(t) >= FLICK) {
        *of = None;
    }
}

/// The gate GSX has.
#[derive(Debug, Default, Clone, Copy)]
enum Gate {
    /// It said nothing yet.
    #[default]
    Unknown,
    No,
    /// The first it said, or one since then.
    At,
    /// There was none before it.
    Since(Instant),
}

#[derive(Debug, Default)]
pub struct Hands {
    off: Option<Of<&'static str>>,
    /// The names of the gate GSX answered ok to from us.
    own: Option<Of<Vec<String>>>,
    airport: Option<String>,
    gate: Gate,
    /// The page that is shown.
    page: Vec<String>,
    /// Pages that came before the parkings of their airport.
    unjudged: VecDeque<Vec<String>>,
    /// The first data of a socket to a GSX that ran already is still to come.
    missed: bool,
}

fn single_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What a menu page can call a parking in brackets.
fn names(p: &Parking) -> Vec<String> {
    let all = [&p.name, &p.name_ps, &p.gate_name];
    all.into_iter().flatten().map(|n| single_spaces(n)).collect()
}

/// The entry is this gate: its name, and then nothing that goes on with it.
fn lists(entry: &str, p: &Parking) -> bool {
    let name = p.gate_name.as_deref().unwrap_or("").trim();
    let rest = entry.trim().strip_prefix(name).filter(|_| !name.is_empty());
    rest.is_some_and(|r| !r.chars().next().is_some_and(char::is_alphanumeric))
}

/// The texts in brackets.
fn bracketed(entry: &str) -> impl Iterator<Item = String> + '_ {
    let parts = entry.split('[').skip(1);
    parts
        .filter_map(|p| p.split_once(']'))
        .map(|(name, _)| single_spaces(name))
}

impl Hands {
    /// A new socket: to a GSX that ran already, or one that does not run.
    pub fn connected(&mut self, running: bool) {
        if running {
            self.missed = true;
            self.page.clear();
        } else {
            self.stopped();
        }
    }

    /// GSX stopped: what was chosen in it is gone.
    pub fn stopped(&mut self) {
        *self = Hands::default();
    }

    /// GSX answered ok to this gate, asked for by us.
    pub fn answered_ok(&mut self, airport: &str, p: &Parking) {
        self.own = Some(Of::new(airport, names(p)));
    }

    /// Looks at what GSX sent: whether its handlerData (then in `st`), and its
    /// menu page. Why hands are off from now on, when that is new.
    pub fn look(
        &mut self,
        st: &GsxState,
        handler: bool,
        menu: Option<&Option<Vec<String>>>,
        now: Instant,
    ) -> Option<&'static str> {
        if handler {
            self.airport = st.airport().map(str::to_string);
            follow(&mut self.off, st.airport(), now);
            follow(&mut self.own, st.airport(), now);
            self.gate = match (st.gate(), self.gate) {
                (None, _) => Gate::No,
                (Some(_), Gate::No) => Gate::Since(now),
                (Some(_), Gate::Unknown) => Gate::At,
                (Some(_), g) => g,
            };
        }
        let known = self.airport.is_some() && !st.parkings().is_empty();
        if let Some(page) = menu {
            self.page = page.clone().unwrap_or_default();
            if !self.page.is_empty() {
                self.unjudged.truncate(UNJUDGED_MAX - 1);
                self.unjudged.push_front(self.page.clone());
            }
        }
        let missed = handler && std::mem::take(&mut self.missed);
        let unknown = missed && st.gate().is_none();
        let chooses = known && {
            let before = std::mem::take(&mut self.unjudged);
            !self.at_gate(now)
                && before
                    .iter()
                    .chain([&self.page])
                    .any(|p| self.chooses(p, st.parkings()))
        };
        let why = match (chooses, unknown) {
            (true, _) => CHOOSES,
            (false, true) => UNKNOWN,
            _ => return None,
        };
        let airport = self.airport.as_deref()?;
        if self.off.as_ref().is_some_and(|o| o.airport == airport) {
            return None;
        }
        self.off = Some(Of::new(airport, why));
        Some(why)
    }

    /// Whether this page shows that the pilot chooses a gate.
    fn chooses(&self, page: &[String], parkings: &[Parking]) -> bool {
        let here = |o: &&Of<Vec<String>>| self.airport.as_deref() == Some(o.airport.as_str());
        let own = self.own.as_ref().filter(here).map_or(&[][..], |o| &o.what);
        let named = |n: String| !own.contains(&n) && parkings.iter().any(|p| names(p).contains(&n));
        let entry = |e: &String| parkings.iter().any(|p| lists(e, p)) || bracketed(e).any(named);
        page.iter().any(entry)
    }

    fn at_gate(&self, now: Instant) -> bool {
        match self.gate {
            Gate::Unknown | Gate::No => false,
            Gate::At => true,
            Gate::Since(t) => now.saturating_duration_since(t) >= STANDS,
        }
    }

    /// Why GSX is not asked for a gate now, if so.
    pub fn off(&self, now: Instant) -> Option<&'static str> {
        let here = |o: &&Of<&'static str>| self.airport.as_deref() == Some(o.airport.as_str());
        let o = self.off.as_ref().filter(here)?;
        (!self.at_gate(now)).then_some(o.what)
    }
}

#[cfg(test)]
mod tests {
    use super::super::msg::Msg;
    use super::*;
    use serde_json::{json, Value};

    /// GSX as [`Hands`] sees it, with a clock in ms.
    struct T {
        hands: Hands,
        st: GsxState,
        t0: Instant,
        now: u64,
    }

    fn parkings() -> Value {
        let gate = |n: u32| {
            json!({"uiGateName":format!(" Gate H{n} "),"uiName":format!("H-Pier | Gate H{n} "),
                "uiNameWithParkingSystem":format!("H-Pier   Gate H{n} ")})
        };
        let mut all: Vec<Value> = [1, 2, 6, 16].map(gate).to_vec();
        all.push(json!({"uiGateName":" Parking 12 ","uiName":null}));
        json!(all)
    }

    fn hd(icao: Option<&str>, gate: Option<&str>) -> Value {
        let airport = icao.map(|i| json!({"icao":i,"parkings":parkings()}));
        json!({"airport":airport,"gate":gate.map(|g| json!({"uiGateName":format!(" {g} ")}))})
    }

    const AREAS: [&str; 5] = [
        "Select from Map",
        "Search parking...",
        "A-Platform =< Cat 4 schengen \t(27 suitable parkings)",
        "H-Pier \t(7 suitable parkings)",
        "Next page▶",
    ];
    const AIRPORTS: [&str; 4] = [
        "Moving Map",
        "LOWI Innsbruck at 395.86 nm [PLANNED]",
        "EHAM Amsterdam Schiphol at 0.36 nm",
        "EHWCY at 4.07 nm",
    ];
    const SERVICES: [&str; 4] = [
        "Request Deboarding",
        "Request Boarding",
        "No Jetways here",
        "Reposition Aircraft",
    ];
    const GATES: [&str; 3] = [" Gate H1  - Medium ", " Gate H6  - Medium ", "↑ Back"];
    const FOLLOW: [&str; 4] = ["Yes", "No", "Request Progressive Taxi", "↑ Back"];
    const CHANGE: [&str; 3] = [
        "Change Facility [H-Pier   Gate H6 ]",
        "Request FollowMe",
        "Revoke parking services",
    ];

    impl T {
        /// Connected while GSX did not run yet.
        fn new() -> T {
            let mut t = T {
                hands: Hands::default(),
                st: GsxState::default(),
                t0: Instant::now(),
                now: 0,
            };
            t.hands.connected(false);
            t
        }

        /// At EHAM without a gate, all seen since GSX started.
        fn taxiing() -> T {
            let mut t = T::new();
            t.hd(Some("EHAM"), None);
            t
        }

        fn at(&self) -> Instant {
            self.t0 + Duration::from_millis(self.now)
        }

        fn put(&mut self, v: &Value) -> Option<&'static str> {
            self.now += 10;
            let Msg::Update(u) = Msg::parse(v) else { panic!("{v}") };
            let (handler, menu) = (u.handler.is_some(), u.menu.clone());
            self.st.apply(u);
            let at = self.at();
            self.hands.look(&self.st, handler, menu.as_ref(), at)
        }

        fn hd(&mut self, icao: Option<&str>, gate: Option<&str>) -> Option<&'static str> {
            self.put(&json!({"type":"patch","path":"/handlerData","value":hd(icao, gate)}))
        }

        fn page(&mut self, entries: &[&str]) -> Option<&'static str> {
            let v = json!({"title":"Any","subtitle":"","entries":entries});
            self.put(&json!({"type":"patch","path":"/menu","value":v}))
        }

        fn pass(&mut self, ms: u64) {
            self.now += ms;
        }

        fn off(&self) -> bool {
            self.hands.off(self.at()).is_some()
        }

        fn off_after(entries: &[&str]) -> bool {
            let mut t = T::taxiing();
            let said = t.page(entries).is_some();
            assert_eq!(said, t.off(), "said once, when it begins: {entries:?}");
            t.off()
        }
    }

    #[test]
    fn a_page_that_lists_gates_or_names_one_is_hands_off() {
        for p in [
            &GATES[..],
            &["Gate H16"],
            &["x", "  Gate H6\t- Heavy"],
            &["Gate H6(AI)"],
            &["Parking 12 - Small"],
            &CHANGE,
            &["Reposition here [H-Pier | Gate H1 ]", "Search parking..."],
            &["Seite [ H-Pier  | Gate  H16 ] x"],
            &["[x] [H-Pier | Gate H2]"],
            &["Change [Parking 12]"],
        ] {
            assert!(T::off_after(p), "{p:?}");
        }
        for p in [
            &AREAS[..],
            &AIRPORTS,
            &SERVICES,
            &FOLLOW,
            &[],
            &["Gate H", "Gate"],
            &["Gate H160 - Medium", "Gate H6b", "Gate H2\u{e9}"],
            &["The Gate H6", "xGate H6"],
            &["gate h6 - Medium"],
            &["H-Pier | Gate H6"],
            &["Change [H-Pier | Gate H7]", "[Gate H]", "[]", "[", "]H-Pier | Gate H6["],
        ] {
            assert!(!T::off_after(p), "{p:?}");
        }
    }

    #[test]
    fn the_sequence_of_a_choice_is_hands_off_from_the_list_of_gates() {
        let mut t = T::taxiing();
        for p in [&AIRPORTS[..], &SERVICES, &AREAS, &[]] {
            t.page(p);
            assert!(!t.off(), "{p:?}");
        }
        assert_eq!(t.page(&GATES), Some(CHOOSES));
        for p in [&FOLLOW[..], &[], &AREAS, &CHANGE, &SERVICES] {
            assert_eq!(t.page(p), None, "said once");
            assert_eq!(t.hands.off(t.at()), Some(CHOOSES));
        }
    }

    #[test]
    fn our_own_gate_named_in_brackets_is_no_choice() {
        let own = |t: &mut T, name: &str| {
            let p =
                t.st.parkings()
                    .iter()
                    .find(|p| p.gate_name.as_deref().unwrap().trim() == name);
            let p = p.unwrap().clone();
            t.hands.answered_ok("EHAM", &p);
        };
        let mut t = T::taxiing();
        own(&mut t, "Gate H6");
        t.page(&CHANGE);
        t.page(&["Change [H-Pier | Gate H6 ]"]);
        t.page(&["Change [Gate H6]"]);
        assert!(!t.off());
        t.page(&["Change Facility [H-Pier   Gate H1 ]"]);
        assert!(t.off());
        // Both, and a list of gates always is.
        let mut t = T::taxiing();
        own(&mut t, "Gate H6");
        t.page(&["[H-Pier   Gate H6 ] or [H-Pier   Gate H2 ]"]);
        assert!(t.off());
        let mut t = T::taxiing();
        own(&mut t, "Gate H6");
        t.page(&GATES[1..]);
        assert!(t.off());
        // The last one, and only at this airport.
        let mut t = T::taxiing();
        own(&mut t, "Gate H6");
        own(&mut t, "Gate H1");
        t.page(&CHANGE);
        assert!(t.off());
        let mut t = T::taxiing();
        own(&mut t, "Gate H6");
        t.hd(Some("EDDF"), None);
        t.page(&CHANGE);
        assert!(t.off());
        let mut t = T::taxiing();
        own(&mut t, "Gate H6");
        t.hands.stopped();
        t.hd(Some("EHAM"), None);
        t.page(&CHANGE);
        assert!(t.off());
    }

    #[test]
    fn parked_at_a_gate_nothing_changes() {
        let mut t = T::new();
        t.hd(Some("EHAM"), Some("Gate H1"));
        for p in [&GATES[..], &CHANGE, &["Reposition here [H-Pier | Gate H1 ]"]] {
            assert_eq!(t.page(p), None);
            assert!(!t.off());
        }
        // The page that is there when it leaves the gate counts; an old one
        // does not.
        t.page(&[]);
        t.hd(Some("EHAM"), None);
        assert!(!t.off());
        let mut t = T::new();
        t.hd(Some("EHAM"), Some("Gate H1"));
        t.page(&CHANGE);
        t.hd(Some("EHAM"), None);
        assert!(t.off());
    }

    #[test]
    fn at_a_gate_it_comes_by_it_is_not_parked() {
        // It passes gates on the way in: a page then counts, and what was
        // hands off stays it.
        let mut t = T::taxiing();
        t.hd(Some("EHAM"), Some("Gate H1"));
        assert!(t.page(&GATES).is_some());
        assert!(t.off());
        t.hd(Some("EHAM"), None);
        t.hd(Some("EHAM"), Some("Gate H2"));
        t.pass(19_000);
        assert!(t.off());
        // It stands: GSX's own guards hold.
        t.pass(2_000);
        assert!(!t.off());
        // A moment without a gate there, and it is as before again.
        t.hd(Some("EHAM"), None);
        assert!(t.off());
        t.hd(Some("EHAM"), Some("Gate H2"));
        t.hd(Some("EHAM"), Some("Gate H2"));
        t.pass(21_000);
        assert!(!t.off());
        // Pages at a gate where it stands do not count.
        let mut t = T::taxiing();
        t.hd(Some("EHAM"), Some("Gate H2"));
        t.pass(21_000);
        t.page(&GATES);
        t.page(&[]);
        t.hd(Some("EHAM"), None);
        assert!(!t.off());
    }

    #[test]
    fn another_airport_or_none_ends_it() {
        for other in [None, Some("EDDF")] {
            let mut t = T::taxiing();
            t.page(&GATES);
            t.page(&[]);
            t.hd(other, None);
            assert!(!t.off(), "{other:?}");
            t.pass(FLICK.as_millis() as u64);
            t.hd(Some("EHAM"), None);
            assert!(!t.off(), "{other:?}");
            // For a moment it does not.
            let mut t = T::taxiing();
            t.page(&GATES);
            t.page(&[]);
            t.hd(other, None);
            t.pass(5_000);
            t.hd(Some("EHAM"), None);
            assert!(t.off(), "{other:?}");
            t.hd(other, None);
            t.pass(5_000);
            t.hd(Some("EHAM"), None);
            assert!(t.off(), "each time anew, {other:?}");
        }
        // GSX's whole handlerData away for a moment.
        let mut t = T::taxiing();
        t.page(&GATES);
        t.put(&json!({"type":"patch","path":"/handlerData","value":null}));
        assert!(!t.off());
        t.hd(Some("EHAM"), None);
        assert!(t.off());
        // At the other one it is hands off by itself.
        let mut t = T::taxiing();
        t.page(&GATES);
        t.page(&[]);
        t.hd(Some("EDDF"), None);
        assert!(t.page(&GATES).is_some());
        assert!(t.off());
    }

    #[test]
    fn a_gsx_that_stops_ends_it() {
        let mut t = T::taxiing();
        t.page(&GATES);
        t.hands.stopped();
        assert!(!t.off());
        t.st.clear();
        t.hd(Some("EHAM"), None);
        assert!(!t.off(), "all of the new one was seen");
        // Found not running on a new socket is the same.
        let mut t = T::taxiing();
        t.page(&GATES);
        t.hands.connected(false);
        t.st.clear();
        t.hd(Some("EHAM"), None);
        assert!(!t.off());
    }

    #[test]
    fn a_new_socket_to_a_gsx_that_ran_knows_nothing_of_before() {
        let fresh = || {
            let mut t = T::new();
            t.hands = Hands::default();
            t.hands.connected(true);
            t
        };
        let mut t = fresh();
        assert_eq!(t.hd(Some("EHAM"), None), Some(UNKNOWN));
        assert!(t.off());
        t.hd(Some("EDDF"), None);
        assert!(!t.off(), "until the airport changes");
        // In a snapshot too, and not before there is handlerData.
        let mut t = fresh();
        t.put(&json!({"type":"snapshot","services":[]}));
        assert!(!t.off());
        assert!(t
            .put(&json!({"type":"snapshot","handlerData":hd(Some("EHAM"), None)}))
            .is_some());
        assert!(t.off());
        // With a gate, or without an airport, it is known.
        let mut t = fresh();
        t.hd(Some("EHAM"), Some("Gate H1"));
        t.hd(Some("EHAM"), None);
        assert!(!t.off());
        let mut t = fresh();
        t.hd(None, None);
        t.hd(Some("EHAM"), None);
        assert!(!t.off());
        // Only the first time.
        let mut t = fresh();
        t.hd(Some("EHAM"), None);
        t.hd(Some("EHAM"), None);
        t.hd(Some("EDDF"), None);
        assert!(!t.off());
    }

    #[test]
    fn a_dropped_socket_does_not_lose_it() {
        let mut t = T::taxiing();
        t.page(&GATES);
        t.page(&[]);
        t.hands.connected(true);
        t.st.clear();
        assert_eq!(t.hd(Some("EHAM"), None), None, "said before");
        assert_eq!(t.hands.off(t.at()), Some(CHOOSES));
        // Nor before the first data, and not by a gate it passes then.
        let mut t = T::taxiing();
        t.page(&GATES);
        t.hands.connected(true);
        t.hd(Some("EHAM"), Some("Gate H1"));
        assert!(t.off());
        // Our own gate is not forgotten by it either.
        let mut t = T::taxiing();
        let p = t.st.parkings()[2].clone();
        t.hands.answered_ok("EHAM", &p);
        t.hands.connected(true);
        t.hd(Some("EHAM"), Some("Gate H1"));
        t.hd(Some("EHAM"), None);
        t.page(&CHANGE);
        assert!(!t.off());
    }

    #[test]
    fn a_page_before_the_parkings_is_judged_when_they_come() {
        let mut t = T::new();
        t.page(&GATES);
        assert!(!t.off());
        assert!(t.hd(Some("EHAM"), None).is_some());
        // Also when the menu is closed since, or other pages came.
        let mut t = T::new();
        t.page(&GATES);
        t.page(&FOLLOW);
        t.page(&[]);
        t.hd(Some("EHAM"), None);
        assert!(t.off());
        let mut t = T::new();
        t.page(&AREAS);
        t.hd(Some("EHAM"), None);
        assert!(!t.off());
        // Judged once; parked it does not count.
        let mut t = T::new();
        t.page(&GATES);
        t.page(&[]);
        t.hd(Some("EHAM"), Some("Gate H1"));
        t.hd(Some("EHAM"), None);
        assert!(!t.off());
        // An airport that has no parkings yet.
        let mut t = T::new();
        t.put(&json!({"type":"patch","path":"/handlerData","value":{"airport":{"icao":"EHAM"}}}));
        t.page(&GATES);
        t.page(&[]);
        assert!(!t.off());
        t.hd(Some("EHAM"), None);
        assert!(t.off());
        // A few of them are kept, and the page that is shown always.
        let mut t = T::new();
        t.page(&GATES);
        for _ in 0..UNJUDGED_MAX {
            t.page(&FOLLOW);
            t.page(&AREAS);
        }
        t.page(&[]);
        t.hd(Some("EHAM"), None);
        assert!(!t.off());
        assert!(t.hands.unjudged.is_empty());
        // GSX stopped in between.
        let mut t = T::new();
        t.page(&GATES);
        t.hands.stopped();
        t.hd(Some("EHAM"), None);
        assert!(!t.off());
    }

    #[test]
    fn a_page_of_the_next_airport_is_judged_by_its_parkings() {
        let mut t = T::taxiing();
        let there = json!([{"uiGateName":"Stand 7"}]);
        assert_eq!(t.page(&["Stand 7 - Medium"]), None);
        let v = json!({"airport":{"icao":"EDDF","parkings":there}});
        assert!(t
            .put(&json!({"type":"patch","path":"/handlerData","value":v}))
            .is_some());
        assert!(t.off());
    }

    #[test]
    fn a_parking_without_a_gate_name_is_no_entry() {
        let mut t = T::new();
        let nameless = json!([{"uiName":"North | Apron"}, {"uiGateName":"Stand 1"}]);
        let v = json!({"airport":{"icao":"EHAM","parkings":nameless}});
        t.put(&json!({"type":"patch","path":"/handlerData","value":v}));
        t.page(&["\u{2191} Back", "", " - "]);
        assert!(!t.off());
        t.page(&["Change [North | Apron]"]);
        assert!(t.off());
    }

    #[test]
    fn what_was_shown_before_the_socket_dropped_is_not_shown_after_it() {
        let mut t = T::new();
        t.hd(Some("EHAM"), Some("Gate H1"));
        t.page(&GATES);
        t.hands.connected(true);
        t.hd(Some("EHAM"), Some("Gate H1"));
        t.hd(Some("EHAM"), None);
        assert!(!t.off());
    }

    #[test]
    fn our_gate_is_forgotten_with_the_airport() {
        for (away, ours) in [(5_000, true), (FLICK.as_millis() as u64, false)] {
            let mut t = T::taxiing();
            let p = t.st.parkings()[2].clone();
            t.hands.answered_ok("EHAM", &p);
            t.hd(None, None);
            t.pass(away);
            t.hd(Some("EHAM"), None);
            t.page(&CHANGE);
            assert_eq!(!t.off(), ours, "{away}");
        }
    }

    #[test]
    fn parkings_without_their_airport_are_not_known() {
        let mut t = T::new();
        let v = json!({"airport":{"parkings":parkings()}});
        t.put(&json!({"type":"patch","path":"/handlerData","value":v}));
        t.page(&GATES);
        // Closed, again and again: that is no page.
        for _ in 0..2 * UNJUDGED_MAX {
            t.page(&[]);
        }
        assert!(!t.off());
        t.hd(Some("EHAM"), None);
        assert!(t.off());
    }

    #[test]
    fn a_menu_that_is_gone_is_no_page() {
        for gone in [json!(null), json!({"entries":[]})] {
            let mut t = T::new();
            t.hd(Some("EHAM"), Some("Gate H1"));
            t.page(&GATES);
            t.put(&json!({"type":"patch","path":"/menu","value":gone}));
            t.hd(Some("EHAM"), None);
            assert!(!t.off(), "{gone}");
        }
    }
}
