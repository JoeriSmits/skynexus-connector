//! The merged GSX state of one connection: the snapshots and patches of the
//! Remote API, cut down to what SkyNexus uses ([`super::msg`]).

use super::billing::{Builder, Operators};
use super::msg::{Handler, Parking, Service, Simbrief, Update};

/// A snapshot sets the keys it carries and a patch one key; a key that is
/// not carried stays, `null` removes it. The read loop clears the state when
/// GSX stops, and starts a connection with an empty one, so a restarted GSX
/// never shows the old services as live.
#[derive(Debug, Default)]
pub struct GsxState {
    services: Option<Vec<Service>>,
    handler: Option<Box<Handler>>,
    simbrief: Option<Simbrief>,
    /// None until GSX said something of it.
    billing: Option<Vec<Builder>>,
    operators: Option<Box<Operators>>,
}

impl GsxState {
    pub fn apply(&mut self, u: Update) {
        if let Some(v) = u.services {
            self.services = v;
        }
        if let Some(v) = u.handler {
            self.handler = v;
        }
        if let Some(v) = u.simbrief {
            self.simbrief = v;
        }
        if let Some(v) = u.billing {
            self.billing = Some(v.unwrap_or_default());
        }
        if let Some(v) = u.operators {
            self.operators = v;
        }
    }

    pub fn clear(&mut self) {
        *self = GsxState::default();
    }

    /// GSX sent something to show.
    pub fn has_data(&self) -> bool {
        self.services.is_some() || self.handler.is_some()
    }

    /// GSX sent everything the block is made of.
    pub fn complete(&self) -> bool {
        self.services.is_some() && self.handler.is_some()
    }

    fn of(&self, f: impl Fn(&Handler) -> &Option<String>) -> Option<&str> {
        self.handler.as_ref().and_then(|h| f(h).as_deref())
    }

    pub fn airport(&self) -> Option<&str> {
        self.of(|h| &h.airport)
    }

    /// The gate's name as GSX has it (padded).
    pub fn gate(&self) -> Option<&str> {
        self.of(|h| &h.gate)
    }

    pub fn gate_type(&self) -> Option<&str> {
        self.of(|h| &h.gate_type)
    }

    /// The aircraft's ICAO type.
    pub fn aircraft(&self) -> Option<&str> {
        self.of(|h| &h.aircraft)
    }

    pub fn services(&self) -> &[Service] {
        self.services.as_deref().unwrap_or(&[])
    }

    pub fn service(&self, id: &str) -> Option<&Service> {
        self.services().iter().find(|s| s.id == id)
    }

    /// The airport's parkings as GSX has them (padded).
    pub fn parkings(&self) -> &[Parking] {
        self.handler.as_ref().map_or(&[], |h| &h.parkings)
    }

    pub fn handler(&self) -> Option<&Handler> {
        self.handler.as_deref()
    }

    /// The bills GSX is making; None when it did not say.
    pub fn billing(&self) -> Option<&[Builder]> {
        self.billing.as_deref()
    }

    pub fn operators(&self) -> Option<&Operators> {
        self.operators.as_deref()
    }

    pub fn simbrief(&self) -> Option<&Simbrief> {
        self.simbrief.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{self, Fixture};
    use super::super::msg::{Cargo, Count, Msg};
    use super::*;
    use serde_json::{json, Value};

    fn put(s: &mut GsxState, v: &Value) {
        if let Msg::Update(u) = Msg::parse(v) {
            s.apply(u);
        }
    }

    /// The state after every message of `f` up to `at` ms.
    fn state_at(f: &Fixture, at: u64) -> GsxState {
        let mut s = GsxState::default();
        for l in f.lines.iter().filter(|l| l.at <= at) {
            if l.msg["type"] == "hello" {
                s.clear();
            }
            put(&mut s, &l.msg);
        }
        s
    }

    #[test]
    fn the_recording_gives_airport_gate_parkings_and_services() {
        let f = fixtures::board();
        let s = state_at(&f, 60_000);
        assert_eq!(s.airport(), Some("EHAM"));
        assert_eq!(s.gate(), Some(" Gate H1 "), "as GSX has it");
        assert_eq!(s.gate_type(), Some("Gate Medium"));
        assert_eq!(s.aircraft(), Some("A320"));
        assert_eq!(s.parkings().len(), 284);
        assert_eq!(s.services().len(), 12);
        assert!(s.complete());
        let sb = s.simbrief().unwrap();
        assert_eq!((sb.status.as_deref(), sb.gen), (Some("error"), Some(0)));
    }

    #[test]
    fn the_recording_is_empty_until_gsx_runs() {
        let f = fixtures::board();
        assert!(!state_at(&f, 43_250).has_data(), "empty snapshots, then /state");
        let s = state_at(&f, 43_264);
        assert!(s.has_data() && !s.complete(), "services, no handlerData yet");
    }

    #[test]
    fn boarding_detail_follows_the_patches() {
        let f = fixtures::board();
        let at = |ms| state_at(&f, ms).service("Boarding").cloned().unwrap();
        let cargo = |done| {
            let sum = Some(Count { done, total: 2 });
            Some(Cargo { sum, full: done == 2 })
        };
        let b = at(650_000);
        assert_eq!(b.state, 5);
        assert_eq!(b.pax, Some(Count { done: 11, total: 11 }));
        assert_eq!(b.cargo, cargo(0));
        assert_eq!(at(1_312_311).cargo, cargo(1));
        assert_eq!(at(1_365_320).cargo, cargo(2));
        assert_eq!(at(1_383_389).state, 6);
        let back = at(1_393_296);
        assert_eq!((back.state, back.pax, back.cargo), (1, None, None));
    }

    #[test]
    fn a_folded_snapshot_gives_the_same_state_as_the_patches() {
        for f in [fixtures::board(), fixtures::deboard()] {
            for at in [60_000, 120_000, 470_000, 650_000] {
                let mut snap = GsxState::default();
                put(&mut snap, &f.snapshot_at(at));
                let patched = state_at(&f, at);
                assert_eq!(snap.services(), patched.services(), "{at}");
                assert_eq!(snap.parkings(), patched.parkings(), "{at}");
                assert_eq!(snap.gate(), patched.gate(), "{at}");
                assert_eq!(snap.simbrief(), patched.simbrief(), "{at}");
            }
        }
    }

    #[test]
    fn in_flight_the_airport_and_gate_are_gone_but_the_data_is_not() {
        let s = state_at(&fixtures::deboard(), 354_961);
        assert!(s.complete());
        assert_eq!((s.airport(), s.gate()), (None, None));
        assert_eq!(s.aircraft(), Some("A320"));
        assert!(s.parkings().is_empty());
    }

    #[test]
    fn a_null_patch_removes_that_key_only() {
        let mut s = state_at(&fixtures::board(), 60_000);
        put(&mut s, &json!({"type":"patch","path":"/handlerData","value":null}));
        assert_eq!((s.airport(), s.gate()), (None, None));
        assert_eq!(s.services().len(), 12);
        put(&mut s, &json!({"type":"patch","path":"/services","value":null}));
        assert!(!s.has_data());
        assert!(s.simbrief().is_some());
        put(&mut s, &json!({"type":"patch","path":"/simbrief","value":null}));
        assert!(s.simbrief().is_none());
    }

    #[test]
    fn a_handler_data_patch_replaces_the_whole_payload() {
        let mut s = state_at(&fixtures::board(), 60_000);
        let hd = json!({"airport":{"icao":"LFPG","parkings":[]}});
        put(&mut s, &json!({"type":"patch","path":"/handlerData","value":hd}));
        assert_eq!(s.airport(), Some("LFPG"));
        assert_eq!((s.gate(), s.aircraft()), (None, None));
    }

    #[test]
    fn garbage_never_clears_good_state() {
        let mut s = state_at(&fixtures::board(), 650_000);
        let before = format!("{s:?}");
        for m in fixtures::garbage() {
            put(&mut s, &m);
        }
        assert_eq!(format!("{s:?}"), before);
    }

    #[test]
    fn a_key_the_snapshot_lacks_stays() {
        let mut s = state_at(&fixtures::board(), 60_000);
        put(
            &mut s,
            &json!({"type":"snapshot","services":[{"id":"GPU","stateRaw":5}]}),
        );
        assert_eq!(s.services().len(), 1);
        assert_eq!(s.airport(), Some("EHAM"));
    }

    #[test]
    fn a_1_7_mb_handler_data_is_not_kept() {
        let mut v = fixtures::handler_data_of_real_size();
        let small = format!("{:?}", state_at(&fixtures::board(), 60_000)).len();
        assert!(v.to_string().len() > 1_700_000);
        let mut s = state_at(&fixtures::board(), 60_000);
        put(&mut s, &v);
        assert_eq!(s.gate(), Some(" Gate H1 "));
        assert_eq!(s.parkings().len(), 284);
        assert_eq!(format!("{s:?}").len(), small);
        assert!(small < 100_000, "{small}");
        v["value"]["gate"] = json!(null);
        put(&mut s, &v);
        assert_eq!(s.gate(), None);
    }
}
