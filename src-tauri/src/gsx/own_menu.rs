//! Whether the GSX menu that is shown is still the one the gate test opened.
//! GSX draws its menu anew now and then: `menuShown` goes false, the menu
//! empty, and both are back in a moment. And another menu, a question, can
//! take its place without `menuShown` ever going false. So what counts is
//! what the menu says: it is ours as long as it has the title and the entries
//! it had right after the test opened it, and was never away for longer than
//! a redraw takes. Whatever is not known makes it not ours.

use std::time::Duration;

use serde_json::Value;
use tokio::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MenuTimes {
    /// `menuShown` may be false, or the menu empty, for so long. And so long
    /// it must be as it was before anything is sent: what it says comes a
    /// little after `menuShown`.
    pub redraw: Duration,
    /// After the first text of the menu, how long it may still change.
    pub freeze: Duration,
    /// How long after it was opened the first text comes.
    pub text: Duration,
}

/// The title and the entries.
type Text = (String, Vec<String>);

#[derive(Debug, Clone, PartialEq)]
pub struct OwnMenu {
    t: MenuTimes,
    opened: Instant,
    /// Its text, and when the first one came.
    own: Option<(Text, Instant)>,
    shown: bool,
    /// It is shown now, or was before.
    seen: bool,
    /// Since when it is not shown, or shown without its text.
    away: Option<Instant>,
    blank: Option<Instant>,
    /// The last time one of these changed.
    moved: Instant,
    lost: bool,
}

/// None when it is not a menu that can be read; an empty one has no entries.
fn text(v: &Value) -> Option<Text> {
    let title = v.get("title")?.as_str()?.to_string();
    let entry = |e: &Value| e.as_str().map(str::to_string);
    let entries: Option<Vec<String>> = v.get("entries")?.as_array()?.iter().map(entry).collect();
    Some((title, entries?))
}

impl OwnMenu {
    pub fn opened(now: Instant, t: MenuTimes) -> OwnMenu {
        OwnMenu {
            t,
            opened: now,
            own: None,
            shown: false,
            seen: false,
            away: None,
            blank: None,
            moved: now,
            lost: false,
        }
    }

    pub fn message(&mut self, v: &Value, now: Instant) {
        self.look(now);
        let of = |k: &str| v.get(k).and_then(Value::as_str);
        match (of("type"), of("path")) {
            (Some("patch"), Some("/menuShown")) => self.on_shown(&v["value"], now),
            (Some("patch"), Some("/menu")) => self.on_menu(&v["value"], now),
            (Some("snapshot"), _) => {
                if let Some(v) = v.get("menuShown") {
                    self.on_shown(v, now);
                }
                if let Some(v) = v.get("menu") {
                    self.on_menu(v, now);
                }
            }
            (Some("hello"), _) => self.lost = true,
            (Some("event"), _) if v["topic"] == "engine" && v["gsxRunning"] == false => self.lost = true,
            _ => {}
        }
    }

    fn on_shown(&mut self, v: &Value, now: Instant) {
        match v.as_bool() {
            Some(true) if !self.shown => {
                (self.shown, self.seen, self.away, self.moved) = (true, true, None, now);
                // Its text is given the time anew.
                self.blank = self.blank.map(|_| now);
            }
            Some(false) if self.shown => {
                (self.shown, self.away, self.moved) = (false, Some(now), now);
            }
            Some(_) => {}
            None => self.lost = true,
        }
    }

    fn on_menu(&mut self, v: &Value, now: Instant) {
        let Some(text) = text(v) else {
            self.lost = true;
            return;
        };
        if text.1.is_empty() {
            if self.own.is_some() && self.blank.is_none() {
                (self.blank, self.moved) = (Some(now), now);
            }
            return;
        }
        match &mut self.own {
            None => (self.own, self.moved) = (Some((text, now)), now),
            Some((own, _)) if *own == text => {
                if self.blank.take().is_some() {
                    self.moved = now;
                }
            }
            Some((own, first)) if now.saturating_duration_since(*first) < self.t.freeze => {
                (*own, self.blank, self.moved) = (text, None, now);
            }
            Some(_) => self.lost = true,
        }
    }

    /// What the time alone decides.
    fn look(&mut self, now: Instant) {
        let over = |t: Option<Instant>, d| t.is_some_and(|t: Instant| now.saturating_duration_since(t) > d);
        let waits = !self.seen || self.own.is_none();
        self.lost |= over(self.away, self.t.redraw)
            || (self.shown && over(self.blank, self.t.redraw))
            || (waits && over(Some(self.opened), self.t.text));
    }

    pub fn lost(&mut self, now: Instant) -> bool {
        self.look(now);
        self.lost
    }

    /// It is shown, with its own text, and nothing moved for a while.
    pub fn settled(&mut self, now: Instant) -> bool {
        let quiet = now.saturating_duration_since(self.moved) >= self.t.redraw;
        !self.lost(now) && self.shown && self.own.is_some() && self.blank.is_none() && quiet
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const T: MenuTimes = MenuTimes {
        redraw: Duration::from_millis(300),
        freeze: Duration::from_millis(100),
        text: Duration::from_millis(2_000),
    };

    fn shown(v: Value) -> Value {
        json!({"type":"patch","path":"/menuShown","value":v})
    }

    fn menu(title: &str, entries: &[&str]) -> Value {
        json!({"type":"patch","path":"/menu","value":{"title":title,"subtitle":"x","entries":entries}})
    }

    fn own() -> Value {
        menu("Services", &["Boarding", "Catering"])
    }

    fn blank() -> Value {
        menu("", &[])
    }

    /// What it is at `at` ms, after these messages: lost, settled or neither.
    fn after(messages: &[(u64, Value)], at: u64) -> &'static str {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut m = OwnMenu::opened(t0, T);
        for (t, v) in messages {
            m.message(v, ms(*t));
        }
        match (m.lost(ms(at)), m.settled(ms(at))) {
            (true, false) => "lost",
            (false, true) => "settled",
            (false, false) => "waits",
            both => panic!("{both:?}"),
        }
    }

    /// Opened and as it was at 1000 ms, then these, so many ms after that.
    fn then(more: &[(u64, Value)], at: u64) -> &'static str {
        let mut all = vec![(5, shown(json!(true))), (6, own())];
        all.extend(more.iter().map(|(t, v)| (1_000 + t, v.clone())));
        after(&all, 1_000 + at)
    }

    #[test]
    fn it_is_ours_once_it_is_shown_with_a_text_that_stays() {
        let open = [(5, shown(json!(true))), (6, own())];
        assert_eq!(after(&open, 7), "waits");
        assert_eq!(after(&open, 105), "waits");
        assert_eq!(after(&open, 310), "settled");
        assert_eq!(after(&open, 60_000), "settled");
        // The text first, or an other one for a moment right at the start.
        assert_eq!(after(&[(3, own()), (40, shown(json!(true)))], 345), "settled");
        let first = [(5, shown(json!(true))), (6, menu("Airport", &["a"])), (50, own())];
        assert_eq!(after(&first, 360), "settled");
        let late = [
            (5, shown(json!(true))),
            (6, own()),
            (120, menu("Follow?", &["Yes", "No"])),
        ];
        assert_eq!(after(&late, 500), "lost");
        // Never shown, or never a text.
        assert_eq!(after(&[(6, own())], 1_000), "waits");
        assert_eq!(after(&[(6, own())], 2_100), "lost");
        assert_eq!(after(&[(5, shown(json!(true)))], 1_000), "waits");
        assert_eq!(after(&[(5, shown(json!(true)))], 2_100), "lost");
        assert_eq!(after(&[(5, shown(json!(true))), (2_100, own())], 2_500), "lost");
    }

    #[test]
    fn a_redraw_is_still_ours() {
        // As GSX does it: false, empty, true, the same text.
        let redraw = [
            (0, shown(json!(false))),
            (8, blank()),
            (8, shown(json!(true))),
            (61, own()),
        ];
        assert_eq!(then(&redraw[..1], 7), "waits");
        assert_eq!(then(&redraw[..3], 60), "waits");
        assert_eq!(then(&redraw, 100), "waits");
        assert_eq!(then(&redraw, 370), "settled");
        // Without a word about the menu: it is what it was.
        assert_eq!(
            then(&[(0, shown(json!(false))), (60, shown(json!(true)))], 365),
            "settled"
        );
        // The longest there is, and the subtitle does not count.
        let mut other = own();
        other["value"]["subtitle"] = json!("y");
        let long = [
            (0, shown(json!(false))),
            (1, blank()),
            (299, shown(json!(true))),
            (340, other),
        ];
        assert_eq!(then(&long, 650), "settled");
        // Often.
        let many: Vec<_> = (0..20)
            .flat_map(|n| redraw.clone().map(|(t, v)| (t + n * 450, v)))
            .collect();
        assert_eq!(then(&many, 19 * 450 + 370), "settled");
        // The menu goes empty and comes back, shown all the time.
        assert_eq!(then(&[(0, blank()), (40, own())], 350), "settled");
        assert_eq!(then(&[(0, blank())], 300), "waits");
    }

    #[test]
    fn anything_else_is_not_ours() {
        let (no, yes) = (|| shown(json!(false)), || shown(json!(true)));
        let cases: Vec<(&str, Vec<(u64, Value)>)> = vec![
            ("away too long", vec![(0, no()), (301, yes()), (302, own())]),
            ("away for good", vec![(0, no())]),
            (
                "another title",
                vec![
                    (0, no()),
                    (8, blank()),
                    (9, yes()),
                    (10, menu("Follow?", &["Boarding", "Catering"])),
                ],
            ),
            (
                "other entries",
                vec![(0, no()), (9, yes()), (10, menu("Services", &["Boarding"]))],
            ),
            (
                "another order",
                vec![(0, no()), (9, yes()), (10, menu("Services", &["Catering", "Boarding"]))],
            ),
            ("empty when it is back", vec![(0, no()), (8, blank()), (9, yes())]),
            ("empty for long", vec![(0, blank()), (301, own())]),
            ("a question without a false", vec![(0, menu("Follow?", &["Yes", "No"]))]),
            (
                "another and back",
                vec![(0, menu("Follow?", &["Yes", "No"])), (20, own())],
            ),
            (
                "another while it is away",
                vec![(0, no()), (5, menu("Follow?", &["Yes"])), (9, yes()), (10, own())],
            ),
            ("not known", vec![(0, shown(json!(null)))]),
            ("not a flag", vec![(0, shown(json!("true")))]),
            (
                "a menu that is gone",
                vec![(0, json!({"type":"patch","path":"/menu","value":null}))],
            ),
            (
                "a menu without entries",
                vec![(0, json!({"type":"patch","path":"/menu","value":{"title":"Services"}}))],
            ),
            (
                "entries that are no text",
                vec![(
                    0,
                    json!({"type":"patch","path":"/menu","value":{"title":"Services","entries":[1]}}),
                )],
            ),
            ("a hello", vec![(0, json!({"type":"hello"}))]),
            (
                "GSX stops",
                vec![(0, json!({"type":"event","topic":"engine","gsxRunning":false}))],
            ),
            (
                "a snapshot",
                vec![(
                    0,
                    json!({"type":"snapshot","menuShown":true,"menu":{"title":"Follow?","entries":["Yes"]}}),
                )],
            ),
        ];
        for (what, more) in cases {
            for at in [400, 800, 5_000] {
                assert_eq!(then(&more, at), "lost", "{what} at {at}");
            }
        }
        // A snapshot of the same changes nothing.
        let same = json!({"type":"snapshot","menuShown":true,"menu":own()["value"]});
        assert_eq!(then(&[(0, same)], 400), "settled");
        let other = json!({"type":"patch","path":"/services","value":[]});
        assert_eq!(then(&[(0, other)], 1), "settled");
        let runs = json!({"type":"event","topic":"engine","gsxRunning":true});
        assert_eq!(then(&[(0, runs)], 1), "settled");
    }
}
