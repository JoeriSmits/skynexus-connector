//! What GSX waits for the pilot to do (`waitConditions`: "open AFT Cargo"),
//! and since when. GSX drops such a text for a moment and gives it again, and
//! a socket drops and comes back, so the moment it was first seen is kept
//! here: the runner owns it, next to the latch.

use std::time::Duration;

use tokio::time::Instant;

use super::block::{GsxWait, SERVICE_IDS};
use super::msg::active;
use super::state::GsxState;

/// The same wait back within this long is the one it was.
const GAP: Duration = Duration::from_secs(5);
/// The most the EFB takes.
const MAX: usize = 3;

#[derive(Debug)]
struct Kept {
    wait: GsxWait,
    /// Since when GSX does not say it.
    gone: Option<Instant>,
}

#[derive(Debug, Default)]
pub struct Waits {
    /// In the order they were first seen, so the oldest first.
    kept: Vec<Kept>,
}

impl Waits {
    /// Takes the state of a GSX that runs, after every message. `epoch_ms` is
    /// the time now. The services that wait for something new, for the log.
    pub fn observe(&mut self, st: &GsxState, now: Instant, epoch_ms: u64) -> Vec<&'static str> {
        let waits = |id: &'static str| {
            let of = st.service(id).filter(|s| active(s.state));
            of.into_iter().flat_map(move |s| s.waits.iter().map(move |t| (id, t)))
        };
        let said: Vec<(&'static str, &String)> = SERVICE_IDS.into_iter().flat_map(waits).collect();
        for k in &mut self.kept {
            if !said.iter().any(|(id, t)| *id == k.wait.id && **t == k.wait.t) {
                k.gone.get_or_insert(now);
            }
        }
        self.kept
            .retain(|k| k.gone.is_none_or(|t| now.saturating_duration_since(t) <= GAP));
        let mut new = vec![];
        for (id, t) in said {
            match self.kept.iter_mut().find(|k| k.wait.id == id && k.wait.t == *t) {
                Some(k) => k.gone = None,
                None => {
                    new.push(id);
                    let (id, t) = (id.to_string(), t.clone());
                    let wait = GsxWait { id, t, at: epoch_ms };
                    self.kept.push(Kept { wait, gone: None });
                }
            }
        }
        new
    }

    /// GSX stopped, or its socket dropped: nothing is said any more.
    pub fn pause(&mut self, now: Instant) {
        for k in &mut self.kept {
            k.gone.get_or_insert(now);
        }
    }

    /// MSFS is gone for good, or it is another account.
    pub fn reset(&mut self) {
        self.kept.clear();
    }

    /// What GSX waits for now, the oldest first.
    pub fn now(&self) -> Vec<GsxWait> {
        let said = self.kept.iter().filter(|k| k.gone.is_none());
        said.take(MAX).map(|k| k.wait.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::msg::Msg;
    use super::*;
    use serde_json::{json, Value};

    /// A clock in ms, and the services GSX has.
    struct T {
        w: Waits,
        t0: Instant,
    }

    impl T {
        fn new() -> T {
            T {
                w: Waits::default(),
                t0: Instant::now(),
            }
        }

        fn at(&mut self, ms: u64, services: Value) -> Vec<&'static str> {
            let mut st = GsxState::default();
            match Msg::parse(&json!({"type":"patch","path":"/services","value":services})) {
                Msg::Update(u) => st.apply(u),
                other => panic!("{other:?}"),
            }
            self.w.observe(&st, self.t0 + Duration::from_millis(ms), ms)
        }

        /// Boarding performing, waiting for `texts`.
        fn boards(&mut self, ms: u64, texts: &[&str]) -> Vec<(String, u64)> {
            self.at(ms, json!([svc("Boarding", 5, texts)]));
            self.said()
        }

        fn said(&self) -> Vec<(String, u64)> {
            self.w.now().into_iter().map(|w| (w.t, w.at)).collect()
        }
    }

    fn svc(id: &str, state: u8, texts: &[&str]) -> Value {
        json!({"id":id,"stateRaw":state,"detail":{"waitConditions":texts}})
    }

    fn one(t: &str, at: u64) -> Vec<(String, u64)> {
        vec![(t.to_string(), at)]
    }

    #[test]
    fn a_wait_has_the_moment_it_was_first_seen() {
        let mut t = T::new();
        assert_eq!(t.boards(1_000, &["open 1L"]), one("open 1L", 1_000));
        assert_eq!(t.boards(9_000, &["open 1L"]), one("open 1L", 1_000));
        let mut both = one("open 1L", 1_000);
        both.extend(one("open 2L", 10_000));
        assert_eq!(t.boards(10_000, &["open 2L", "open 1L"]), both, "the oldest first");
        assert_eq!(t.boards(11_000, &["open 2L"]), one("open 2L", 10_000));
        assert!(t.boards(12_000, &[]).is_empty());
    }

    #[test]
    fn a_flicker_of_5_s_at_most_keeps_it() {
        for (gap, at) in [(1, 1_000), (5_000, 1_000), (5_001, 100_000 + 5_001)] {
            let mut t = T::new();
            t.boards(1_000, &["open 1L"]);
            assert!(t.boards(100_000, &[]).is_empty(), "not said, not sent");
            assert_eq!(t.boards(100_000 + gap, &["open 1L"]), one("open 1L", at), "{gap}");
        }
        // Looked at again while it is gone does not make the gap shorter.
        let mut t = T::new();
        t.boards(0, &["a"]);
        for ms in [1_000, 3_000, 6_000] {
            t.boards(ms, &[]);
        }
        assert_eq!(t.boards(6_001, &["a"]), one("a", 6_001));
        // A gap that was over starts the next one anew.
        let mut t = T::new();
        for ms in [0, 4_000, 8_000, 12_000] {
            assert_eq!(t.boards(ms, &["a"]), one("a", 0));
            t.boards(ms + 500, &[]);
        }
    }

    #[test]
    fn the_same_text_of_another_service_is_another_wait() {
        let mut t = T::new();
        t.at(0, json!([svc("Boarding", 5, &["open 1L"])]));
        t.at(
            1_000,
            json!([svc("Catering", 4, &["open 1L"]), svc("Boarding", 5, &["open 1L"])]),
        );
        let got: Vec<_> = t.w.now().into_iter().map(|w| (w.id, w.at)).collect();
        assert_eq!(got, [("Boarding".to_string(), 0), ("Catering".to_string(), 1_000)]);
    }

    #[test]
    fn only_a_service_that_runs_and_the_efb_knows_waits() {
        for state in 0..=7 {
            let mut t = T::new();
            t.at(0, json!([svc("Refueling", state, &["open the panel"])]));
            assert_eq!(!t.said().is_empty(), matches!(state, 4 | 5 | 7), "{state}");
        }
        let mut t = T::new();
        t.at(0, json!([svc("Pushback", 5, &["x"])]));
        assert!(t.said().is_empty());
    }

    #[test]
    fn at_most_three_go_out_and_the_oldest_do() {
        let mut t = T::new();
        t.boards(0, &["a"]);
        t.boards(1, &["a", "b"]);
        t.at(
            2,
            json!([svc("Boarding", 5, &["a", "b"]), svc("Deboarding", 5, &["c", "d"])]),
        );
        let texts: Vec<String> = t.said().into_iter().map(|w| w.0).collect();
        assert_eq!(texts, ["a", "b", "c"]);
        // The one that had no room comes with its own time.
        t.at(
            50,
            json!([svc("Boarding", 5, &["b"]), svc("Deboarding", 5, &["c", "d"])]),
        );
        assert_eq!(t.said().last().unwrap(), &("d".to_string(), 2));
    }

    #[test]
    fn a_dropped_socket_counts_as_a_gap_from_when_it_dropped() {
        for (gap, at) in [(5_000, 0), (5_001, 65_001)] {
            let mut t = T::new();
            t.boards(0, &["a"]);
            t.w.pause(t.t0 + Duration::from_secs(60));
            assert!(t.said().is_empty());
            // The session that ends says so again.
            t.w.pause(t.t0 + Duration::from_secs(61));
            // Its first data may have no services yet.
            t.at(60_000 + 1, json!([]));
            assert_eq!(t.boards(60_000 + gap, &["a"]), one("a", at), "{gap}");
        }
    }

    #[test]
    fn a_new_wait_is_news_and_a_flicker_is_not() {
        let mut t = T::new();
        let b = |texts: &[&str]| json!([svc("Boarding", 5, texts)]);
        assert_eq!(t.at(0, b(&["a"])), ["Boarding"]);
        assert!(t.at(0, b(&["a"])).is_empty());
        assert_eq!(
            t.at(0, b(&["a", "b", "c"])),
            ["Boarding", "Boarding"],
            "in the same moment"
        );
        t.at(100, b(&[]));
        assert!(t.at(200, b(&["a"])).is_empty());
        t.w.reset();
        assert_eq!(t.at(300, b(&["a"])), ["Boarding"]);
        assert_eq!(t.said(), one("a", 300));
    }
}
