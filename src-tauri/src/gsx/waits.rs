//! What GSX waits for the pilot to do (`waitConditions`: "open the nose hold"),
//! and since when. GSX drops such a text for a moment and gives it again, and
//! a socket drops and comes back, so the moment it was first seen is kept
//! here: the runner owns it, next to the latch. A text that counts down is one
//! wait, with its words of now.

use std::time::Duration;

use tokio::time::Instant;

use super::block::{GsxWait, SERVICE_IDS};
use super::msg::active;
use super::state::GsxState;

/// The same wait back within this long is the one it was.
const GAP: Duration = Duration::from_secs(5);
/// The most the EFB takes.
const MAX: usize = 3;

/// News of a wait, for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Said {
    New {
        id: &'static str,
        t: String,
    },
    /// It is over; `secs` is how long it stood.
    Over {
        id: &'static str,
        secs: u64,
    },
}

#[derive(Debug)]
struct Kept {
    id: &'static str,
    wait: GsxWait,
    since: Instant,
    /// Since when GSX does not say it.
    gone: Option<Instant>,
}

/// The text without its numbers. The name of a door ("1L") is no number:
/// the next door is another wait.
pub(super) fn without_numbers(t: &str) -> String {
    let word = |w: &str| {
        let number = w.contains(|c: char| c.is_ascii_digit()) && !w.contains(char::is_uppercase);
        let letter = |c: &char| !number || c.is_alphabetic();
        w.chars().filter(letter).collect::<String>()
    };
    let words = t.split_whitespace().map(word).filter(|w| !w.is_empty());
    words.collect::<Vec<_>>().join(" ")
}

#[derive(Debug, Default)]
pub struct Waits {
    /// In the order they were first seen, so the oldest first.
    kept: Vec<Kept>,
}

impl Waits {
    /// Takes the state of a GSX that runs, after every message. `epoch_ms` is
    /// the time now.
    pub fn observe(&mut self, st: &GsxState, now: Instant, epoch_ms: u64) -> Vec<Said> {
        let waits = |id: &'static str| {
            let of = st.service(id).filter(|s| active(s.state) || s.state == 6);
            of.into_iter().flat_map(move |s| s.waits.iter().map(move |t| (id, t)))
        };
        let said: Vec<(&'static str, &String)> = SERVICE_IDS.into_iter().flat_map(waits).collect();
        let mut news = vec![];
        self.kept.retain(|k| {
            let Some(gone) = k.gone.filter(|t| now.saturating_duration_since(*t) > GAP) else {
                return true;
            };
            let secs = (gone.saturating_duration_since(k.since).as_millis() as u64 + 500) / 1_000;
            news.push(Said::Over { id: k.id, secs });
            false
        });
        // Which of `said` each kept one is, the same text before one that
        // differs in its numbers only.
        let mut is: Vec<Option<usize>> = vec![None; self.kept.len()];
        let mut left: Vec<usize> = (0..said.len()).collect();
        for exact in [true, false] {
            left.retain(|n| {
                let (id, t) = said[*n];
                let same = |k: &Kept| {
                    k.id == id && (k.wait.t == *t || !exact && without_numbers(&k.wait.t) == without_numbers(t))
                };
                let at = (0..is.len()).find(|i| is[*i].is_none() && same(&self.kept[*i]));
                at.inspect(|i| is[*i] = Some(*n)).is_none()
            });
        }
        for (k, n) in self.kept.iter_mut().zip(is) {
            match n {
                Some(n) => {
                    k.gone = None;
                    k.wait.t = said[n].1.clone();
                }
                None => {
                    k.gone.get_or_insert(now);
                }
            }
        }
        for (id, t) in left.into_iter().map(|n| said[n]) {
            news.push(Said::New { id, t: t.clone() });
            let wait = GsxWait {
                id: id.to_string(),
                t: t.clone(),
                at: epoch_ms,
            };
            self.kept.push(Kept {
                id,
                wait,
                since: now,
                gone: None,
            });
        }
        news
    }

    /// When a wait that GSX does not say any more is over, with no message.
    pub fn deadline(&self) -> Option<Instant> {
        let gone = self.kept.iter().filter_map(|k| k.gone).min()?;
        Some(gone + GAP + Duration::from_millis(1))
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
        news: Vec<Said>,
    }

    impl T {
        fn new() -> T {
            T {
                w: Waits::default(),
                t0: Instant::now(),
                news: vec![],
            }
        }

        fn at(&mut self, ms: u64, services: Value) -> Vec<&'static str> {
            let mut st = GsxState::default();
            match Msg::parse(&json!({"type":"patch","path":"/services","value":services})) {
                Msg::Update(u) => st.apply(u),
                other => panic!("{other:?}"),
            }
            let news = self.w.observe(&st, self.t0 + Duration::from_millis(ms), ms);
            let new = news.iter().filter_map(|n| match n {
                Said::New { id, .. } => Some(*id),
                Said::Over { .. } => None,
            });
            let ids = new.collect();
            self.news.extend(news);
            ids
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
    fn a_countdown_is_one_wait_with_its_words_of_now() {
        let texts = [
            "hold on for 30 s",
            "hold on for 29 s",
            "hold on for 9s",
            "hold on for 0:08 s",
        ];
        for pair in texts.windows(2) {
            let mut t = T::new();
            t.boards(1_000, &[pair[0]]);
            assert_eq!(t.boards(9_000, &[pair[1]]), one(pair[1], 1_000), "{pair:?}");
        }
        let mut t = T::new();
        for s in (0..60u64).rev() {
            let text = format!("hold on for {s} s");
            let new = t.at((60 - s) * 1_000, json!([svc("Boarding", 5, &[&text])]));
            assert_eq!(new.len(), usize::from(s == 59), "one line in the log");
            assert_eq!(t.said(), one(&text, 1_000));
            assert_eq!(t.w.kept.len(), 1);
        }
        // Also over a flicker of 5 s at most.
        t.boards(61_000, &[]);
        assert_eq!(t.boards(66_000, &["hold on for 44 s"]), one("hold on for 44 s", 1_000));
        t.boards(67_000, &[]);
        assert_eq!(t.boards(72_001, &["hold on for 40 s"]), one("hold on for 40 s", 72_001));
    }

    #[test]
    fn another_door_is_another_wait_and_two_that_count_are_two() {
        let mut t = T::new();
        t.boards(1_000, &["open 1L"]);
        assert_eq!(t.boards(2_000, &["open 2L"]), one("open 2L", 2_000));
        assert_eq!(t.boards(3_000, &["open 2R"]), one("open 2R", 3_000));
        let ats = |w: Vec<(String, u64)>| w.into_iter().map(|w| w.1).collect::<Vec<_>>();
        let mut t = T::new();
        assert_eq!(ats(t.boards(1_000, &["trip 1", "trip 2"])), [1_000, 1_000]);
        // The same text is the same one, whatever else counts.
        let got = t.boards(2_000, &["trip 3", "trip 2"]);
        assert_eq!(got, [("trip 3".to_string(), 1_000), ("trip 2".to_string(), 1_000)]);
        let got = t.boards(3_000, &["trip 2", "trip 4", "trip 5"]);
        assert_eq!(ats(got), [1_000, 1_000, 3_000], "a third one");
        let mut t = T::new();
        t.boards(1_000, &["trip 1"]);
        t.boards(2_000, &["trip 1", "trip 2"]);
        assert_eq!(t.boards(3_000, &["trip 2"]), one("trip 2", 2_000), "not the older one");
        // Of another service it is another one.
        t.at(4_000, json!([svc("Catering", 5, &["trip 6"])]));
        assert_eq!(ats(t.said()), [4_000]);
    }

    #[test]
    fn only_a_service_that_runs_and_the_efb_knows_waits() {
        for state in 0..=7 {
            let mut t = T::new();
            t.at(0, json!([svc("Refueling", state, &["open the panel"])]));
            // 6 too: Boarding can stand in completed over a door.
            assert_eq!(!t.said().is_empty(), matches!(state, 4..=7), "{state}");
        }
        let mut t = T::new();
        t.at(0, json!([svc("Pushback", 5, &["x"])]));
        assert!(t.said().is_empty());
        let mut t = T::new();
        t.boards(0, &["open 1L"]);
        t.at(60_000, json!([svc("Boarding", 6, &["open 1L"])]));
        assert_eq!(
            t.said(),
            one("open 1L", 0),
            "from performing to completed it is one wait"
        );
        t.at(61_000, json!([svc("Boarding", 6, &[])]));
        assert!(t.said().is_empty(), "completed without one");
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

    #[test]
    fn what_a_wait_says_and_how_long_it_stood_is_news() {
        let mut t = T::new();
        let new = |text: &str| Said::New {
            id: "Boarding",
            t: text.into(),
        };
        let over = |secs| Said::Over { id: "Boarding", secs };
        t.boards(1_000, &["open 1L"]);
        assert_eq!(t.news, [new("open 1L")]);
        assert_eq!(t.w.deadline(), None, "it stands");
        // A flicker is no end, and the time without it is not over yet.
        t.boards(20_000, &[]);
        assert_eq!(t.w.deadline(), Some(t.t0 + Duration::from_millis(25_001)));
        t.boards(25_000, &["open 1L"]);
        assert_eq!(t.w.deadline(), None);
        t.boards(42_400, &["open 2L"]);
        t.boards(47_400, &["open 2L"]);
        assert_eq!(t.news, [new("open 1L"), new("open 2L")]);
        // It stood until GSX last said it, and only once.
        t.boards(47_401, &["open 2L"]);
        t.boards(60_000, &["open 2L"]);
        assert_eq!(t.news[2..], [over(41)]);
        // As long as it was, rounded, and from a drop of the socket on it stood.
        t.w.pause(t.t0 + Duration::from_millis(60_900));
        assert_eq!(t.w.deadline(), Some(t.t0 + Duration::from_millis(65_901)));
        t.boards(70_000, &[]);
        assert_eq!(t.news[3..], [over(19)]);
        assert_eq!(t.w.deadline(), None);
        // Of two the one that went first.
        let mut two = T::new();
        two.boards(0, &["open 1L", "open 2L"]);
        two.boards(1_000, &["open 2L"]);
        two.boards(3_000, &[]);
        assert_eq!(two.w.deadline(), Some(two.t0 + Duration::from_millis(6_001)));
        // Forgotten is no news.
        t.boards(80_000, &["open 1L"]);
        t.w.reset();
        t.boards(90_000, &[]);
        assert_eq!(t.news.len(), 5);
    }
}
