//! Hands off: where the pilot chooses a gate in GSX, SkyNexus does not ask
//! for one. GSX does not say which gate it prepares while the aircraft taxies
//! (`handlerData.gate` is the one it stands at), but its menu pages show that
//! one is being chosen: a page that lists parkings, or names one in brackets
//! ("Change Facility [North Pier   Gate B6 ]"). The area list GSX opens by
//! itself after every landing is no such page, and no title is looked at.
//!
//! - From such a page on, at no gate, `gsx.gate` is refused at that airport.
//! - A page that names the gate GSX answered ok to from us is no choice.
//! - A page that comes before its airport's parkings is judged when they are
//!   there. Of it only the lines that can name a gate are kept: those of an
//!   airport until GSX has another one or none, those that came when it had
//!   none until they matched the gates of one (or GSX stops). A page of one
//!   airport never judges another.
//! - On the way in GSX names the gates the aircraft passes. So it is at a
//!   gate only once GSX named that one, and no other, for [`STANDS`].
//! - A socket to a GSX that ran already may have missed pages: hands are off
//!   at the airport of its first data, until the aircraft was parked there.
//!   Not after a gap of at most [`GAP`] at the airport it followed before
//!   (a dropped socket, a pause, reading off and on): then it goes on with
//!   what it knew, but for the gate, which must be there for [`STANDS`] again.
//! - It ends when GSX has another airport or none (not for a moment, as
//!   [`FLICK`]), and when GSX stops: what was chosen went with it. The runner
//!   owns it, so a dropped socket does not end it.
//!
//! What it does not see:
//!
//! - A gate picked on GSX's map has no page that says so. In the recordings
//!   only the page after every choice follows, whose entries are fixed texts,
//!   state 4 when the pilot takes a follow-me car, and (late, with the next
//!   `handlerData`, and for good) `lcs` and `preferredCodes` of that parking.
//! - A gate of the arrival that is chosen while GSX still has the departure.
//! - A choice made inside a gap it goes on after.
//! - Whether GSX forgets what was chosen when it has no airport for a while
//!   (a go-around, say). Nothing says so; here it is over after [`FLICK`].
//! - A gate picked while the aircraft stands at one for over [`STANDS`], with
//!   the menu closed before it moves.
//! - A list of gates GSX shows without a pilot who chooses, or one he only
//!   looks at and closes: hands are off then, too, and the gate is his.
//! - A parking whose name has no digit, in a list: an area's line can begin
//!   as it does ("Parking (12 suitable parkings)").

use std::collections::HashSet;
use std::time::Duration;

use tokio::time::Instant;

use super::msg::Parking;
use super::state::GsxState;

/// GSX may have another airport or none this long without it being over.
const FLICK: Duration = Duration::from_secs(10);
/// A gate GSX named this long is where the aircraft is.
pub const STANDS: Duration = Duration::from_secs(20);
/// Without GSX for no longer than this nothing was missed.
const GAP: Duration = Duration::from_secs(30);
/// Lines kept. When there are more, hands are off until GSX stops.
const LINES_MAX: usize = 5_000;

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

/// What menu pages can call an airport's parkings, of the whole list at once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateNames {
    /// Trimmed gate names, as an entry begins.
    entries: HashSet<String>,
    /// What can stand in brackets.
    bracketed: HashSet<String>,
}

impl GateNames {
    pub fn of(parkings: &[Parking]) -> GateNames {
        let gates = parkings.iter().filter_map(|p| p.gate_name.as_deref());
        let entries = gates.map(str::trim).filter(|n| digit(n));
        GateNames {
            entries: entries.map(undecimal).collect(),
            bracketed: parkings.iter().flat_map(names).map(|n| undecimal(&n)).collect(),
        }
    }

    /// The entry is one of these gates: its name, and then nothing that goes
    /// on with it.
    fn lists(&self, entry: &str) -> bool {
        let entry = undecimal(entry.trim());
        let goes_on = |rest: &str| rest.chars().next().is_some_and(char::is_alphanumeric);
        self.entries
            .iter()
            .any(|n| entry.strip_prefix(n.as_str()).is_some_and(|rest| !goes_on(rest)))
    }
}

fn digit(s: &str) -> bool {
    s.contains(|c: char| c.is_ascii_digit())
}

fn single_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Without the value of its decimal numbers: the distances in a list of
/// airports change with every redraw of it, and each would be kept. Gates are
/// compared so, too.
fn undecimal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(|c: char| c.is_ascii_digit()) {
        let (before, from) = rest.split_at(i);
        let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let (whole, after) = from.split_at(digits(from));
        let n = after.strip_prefix(['.', ',']).map_or(0, digits);
        out.push_str(before);
        out.push_str(if n > 0 { "0.0" } else { whole });
        rest = if n > 0 { &after[1 + n..] } else { after };
    }
    out + rest
}

/// What a menu page can call a parking in brackets.
fn names(p: &Parking) -> Vec<String> {
    let all = [&p.name, &p.name_ps, &p.gate_name];
    all.into_iter().flatten().map(|n| single_spaces(n)).collect()
}

/// The texts in brackets.
fn bracketed(entry: &str) -> impl Iterator<Item = String> + '_ {
    let parts = entry.split('[').skip(1);
    parts
        .filter_map(|p| p.split_once(']'))
        .map(|(name, _)| single_spaces(name))
}

/// What is kept of a page: the lines that can name a gate.
fn lines(page: &[String]) -> Vec<String> {
    let can = |l: &&String| digit(l) || l.contains('[');
    page.iter().filter(can).cloned().collect()
}

#[derive(Debug)]
pub struct Hands {
    stands: Duration,
    off: Option<Of<&'static str>>,
    /// The names of the gate GSX answered ok to from us.
    own: Option<Of<Vec<String>>>,
    airport: Option<String>,
    /// The gate GSX has, and since when.
    gate: Option<(String, Instant)>,
    /// The page that is shown.
    page: Vec<String>,
    /// Lines of pages that came while GSX had no airport.
    lines: HashSet<String>,
    /// Those that came at this one, before its parkings.
    here: HashSet<String>,
    /// There were more than are kept.
    over: bool,
    /// The first data of a socket to a GSX that ran already is still to come.
    missed: bool,
    /// The airport at which it came at a gate where the aircraft may or may
    /// not be parked.
    unsure: Option<Of<()>>,
    /// Which socket this is.
    socket: u64,
    /// When the last one with data was gone.
    gone: Option<Instant>,
    /// The airport GSX had then.
    followed: Option<String>,
}

impl Hands {
    /// `stands`: how long GSX names the gate it stands at ([`STANDS`]).
    pub fn new(stands: Duration) -> Hands {
        Hands {
            stands,
            off: None,
            own: None,
            airport: None,
            gate: None,
            page: vec![],
            lines: HashSet::new(),
            here: HashSet::new(),
            over: false,
            missed: false,
            unsure: None,
            socket: 0,
            gone: None,
            followed: None,
        }
    }

    /// A new socket: to a GSX that ran already, or one that does not run.
    /// What to call [`Hands::disconnected`] with.
    pub fn connected(&mut self, running: bool) -> u64 {
        self.socket += 1;
        if running {
            self.missed = true;
            self.page.clear();
            self.gate = None;
        } else {
            self.stopped();
        }
        self.socket
    }

    /// That socket is gone.
    pub fn disconnected(&mut self, socket: u64, now: Instant) {
        // Without a first data on it the gap goes on.
        if socket == self.socket && !self.missed {
            self.parked(now);
            self.gone = Some(now);
        }
    }

    /// GSX stopped: what was chosen in it is gone.
    pub fn stopped(&mut self) {
        *self = Hands {
            socket: self.socket,
            followed: self.followed.take(),
            ..Hands::new(self.stands)
        };
    }

    fn short_gap(&self, now: Instant) -> bool {
        self.gone.is_some_and(|t| now.saturating_duration_since(t) <= GAP)
    }

    /// GSX answered ok to this gate, asked for by us.
    pub fn answered_ok(&mut self, airport: &str, p: &Parking) {
        self.own = Some(Of::new(airport, names(p)));
    }

    /// Parked: what was missed before that does not matter any more.
    fn parked(&mut self, now: Instant) {
        if self.at_gate(now) {
            self.unsure = None;
            self.off.take_if(|o| o.what == UNKNOWN);
        }
    }

    /// Takes over where GSX says the aircraft is. Whether what was chosen
    /// there is not known from now on.
    fn moved(&mut self, st: &GsxState, now: Instant) -> bool {
        self.parked(now);
        let (before, airport) = (self.airport.take(), st.airport());
        let same = before.as_deref() == airport;
        if before.is_some() && !same {
            self.here.clear();
            self.page.clear();
        }
        follow(&mut self.off, airport, now);
        follow(&mut self.own, airport, now);
        follow(&mut self.unsure, airport, now);
        let since = self.gate.take();
        self.gate = st.gate().map(|g| {
            let stays = since.filter(|(name, _)| same && name == g);
            (g.to_string(), stays.map_or(now, |(_, t)| t))
        });
        self.airport = airport.map(String::from);
        if std::mem::take(&mut self.missed) {
            let followed = self.followed.as_deref() == airport;
            if !(followed && self.short_gap(now)) {
                self.unsure = airport.map(|a| Of::new(a, ()));
            }
        }
        self.followed = self.airport.clone();
        let unparked = |o: &mut Of<()>| Some(o.airport.as_str()) == airport && st.gate().is_none();
        self.unsure.take_if(unparked).is_some()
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
        let unknown = handler && self.moved(st, now);
        let names = st.handler().map(|h| &h.names);
        let names = names.filter(|_| self.airport.is_some() && !st.parkings().is_empty());
        if let Some(page) = menu {
            self.page = lines(page.as_deref().unwrap_or_default());
            if names.is_none() {
                let no_airport = self.airport.is_none() || self.missed;
                let room = LINES_MAX.saturating_sub(self.lines.len() + self.here.len());
                let lines = if no_airport { &mut self.lines } else { &mut self.here };
                let new: HashSet<String> = self.page.iter().map(|l| undecimal(l)).collect();
                let new: Vec<String> = new.difference(lines).cloned().collect();
                self.over |= new.len() > room;
                lines.extend(new.into_iter().take(room));
            }
        }
        let mut chooses = false;
        if let Some(n) = names.filter(|_| handler || menu.is_some()) {
            let (mut lines, here) = (std::mem::take(&mut self.lines), std::mem::take(&mut self.here));
            let before = lines.len();
            lines.retain(|l| !self.chooses(l, n));
            let seen = lines.len() < before || here.iter().chain(&self.page).any(|l| self.chooses(l, n));
            self.lines = lines;
            chooses = (self.over || seen) && !self.at_gate(now);
        }
        let why = match (chooses, unknown) {
            (true, _) => CHOOSES,
            (false, true) => UNKNOWN,
            _ => return None,
        };
        let airport = self.airport.as_deref()?;
        match &mut self.off {
            Some(o) if o.airport == airport => {
                if chooses {
                    o.what = CHOOSES;
                }
                None
            }
            off => {
                *off = Some(Of::new(airport, why));
                Some(why)
            }
        }
    }

    /// Whether this line of a page shows that the pilot chooses a gate.
    fn chooses(&self, line: &str, gates: &GateNames) -> bool {
        let here = |o: &&Of<Vec<String>>| self.airport.as_deref() == Some(o.airport.as_str());
        let own = self.own.as_ref().filter(here).map_or(&[][..], |o| &o.what);
        let named = |n: String| !own.contains(&n) && gates.bracketed.contains(&undecimal(&n));
        gates.lists(line) || bracketed(line).any(named)
    }

    fn at_gate(&self, now: Instant) -> bool {
        let since = self.gate.as_ref().map(|(_, t)| *t);
        since.is_some_and(|t| now.saturating_duration_since(t) >= self.stands)
    }

    /// Why GSX is not asked for a gate now, if so.
    pub fn off(&self, now: Instant) -> Option<&'static str> {
        let airport = self.airport.as_deref()?;
        let off = self.off.as_ref().filter(|o| o.airport == airport).map(|o| o.what);
        let unsure = self.unsure.as_ref().is_some_and(|o| o.airport == airport);
        off.or(unsure.then_some(UNKNOWN)).filter(|_| !self.at_gate(now))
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
        socket: u64,
        st: GsxState,
        t0: Instant,
        now: u64,
    }

    fn parkings() -> Value {
        let gate = |n: u32| {
            json!({"uiGateName":format!(" Gate B{n} "),"uiName":format!("North Pier | Gate B{n} "),
                "uiNameWithParkingSystem":format!("North Pier   Gate B{n} ")})
        };
        let mut all: Vec<Value> = [1, 2, 6, 16].map(gate).to_vec();
        all.push(json!({"uiGateName":" Parking 12 ","uiName":null}));
        json!(all)
    }

    fn hd(icao: Option<&str>, gate: Option<&str>) -> Value {
        let airport = icao.map(|i| json!({"icao":i,"parkings":parkings()}));
        json!({"airport":airport,"gate":gate.map(|g| json!({"uiGateName":format!(" {g} ")}))})
    }

    const A: Option<&str> = Some("XAAA");
    const B: Option<&str> = Some("XBBB");
    const AREAS: [&str; 5] = [
        "Select from Map",
        "Search parking...",
        "East Apron \t(31 suitable parkings)",
        "North Pier \t(5 suitable parkings)",
        "Next page▶",
    ];
    const AIRPORTS: [&str; 3] = [
        "Moving Map",
        "XAAA Anytown at 0.50 nm",
        "XBBB Elsewhere at 99.00 nm [PLANNED]",
    ];
    const SERVICES: [&str; 4] = [
        "Request Deboarding",
        "Request Boarding",
        "No Jetways here",
        "Reposition Aircraft",
    ];
    const GATES: [&str; 3] = [" Gate B1  - Medium ", " Gate B6  - Medium ", "↑ Back"];
    const FOLLOW: [&str; 4] = ["Yes", "No", "Request Progressive Taxi", "↑ Back"];
    const CHANGE: [&str; 3] = [
        "Change Facility [North Pier   Gate B6 ]",
        "Request FollowMe",
        "Revoke parking services",
    ];

    impl T {
        /// Connected while GSX did not run yet.
        fn new() -> T {
            T::connected(false)
        }

        fn connected(running: bool) -> T {
            let mut t = T {
                hands: Hands::new(STANDS),
                socket: 0,
                st: GsxState::default(),
                t0: Instant::now(),
                now: 0,
            };
            t.connect(running);
            t
        }

        fn connect(&mut self, running: bool) {
            self.st.clear();
            self.socket = self.hands.connected(running);
        }

        fn drop(&mut self) {
            self.hands.disconnected(self.socket, self.at());
        }

        /// The socket drops, and `ms` later there is a new one.
        fn redial(&mut self, ms: u64) {
            self.drop();
            self.pass(ms);
            self.connect(true);
        }

        /// GSX stops, and says so.
        fn stop(&mut self) {
            self.hands.stopped();
            self.st.clear();
        }

        /// At XAAA without a gate, all seen since GSX started.
        fn taxiing() -> T {
            let mut t = T::new();
            t.hd(A, None);
            t
        }

        /// At XAAA, parked for long.
        fn parked(gate: &str) -> T {
            let mut t = T::new();
            t.hd(A, Some(gate));
            t.pass(60_000);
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
            self.why().is_some()
        }

        fn why(&self) -> Option<&'static str> {
            self.hands.off(self.at())
        }

        fn ours(&mut self, gate: &str) {
            let mut all = self.st.parkings().iter();
            let p = all.find(|p| p.is_called(gate)).unwrap().clone();
            self.hands.answered_ok("XAAA", &p);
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
            &["Gate B16"],
            &["x", "  Gate B6\t- Heavy"],
            &["Gate B6(AI)"],
            &["Parking 12 - Small"],
            &CHANGE,
            &["Reposition here [North Pier | Gate B1 ]", "Search parking..."],
            &["Seite [ North Pier  | Gate  B16 ] x"],
            &["[x] [North Pier | Gate B2]"],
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
            &["Gate B", "Gate"],
            &["Gate B160 - Medium", "Gate B6b", "Gate B2\u{e9}"],
            &["The Gate B6", "xGate B6"],
            &["gate b6 - Medium"],
            &["North Pier | Gate B6"],
            &[
                "Change [North Pier | Gate B7]",
                "[Gate B]",
                "[]",
                "[",
                "]North Pier | Gate B6[",
            ],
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
            assert_eq!(t.why(), Some(CHOOSES));
        }
    }

    #[test]
    fn a_line_of_an_area_is_no_parking_of_that_name() {
        let all = json!([{"uiGateName":" Parking "},{"uiGateName":"Parking 7"},{"uiGateName":"Dock \u{663}"}]);
        let of = |entries: &[&str]| {
            let mut t = T::new();
            let v = json!({"airport":{"icao":"XAAA","parkings":all}});
            t.put(&json!({"type":"patch","path":"/handlerData","value":v}));
            t.page(entries).is_some()
        };
        assert!(!of(&["Parking (12 suitable parkings)", "Parking", "Parking - Medium"]));
        assert!(!of(&["Dock \u{663} 1"]));
        assert!(of(&["Parking 7 - Medium"]));
        assert!(of(&["Change [Parking]"]), "in brackets it is meant");
    }

    #[test]
    fn our_own_gate_named_in_brackets_is_no_choice() {
        let ours = |gates: &[&str]| {
            let mut t = T::taxiing();
            gates.iter().for_each(|g| t.ours(g));
            t
        };
        let mut t = ours(&["Gate B6"]);
        t.page(&CHANGE);
        t.page(&["Change [North Pier | Gate B6 ]"]);
        t.page(&["Change [Gate B6]"]);
        assert!(!t.off());
        t.page(&["Change Facility [North Pier   Gate B1 ]"]);
        assert!(t.off());
        // Both, and a list of gates always is.
        let mut t = ours(&["Gate B6"]);
        t.page(&["[North Pier   Gate B6 ] or [North Pier   Gate B2 ]"]);
        assert!(t.off());
        let mut t = ours(&["Gate B6"]);
        t.page(&GATES[1..]);
        assert!(t.off());
        // The last one, and only at this airport.
        let mut t = ours(&["Gate B6", "Gate B1"]);
        t.page(&CHANGE);
        assert!(t.off());
        let mut t = ours(&["Gate B6"]);
        t.hd(B, None);
        t.page(&CHANGE);
        assert!(t.off());
        let mut t = ours(&["Gate B6"]);
        t.stop();
        t.hd(A, None);
        t.page(&CHANGE);
        assert!(t.off());
    }

    #[test]
    fn parked_at_a_gate_nothing_changes() {
        let mut t = T::parked("Gate B1");
        for p in [&GATES[..], &CHANGE, &["Reposition here [North Pier | Gate B1 ]"]] {
            assert_eq!(t.page(p), None);
            assert!(!t.off());
        }
        // The page that is there when it leaves the gate counts; an old one
        // does not.
        t.page(&[]);
        t.hd(A, None);
        assert!(!t.off());
        let mut t = T::parked("Gate B1");
        t.page(&CHANGE);
        t.hd(A, None);
        assert!(t.off());
    }

    #[test]
    fn at_a_gate_it_comes_by_it_is_not_parked() {
        // It passes gates on the way in: a page then counts, and what was
        // hands off stays it.
        let mut t = T::taxiing();
        t.hd(A, Some("Gate B1"));
        assert!(t.page(&GATES).is_some());
        assert!(t.off());
        t.hd(A, None);
        t.hd(A, Some("Gate B2"));
        t.pass(19_000);
        assert!(t.off());
        // It stands: GSX's own guards hold.
        t.pass(2_000);
        assert!(!t.off());
        // A moment without a gate there, and it is as before again.
        t.page(&[]);
        t.hd(A, None);
        assert!(t.off());
        t.hd(A, Some("Gate B2"));
        t.hd(A, Some("Gate B2"));
        t.pass(21_000);
        assert!(!t.off());
        // Pages at a gate where it stands do not count.
        let mut t = T::taxiing();
        t.hd(A, Some("Gate B2"));
        t.pass(21_000);
        t.page(&GATES);
        t.page(&[]);
        t.hd(A, None);
        assert!(!t.off());
    }

    #[test]
    fn several_gates_in_a_row_are_not_one_it_stands_at() {
        let mut t = T::taxiing();
        t.page(&GATES);
        for g in ["Gate B1", "Gate B2", "Gate B6", "Gate B16"] {
            t.hd(A, Some(g));
            t.pass(8_000);
            assert!(t.off(), "{g}");
        }
        // A page there counts, too.
        let mut t = T::taxiing();
        for g in ["Gate B1", "Gate B2", "Gate B6"] {
            t.hd(A, Some(g));
            t.pass(15_000);
        }
        assert!(t.page(&GATES).is_some());
        // The same at another airport is another one.
        let mut t = T::taxiing();
        t.hd(A, Some("Gate B1"));
        t.pass(15_000);
        t.hd(B, Some("Gate B1"));
        t.pass(15_000);
        assert!(t.page(&GATES).is_some());
        // Parked it stays, also when it is towed to another one.
        let mut t = T::parked("Gate B1");
        t.hd(A, Some("Gate B2"));
        assert!(!t.off());
        // Also the first gate GSX has.
        let mut t = T::new();
        t.hd(A, Some("Gate B1"));
        assert!(t.page(&GATES).is_some());
        assert!(t.off());
        t.pass(20_000);
        assert!(!t.off());
    }

    #[test]
    fn another_airport_or_none_ends_it() {
        for other in [None, B] {
            let mut t = T::taxiing();
            t.page(&GATES);
            t.hd(other, None);
            assert!(!t.off(), "{other:?}");
            t.pass(FLICK.as_millis() as u64);
            t.hd(A, None);
            assert!(!t.off(), "{other:?}");
            // For a moment it does not.
            let mut t = T::taxiing();
            t.page(&GATES);
            t.hd(other, None);
            t.pass(5_000);
            t.hd(A, None);
            assert!(t.off(), "{other:?}");
            t.hd(other, None);
            t.pass(5_000);
            t.hd(A, None);
            assert!(t.off(), "each time anew, {other:?}");
        }
        // GSX's whole handlerData away for a moment.
        let mut t = T::taxiing();
        t.page(&GATES);
        t.put(&json!({"type":"patch","path":"/handlerData","value":null}));
        assert!(!t.off());
        t.hd(A, None);
        assert!(t.off());
        // At the other one it is hands off by itself.
        let mut t = T::taxiing();
        t.page(&GATES);
        t.hd(B, None);
        assert!(t.page(&GATES).is_some());
        assert!(t.off());
    }

    #[test]
    fn a_gsx_that_stops_ends_it() {
        let mut t = T::taxiing();
        t.page(&GATES);
        t.stop();
        assert!(!t.off());
        t.hd(A, None);
        assert!(!t.off(), "all of the new one was seen");
        // Found not running on a new socket is the same.
        let mut t = T::taxiing();
        t.page(&GATES);
        t.drop();
        t.connect(false);
        t.hd(A, None);
        assert!(!t.off());
    }

    #[test]
    fn a_new_socket_to_a_gsx_that_ran_knows_nothing_of_before() {
        let fresh = || T::connected(true);
        let mut t = fresh();
        assert_eq!(t.hd(A, None), Some(UNKNOWN));
        assert!(t.off());
        t.hd(B, None);
        assert!(!t.off(), "until the airport changes");
        // In a snapshot too, and not before there is handlerData.
        let mut t = fresh();
        t.put(&json!({"type":"snapshot","services":[]}));
        assert!(!t.off());
        assert!(t.put(&json!({"type":"snapshot","handlerData":hd(A, None)})).is_some());
        assert!(t.off());
        // Without an airport, it is known.
        let mut t = fresh();
        t.hd(None, None);
        t.hd(A, None);
        assert!(!t.off());
        // Only the first time.
        let mut t = fresh();
        t.hd(A, None);
        t.hd(A, None);
        t.hd(B, None);
        assert!(!t.off());
    }

    #[test]
    fn a_new_socket_at_a_gate_knows_after_a_while_whether_it_is_parked() {
        // It started while passing a gate.
        let mut t = T::connected(true);
        assert_eq!(t.hd(A, Some("Gate B1")), None);
        assert_eq!(t.why(), Some(UNKNOWN));
        t.pass(5_000);
        assert_eq!(t.hd(A, Some("Gate B2")), None);
        t.pass(5_000);
        assert_eq!(t.why(), Some(UNKNOWN));
        assert_eq!(t.hd(A, None), Some(UNKNOWN));
        assert_eq!(t.why(), Some(UNKNOWN));
        assert_eq!(t.hd(A, None), None);
        // Parked it was parked all the time.
        let mut t = T::connected(true);
        t.hd(A, Some("Gate B1"));
        t.pass(19_000);
        assert!(t.off());
        t.hd(A, Some("Gate B1"));
        assert!(t.off());
        t.pass(1_000);
        assert!(!t.off());
        assert_eq!(t.hd(A, None), None);
        assert!(!t.off(), "also when it leaves");
        // Where it came to park later, the same.
        let mut t = T::connected(true);
        t.hd(A, None);
        t.hd(A, Some("Gate B1"));
        t.pass(20_000);
        t.hd(A, None);
        assert!(!t.off());
        // But not what it knew the pilot chose.
        let mut t = T::connected(true);
        t.hd(A, None);
        t.hd(A, Some("Gate B1"));
        t.pass(20_000);
        t.redial(60_000);
        t.hd(A, Some("Gate B1"));
        assert!(t.page(&GATES).is_some());
        assert_eq!(t.why(), Some(CHOOSES));
        t.pass(20_000);
        t.hd(A, None);
        assert_eq!(t.why(), Some(CHOOSES));
        // Nor what it sees while it does not know.
        let mut t = T::connected(true);
        t.hd(A, None);
        assert_eq!(t.page(&GATES), None, "said before");
        assert_eq!(t.why(), Some(CHOOSES));
        t.hd(A, Some("Gate B1"));
        t.pass(20_000);
        t.hd(A, None);
        assert_eq!(t.why(), Some(CHOOSES));
        // None for a moment does not make it known, another airport does.
        let mut t = T::connected(true);
        t.hd(A, Some("Gate B1"));
        t.hd(None, None);
        t.hd(A, Some("Gate B1"));
        assert!(t.off());
        t.hd(B, Some("Gate B1"));
        assert!(!t.off());
        t.hd(B, None);
        assert!(!t.off());
        // Back there: for a moment as before, later it is over.
        for (away, off) in [(5_000, true), (FLICK.as_millis() as u64, false)] {
            for other in [None, B] {
                let mut t = T::connected(true);
                t.hd(A, Some("Gate B1"));
                t.hd(other, None);
                t.pass(away);
                t.hd(A, Some("Gate B1"));
                assert_eq!(t.off(), off, "{other:?} {away}");
                t.hd(A, None);
                assert_eq!(t.off(), off, "{other:?} {away}");
            }
        }
        // A GSX that stops has nothing to know.
        let mut t = T::connected(true);
        t.hd(A, Some("Gate B1"));
        t.stop();
        t.hd(A, Some("Gate B1"));
        assert!(!t.off());
    }

    #[test]
    fn a_new_socket_begins_anew_at_a_gate_it_was_at() {
        // It may have passed others meanwhile.
        for gap in [1_000, 60_000] {
            let mut t = T::taxiing();
            t.page(&GATES);
            t.page(&[]);
            t.hd(A, Some("Gate B1"));
            t.pass(15_000);
            t.redial(gap);
            t.hd(A, Some("Gate B1"));
            t.pass(15_000);
            assert!(t.off(), "{gap}");
            t.pass(5_000);
            assert!(!t.off(), "{gap}");
        }
    }

    #[test]
    fn a_dropped_socket_does_not_lose_it() {
        for gap in [1_000, 600_000] {
            let mut t = T::taxiing();
            t.page(&GATES);
            t.page(&[]);
            t.redial(gap);
            assert_eq!(t.hd(A, None), None, "said before");
            assert_eq!(t.why(), Some(CHOOSES));
            // Nor before the first data, and not by a gate it passes then.
            let mut t = T::taxiing();
            t.page(&GATES);
            t.redial(gap);
            assert!(t.off());
            t.hd(A, Some("Gate B1"));
            assert!(t.off());
            // Our own gate is not forgotten by it either.
            let mut t = T::parked("Gate B1");
            t.ours("Gate B6");
            t.redial(gap);
            t.hd(A, Some("Gate B1"));
            t.pass(20_000);
            t.hd(A, None);
            t.page(&CHANGE);
            assert!(!t.off());
        }
    }

    #[test]
    fn a_short_gap_at_the_same_airport_keeps_what_it_knew() {
        for (gap, kept) in [(2_000, true), (29_900, true), (30_100, false), (600_000, false)] {
            let mut t = T::taxiing();
            t.redial(gap);
            assert_eq!(t.hd(A, None).is_none(), kept, "{gap}");
            assert_eq!(!t.off(), kept, "{gap}");
            // Passing a gate, too.
            let mut t = T::taxiing();
            t.redial(gap);
            t.hd(A, Some("Gate B1"));
            assert_eq!(!t.off(), kept, "{gap}");
        }
        // What counts is until GSX said where it is.
        let mut t = T::taxiing();
        t.redial(2_000);
        t.pass(29_000);
        t.hd(A, None);
        assert!(t.off());
        // Another airport, or one it did not have.
        let mut t = T::taxiing();
        t.redial(2_000);
        t.hd(B, None);
        assert!(t.off());
        let mut t = T::taxiing();
        t.hd(None, None);
        t.redial(2_000);
        t.hd(A, None);
        assert!(t.off());
        // Nothing was known of it: a Connector that starts, and one whose
        // socket dropped before GSX said anything.
        let mut t = T::connected(true);
        t.redial(2_000);
        t.hd(A, None);
        assert!(t.off());
        let mut t = T::taxiing();
        t.redial(20_000);
        t.redial(20_000);
        t.hd(A, None);
        assert!(t.off(), "both gaps together");
        // It knew that it did not know.
        let mut t = T::connected(true);
        t.hd(A, None);
        t.redial(2_000);
        t.hd(A, None);
        assert!(t.off());
        let mut t = T::connected(true);
        t.hd(A, Some("Gate B1"));
        t.redial(2_000);
        t.hd(A, Some("Gate B1"));
        assert!(t.off());
        t.hd(A, None);
        assert!(t.off());
        // Parked it was known already.
        let mut t = T::connected(true);
        t.hd(A, Some("Gate B1"));
        t.pass(20_000);
        t.redial(2_000);
        t.hd(A, None);
        assert!(!t.off());
        // One after the other.
        let mut t = T::taxiing();
        for _ in 0..5 {
            t.redial(20_000);
            t.hd(A, None);
        }
        assert!(!t.off());
    }

    #[test]
    fn a_gsx_that_restarts_with_its_socket_is_known_as_after_a_short_gap() {
        for (gap, kept) in [(20_000, true), (40_000, false)] {
            let mut t = T::taxiing();
            t.page(&GATES);
            t.stop();
            t.redial(gap);
            t.hd(A, None);
            assert_eq!(!t.off(), kept, "{gap}");
            // Not the first socket of the Connector.
            let mut t = T::taxiing();
            t.redial(1_000);
            t.hd(A, None);
            t.stop();
            t.redial(gap);
            t.hd(A, None);
            assert_eq!(!t.off(), kept, "{gap}");
        }
    }

    #[test]
    fn a_socket_of_before_says_nothing_of_this_one() {
        let mut t = T::taxiing();
        let old = t.socket;
        t.redial(60_000);
        t.hands.disconnected(old, t.at());
        t.hd(A, None);
        assert!(t.off());
        let mut t = T::taxiing();
        let old = t.socket;
        t.redial(1_000);
        t.hd(A, None);
        t.drop();
        t.pass(60_000);
        t.hands.disconnected(old, t.at());
        t.connect(true);
        t.hd(A, None);
        assert!(t.off());
    }

    #[test]
    fn a_page_before_the_parkings_is_judged_when_they_come() {
        let mut t = T::new();
        t.page(&GATES);
        assert!(!t.off());
        assert!(t.hd(A, None).is_some());
        // Also when the menu is closed since, or other pages came.
        let mut t = T::new();
        t.page(&GATES);
        t.page(&FOLLOW);
        t.page(&[]);
        t.hd(A, None);
        assert!(t.off());
        let mut t = T::new();
        t.page(&AREAS);
        t.page(&AIRPORTS);
        t.hd(A, None);
        assert!(!t.off());
        // Judged once; parked it does not count.
        let mut t = T::new();
        t.page(&GATES);
        t.page(&[]);
        t.hd(A, None);
        t.hd(B, None);
        assert!(!t.off());
        // An airport that has no parkings yet.
        let bare = json!({"type":"patch","path":"/handlerData","value":{"airport":{"icao":"XAAA"}}});
        let mut t = T::new();
        t.put(&bare);
        t.page(&GATES);
        t.page(&[]);
        assert!(!t.off());
        t.hd(A, None);
        assert!(t.off());
        // GSX stopped in between.
        let mut t = T::new();
        t.page(&GATES);
        t.stop();
        t.hd(A, None);
        assert!(!t.off());
        // What cannot name a gate pushes nothing out, however often it comes.
        let mut t = T::new();
        t.page(&GATES);
        for _ in 0..20_000 {
            t.page(&FOLLOW);
            t.page(&AREAS);
        }
        t.page(&[]);
        assert!(t.hands.lines.len() < 10, "{}", t.hands.lines.len());
        t.hd(A, None);
        assert!(t.off());
        assert!(!t.hands.lines.iter().any(|l| l.contains("Gate")), "judged once");
    }

    #[test]
    fn an_airport_list_whose_distances_change_pushes_nothing_out() {
        for chosen in [true, false] {
            let mut t = T::new();
            if chosen {
                t.page(&GATES);
            }
            for n in 0..3_000 {
                let near = format!("XAAA Anytown at {}.{:02} nm", n / 100, n % 100);
                let far = format!("XBBB Elsewhere at {},{} nm [PLANNED]", 400 + n / 10, n % 10);
                t.page(&[&near, &far]);
            }
            t.page(&[]);
            assert!(t.hands.lines.len() < 10, "{:?}", t.hands.lines);
            t.hd(A, None);
            assert_eq!(t.off(), chosen);
        }
        // A gate that has such a number is found by it all the same.
        for before in [true, false] {
            let mut t = T::new();
            let list = json!([{"uiGateName":"Stand 10.1","uiName":"West | Stand 10.1"}]);
            let hd = json!({"type":"patch","path":"/handlerData","value":{"airport":{"icao":"XAAA","parkings":list}}});
            let page = if before {
                "Stand 10.1 - Medium"
            } else {
                "Change [West | Stand 10.1]"
            };
            t.page(&[page]);
            t.page(&["Stand 1 - Medium", "Change [West | Stand 1]"]);
            t.put(&hd);
            assert!(t.off(), "{page}");
            // And on a page that comes after its parkings.
            let mut t = T::new();
            t.put(&hd);
            assert!(t.page(&[page]).is_some(), "{page}");
        }
    }

    #[test]
    fn our_own_gate_is_told_from_one_with_another_decimal() {
        let list = json!([{"uiGateName":"Stand 10.1"},{"uiGateName":"Stand 10.2"}]);
        for (named, ours) in [("Stand 10.1", true), ("Stand 10.2", false)] {
            let mut t = T::new();
            let v = json!({"airport":{"icao":"XAAA","parkings":list}});
            t.put(&json!({"type":"patch","path":"/handlerData","value":v}));
            t.ours("Stand 10.1");
            t.page(&[&format!("Change [{named}]")]);
            assert_eq!(!t.off(), ours, "{named}");
        }
    }

    #[test]
    fn more_lines_than_are_kept_count_as_a_choice() {
        let mut t = T::new();
        for n in 0..LINES_MAX {
            t.page(&[&format!("Line {n}")]);
        }
        t.page(&["Line 7"]);
        t.page(&[]);
        assert_eq!(t.hands.lines.len(), LINES_MAX);
        let full = |mut t: T| {
            t.hd(A, None);
            t.off()
        };
        assert!(!full(t));
        let mut t = T::new();
        for n in 0..LINES_MAX + 50 {
            t.page(&[&format!("Line {n}")]);
        }
        t.page(&[]);
        assert_eq!(t.hands.lines.len(), LINES_MAX);
        for at in [A, B] {
            t.hd(at, None);
            assert!(t.off(), "not known which, until GSX stops");
        }
        t.stop();
        t.hd(A, None);
        assert!(!t.off());
        // Those of an airport before its parkings count with them.
        let mut t = T::new();
        t.put(&json!({"type":"patch","path":"/handlerData","value":{"airport":{"icao":"XAAA"}}}));
        for n in 0..LINES_MAX + 50 {
            t.page(&[&format!("Line {n}")]);
        }
        t.page(&[]);
        assert_eq!(t.hands.here.len(), LINES_MAX);
        t.hd(A, None);
        assert!(t.off());
    }

    #[test]
    fn a_page_of_one_airport_never_judges_another() {
        // Shown at the departure gate and never closed.
        let mut t = T::parked("Gate B1");
        t.page(&GATES);
        t.hd(None, None);
        t.pass(60_000);
        assert_eq!(t.hd(B, None), None);
        assert!(!t.off());
        let mut t = T::parked("Gate B1");
        t.page(&GATES);
        t.hd(B, None);
        assert!(!t.off());
        // Taxiing there it was judged where it was shown, even when the
        // gates are called as those of the next.
        let mut t = T::taxiing();
        let there = json!([{"uiGateName":"Stand 7"}]);
        assert_eq!(t.page(&["Stand 7 - Medium"]), None);
        let v = json!({"airport":{"icao":"XBBB","parkings":there}});
        t.put(&json!({"type":"patch","path":"/handlerData","value":v}));
        assert!(!t.off());
        // Nor one of an airport that had no parkings.
        let mut t = T::new();
        t.put(&json!({"type":"patch","path":"/handlerData","value":{"airport":{"icao":"XAAA"}}}));
        t.page(&GATES);
        t.hd(B, None);
        assert!(!t.off());
        // Shown while there was none it is of the next.
        let mut t = T::taxiing();
        t.hd(None, None);
        t.page(&GATES);
        t.page(&[]);
        assert!(t.hd(B, None).is_some());
        let mut t = T::taxiing();
        t.hd(None, None);
        t.page(&GATES);
        t.hd(None, None);
        assert!(t.hd(B, None).is_some());
    }

    #[test]
    fn a_page_seen_at_no_airport_counts_until_one_it_matches_has_judged_it() {
        let elsewhere = || {
            let there = json!([{"uiGateName":"Stand 7"}]);
            json!({"type":"patch","path":"/handlerData","value":{"airport":{"icao":"XCCC","parkings":there}}})
        };
        // After a gap, however long.
        for gap in [2_000, 60_000, 6_000_000] {
            let mut t = T::taxiing();
            t.hd(None, None);
            t.page(&GATES);
            t.page(&[]);
            t.redial(gap);
            t.hd(None, None);
            assert_eq!(t.hd(B, None), Some(CHOOSES), "{gap}");
            t.hd(None, None);
            t.pass(60_000);
            t.hd(A, None);
            assert!(!t.off(), "judged once, {gap}");
        }
        // Another airport on the way, with and without gates.
        let bare = json!({"type":"patch","path":"/handlerData","value":{"airport":{"icao":"XCCC"}}});
        for on_the_way in [elsewhere(), bare] {
            let mut t = T::taxiing();
            t.hd(None, None);
            t.page(&GATES);
            t.page(&[]);
            assert_eq!(t.put(&on_the_way), None);
            assert!(!t.off());
            assert_eq!(t.hd(B, None), Some(CHOOSES));
        }
        // What it does not match stays, what it does is gone.
        let mut t = T::taxiing();
        t.hd(None, None);
        t.page(&["Stand 7 - Medium", "Gate B1 - Medium"]);
        t.page(&[]);
        assert_eq!(t.hd(B, None), Some(CHOOSES));
        assert!(t.put(&elsewhere()).is_some());
        t.pass(60_000);
        t.hd(None, None);
        t.hd(B, None);
        assert!(!t.off());
        // Parked where it matches it is judged, too.
        let mut t = T::new();
        t.hands.stands = Duration::ZERO;
        t.page(&GATES);
        t.page(&[]);
        assert_eq!(t.hd(A, Some("Gate B1")), None);
        t.hd(A, None);
        assert!(!t.off());
        // The same of a page before the parkings of its airport.
        for (closed, off) in [(true, false), (false, true)] {
            for bare in [true, false] {
                let mut t = T::new();
                t.hands.stands = Duration::ZERO;
                if bare {
                    t.put(&json!({"type":"patch","path":"/handlerData","value":{"airport":{"icao":"XAAA"}}}));
                }
                t.page(&GATES);
                if closed {
                    t.page(&[]);
                }
                t.hd(A, Some("Gate B1"));
                t.hd(A, None);
                assert_eq!(t.off(), off, "one that is still shown is judged when it leaves");
            }
        }
        // A page before the first data of a socket has no airport either.
        let mut t = T::taxiing();
        t.redial(60_000);
        t.page(&GATES);
        t.page(&[]);
        assert_eq!(t.hd(B, None), Some(CHOOSES));
        // GSX that stops, or does not run, has none.
        for running in [true, false] {
            let mut t = T::taxiing();
            t.hd(None, None);
            t.page(&GATES);
            t.page(&[]);
            t.stop();
            t.redial(1_000);
            if !running {
                t.drop();
                t.connect(false);
            }
            t.hd(None, None);
            t.hd(B, None);
            assert!(!t.off());
        }
    }

    #[test]
    fn a_parking_without_a_gate_name_is_no_entry() {
        let mut t = T::new();
        let nameless = json!([{"uiName":"North | Apron"}, {"uiGateName":"Stand 1"}]);
        let v = json!({"airport":{"icao":"XAAA","parkings":nameless}});
        t.put(&json!({"type":"patch","path":"/handlerData","value":v}));
        t.page(&["\u{2191} Back", "", " - ", "1", " 1 - "]);
        assert!(!t.off());
        t.page(&["Change [North | Apron]"]);
        assert!(t.off());
    }

    #[test]
    fn what_was_shown_before_the_socket_dropped_is_not_shown_after_it() {
        let mut t = T::parked("Gate B1");
        t.page(&GATES);
        t.redial(1_000);
        t.hd(A, Some("Gate B1"));
        t.hd(A, None);
        assert!(!t.off());
    }

    #[test]
    fn our_gate_is_forgotten_with_the_airport() {
        for (away, ours) in [(5_000, true), (FLICK.as_millis() as u64, false)] {
            let mut t = T::taxiing();
            t.ours("Gate B6");
            t.hd(None, None);
            t.pass(away);
            t.hd(A, None);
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
        t.page(&[]);
        assert!(!t.off());
        t.hd(A, None);
        assert!(t.off());
    }

    #[test]
    fn a_menu_that_is_gone_is_no_page() {
        for gone in [json!(null), json!({"entries":[]})] {
            let mut t = T::parked("Gate B1");
            t.page(&GATES);
            t.put(&json!({"type":"patch","path":"/menu","value":gone}));
            t.hd(A, None);
            assert!(!t.off(), "{gone}");
        }
    }
}
