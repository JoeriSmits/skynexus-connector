//! GSX's messages (`/message`: "Please set the parking brake"), the one that
//! asks for something. GSX shows it for some seconds, so it goes on for a
//! minute after that. GSX can take it away and show it again at once, and a
//! socket drops and comes back, so the moment it was first seen is kept here:
//! the runner owns it. A message about an invoice asks for nothing.

use std::time::Duration;

use serde_json::Value;
use tokio::time::Instant;

use super::block::GsxMsg;
use super::latch::moved;
use super::msg::{clean, Change};
use super::waits::without_numbers;

/// The most of a text that goes out and into the log.
const TEXT: usize = 100;
/// It goes out this long after GSX showed it.
const AFTER: Duration = Duration::from_secs(60);
/// The same text shown again within this long is the one it was.
const GAP: Duration = Duration::from_secs(5);

/// A message GSX shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub text: String,
    /// It asks the pilot for something.
    pub asks: bool,
}

/// The payload of `/message`: `Some(None)` when GSX shows nothing.
pub fn parse(v: &Value) -> Change<Box<Shown>> {
    if v.is_null() || !v.get("visible")?.as_bool()? {
        return Some(None);
    }
    let all = v.get("text")?.as_str()?.replace(char::is_control, " ");
    let all = all.split_whitespace().collect::<Vec<_>>().join(" ");
    let shown = |text| Box::new(Shown { text, asks: asks(&all) });
    Some(clean(&all, TEXT).map(shown))
}

fn asks(text: &str) -> bool {
    const WORDS: [&str; 5] = ["please", "cannot", "can't", "unable", "must"];
    let t = text.to_lowercase().replace('\u{2019}', "'");
    let bill = t.contains("invoice") || t.contains("receipt");
    !bill && WORDS.iter().any(|w| t.contains(w))
}

#[derive(Debug)]
struct Last {
    msg: GsxMsg,
    /// Since when GSX does not show it, and how long it is the same one when
    /// GSX shows it again.
    gone: Option<(Instant, Duration)>,
}

#[derive(Debug, Default)]
pub struct Messages {
    /// What GSX shows, whether it asks for something or not.
    shown: Option<String>,
    /// The last one that asks for something.
    last: Option<Last>,
    airport: Option<String>,
}

fn same(a: &str, b: &str) -> bool {
    without_numbers(a) == without_numbers(b)
}

impl Messages {
    /// What GSX shows from now on. Its text when that asks for something and
    /// is a new showing, for the log: not again when only a number in it
    /// counts down.
    pub fn observe(&mut self, now_shown: Option<Box<Shown>>, now: Instant, epoch_ms: u64) -> Option<String> {
        let before = std::mem::replace(&mut self.shown, now_shown.as_ref().map(|s| s.text.clone()));
        let asks = now_shown.as_ref().filter(|s| s.asks);
        match (&mut self.last, asks) {
            (Some(l), Some(s)) if same(&l.msg.t, &s.text) && l.is_still(now) => {
                l.msg.t = s.text.clone();
                l.gone = None;
            }
            (_, Some(s)) => {
                let (t, at) = (s.text.clone(), epoch_ms);
                let msg = GsxMsg { t, at };
                self.last = Some(Last { msg, gone: None });
            }
            (Some(l), None) => {
                l.gone.get_or_insert((now, GAP));
            }
            (None, None) => {}
        }
        let text = now_shown.filter(|s| s.asks)?.text;
        before.is_none_or(|b| !same(&b, &text)).then_some(text)
    }

    /// GSX's airport: what was asked for at another one is over.
    pub fn at(&mut self, airport: Option<&str>) {
        if moved(&mut self.airport, airport) {
            self.last = None;
        }
    }

    /// The socket dropped: what GSX shows is not known.
    pub fn pause(&mut self, now: Instant) {
        if let Some(l) = &mut self.last {
            l.gone.get_or_insert((now, AFTER));
        }
    }

    /// GSX stopped.
    pub fn stopped(&mut self) {
        (self.shown, self.last) = (None, None);
    }

    /// MSFS is gone for good, or it is another account.
    pub fn reset(&mut self) {
        *self = Messages::default();
    }

    /// What goes out now.
    pub fn now(&mut self, now: Instant) -> Option<GsxMsg> {
        self.last.take_if(|l| l.over().is_some_and(|t| now >= t));
        self.last.as_ref().map(|l| l.msg.clone())
    }

    /// When it goes if nothing happens.
    pub fn deadline(&self) -> Option<Instant> {
        self.last.as_ref()?.over()
    }
}

impl Last {
    fn over(&self) -> Option<Instant> {
        self.gone.map(|(t, _)| t + AFTER)
    }

    fn is_still(&self, now: Instant) -> bool {
        self.gone.is_none_or(|(t, gap)| now.saturating_duration_since(t) <= gap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shown(text: &str) -> Option<Box<Shown>> {
        parse(&json!({"text":text,"visible":true})).unwrap()
    }

    #[test]
    fn only_a_visible_text_is_shown() {
        assert_eq!(shown("Please wait").unwrap().text, "Please wait");
        for none in [
            json!(null),
            json!({"text":"","visible":false}),
            json!({"text":"Please wait","visible":false}),
            json!({"visible":false}),
            json!({"text":" ","visible":true}),
            json!({"text":"\u{7}","visible":true}),
        ] {
            assert_eq!(parse(&none), Some(None), "{none}");
        }
        for wrong in [
            json!("Please wait"),
            json!(7),
            json!({}),
            json!({"text":"Please wait"}),
            json!({"text":"Please wait","visible":1}),
            json!({"text":"Please wait","visible":null}),
            json!({"text":7,"visible":true}),
            json!({"visible":true}),
        ] {
            assert_eq!(parse(&wrong), None, "{wrong}");
        }
    }

    #[test]
    fn a_text_is_one_line_of_at_most_100() {
        assert_eq!(
            shown(" Please\r\n set\tthe brake ").unwrap().text,
            "Please set the brake"
        );
        assert_eq!(
            shown("Please\u{7}set\u{0} the brake").unwrap().text,
            "Please set the brake"
        );
        for (letter, n) in [("e", 100), ("\u{e9}", 100), ("\u{1F6EB}", 50)] {
            let t = shown(&letter.repeat(5_000)).unwrap().text;
            assert_eq!((t.chars().count(), t.encode_utf16().count()), (n, 100));
        }
        // What it asks for may come after that.
        assert!(shown(&format!("{} please", "e".repeat(500))).unwrap().asks);
    }

    #[test]
    fn what_asks_for_something() {
        for t in [
            "Please set the parking brake",
            "PLEASE!",
            "The bus cannot reach the aircraft",
            "We can't reach the aircraft",
            "We CAN\u{2019}T reach the aircraft",
            "Unable to start the push",
            "You must release the brake",
        ] {
            assert!(shown(t).unwrap().asks, "{t}");
        }
        for t in [
            "Boarding is completed",
            "The bus can reach the aircraft",
            "Invoice from Acme Catering available, please see the menu",
            "Please print the RECEIPT",
            "The invoices cannot be printed",
        ] {
            assert!(!shown(t).unwrap().asks, "{t}");
        }
    }

    struct T {
        m: Messages,
        t0: Instant,
    }

    impl T {
        fn new() -> T {
            let t0 = Instant::now();
            let m = Messages::default();
            T { m, t0 }
        }

        fn at(&self, ms: u64) -> Instant {
            self.t0 + Duration::from_millis(ms)
        }

        /// GSX shows `text`, or nothing; what the log says.
        fn see(&mut self, ms: u64, text: &str) -> Option<String> {
            let s = parse(&json!({"text":text,"visible":!text.is_empty()})).unwrap();
            let now = self.at(ms);
            self.m.observe(s, now, ms)
        }

        fn now(&mut self, ms: u64) -> Option<(String, u64)> {
            let now = self.at(ms);
            self.m.now(now).map(|m| (m.t, m.at))
        }
    }

    fn of(t: &str, at: u64) -> Option<(String, u64)> {
        Some((t.to_string(), at))
    }

    #[test]
    fn it_goes_out_while_it_shows_and_a_minute_after() {
        let mut t = T::new();
        t.see(1_000, "Please wait");
        assert_eq!(t.now(1_000), of("Please wait", 1_000));
        assert_eq!(t.m.deadline(), None);
        assert_eq!(t.now(600_000), of("Please wait", 1_000));
        t.see(600_000, "");
        t.see(630_000, "");
        assert_eq!(t.m.deadline(), Some(t.at(660_000)));
        assert_eq!(t.now(659_999), of("Please wait", 1_000));
        assert_eq!(t.now(660_000), None);
        assert_eq!(t.m.deadline(), None);
        assert_eq!(t.now(1_000), None, "gone is gone");
    }

    #[test]
    fn the_next_one_takes_its_place_and_another_text_does_not() {
        let mut t = T::new();
        t.see(1_000, "Please wait");
        t.see(2_000, "Boarding is completed");
        assert_eq!(t.now(2_000), of("Please wait", 1_000));
        assert_eq!(t.m.deadline(), Some(t.at(62_000)), "it is not shown any more");
        t.see(3_000, "Unable to push");
        assert_eq!(t.now(3_000), of("Unable to push", 3_000));
        assert_eq!(t.m.deadline(), None);
        let mut t = T::new();
        t.see(1_000, "Boarding is completed");
        assert_eq!(t.now(1_000), None);
    }

    #[test]
    fn shown_again_within_5_s_it_is_the_same_one() {
        for (gap, at) in [(1, 1_000), (5_000, 1_000), (5_001, 15_001)] {
            let mut t = T::new();
            t.see(1_000, "Please wait");
            t.see(10_000, "");
            t.see(10_000 + gap, "Please wait");
            assert_eq!(t.now(20_000), of("Please wait", at), "{gap}");
            assert_eq!(t.m.deadline(), None);
        }
        // With the numbers it has now, also while it shows.
        let mut t = T::new();
        for s in 0..9u64 {
            let text = format!("Please wait {} s", 9 - s);
            let log = t.see(s * 1_000, &text);
            assert_eq!(log.is_some(), s == 0, "one line in the log");
            assert_eq!(t.now(s * 1_000), of(&text, 0));
        }
        t.see(60_000, "Please wait for the bus");
        assert_eq!(t.now(60_000), of("Please wait for the bus", 60_000));
    }

    #[test]
    fn over_a_dropped_socket_it_keeps_its_time() {
        for (gap, at) in [(5_001, 1_000), (60_000, 1_000), (60_001, 100_000 + 60_001)] {
            let mut t = T::new();
            t.see(1_000, "Please wait");
            let now = t.at(100_000);
            t.m.pause(now);
            // Said again by the session that ends, and by the next one.
            let now = t.at(101_000);
            t.m.pause(now);
            assert_eq!(t.m.deadline(), Some(t.at(160_000)));
            assert_eq!(t.see(100_000 + gap, "Please wait"), None, "the same showing");
            assert_eq!(t.now(200_000), of("Please wait", at), "{gap}");
        }
        // One that GSX took away before the drop did not come back by it.
        let mut t = T::new();
        t.see(1_000, "Please wait");
        t.see(2_000, "");
        let now = t.at(3_000);
        t.m.pause(now);
        t.see(20_000, "Please wait");
        assert_eq!(t.now(20_000), of("Please wait", 20_000));
    }

    #[test]
    fn it_goes_with_gsx_and_with_another_airport() {
        let mut t = T::new();
        t.see(1_000, "Please wait");
        t.m.stopped();
        assert_eq!(t.now(1_001), None);
        assert!(t.see(1_002, "Please wait").is_some(), "another showing");
        assert_eq!(t.now(1_002), of("Please wait", 1_002));
        // The first airport, none and the same one are no other airport.
        for apt in [None, Some("XAAA"), None, Some("XAAA"), Some(" XAAA ")] {
            t.m.at(apt);
            assert_eq!(t.now(1_003), of("Please wait", 1_002), "{apt:?}");
        }
        t.m.at(Some("XBBB"));
        assert_eq!(t.now(1_004), None);
        t.see(1_005, "Please wait");
        t.m.reset();
        assert_eq!(t.now(1_006), None);
        t.see(1_007, "Please wait");
        t.m.at(Some("XCCC"));
        assert_eq!(t.now(1_008), of("Please wait", 1_007), "the first airport again");
    }

    #[test]
    fn a_text_that_asks_for_something_is_in_the_log_once_per_showing() {
        let mut t = T::new();
        let line = |t: &str| Some(t.to_string());
        assert_eq!(t.see(0, ""), None);
        assert_eq!(t.see(1, "Boarding is completed"), None);
        assert_eq!(t.see(2, "Please wait"), line("Please wait"));
        assert_eq!(t.see(3, "Please wait"), None);
        assert_eq!(t.see(4, ""), None);
        assert_eq!(t.see(5, "Please wait"), line("Please wait"));
        assert_eq!(t.see(6, "Please see your invoice"), None);
        assert_eq!(t.see(7, "Please wait"), line("Please wait"));
    }
}
