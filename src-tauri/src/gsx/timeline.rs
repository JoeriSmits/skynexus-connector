//! A turnaround in the local log: one line per change, at most one per
//! second, such as `gsx timeline Boarding 5 pax 4/11 cargo 1/2 pct 35`, so
//! the READY estimate can be tuned on what GSX really did. Service ids and
//! counts only: no names, no callsign, and nothing leaves this PC. Also the
//! moments the aircraft is weighed for the log: loaded, and at the push.

use std::time::Duration;

use tokio::time::Instant;

use super::block::GsxBlock;
use super::latch::performs;
use super::msg::active;
use super::state::GsxState;

const EVERY: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
pub struct Timeline {
    /// What was last logged of each service.
    logged: Vec<(String, String)>,
    last_at: Option<Instant>,
    /// A change waits for the second to pass.
    waiting: bool,
}

/// Sees boarding complete and the push start, on one connection: what it did
/// not see begin is no news.
#[derive(Debug, Default)]
pub struct Moments {
    boarding: Option<u8>,
    departure: Option<u8>,
}

impl Moments {
    /// Takes the state after every message; what just happened.
    pub fn observe(&mut self, st: &GsxState) -> Vec<&'static str> {
        let state = |id: &str| st.service(id).map(|s| s.state).filter(|s| *s > 0);
        let mut out = vec![];
        if let Some(s) = state("Boarding") {
            if self.boarding.replace(s).is_some_and(active) && s == 6 {
                out.push("Boarding completed");
            }
        }
        if let Some(s) = state("Departure") {
            let before = self.departure.replace(s);
            if before.is_some_and(|b| !performs(b) && b != 6) && performs(s) {
                out.push("the push starts");
            }
        }
        out
    }
}

/// `5 pax 4/11 cargo 1/2 pct 35`: the counts are Boarding's.
fn entry(b: &GsxBlock, id: &str, s: u8) -> String {
    let mut t = s.to_string();
    if id == "Boarding" {
        if let Some(p) = &b.pax {
            t += &format!(" pax {}/{}", p.board, p.total);
        }
        if let Some(c) = &b.cargo {
            t += &format!(" cargo {}/{}", c.done, c.total);
        }
        if let Some(p) = b.cargo_pct {
            t += &format!(" pct {p}");
        }
    }
    t
}

impl Timeline {
    /// The line to log for `b`, if something changed since the last one. A
    /// service that is only available is no news the first time.
    pub fn line(&mut self, b: &GsxBlock, now: Instant) -> Option<String> {
        let current: Vec<(String, String)> = b.svc.iter().map(|s| (s.id.clone(), entry(b, &s.id, s.s))).collect();
        let before = |id: &str| self.logged.iter().find(|(i, _)| i == id).map_or("1", |(_, e)| e);
        let changed: Vec<String> = current
            .iter()
            .filter(|(id, e)| before(id) != e)
            .map(|(id, e)| format!("{id} {e}"))
            .collect();
        self.waiting = !changed.is_empty();
        if changed.is_empty() || self.due_at().is_some_and(|t| now < t) {
            return None;
        }
        self.waiting = false;
        self.last_at = Some(now);
        self.logged = current;
        Some(format!("gsx timeline {}", changed.join(", ")))
    }

    /// When a change that waits may be logged.
    pub fn deadline(&self) -> Option<Instant> {
        self.due_at().filter(|_| self.waiting)
    }

    fn due_at(&self) -> Option<Instant> {
        self.last_at.map(|t| t + EVERY)
    }
}

#[cfg(test)]
mod tests {
    use super::super::block::{block, GsxCount, Kept};
    use super::super::fixtures;
    use super::super::msg::Msg;
    use super::super::state::GsxState;
    use super::*;
    use crate::sim::SimExtras;

    #[test]
    fn the_board_recording_as_a_timeline() {
        let f = fixtures::board();
        let (mut t, mut st, t0) = (Timeline::default(), GsxState::default(), Instant::now());
        let mut lines = vec![];
        for l in &f.lines {
            if let Msg::Update(u) = Msg::parse(&l.msg) {
                st.apply(u);
            }
            let b = block(&st, &SimExtras::default(), None, &Kept::default());
            lines.extend(t.line(&b, t0 + Duration::from_millis(l.at)));
        }
        assert_eq!(lines[0], "gsx timeline Catering 4", "the first lists are no news");
        for want in [
            "gsx timeline Boarding 5 pax 0/11 cargo 0/2",
            "gsx timeline Boarding 5 pax 11/11 cargo 0/2",
            "gsx timeline Boarding 5 pax 11/11 cargo 1/2",
            "gsx timeline Boarding 6 pax 11/11 cargo 2/2",
            "gsx timeline Boarding 1",
        ] {
            assert!(lines.iter().any(|l| l == want), "{want} not in {lines:#?}");
        }
        let all = lines.join("\n");
        assert!(!all.contains("EHAM") && !all.contains("Gate"), "{all}");
        let pushback = "Boarding 3, Departure 4";
        assert!(all.contains(pushback), "{all}");
    }

    #[test]
    fn at_most_one_line_per_second_and_the_last_change_is_not_lost() {
        let mut b: GsxBlock = serde_json::from_str(r#"{"v":1,"svc":[{"id":"Refueling","s":4}]}"#).unwrap();
        let (mut t, t0) = (Timeline::default(), Instant::now());
        let at = |ms| t0 + Duration::from_millis(ms);
        assert_eq!(t.line(&b, at(0)).as_deref(), Some("gsx timeline Refueling 4"));
        assert_eq!(t.deadline(), None);
        // The flicker: 1, 4, 1, 5 within the second.
        for (ms, s) in [(200, 1), (400, 4), (600, 1), (800, 5)] {
            b.svc[0].s = s;
            assert_eq!(t.line(&b, at(ms)), None);
        }
        assert_eq!(t.deadline(), Some(at(1000)));
        assert_eq!(t.line(&b, at(1000)).as_deref(), Some("gsx timeline Refueling 5"));
        assert_eq!(t.line(&b, at(2500)), None, "no change, no line");
        assert_eq!(t.deadline(), None);
    }

    #[test]
    fn the_cargo_percent_is_part_of_boarding() {
        let mut b: GsxBlock = serde_json::from_str(r#"{"v":1,"svc":[{"id":"Boarding","s":5}]}"#).unwrap();
        b.cargo = Some(GsxCount { done: 1, total: 2 });
        b.cargo_pct = Some(35);
        let line = Timeline::default().line(&b, Instant::now());
        assert_eq!(line.as_deref(), Some("gsx timeline Boarding 5 cargo 1/2 pct 35"));
    }

    #[test]
    fn boarding_that_completes_and_the_push_that_starts_are_moments() {
        use serde_json::json;
        let of = |id: &str, states: &[u8]| {
            let mut m = Moments::default();
            let mut seen = vec![];
            for s in states {
                let mut st = GsxState::default();
                let v = json!({"type":"patch","path":"/services","value":[{"id":id,"stateRaw":s}]});
                let Msg::Update(u) = Msg::parse(&v) else { panic!() };
                st.apply(u);
                seen.push(m.observe(&st).len());
                // A list without it changes nothing.
                assert!(m.observe(&GsxState::default()).is_empty());
            }
            seen
        };
        assert_eq!(of("Boarding", &[1, 4, 5, 6, 6, 1]), [0, 0, 0, 1, 0, 0]);
        assert_eq!(of("Boarding", &[7, 6, 5, 6]), [0, 1, 0, 1]);
        assert_eq!(of("Boarding", &[4, 6]), [0, 1]);
        assert_eq!(of("Boarding", &[6, 1]), [0, 0], "not seen to begin");
        assert_eq!(of("Boarding", &[5, 1, 6, 0, 6]), [0; 5], "not performing before");
        assert_eq!(of("Boarding", &[5, 0, 6]), [0, 0, 1], "unreadable in between");
        assert_eq!(of("Departure", &[1, 4, 5, 5, 7, 6, 7]), [0, 0, 1, 0, 0, 0, 0]);
        assert_eq!(of("Departure", &[4, 7]), [0, 1]);
        assert_eq!(of("Departure", &[5, 5]), [0, 0], "not seen to begin");
        assert_eq!(of("Departure", &[4, 6, 5]), [0, 0, 0]);
        assert_eq!(of("Deboarding", &[5, 6]), [0, 0]);
    }
}
