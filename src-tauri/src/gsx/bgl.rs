//! The BGL names of an airport's gates, as its GSX profile says them.
//! `handlerData.airport.customizedParkings` is `{group: {number: [{group,
//! template}, ..]}}`: the key is the BGL parking name of the sim (12 to 37 are
//! "Gate A" to "Gate Z") and the number behind it, and the template is what
//! GSX calls that gate, `uiName` with `#` for the number. GSX finds a gate by
//! its BGL name first but does not say it, and a profile may call it anything:
//! "Gate K 35" can be the pilot's "Gate 35", and "Gate L 35" his "Gate K35".
//!
//! The templates are the profile's text: compared, never looked into. Of an
//! entry that is not understood it is remembered which letter it may be of,
//! or that it may be any.

use serde_json::Value;

use super::msg::Parking;

/// More than this is no profile; then nothing is known of any gate.
const ENTRIES_MAX: usize = 2_000;
const TEMPLATE_MAX: usize = 200;
/// The sim's number of "Gate A".
const GATE_A: u64 = 12;
const GATE_Z: u64 = 37;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BglList {
    gates: Vec<Gate>,
    /// Letters of which an entry is not understood.
    vague: Vec<char>,
    /// An entry, or all of it, may be of any letter.
    any: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Gate {
    group: u64,
    number: u32,
    /// Its `uiName`, single-spaced; None when that is not understood.
    name: Option<String>,
}

impl Gate {
    /// Its name behind the area.
    fn short(&self) -> Option<&str> {
        let name = self.name.as_deref()?;
        Some(name.rsplit('|').next().unwrap_or(name).trim())
    }

    /// Its BGL name. The other groups (gates by compass, none) are not
    /// looked at.
    fn bgl(&self) -> Option<String> {
        let n = self.number;
        match (letter(self.group), self.group) {
            (Some(l), _) => Some(format!("Gate {l} {n}")),
            (_, 1) => Some(format!("Parking {n}")),
            (_, 10) => Some(format!("Gate {n}")),
            (_, 11) => Some(format!("Dock {n}")),
            _ => None,
        }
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

fn single_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// No entry: there is nothing in it.
fn nothing(v: &Value) -> bool {
    v.is_null() || v.as_array().is_some_and(Vec::is_empty)
}

/// What GSX calls the gate with this number, by its entry.
fn name(entry: &Value, number: u32) -> Option<String> {
    let t = entry.get(0)?.get("template")?.as_str()?;
    let name = single_spaces(&t.replace('#', &number.to_string()));
    let fits = t.len() <= TEMPLATE_MAX && t.matches('#').count() <= 1;
    (fits && !name.is_empty()).then_some(name)
}

/// What the list says of a parking's BGL name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Says {
    /// It is this.
    Name(String),
    /// The list has more gates of that name, or one that may be another, or
    /// the gate has no letter.
    Unclear,
    Nothing,
}

enum Found<'a> {
    One(&'a Gate),
    Unclear,
    Nothing,
}

impl BglList {
    /// Empty when the airport has no profile.
    pub fn parse(v: Option<&Value>) -> BglList {
        let mut out = BglList::default();
        let Some(v) = v.filter(|v| !nothing(v)) else { return out };
        let Some(groups) = v.as_object() else {
            out.any = true;
            return out;
        };
        for (group, entries) in groups {
            match plain(group).filter(|g| *g <= GATE_Z) {
                Some(g) => out.group(g, entries),
                None => out.any = true,
            }
            if out.gates.len() > ENTRIES_MAX {
                return BglList {
                    any: true,
                    ..BglList::default()
                };
            }
        }
        out
    }

    fn group(&mut self, group: u64, entries: &Value) {
        let vague = letter(group);
        let Some(numbers) = entries.as_object() else {
            if !nothing(entries) {
                self.vague.extend(vague);
            }
            return;
        };
        for (key, entry) in numbers.iter().filter(|(_, e)| !nothing(e)) {
            let Some(number) = plain(key).and_then(|n| u32::try_from(n).ok()) else {
                self.vague.extend(vague);
                continue;
            };
            let name = name(entry, number);
            if vague.is_none() && name.is_none() {
                continue;
            }
            self.gates.push(Gate { group, number, name });
        }
    }

    /// The gate of the list that `p` is: by its whole name, or without one by
    /// what stands behind the area.
    fn find(&self, p: &Parking) -> Found<'_> {
        let whole = p.name.as_deref().map(single_spaces);
        let short = p.gate_name.as_deref().map(single_spaces).unwrap_or_default();
        let by_short = || self.gates.iter().filter(|g| g.short() == Some(&short));
        let mut of: Vec<&Gate> = match &whole {
            Some(w) => self.gates.iter().filter(|g| g.name.as_ref() == Some(w)).collect(),
            None => by_short().collect(),
        };
        match (of.pop(), of.is_empty()) {
            (Some(g), true) => Found::One(g),
            (None, _) if by_short().next().is_none() => Found::Nothing,
            _ => Found::Unclear,
        }
    }

    pub fn of(&self, p: &Parking) -> Says {
        match self.find(p) {
            Found::One(g) if letter(g.group).is_some() => g.bgl().map_or(Says::Unclear, Says::Name),
            Found::One(_) | Found::Unclear => Says::Unclear,
            Found::Nothing => Says::Nothing,
        }
    }

    /// Whether the gate with this letter and number may be one of the list.
    pub fn may_have(&self, letters: &str, number: &str) -> bool {
        let letters = letters.to_ascii_uppercase();
        let is = |l: char| letters == l.to_string();
        let gate = |g: &Gate| letter(g.group).is_some_and(is) && number.parse() == Ok(g.number);
        self.any || self.vague.iter().any(|l| is(*l)) || self.gates.iter().any(gate)
    }

    /// Whether the text `v` is the BGL name of a gate of the list, and that
    /// gate is not `p`.
    pub fn names_another(&self, v: &str, p: &Parking) -> bool {
        let v = single_spaces(v).to_lowercase();
        let own = self.find(p);
        let is_own = |g: &Gate| matches!(own, Found::One(o) if std::ptr::eq(o, g));
        let named = self.gates.iter().filter(|g| g.name.is_some() && !is_own(g));
        named.filter_map(Gate::bgl).any(|n| n.to_lowercase() == v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn list(v: Value) -> BglList {
        BglList::parse(Some(&v))
    }

    fn entry(template: &str) -> Value {
        json!([{"group":1,"template":template}, "SomeFunction"])
    }

    fn parking(gate: &str, ui: Option<&str>) -> Parking {
        Parking {
            gate_name: Some(gate.into()),
            name: ui.map(String::from),
            ..Parking::default()
        }
    }

    fn name(s: &str) -> Says {
        Says::Name(s.into())
    }

    #[test]
    fn a_gate_is_found_by_what_gsx_calls_it() {
        let l = list(json!({
            "22": {"35": entry("North | Gate # "), "36": entry("North | Gate K# "), "None": []},
            "23": {"35": entry("East | Gate K# ")},
            "12": {"1": entry("West | Gate One ")},
            "37": {"9": entry("Z | Gate # ")},
        }));
        assert_eq!(l.of(&parking(" Gate 35 ", Some("North | Gate 35 "))), name("Gate K 35"));
        assert_eq!(
            l.of(&parking("Gate K36", Some("North  |  Gate K36"))),
            name("Gate K 36")
        );
        assert_eq!(l.of(&parking("Gate K35", Some("East | Gate K35 "))), name("Gate L 35"));
        assert_eq!(l.of(&parking("Gate One", Some("West | Gate One"))), name("Gate A 1"));
        assert_eq!(l.of(&parking("Gate 9", Some("Z | Gate 9"))), name("Gate Z 9"));
        // Without its whole name by what stands behind the area.
        assert_eq!(l.of(&parking(" Gate 35 ", None)), name("Gate K 35"));
        assert_eq!(l.of(&parking("Gate K35", None)), name("Gate L 35"));
        // Not in it.
        assert_eq!(l.of(&parking("Gate 36", Some("North | Gate 36"))), Says::Nothing);
        assert_eq!(l.of(&parking("Gate 37", None)), Says::Nothing);
        assert_eq!(l.of(&Parking::default()), Says::Nothing);
        assert_eq!(BglList::default().of(&parking("Gate 35", None)), Says::Nothing);
    }

    #[test]
    fn what_cannot_be_told_apart_is_unclear() {
        let l = list(json!({
            "22": {"35": entry("North | Gate # "), "40": entry("North | Gate 1 ")},
            "23": {"35": entry("East | Gate # "), "40": entry("North | Gate 1 ")},
        }));
        // Two of the name; the whole name tells them apart.
        assert_eq!(l.of(&parking("Gate 35", None)), Says::Unclear);
        assert_eq!(l.of(&parking("Gate 35", Some("East | Gate 35"))), name("Gate L 35"));
        // In another area it is another gate, or the same: not known.
        assert_eq!(l.of(&parking("Gate 35", Some("South | Gate 35"))), Says::Unclear);
        assert_eq!(l.of(&parking("Gate 1", Some("North | Gate 1"))), Says::Unclear);
    }

    #[test]
    fn a_gate_of_the_list_is_taken_whatever_it_is_called() {
        let l = list(json!({"22": {"35": entry("North | Gate # "), "36": [{"group":1}], "None": []}}));
        assert!(l.may_have("K", "35") && l.may_have("k", "35") && l.may_have("K", "035"));
        assert!(l.may_have("K", "36"), "its name is not understood");
        for (letters, n) in [("K", "34"), ("L", "35"), ("KK", "35")] {
            assert!(!l.may_have(letters, n), "{letters} {n}");
        }
        assert_eq!(l.of(&parking("Gate 36", None)), Says::Nothing);
    }

    #[test]
    fn what_is_not_understood_may_be_any_gate_it_can_be() {
        // A letter whose numbers are not plain.
        for key in ["35A", "035", "-1", "x", "99999999999", ""] {
            let l = list(json!({"22": {key: entry("North | Gate #")}}));
            assert!(l.may_have("K", "7") && !l.may_have("L", "7"), "{key}");
            assert_eq!(l.of(&parking("Gate 35A", None)), Says::Nothing, "{key}");
        }
        for value in [json!("x"), json!(1), json!({"a":1})] {
            let l = list(json!({"22": value}));
            assert!(l.may_have("K", "7") && !l.may_have("L", "7"));
        }
        // A gate whose template is not understood.
        let long = "x".repeat(TEMPLATE_MAX + 1);
        for e in [
            json!({"template":"North | Gate #"}),
            json!("x"),
            json!(["x"]),
            json!([{"template":7}]),
            entry("North | Gate # #"),
            entry(" "),
            entry(&long),
        ] {
            let l = list(json!({"22": {"35": e}}));
            assert!(l.may_have("K", "35") && !l.may_have("K", "36"), "{e}");
            assert_eq!(l.of(&parking("Gate 35", None)), Says::Nothing, "{e}");
        }
        let l = list(json!({"22": {"35": entry(&long), "36": entry("Gate # #")}}));
        for name in [&long, "Gate 36 36", "Gate # #"] {
            assert_eq!(l.of(&parking(name, None)), Says::Nothing, "{name}");
        }
        // A group that is no number, or none the sim has; and no object.
        for v in [
            json!({"38": {"1": entry("a | Gate #")}}),
            json!({"Gate K": {"1": entry("a | Gate #")}}),
            json!({"-1": {"1": entry("a | Gate #")}}),
            json!({"012": {"1": entry("a | Gate #")}}),
            json!([1]),
            json!("x"),
            json!(7),
        ] {
            let l = list(v.clone());
            assert!(l.may_have("K", "7") && l.may_have("AB", "7"), "{v}");
        }
        // Nothing to understand.
        for v in [
            json!(null),
            json!({}),
            json!([]),
            json!({"22": {"None": [], "35": []}}),
            json!({"22": {}}),
            json!({"22": null}),
            json!({"22": []}),
            // Parkings, gates without a letter and docks have other names.
            json!({"0": {"1": [1]}, "1": {"x": 1}, "10": 7, "11": {"1": entry(" ")}}),
        ] {
            assert_eq!(list(v.clone()), BglList::default(), "{v}");
        }
        assert_eq!(BglList::parse(None), BglList::default());
    }

    #[test]
    fn a_gate_without_a_letter_is_known_not_to_have_one() {
        let l = list(json!({"10": {"5": entry("North | Gate K# ")}, "1": {"6": entry("North | Stand # ")}}));
        for (gate, ui) in [
            ("Gate K5", Some("North | Gate K5")),
            ("Gate K5", None),
            ("Stand 6", None),
        ] {
            assert_eq!(l.of(&parking(gate, ui)), Says::Unclear, "{gate} {ui:?}");
        }
        assert!(!l.may_have("K", "5"));
    }

    #[test]
    fn a_text_can_be_the_bgl_name_of_another_gate() {
        let l = list(json!({
            "22": {"35": entry("North | Gate # "), "36": [7]},
            "23": {"35": entry("East | Gate K 35 "), "7": entry("East | Gate L 7")},
            "1": {"4": entry("North | Stand A")},
            "10": {"5": entry("North | Gate 6")},
            "11": {"5": entry("North | Gate 7")},
            "2": {"9": entry("North | Gate 9")},
        }));
        let (k, east) = (
            parking("Gate 35", Some("North | Gate 35")),
            parking("Gate K 35", Some("East | Gate K 35")),
        );
        assert!(l.names_another("Gate K 35", &east), "that is Gate 35");
        assert!(l.names_another(" gate  k 35 ", &east));
        assert!(!l.names_another("Gate L 35", &east), "its own");
        assert!(!l.names_another("Gate K35", &east));
        assert!(!l.names_another("Gate K 35", &k));
        assert!(l.names_another("Gate L 35", &k));
        assert!(!l.names_another("Gate L 7", &parking("Gate L 7", None)));
        // One of which the name is not understood may be the gate itself.
        assert!(!l.names_another("Gate K 36", &parking("Gate K 36", None)));
        // Also the names without a letter.
        for v in ["Gate 5", "Parking 4", "Dock 5"] {
            assert!(l.names_another(v, &parking(v, None)), "{v}");
        }
        assert!(!l.names_another("Gate 5", &parking("Gate 6", None)));
        assert!(!l.names_another("Gate 9", &parking("Gate 9", None)));
        assert!(!BglList::default().names_another("Gate K 35", &east));
    }

    #[test]
    fn it_is_bounded() {
        let many: serde_json::Map<String, Value> = (0..5_000).map(|n| (n.to_string(), entry("a | Gate #"))).collect();
        let l = list(json!({ "22": many }));
        assert!(l.any && l.gates.is_empty());
        assert!(l.may_have("B", "1"));
    }
}
