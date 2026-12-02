//! Whether the aircraft is parked at a gate as far as GSX says, the rule both
//! the gate test (`--gsx-gate-test`, [`super::gate_test`]) and the gate probe
//! ([`super::gate_probe`]) look at right before every `gate.select`: GSX's
//! `state` 5, its `parking` key that gate, and no service requested, running
//! or completing. What GSX does not say counts as not parked. And the least
//! time between two messages to GSX of both.

use std::time::Duration;

use super::msg::SpotUpdate;

/// At least this long between two messages to GSX.
pub const GAP: Duration = Duration::from_millis(300);

/// A service raw state in which nothing is requested, runs or completes:
/// available, unavailable, bypassed, completed. Any other (4, 5, 7, or one
/// that is not known) is not.
pub fn quiet(state_raw: u64) -> bool {
    matches!(state_raw, 1 | 2 | 3 | 6)
}

/// The words of `s` with one space between them, and none around.
pub fn single_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Why the aircraft is not parked at the gate with these names (`uiName`,
/// `uiGateName`), as far as GSX says: its `state`, its `parking` key, and
/// whether it said of every service that it is [`quiet`].
pub fn not_parked(
    state: Option<i64>,
    parking: Option<&str>,
    names: [Option<&str>; 2],
    idle: bool,
) -> Option<&'static str> {
    let key = parking.map(single_spaces);
    let names = names.map(|n| n.map(single_spaces));
    if state != Some(5) {
        return Some("GSX's state is not 5 (parked)");
    }
    if key.is_none() || !names.contains(&key) {
        return Some("GSX's parking key is not the gate it has");
    }
    (!idle).then_some("a service is requested or runs, or GSX does not say")
}

/// What GSX says of the aircraft and its menu, besides the state the block is
/// made of: `state`, the `parking` key and `menuShown`. None where it did not
/// say, or not in a form that is understood.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Spot {
    pub state: Option<i64>,
    pub parking: Option<String>,
    pub menu_shown: Option<bool>,
}

impl Spot {
    pub fn apply(&mut self, u: SpotUpdate) {
        if let Some(v) = u.state {
            self.state = v;
        }
        if let Some(v) = u.parking {
            self.parking = v;
        }
        if let Some(v) = u.menu_shown {
            self.menu_shown = v;
        }
    }

    /// GSX starts over or stops: nothing it said counts.
    pub fn forget(&mut self) {
        *self = Spot::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: [Option<&str>; 2] = [Some("H-Pier | Gate H1 "), Some(" Gate H1 ")];

    #[test]
    fn parked_is_state_5_the_key_that_gate_and_every_service_quiet() {
        assert_eq!(not_parked(Some(5), Some("H-Pier |  Gate H1"), NAMES, true), None);
        assert_eq!(not_parked(Some(5), Some("Gate H1"), NAMES, true), None);
        for s in [None, Some(0), Some(4), Some(6), Some(8)] {
            assert!(not_parked(s, Some("Gate H1"), NAMES, true).is_some(), "{s:?}");
        }
        for k in [None, Some("Gate H2"), Some("h-pier | gate h1"), Some("")] {
            assert!(not_parked(Some(5), k, NAMES, true).is_some(), "{k:?}");
        }
        assert!(not_parked(Some(5), Some("Gate H1"), NAMES, false).is_some());
    }

    #[test]
    fn only_these_service_states_are_quiet() {
        let q: Vec<u64> = (0..10).filter(|s| quiet(*s)).collect();
        assert_eq!(q, [1, 2, 3, 6]);
    }

    #[test]
    fn what_is_not_said_stays_and_null_forgets() {
        let mut s = Spot::default();
        let u = |state, parking, menu_shown| SpotUpdate {
            state,
            parking,
            menu_shown,
        };
        s.apply(u(Some(Some(5)), Some(Some("Gate H1".into())), Some(Some(false))));
        s.apply(u(None, None, None));
        assert_eq!(s.state, Some(5));
        s.apply(u(Some(None), None, Some(None)));
        assert_eq!(
            (s.state, s.parking.as_deref(), s.menu_shown),
            (None, Some("Gate H1"), None)
        );
        s.forget();
        assert_eq!(s, Spot::default());
    }
}
