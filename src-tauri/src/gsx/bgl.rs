//! The BGL names of an airport's gates, as its GSX profile says them.
//! `handlerData.airport.customizedParkings` is `{group: {number: [{group,
//! template}, ..]}}`: the key is the BGL parking name of the sim (12 to 37 are
//! "Gate A" to "Gate Z") and the number behind it, and the template is what
//! GSX calls that gate, its `uiName`, with `#` for the number and `§` for the
//! suffix letter, if it has one. Without a `|` it is only the name behind the
//! area. Under "None" is the rule for every number of the group that has no
//! entry of its own. GSX finds a gate by its BGL name first but does not say
//! it, and a profile may call it anything: "Gate K 35" can be the pilot's
//! "Gate 35", and "Gate L 35" his "Gate K35".
//!
//! The templates are the profile's text: compared with the names of the
//! airport's parkings, never looked into. One that gives none of them (or is
//! made by a function, which arrives as its type's name) is not understood.
//! Such an entry may be of its letter and number, whatever it is called, and
//! such a rule of any number of its letter. That holds back derived names
//! only; a name GSX itself has for a gate is held back only when the list
//! gives it to another.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::commands::may_have_number;
use super::msg::Parking;

/// More than this is no profile; then nothing is known of any gate.
const ENTRIES_MAX: usize = 2_000;
const TEMPLATE_MAX: usize = 200;
/// The sim's number of "Gate A".
const GATE_A: u64 = 12;
const GATE_Z: u64 = 37;
const RULE: &str = "None";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BglList {
    /// What each of the airport's parkings can be.
    found: Vec<Found>,
    /// Letters and numbers that have an entry.
    taken: HashSet<(char, u32)>,
    /// Letters of which an entry is not understood.
    vague: Vec<char>,
    /// Letters of which the rule is not understood.
    vague_rules: Vec<char>,
    /// An entry, or all of it, may be of any letter.
    any: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Found {
    of: Vec<Bgl>,
    /// It can also be one of which the number is not known.
    unclear: bool,
}

/// A gate in the sim: its name, its number and its suffix letter.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Bgl {
    group: u64,
    number: u32,
    suffix: Option<char>,
}

impl Bgl {
    /// Its BGL name; with a suffix letter that letter may stand apart. The
    /// other groups (gates by compass, none) are not looked at.
    fn names(&self) -> Vec<String> {
        let n = self.number;
        let name = match (letter(self.group), self.group) {
            (Some(l), _) => format!("Gate {l} {n}"),
            (_, 1) => format!("Parking {n}"),
            (_, 10) => format!("Gate {n}"),
            (_, 11) => format!("Dock {n}"),
            _ => return vec![],
        };
        match self.suffix {
            Some(s) => vec![format!("{name}{s}"), format!("{name} {s}")],
            None => vec![name],
        }
    }

    fn is(&self, l: char, number: u32) -> bool {
        letter(self.group) == Some(l) && self.number == number
    }
}

/// The letter of a group of gates that have one.
fn letter(group: u64) -> Option<char> {
    let i = group.checked_sub(GATE_A)?;
    Some(char::from(b'A' + u8::try_from(i).ok()?))
}

/// A number written as one.
fn plain(key: &str) -> Option<u64> {
    key.parse().ok().filter(|n: &u64| n.to_string() == key)
}

fn number(key: &str) -> Option<u32> {
    plain(key).and_then(|n| u32::try_from(n).ok())
}

/// Single-spaced, and without spaces around the bars.
fn normal(s: &str) -> String {
    let part = |p: &str| p.split_whitespace().collect::<Vec<_>>().join(" ");
    s.split('|').map(part).collect::<Vec<_>>().join("|")
}

/// No entry: there is nothing in it.
fn nothing(v: &Value) -> bool {
    v.is_null() || v.as_array().is_some_and(Vec::is_empty)
}

/// The template of an entry or a rule.
struct Template(String);

impl Template {
    fn of(entry: &Value) -> Option<Template> {
        let t = entry.as_array()?.iter().find_map(|e| e.get("template"))?.as_str()?;
        let fits = t.len() <= TEMPLATE_MAX && ['#', '§'].iter().all(|c| t.matches(*c).count() <= 1);
        (fits && !t.trim().is_empty()).then(|| Template(t.to_string()))
    }

    /// What it gives without a suffix letter, and with each if it shows it.
    fn suffixes(&self) -> Vec<(Option<char>, String)> {
        let with = ('A'..='Z').map(Some).filter(|_| self.0.contains('§'));
        let give = |s: Option<char>| (s, normal(&self.0.replace('§', &s.map_or(String::new(), String::from))));
        [None].into_iter().chain(with).map(give).collect()
    }
}

/// The names of a parking a template can give: the whole one, and for a
/// template without an area what stands behind it.
struct Names {
    whole: String,
    short: String,
}

impl Names {
    fn of(p: &Parking) -> Option<Names> {
        let whole = normal(p.name.as_deref()?);
        let short = whole.rsplit('|').next().unwrap_or_default().to_string();
        Some(Names { whole, short })
    }

    fn like(&self, template: &str) -> &str {
        if template.contains('|') {
            &self.whole
        } else {
            &self.short
        }
    }
}

/// What the list says of a parking's BGL name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Says {
    /// It is this, in these forms.
    Names(Vec<String>),
    /// It can be more than one, or it has no letter.
    Unclear,
    Nothing,
}

impl BglList {
    /// What the list `v` says of these parkings; of none when the airport has
    /// no profile.
    pub fn parse(v: Option<&Value>, parkings: &[Parking]) -> BglList {
        let mut out = BglList::default();
        let Some(v) = v.filter(|v| !nothing(v)) else { return out };
        let mut all = All::default();
        let Some(groups) = v.as_object() else {
            out.any = true;
            return out;
        };
        for (group, entries) in groups {
            match plain(group).filter(|g| *g <= GATE_Z) {
                Some(g) => out.group(g, entries, &mut all),
                None => out.any = true,
            }
            if all.entries.len() > ENTRIES_MAX {
                return BglList {
                    any: true,
                    ..BglList::default()
                };
            }
        }
        out.find(&all, parkings);
        out
    }

    fn group(&mut self, group: u64, entries: &Value, all: &mut All) {
        let of = letter(group);
        let Some(numbers) = entries.as_object() else {
            if !nothing(entries) {
                self.vague.extend(of);
            }
            return;
        };
        for (key, entry) in numbers.iter().filter(|(_, e)| !nothing(e)) {
            let template = Template::of(entry);
            if key == RULE {
                all.rules.push((group, template));
                continue;
            }
            let Some(number) = number(key) else {
                self.vague.extend(of);
                continue;
            };
            self.taken.extend(of.map(|l| (l, number)));
            all.entries.insert((group, number), template);
        }
    }

    /// Finds out which of them each parking can be.
    fn find(&mut self, all: &All, parkings: &[Parking]) {
        let given = all.given();
        let mut understood = vec![false; all.rules.len()];
        for p in parkings {
            let mut found = Found::default();
            if let Some(names) = Names::of(p) {
                // Only a template with an area gives a name with one.
                let texts = HashSet::from([&names.whole, &names.short]);
                let of = texts.into_iter().filter_map(|n| given.get(n));
                found.of.extend(of.flatten().cloned());
                for (i, (group, t)) in all.rules.iter().enumerate() {
                    let before = found.clone();
                    for (suffix, text) in t.iter().flat_map(Template::suffixes) {
                        let name = names.like(&text);
                        let Some((pre, post)) = text.split_once('#') else {
                            found.unclear |= name == text;
                            continue;
                        };
                        let n = name.strip_prefix(pre).and_then(|n| n.strip_suffix(post));
                        let Some(number) = n.and_then(number) else { continue };
                        if !all.entries.contains_key(&(*group, number)) {
                            let group = *group;
                            found.of.push(Bgl { group, number, suffix });
                        }
                    }
                    understood[i] |= found != before;
                }
            }
            self.found.push(found);
        }
        let rules = all.rules.iter().zip(understood);
        let not = rules.filter(|(_, understood)| !understood);
        self.vague_rules
            .extend(not.filter_map(|((group, _), _)| letter(*group)));
    }

    /// Of the parking with this index.
    pub fn of(&self, i: usize) -> Says {
        match self.found.get(i) {
            None => Says::Nothing,
            Some(f) => match &f.of[..] {
                [] if !f.unclear => Says::Nothing,
                [b] if !f.unclear && letter(b.group).is_some() => Says::Names(b.names()),
                _ => Says::Unclear,
            },
        }
    }

    /// Whether a gate with this letter and number may be another one than the
    /// parking with this index: by the list, or because the list is not
    /// understood and the other may have that number.
    pub fn may_be_another(&self, letters: &str, number: &str, i: usize, all: &[Parking]) -> bool {
        let mut chars = letters.chars();
        let one = chars.next().filter(|_| chars.next().is_none());
        let (Some(l), Ok(n)) = (one.map(|c| c.to_ascii_uppercase()), number.parse()) else {
            return self.any;
        };
        let others = || self.found.iter().enumerate().filter(|(j, _)| *j != i);
        let is = |(_, f): (usize, &Found)| f.of.iter().any(|b| b.is(l, n));
        let known = |f: &Found| f.of.len() == 1 && !f.unclear;
        let may = |(j, f): (usize, &Found)| !known(f) && all.get(j).is_some_and(|q| may_be_number(q, n));
        self.any
            || self.vague.contains(&l)
            || self.taken.contains(&(l, n))
            || others().any(is)
            || (self.vague_rules.contains(&l) && others().any(may))
    }

    /// Whether the text `v` is the BGL name of a parking of the list, and that
    /// is not the one with this index.
    pub fn names_another(&self, v: &str, i: usize) -> bool {
        let v = normal(v).to_lowercase();
        let others = self.found.iter().enumerate().filter(|(j, _)| *j != i);
        let of = others.flat_map(|(_, f)| &f.of);
        of.flat_map(Bgl::names).any(|n| n.to_lowercase() == v)
    }
}

/// Whether `p` has this number, or may have it: it says none at all.
fn may_be_number(p: &Parking, n: u32) -> bool {
    let digit = |s: &String| s.contains(|c: char| c.is_ascii_digit());
    let none = p.number.is_none() && !p.gate_name.as_ref().is_some_and(digit);
    none || may_have_number(p, n)
}

/// The entries and the rules of the list.
#[derive(Default)]
struct All {
    entries: HashMap<(u64, u32), Option<Template>>,
    rules: Vec<(u64, Option<Template>)>,
}

impl All {
    /// What the entries call which gate.
    fn given(&self) -> HashMap<String, Vec<Bgl>> {
        let mut out: HashMap<String, Vec<Bgl>> = HashMap::new();
        for (&(group, number), t) in &self.entries {
            for (suffix, text) in t.iter().flat_map(Template::suffixes) {
                let name = text.replace('#', &number.to_string());
                out.entry(name).or_default().push(Bgl { group, number, suffix });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(template: &str) -> Value {
        json!([{"group":1,"template":template}, "SomeFunction"])
    }

    fn gate(ui: &str) -> Parking {
        Parking {
            gate_name: ui.rsplit('|').next().map(String::from),
            name: Some(ui.into()),
            ..Parking::default()
        }
    }

    fn list(v: &Value, parkings: &[&str]) -> (BglList, Vec<Parking>) {
        let all: Vec<Parking> = parkings.iter().map(|n| gate(n)).collect();
        (BglList::parse(Some(v), &all), all)
    }

    /// What it says of each of these parkings.
    fn says(v: &Value, parkings: &[&str]) -> Vec<Vec<String>> {
        let (l, all) = list(v, parkings);
        let one = |i| match l.of(i) {
            Says::Names(n) => n,
            Says::Unclear => vec!["?".into()],
            Says::Nothing => vec![],
        };
        (0..all.len()).map(one).collect()
    }

    /// Whether a gate with this letter and number may be another than the
    /// first of these.
    fn may(v: &Value, parkings: &[&str], letters: &str, number: &str) -> bool {
        let (l, all) = list(v, parkings);
        l.may_be_another(letters, number, 0, &all)
    }

    #[test]
    fn a_gate_is_found_by_what_gsx_calls_it() {
        let v = json!({
            "22": {"35": entry("North | Gate # "), "36": entry("North | Gate K# "), "None": []},
            "23": {"35": entry("East | Gate K# ")},
            "12": {"1": entry("West | Gate One ")},
            "37": {"9": entry("Z | Gate # ")},
        });
        let got = says(
            &v,
            &[
                "North | Gate 35 ",
                "North  |  Gate K36",
                "East | Gate K35",
                "West | Gate One",
                "Z|Gate 9",
                "North | Gate 36",
                "Gate 35",
            ],
        );
        let want = [
            vec!["Gate K 35"],
            vec!["Gate K 36"],
            vec!["Gate L 35"],
            vec!["Gate A 1"],
            vec!["Gate Z 9"],
            vec![],
            vec![],
        ];
        assert_eq!(got, want);
        let (l, _) = list(&v, &[]);
        assert_eq!(l.of(0), Says::Nothing);
        let nameless = [Parking::default()];
        assert_eq!(BglList::parse(Some(&v), &nameless).of(0), Says::Nothing);
    }

    #[test]
    fn the_template_is_wherever_it_is_in_the_entry() {
        let t = json!({"template":"T|Gate #"});
        for e in [json!([t]), json!(["f", t]), json!([{"group":1}, t, "f"])] {
            assert_eq!(says(&json!({"22":{"35":e}}), &["T|Gate 35"]), [["Gate K 35"]], "{e}");
        }
        for e in [
            t.clone(),
            json!(["f"]),
            json!([{"template":7}]),
            json!([{"template":7}, t]),
        ] {
            assert_eq!(says(&json!({"22":{"35":e}}), &["T|Gate 35"]), [vec![""; 0]], "{e}");
        }
    }

    #[test]
    fn what_can_be_more_than_one_is_unclear() {
        let v = json!({"22": {"40": entry("North | Gate 1")}, "23": {"40": entry("North | Gate 1")}});
        assert_eq!(says(&v, &["North | Gate 1"]), [["?"]]);
        // An entry and the rule of another letter, and a gate without one.
        let v = json!({"22": {"1": entry("T|Gate #")}, "23": {"None": entry("T|Gate #")}});
        assert_eq!(says(&v, &["T|Gate 1", "T|Gate 2"]), [["?"], ["Gate L 2"]]);
        let v = json!({"10": {"1": entry("T|Gate #")}, "0": {"None": entry("T|Stand #")}});
        assert_eq!(says(&v, &["T|Gate 1", "T|Stand 1"]), [["?"], ["?"]]);
        // The rule has no number, so any of its gates is called so.
        let v = json!({"22": {"None": entry("T|Gate 1"), "5": entry("T|Gate 1")}});
        assert_eq!(says(&v, &["T|Gate 1", "T|Gate 2"]), [vec!["?"], vec![]]);
    }

    #[test]
    fn a_rule_without_a_number_is_unclear() {
        let v = json!({"22": {"None": entry("T|Gate 1")}});
        assert_eq!(says(&v, &["T|Gate 1"]), [["?"]]);
    }

    #[test]
    fn a_template_without_an_area_is_the_name_behind_it() {
        let v = json!({"22": {"35": entry("Gate #"), "36": entry(" ")}});
        let got = says(&v, &["T|Gate 35", "T | "]);
        assert_eq!(got, [vec!["Gate K 35"], vec![]]);
        assert_eq!(says(&v, &["Gate 35"]), [["Gate K 35"]]);
        let v = json!({"22": {"35": entry("T|Gate #")}});
        assert_eq!(says(&v, &["Gate 35", "N|Gate 35"]), [vec![""; 0], vec![]]);
    }

    #[test]
    fn a_suffix_letter_is_one_capital() {
        let v = json!({"22": {"None": entry("T|Gate #§"), "7": entry("T|Seven§")}});
        let got = says(
            &v,
            &[
                "T|Gate 2",
                "T|Gate 2B",
                "T|Gate 2b",
                "T|Gate 2BC",
                "T|Gate 2 B",
                "T|SevenZ",
                "T|Seven",
            ],
        );
        let want = [
            vec!["Gate K 2"],
            vec!["Gate K 2B", "Gate K 2 B"],
            vec![],
            vec![],
            vec![],
            vec!["Gate K 7Z", "Gate K 7 Z"],
            vec!["Gate K 7"],
        ];
        assert_eq!(got, want);
        let v = json!({"22": {"None": entry("T|Gate #-§ x")}});
        assert_eq!(
            says(&v, &["T|Gate 2-B x", "T|Gate 2- x", "T|Gate -B x", "T|Gate 2-B"]),
            [vec!["Gate K 2B", "Gate K 2 B"], vec!["Gate K 2"], vec![], vec![],]
        );
    }

    #[test]
    fn an_entry_takes_its_letter_and_number_whatever_it_says() {
        for e in [
            entry("T|Gate #"),
            entry("function"),
            json!("x"),
            json!([7]),
            json!({"a":1}),
            entry(" "),
        ] {
            let v = json!({"22": {"35": e}});
            for n in ["35", "035"] {
                assert!(may(&v, &["T|x1"], "K", n) && may(&v, &["T|x1"], "k", n), "{e}");
            }
            for (l, n) in [("K", "34"), ("L", "35"), ("KK", "35"), ("", "35"), ("K", "x")] {
                assert!(!may(&v, &["T|x1"], l, n), "{e} {l} {n}");
            }
        }
        // What the rule of the letter gives to another, or to the gate itself.
        let v = json!({"22": {"None": entry("T|Gate #§")}});
        assert!(may(&v, &["E|Gate K7", "T|Gate 7"], "K", "7"));
        assert!(may(&v, &["E|Gate K7", "T|Gate 7A"], "K", "7"));
        assert!(!may(&v, &["E|Gate K7", "T|Gate 8"], "K", "7"));
        assert!(!may(&v, &["T|Gate 7", "T|Gate 8"], "K", "7"));
    }

    #[test]
    fn what_is_not_understood_may_be_any_gate_it_can_be() {
        for v in [
            json!({"22": {"35A": entry("T|Gate #")}}),
            json!({"22": {"035": entry("T|Gate #")}}),
            json!({"22": {"-1": entry("T|Gate #")}}),
            json!({"22": {"99999999999": entry("T|Gate #")}}),
            json!({"22": {"": entry("T|Gate #")}}),
            json!({"22": "x"}),
            json!({"22": 1}),
        ] {
            assert!(may(&v, &["T|x1"], "K", "7") && !may(&v, &["T|x1"], "L", "7"), "{v}");
            assert_eq!(says(&v, &["T|Gate 35"]), [vec![""; 0]], "{v}");
        }
        for v in [
            json!({"38": {"1": entry("T|Gate #")}}),
            json!({"Gate K": {"1": entry("T|Gate #")}}),
            json!({"012": {"1": entry("T|Gate #")}}),
            json!([1]),
            json!("x"),
            json!(7),
        ] {
            for l in ["K", "L", "AB", ""] {
                assert!(may(&v, &["T|x1"], l, "7"), "{v}");
            }
        }
        for v in [
            json!(null),
            json!({}),
            json!([]),
            json!({"22": {"None": [], "35": []}}),
            json!({"22": {"None": null}}),
            json!({"22": {}}),
            json!({"22": null}),
            json!({"22": []}),
            json!({"0": {"1": [1]}, "1": {"x": 1}, "10": 7, "11": {"None": entry("f")}}),
        ] {
            let (l, _) = list(&v, &["T|Gate 7"]);
            let plain = BglList {
                found: l.found.clone(),
                ..BglList::default()
            };
            assert_eq!(l, plain, "{v}");
            assert!(l.found.iter().all(|f| *f == Found::default()), "{v}");
        }
        assert_eq!(BglList::parse(None, &[gate("x")]), BglList::default());
    }

    #[test]
    fn a_template_that_is_too_much_gives_no_name() {
        let long = "x".repeat(TEMPLATE_MAX + 1);
        let v = json!({"22": {"1": entry(&long), "2": entry("Gate # #"), "3": entry("Gate §§ #"), "4": entry(&"y".repeat(TEMPLATE_MAX))}});
        let got = says(&v, &[&long, "Gate 2 2", "Gate 3", &"y".repeat(TEMPLATE_MAX)]);
        assert_eq!(got, [vec![], vec![], vec![], vec!["Gate K 4"]]);
    }

    #[test]
    fn a_rule_that_gives_no_name_may_be_any_gate_that_may_have_the_number() {
        let v = json!({"22": {"None": entry("T|Gate #§")}});
        let other = |p: Parking| {
            let all = [gate("E|Gate K7"), p];
            BglList::parse(Some(&v), &all).may_be_another("K", "7", 0, &all)
        };
        assert!(other(gate("N|Gate 7")) && other(gate("N|Stand 7B")) && other(gate("N|Cargo")));
        assert!(!other(gate("N|Gate 8")) && !other(gate("N7 | Gate 8")));
        let numbered = |n| Parking {
            number: Some(n),
            ..gate("N|Cargo")
        };
        assert!(other(numbered(7)) && !other(numbered(8)));
        // Not itself, and not one whose name is known.
        assert!(!may(&v, &["E|Gate K7"], "K", "7"));
        let known = json!({"22": {"None": entry("T|Gate #§")}, "23": {"7": entry("N|Gate #")}});
        assert!(!may(&known, &["E|Gate K7", "N|Gate 7"], "K", "7"));
        let unclear =
            json!({"22": {"None": entry("f")}, "23": {"7": entry("N|Gate #")}, "24": {"7": entry("N|Gate #")}});
        assert!(may(&unclear, &["E|Gate K7", "N|Gate 7"], "K", "7"));
        let unclear =
            json!({"22": {"None": entry("f")}, "23": {"7": entry("N|Gate #")}, "24": {"None": entry("N|Gate 7")}});
        assert!(may(&unclear, &["E|Gate K7", "N|Gate 7"], "K", "7"));
        // Understood by one of its gates: the others are not of it.
        assert!(!may(&v, &["E|Gate K7", "T|Gate 1", "N|Gate 7"], "K", "7"));
        assert!(!may(&v, &["E|Gate K7", "N|Gate 7", "T|Gate 1"], "K", "7"));
        // One that only gives numbers with an entry of their own is not.
        let own = json!({"22": {"None": entry("T|Gate #"), "1": entry("f")}});
        assert!(may(&own, &["E|Gate K7", "N|Gate 7", "T|Gate 1"], "K", "7"));
        assert_eq!(says(&own, &["T|Gate 1"]), [vec![""; 0]]);
    }

    #[test]
    fn a_text_can_be_the_bgl_name_of_another_gate() {
        let v = json!({
            "22": {"35": entry("North | Gate # "), "36": [7]},
            "23": {"35": entry("East | Gate K 35 "), "None": entry("South|Gate #§")},
            "1": {"4": entry("North | Stand A")},
            "10": {"5": entry("North | Gate 6")},
            "11": {"5": entry("North | Gate 7")},
            "2": {"9": entry("North | Gate 9")},
        });
        let all = [
            "North | Gate 35",
            "East | Gate K 35",
            "South | Gate 8B",
            "North | Stand A",
            "North | Gate 6",
            "North | Gate 7",
            "North | Gate 9",
            "x",
        ];
        let (l, _) = list(&v, &all);
        let (k, east, x) = (0, 1, 7);
        assert!(l.names_another("Gate K 35", east), "that is Gate 35");
        assert!(l.names_another(" gate  k 35 ", east));
        assert!(!l.names_another("Gate L 35", east), "its own");
        assert!(!l.names_another("Gate K35", east));
        assert!(!l.names_another("Gate K 35", k));
        assert!(l.names_another("Gate L 35", k));
        for v in ["Gate 5", "Parking 4", "Dock 5", "Gate L 8B", "Gate L 8 B"] {
            assert!(l.names_another(v, x), "{v}");
        }
        for v in ["Gate K 36", "Gate 9", "Gate L 8", "Gate L 9"] {
            assert!(!l.names_another(v, x), "{v}");
        }
        assert!(l.names_another("Gate K 35", 99), "of no parking");
        assert!(!BglList::default().names_another("Gate K 35", 0));
        // One that is not listed is not held back by it.
        let (l, _) = list(&v, &["x"]);
        assert!(!l.names_another("Gate K 35", 0));
    }

    #[test]
    fn it_is_bounded() {
        let many: serde_json::Map<String, Value> = (0..5_000).map(|n| (n.to_string(), entry("T|Gate #"))).collect();
        let (l, all) = list(&json!({ "22": many }), &["T|Gate 1"]);
        assert!(l.any && l.found.is_empty() && l.taken.is_empty());
        assert!(l.may_be_another("B", "1", 0, &all));
        assert_eq!(l.of(0), Says::Nothing);
    }
}
