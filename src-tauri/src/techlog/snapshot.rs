//! The TechLog snapshot, schema version 1: what the Connector POSTs to the
//! EFB server.
//!
//! Field names are camelCase, every key is always present and nulls are
//! written, because the server validates it with a strict schema.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::model::{AircraftExtra, CheckExtra, DispatchStatus, Extras, ItemExtra, ReportExtra, State};

/// The snapshot schema version.
pub const SNAPSHOT_VERSION: u8 = 1;

/// The most items one snapshot carries.
pub const MAX_ITEMS: usize = 60;

/// The categories the server accepts; anything else becomes null.
const CATEGORIES: [&str; 5] = ["A", "B", "C", "D", "NO-GO"];

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub v: u8,
    /// SHA-256 hex of the snapshot without `hash` and `readAt`.
    pub hash: String,
    pub techlog_version: String,
    /// ISO 8601 UTC, such as `2026-11-26T10:00:00.000Z`.
    pub read_at: String,
    /// Whether the TechLog airframe is the aircraft loaded in the sim.
    pub loaded: bool,
    pub sim_registration: Option<String>,
    pub airframe: Airframe,
    pub dispatch: DispatchStatus,
    pub reasons: Vec<String>,
    pub items: Vec<Item>,
    pub fuel_factor_pct: Option<f64>,
    pub sim_brief_factor: Option<String>,
    /// Null when the block was unreadable or there is no airframe; never absent.
    pub aircraft: Option<Aircraft>,
    /// Null when the block was unreadable; never absent.
    pub checks: Option<Vec<Check>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Airframe {
    pub registration: String,
    pub family: String,
    pub family_label: Option<String>,
    pub variant: Option<String>,
    pub engine: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub id: i64,
    pub mel_id: Option<String>,
    pub ata: Option<i64>,
    pub title: String,
    pub category: Option<String>,
    pub status: String,
    pub raised_utc: Option<String>,
    pub deferred_until: Option<String>,
    pub placard: Option<String>,
    pub restrictions: Option<String>,
    pub ops: Option<String>,
    pub position: Option<String>,
    pub label: Option<String>,
    pub performance_note: Option<String>,
    pub maint: Option<String>,
    pub report: Option<Report>,
    pub parts_expected_utc: Option<String>,
    pub fix_hours: Option<f64>,
    pub raised_flight_id: Option<i64>,
    pub fenix_failure_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub reporter: Option<String>,
    pub phase: Option<String>,
    pub pattern: Option<String>,
    pub action: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Aircraft {
    pub age_years: Option<f64>,
    pub flight_hours: Option<f64>,
    pub cycles: Option<f64>,
    pub landings: Option<f64>,
    pub apu_hours: Option<f64>,
    pub apu_starts: Option<f64>,
    pub engines: Vec<Engine>,
    pub llp_cycles: Option<f64>,
    pub airframe_fuel_pct: Option<f64>,
    pub apu_fuel_pct: Option<f64>,
    pub last_flight_id: Option<f64>,
    pub last_takeoff: Option<String>,
    pub last_flight_parts: Vec<FlightPart>,
    pub systems_fh_per_failure: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Engine {
    pub cycles_since_shop: Option<f64>,
    pub cycles: Option<f64>,
    pub egt_margin_c: Option<f64>,
    pub fod_suspected: Option<bool>,
    pub fuel_pct: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FlightPart {
    pub item: String,
    pub pct: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Check {
    pub key: String,
    pub name: String,
    pub last_done_utc: Option<String>,
    pub due_utc: Option<String>,
    pub due_fh: Option<f64>,
    pub due_fc: Option<f64>,
    pub interval_days: Option<f64>,
    pub interval_fh: Option<f64>,
    pub interval_fc: Option<f64>,
    pub overdue: bool,
}

// Caps the server schema enforces. An out-of-range value would get the whole
// body rejected, so everything below is clamped or dropped before sending.
const MAX_ENGINES: usize = 4;
const MAX_PARTS: usize = 8;
const MAX_CHECKS: usize = 12;
const MAX_TEXT: usize = 300;

/// Truncates on a char boundary to at most `max` UTF-16 code units, because
/// the server's zod `.max()` counts `string.length` (an emoji is 2, not 1).
pub(crate) fn clip(s: &str, max: usize) -> String {
    let mut units = 0;
    s.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= max
        })
        .collect()
}

fn text(s: &Option<String>, max: usize) -> Option<String> {
    s.as_deref().map(|s| clip(s, max))
}

/// A counter: finite and not negative, else null.
fn count(n: Option<f64>) -> Option<f64> {
    n.filter(|n| n.is_finite() && *n >= 0.0)
}

/// A percentage: finite and within -50..=50, else null.
fn pct(n: Option<f64>) -> Option<f64> {
    n.filter(|n| n.is_finite() && (-50.0..=50.0).contains(n))
}

fn engine_values<T: Copy>(v: &Option<Vec<Option<T>>>, i: usize) -> Option<T> {
    v.as_ref().and_then(|v| v.get(i).copied().flatten())
}

fn aircraft(a: &AircraftExtra) -> Aircraft {
    let perf = a.performance.as_ref();
    let load = a.engine_load.as_ref();
    let engine_pct = perf.and_then(|p| p.engine_pct.clone());
    let n = [
        a.eng_cycles_since_shop.as_ref().map(Vec::len),
        a.eng_cycles.as_ref().map(Vec::len),
        a.egt_margin_c.as_ref().map(Vec::len),
        a.fod_suspected.as_ref().map(Vec::len),
        engine_pct.as_ref().map(Vec::len),
    ]
    .into_iter()
    .flatten()
    .max()
    .unwrap_or(0)
    .min(MAX_ENGINES);
    Aircraft {
        age_years: count(a.age_years),
        // One decimal, as the spec says.
        flight_hours: count(a.flight_hours).map(|h| (h * 10.0).round() / 10.0),
        cycles: count(a.cycles),
        landings: count(a.landings),
        apu_hours: count(a.apu_hours),
        apu_starts: count(a.apu_starts),
        engines: (0..n)
            .map(|i| Engine {
                cycles_since_shop: count(engine_values(&a.eng_cycles_since_shop, i)),
                cycles: count(engine_values(&a.eng_cycles, i)),
                egt_margin_c: engine_values(&a.egt_margin_c, i).filter(|n| n.is_finite()),
                fod_suspected: engine_values(&a.fod_suspected, i),
                fuel_pct: pct(engine_values(&engine_pct, i)),
            })
            .collect(),
        llp_cycles: count(a.llp_cycles),
        airframe_fuel_pct: pct(perf.and_then(|p| p.airframe_pct)),
        apu_fuel_pct: pct(perf.and_then(|p| p.apu_pct)),
        last_flight_id: count(load.and_then(|l| l.last_flight_id)),
        last_takeoff: load.and_then(|l| text(&l.last_takeoff, 24)),
        last_flight_parts: load
            .and_then(|l| l.last_flight_parts.as_ref())
            .into_iter()
            .flatten()
            .filter_map(|p| {
                let pct = p.pct.filter(|n| n.is_finite() && (-100.0..=100.0).contains(n))?;
                Some(FlightPart {
                    item: clip(p.item.as_deref()?, 60),
                    pct,
                })
            })
            .take(MAX_PARTS)
            .collect(),
        systems_fh_per_failure: count(a.systems_fh_per_failure),
    }
}

fn check(c: &CheckExtra) -> Option<Check> {
    Some(Check {
        key: clip(c.key.as_deref()?, 24),
        name: clip(c.name.as_deref()?, 40),
        last_done_utc: text(&c.last_done_utc, MAX_TEXT),
        due_utc: text(&c.due_utc, MAX_TEXT),
        due_fh: count(c.due_fh),
        due_fc: count(c.due_fc),
        interval_days: count(c.interval_days),
        interval_fh: count(c.interval_fh),
        interval_fc: count(c.interval_fc),
        // False when TechLog omits it.
        overdue: c.overdue.unwrap_or(false),
    })
}

/// The extras of one item; all null when TechLog gave none.
struct ItemExtras {
    maint: Option<String>,
    report: Option<Report>,
    parts_expected_utc: Option<String>,
    fix_hours: Option<f64>,
    raised_flight_id: Option<i64>,
    fenix_failure_name: Option<String>,
}

fn item_extras(e: Option<&ItemExtra>) -> ItemExtras {
    let Some(e) = e else {
        return ItemExtras {
            maint: None,
            report: None,
            parts_expected_utc: None,
            fix_hours: None,
            raised_flight_id: None,
            fenix_failure_name: None,
        };
    };
    let report = |r: &ReportExtra| Report {
        reporter: text(&r.reporter, 60),
        phase: text(&r.phase, 60),
        pattern: text(&r.pattern, 60),
        action: text(&r.action, 60),
    };
    ItemExtras {
        maint: text(&e.maint, 200),
        report: e.report.as_ref().map(report),
        parts_expected_utc: text(&e.parts_expected_utc, MAX_TEXT),
        fix_hours: e.fix_hours.filter(|n| n.is_finite() && (0.0..=1000.0).contains(n)),
        // An id: a whole number from 0 up, else null.
        raised_flight_id: e
            .raised_flight_id
            .filter(|n| n.is_finite() && *n >= 0.0 && n.fract() == 0.0 && *n <= 9e15)
            .map(|n| n as i64),
        fenix_failure_name: text(&e.fenix_failure_name, 120),
    }
}

/// Builds the snapshot from TechLog's state. None when TechLog has no airframe.
pub fn build(state: &State, extras: &Extras, techlog_version: &str, read_at: DateTime<Utc>) -> Option<Snapshot> {
    let af = state.airframe.as_ref()?;
    let loaded = is_loaded(&state.sim, af);
    let items = state
        .defects
        .iter()
        .filter(|d| d.rectified_utc.is_none())
        .take(MAX_ITEMS)
        .map(|d| {
            let x = item_extras(extras.items.get(&d.id));
            Item {
                id: d.id,
                mel_id: d.mel_id.clone(),
                ata: d.ata,
                title: d.title.clone(),
                category: d.category.clone().filter(|c| CATEGORIES.contains(&c.as_str())),
                status: d.status.clone(),
                raised_utc: d.raised_utc.clone(),
                deferred_until: d.deferred_until.clone(),
                placard: d.placard.clone(),
                restrictions: d.restrictions.clone(),
                ops: d.ops.clone(),
                position: d.position.clone(),
                label: d.label.clone(),
                performance_note: d.performance_note.clone(),
                maint: x.maint,
                report: x.report,
                parts_expected_utc: x.parts_expected_utc,
                fix_hours: x.fix_hours,
                raised_flight_id: x.raised_flight_id,
                fenix_failure_name: x.fenix_failure_name,
            }
        })
        .collect();
    let perf = af.performance.as_ref();
    let mut snap = Snapshot {
        v: SNAPSHOT_VERSION,
        hash: String::new(),
        techlog_version: techlog_version.to_string(),
        read_at: read_at.to_rfc3339_opts(SecondsFormat::Millis, true),
        loaded,
        sim_registration: state.sim.registration.clone(),
        airframe: Airframe {
            registration: af.registration.clone(),
            family: af.family.clone(),
            family_label: af.family_label.clone(),
            variant: af.variant.clone(),
            engine: af.engine.clone(),
        },
        dispatch: state.dispatch.status,
        reasons: state.dispatch.reasons.clone(),
        items,
        fuel_factor_pct: perf.and_then(|p| p.fuel_factor_pct),
        sim_brief_factor: perf.and_then(|p| p.sim_brief.clone()),
        aircraft: extras.aircraft.as_ref().map(aircraft),
        checks: extras
            .checks
            .as_ref()
            .map(|c| c.iter().filter_map(check).take(MAX_CHECKS).collect()),
    };
    snap.hash = hash(&snap);
    Some(snap)
}

/// SHA-256 hex over the snapshot without `hash` and `readAt`, so a re-read of
/// unchanged TechLog state gives the same hash. Nothing that changes with the
/// clock (`hoursLeft`, `today`, `notices`) is ever in the snapshot, so the hash
/// only moves when TechLog's data does.
///
/// In the hash input only, `flightHours` and `apuHours` are rounded to whole
/// hours: TechLog may tick these counters during a flight, and every hash
/// change is a POST and an EFB refetch. The snapshot itself keeps 1 decimal.
pub fn hash(s: &Snapshot) -> String {
    let mut value = serde_json::to_value(s).expect("snapshot serialises");
    let fields = value.as_object_mut().expect("snapshot is an object");
    fields.remove("hash");
    fields.remove("readAt");
    if let Some(a) = fields.get_mut("aircraft").and_then(|a| a.as_object_mut()) {
        for key in ["flightHours", "apuHours"] {
            if let Some(h) = a.get(key).and_then(|h| h.as_f64()) {
                a.insert(key.into(), h.round().into());
            }
        }
    }
    let json = serde_json::to_vec(&value).expect("snapshot serialises");
    hex::encode(Sha256::digest(&json))
}

/// The first 12 characters of a hash: the frame's `tl` field.
pub fn short(hash: &str) -> String {
    hash.chars().take(12).collect()
}

/// Uppercase, without `-`, spaces and `.`, so `ph-eza` matches `PH-EZA`.
/// TechLog switches its airframe when an aircraft is loaded, but the airframe
/// registration can differ from the livery's ATC ID (Fenix), so the family is
/// the primary signal. Registration is only the fallback when the family is unknown.
fn is_loaded(sim: &crate::techlog::model::Sim, af: &crate::techlog::model::Airframe) -> bool {
    if !sim.connected {
        return false;
    }
    match sim.family.as_deref() {
        Some(family) => family == af.family,
        None => sim
            .registration
            .as_deref()
            .map(normalise_registration)
            .is_some_and(|r| !r.is_empty() && r == normalise_registration(&af.registration)),
    }
}

fn normalise_registration(reg: &str) -> String {
    reg.chars()
        .filter(|c| !matches!(c, '-' | ' ' | '.'))
        .flat_map(char::to_uppercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::techlog::model::{parse_extras, parse_state, tests::fixture};
    use chrono::TimeZone;

    fn at(min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 26, 10, min, 0).unwrap()
    }

    fn go_mel() -> State {
        parse_state(&fixture("state-fenix-go-mel.json")).unwrap()
    }

    #[test]
    fn go_mel_fixture_builds_a_loaded_snapshot() {
        let s = build(&go_mel(), &Extras::default(), "2.1.2", at(0)).unwrap();
        assert_eq!(s.items.len(), 2);
        assert_eq!(s.dispatch, DispatchStatus::GoMel);
        assert_eq!(s.fuel_factor_pct, Some(2.3));
        assert_eq!(s.sim_brief_factor.as_deref(), Some("P02"));
        assert!(s.loaded);
        assert_eq!(s.read_at, "2026-11-26T10:00:00.000Z");
        assert_eq!(s.items[0].mel_id.as_deref(), Some("78-30-01"));
    }

    #[test]
    fn other_aircraft_in_the_sim_is_not_loaded() {
        let mut state = go_mel();
        state.sim.registration = Some("PH-BXA".into());
        state.sim.family = Some("pmdg737".into());
        assert!(!build(&state, &Extras::default(), "2.1.2", at(0)).unwrap().loaded);
    }

    #[test]
    fn fenix_livery_atc_id_differs_from_airframe_registration_but_is_loaded() {
        let mut state = go_mel();
        state.airframe.as_mut().unwrap().registration = "PH-SNX".into();
        state.sim.registration = Some("G-EZRY".into());
        state.sim.family = Some("fenix-a32x".into());
        let s = build(&state, &Extras::default(), "2.1.2", at(0)).unwrap();
        assert!(s.loaded);
        assert_eq!(s.sim_registration.as_deref(), Some("G-EZRY"));
    }

    #[test]
    fn sim_not_connected_is_not_loaded() {
        let mut state = go_mel();
        state.sim.connected = false;
        assert!(!build(&state, &Extras::default(), "2.1.2", at(0)).unwrap().loaded);
    }

    #[test]
    fn unknown_sim_family_falls_back_to_registration() {
        let mut state = go_mel();
        state.sim.family = None;
        assert!(build(&state, &Extras::default(), "2.1.2", at(0)).unwrap().loaded);
        state.sim.registration = Some("G-EZRY".into());
        assert!(!build(&state, &Extras::default(), "2.1.2", at(0)).unwrap().loaded);
    }

    #[test]
    fn no_sim_aircraft_is_not_loaded() {
        let mut state = go_mel();
        state.sim.registration = None;
        state.sim.family = None;
        let s = build(&state, &Extras::default(), "2.1.2", at(0)).unwrap();
        assert!(!s.loaded);
        assert_eq!(s.sim_registration, None);
    }

    #[test]
    fn registration_match_ignores_case_dashes_spaces_and_dots() {
        let mut state = go_mel();
        state.sim.registration = Some("ph eza.".into());
        assert!(build(&state, &Extras::default(), "2.1.2", at(0)).unwrap().loaded);
    }

    #[test]
    fn no_airframe_gives_no_snapshot() {
        let state = parse_state(&fixture("state-no-airframe.json")).unwrap();
        assert!(build(&state, &Extras::default(), "2.1.2", at(0)).is_none());
    }

    #[test]
    fn hash_ignores_read_at() {
        let a = build(&go_mel(), &Extras::default(), "2.1.2", at(0)).unwrap();
        let b = build(&go_mel(), &Extras::default(), "2.1.2", at(7)).unwrap();
        assert_ne!(a.read_at, b.read_at);
        assert_eq!(a.hash, b.hash);
        assert_eq!(a.hash.len(), 64);
        assert!(a.hash.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        assert_eq!(hash(&a), a.hash);
    }

    #[test]
    fn hash_ignores_only_hash_and_read_at() {
        let a = build(&go_mel(), &Extras::default(), "2.1.2", at(0)).unwrap();
        let mut b = a.clone();
        b.hash = "x".into();
        b.read_at = "y".into();
        assert_eq!(hash(&b), a.hash);
        let mut c = a.clone();
        c.loaded = !c.loaded;
        assert_ne!(hash(&c), a.hash);
        let mut d = a.clone();
        d.sim_brief_factor = None;
        assert_ne!(hash(&d), a.hash);
        let mut e = a.clone();
        e.techlog_version = "2.1.3".into();
        assert_ne!(hash(&e), a.hash);
    }

    #[test]
    fn hash_changes_with_the_items() {
        let a = build(&go_mel(), &Extras::default(), "2.1.2", at(0)).unwrap();
        let mut state = go_mel();
        state.defects.pop();
        let b = build(&state, &Extras::default(), "2.1.2", at(0)).unwrap();
        assert_ne!(a.hash, b.hash);
    }

    #[test]
    fn short_is_the_first_12_chars() {
        let s = build(&go_mel(), &Extras::default(), "2.1.2", at(0)).unwrap();
        assert_eq!(short(&s.hash), s.hash[..12]);
    }

    #[test]
    fn rectified_items_are_left_out_and_items_are_capped() {
        let mut state = go_mel();
        state.defects[0].rectified_utc = Some("2026-11-26T09:00:00+00:00".into());
        let s = build(&state, &Extras::default(), "2.1.2", at(0)).unwrap();
        assert_eq!(s.items.len(), 1);
        assert_eq!(s.items[0].id, 497);

        let one = state.defects[1].clone();
        state.defects = vec![one; 75];
        let s = build(&state, &Extras::default(), "2.1.2", at(0)).unwrap();
        assert_eq!(s.items.len(), MAX_ITEMS);
    }

    #[test]
    fn unknown_category_becomes_null() {
        let mut state = go_mel();
        state.defects[0].category = Some("E".into());
        state.defects[1].category = Some("NO-GO".into());
        let s = build(&state, &Extras::default(), "2.1.2", at(0)).unwrap();
        assert_eq!(s.items[0].category, None);
        assert_eq!(s.items[1].category.as_deref(), Some("NO-GO"));
    }

    #[test]
    fn wire_keys_match_the_server_schema() {
        let mut state = go_mel();
        state.sim.registration = None;
        let s = build(&state, &Extras::default(), "2.1.2", at(0)).unwrap();
        let v = serde_json::to_value(&s).unwrap();
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        let mut want = vec![
            "v",
            "hash",
            "techlogVersion",
            "readAt",
            "loaded",
            "simRegistration",
            "airframe",
            "dispatch",
            "reasons",
            "items",
            "fuelFactorPct",
            "simBriefFactor",
            "aircraft",
            "checks",
        ];
        let mut got = keys.clone();
        got.sort_unstable();
        want.sort_unstable();
        assert_eq!(got, want);
        assert_eq!(v["v"], 1);
        assert_eq!(v["dispatch"], "GO_MEL");
        assert!(v["simRegistration"].is_null());

        let af: Vec<&String> = v["airframe"].as_object().unwrap().keys().collect();
        assert_eq!(af.len(), 5);
        assert_eq!(v["airframe"]["familyLabel"], "Fenix A320");

        let item = v["items"][1].as_object().unwrap();
        let mut item_keys: Vec<&str> = item.keys().map(String::as_str).collect();
        item_keys.sort_unstable();
        let mut want_item = vec![
            "id",
            "melId",
            "ata",
            "title",
            "category",
            "status",
            "raisedUtc",
            "deferredUntil",
            "placard",
            "restrictions",
            "ops",
            "position",
            "label",
            "performanceNote",
            "maint",
            "report",
            "partsExpectedUtc",
            "fixHours",
            "raisedFlightId",
            "fenixFailureName",
        ];
        want_item.sort_unstable();
        assert_eq!(item_keys, want_item);
        assert!(item["position"].is_null());

        // Nested blocks, from the fixture that fills every one of them.
        let (state, extras) = go_mel_with_extras();
        let v = serde_json::to_value(build(&state, &extras, "2.1.2", at(0)).unwrap()).unwrap();
        let sorted = |o: &serde_json::Value, mut want: Vec<&str>| {
            let mut got: Vec<&str> = o.as_object().unwrap().keys().map(String::as_str).collect();
            got.sort_unstable();
            want.sort_unstable();
            assert_eq!(got, want);
        };
        sorted(
            &v["aircraft"],
            vec![
                "ageYears",
                "flightHours",
                "cycles",
                "landings",
                "apuHours",
                "apuStarts",
                "engines",
                "llpCycles",
                "airframeFuelPct",
                "apuFuelPct",
                "lastFlightId",
                "lastTakeoff",
                "lastFlightParts",
                "systemsFhPerFailure",
            ],
        );
        sorted(
            &v["aircraft"]["engines"][0],
            vec!["cyclesSinceShop", "cycles", "egtMarginC", "fodSuspected", "fuelPct"],
        );
        sorted(&v["aircraft"]["lastFlightParts"][0], vec!["item", "pct"]);
        sorted(
            &v["checks"][0],
            vec![
                "key",
                "name",
                "lastDoneUtc",
                "dueUtc",
                "dueFh",
                "dueFc",
                "intervalDays",
                "intervalFh",
                "intervalFc",
                "overdue",
            ],
        );
        sorted(&v["items"][0]["report"], vec!["reporter", "phase", "pattern", "action"]);
    }

    fn go_mel_with_extras() -> (State, Extras) {
        let body = fixture("state-fenix-go-mel.json");
        (parse_state(&body).unwrap(), parse_extras(&body))
    }

    fn built(body: &str) -> Snapshot {
        let state = parse_state(body).unwrap();
        build(&state, &parse_extras(body), "2.1.2", at(0)).unwrap()
    }

    fn edited(f: impl FnOnce(&mut serde_json::Value)) -> String {
        let mut v: serde_json::Value = serde_json::from_str(&fixture("state-fenix-go-mel.json")).unwrap();
        f(&mut v);
        v.to_string()
    }

    #[test]
    fn the_fixture_extras_reach_the_snapshot() {
        let (state, extras) = go_mel_with_extras();
        let s = build(&state, &extras, "2.1.2", at(0)).unwrap();
        let a = s.aircraft.unwrap();
        assert_eq!(a.flight_hours, Some(31208.6));
        assert_eq!(a.engines.len(), 2);
        assert_eq!(a.engines[1].cycles_since_shop, Some(1874.0));
        assert_eq!(a.engines[0].fuel_pct, Some(1.4));
        assert_eq!(a.airframe_fuel_pct, Some(0.6));
        assert_eq!(a.apu_fuel_pct, Some(0.4));
        assert_eq!(a.last_flight_id, Some(118.0));
        assert_eq!(a.last_takeoff.as_deref(), Some("FLEX 52"));
        assert_eq!(a.last_flight_parts.len(), 2);
        assert_eq!(a.systems_fh_per_failure, Some(162.4));
        let checks = s.checks.unwrap();
        assert_eq!(checks[0].key, "daily");
        assert_eq!(s.items[0].raised_flight_id, Some(118));
        assert_eq!(s.items[0].fix_hours, Some(3.0));
        assert_eq!(s.items[0].report.as_ref().unwrap().reporter.as_deref(), Some("Captain"));
        assert!(s.items[0].maint.is_some());
    }

    #[test]
    fn extras_are_in_the_snapshot_with_caps() {
        let long = "é".repeat(500);
        let body = edited(|v| {
            v["defects"][0]["maint"] = long.clone().into();
            v["defects"][0]["fenixFailureName"] = long.clone().into();
            for k in ["reporter", "phase", "pattern", "action"] {
                v["defects"][0]["report"][k] = long.clone().into();
            }
            v["airframe"]["engineLoad"]["lastTakeoff"] = long.clone().into();
            v["airframe"]["engineLoad"]["lastFlightParts"] = (0..12)
                .map(|_| serde_json::json!({ "item": long, "pct": 0.1 }))
                .collect();
            let check = v["checks"][0].clone();
            v["checks"] = (0..15).map(|_| check.clone()).collect();
            v["checks"][0]["key"] = long.clone().into();
            v["checks"][0]["name"] = long.clone().into();
            v["airframe"]["engCycles"] = serde_json::json!([1, 2, 3, 4, 5, 6]);
        });
        let s = built(&body);
        let i = &s.items[0];
        assert_eq!(i.maint.as_ref().unwrap().chars().count(), 200);
        assert_eq!(i.fenix_failure_name.as_ref().unwrap().chars().count(), 120);
        let r = i.report.as_ref().unwrap();
        for f in [&r.reporter, &r.phase, &r.pattern, &r.action] {
            assert_eq!(f.as_ref().unwrap().chars().count(), 60);
        }
        let a = s.aircraft.unwrap();
        assert_eq!(a.last_takeoff.as_ref().unwrap().chars().count(), 24);
        assert_eq!(a.last_flight_parts.len(), 8);
        assert_eq!(a.last_flight_parts[0].item.chars().count(), 60);
        assert_eq!(a.engines.len(), 4);
        let checks = s.checks.unwrap();
        assert_eq!(checks.len(), 12);
        assert_eq!(checks[0].key.chars().count(), 24);
        assert_eq!(checks[0].name.chars().count(), 40);
    }

    #[test]
    fn out_of_range_numbers_become_null() {
        let body = edited(|v| {
            v["airframe"]["performance"]["airframePct"] = 80.0.into();
            v["airframe"]["performance"]["apuPct"] = (-51.0).into();
            v["airframe"]["cycles"] = (-3.0).into();
            v["defects"][0]["fixHours"] = 5000.0.into();
            v["defects"][0]["raisedFlightId"] = 1.5.into();
            v["defects"][1]["raisedFlightId"] = (-2).into();
        });
        let s = built(&body);
        let a = s.aircraft.unwrap();
        assert_eq!(a.airframe_fuel_pct, None);
        assert_eq!(a.apu_fuel_pct, None);
        assert_eq!(a.cycles, None);
        assert_eq!(a.flight_hours, Some(31208.6));
        assert_eq!(s.items[0].fix_hours, None);
        assert_eq!(s.items[0].raised_flight_id, None);
        assert_eq!(s.items[1].raised_flight_id, None);
    }

    #[test]
    fn the_hash_does_not_change_when_only_the_clock_fields_change() {
        let a = built(&fixture("state-fenix-go-mel.json"));
        let body = edited(|v| {
            v["today"] = "2030-01-01".into();
            v["notices"] = serde_json::json!([{ "text": "something new" }]);
            for c in v["checks"].as_array_mut().unwrap() {
                c["hoursLeft"] = 123.456.into();
            }
        });
        let b = built(&body);
        assert_eq!(a.hash, b.hash);
        // Counters tick in flight: a change inside the hour keeps the hash,
        // crossing a whole hour changes it. The sent value keeps its decimal.
        let c = built(&edited(|v| v["airframe"]["flightHours"] = 31209.1.into()));
        assert_eq!(a.hash, c.hash);
        assert_eq!(c.aircraft.as_ref().unwrap().flight_hours, Some(31209.1));
        let d = built(&edited(|v| v["airframe"]["flightHours"] = 31209.6.into()));
        assert_ne!(a.hash, d.hash);
        let e = built(&edited(|v| v["airframe"]["apuHours"] = 9120.9.into()));
        assert_ne!(a.hash, e.hash);
    }

    #[test]
    fn caps_count_utf16_units_like_the_server() {
        let emoji = "\u{1F600}".repeat(500);
        assert_eq!(clip(&emoji, 200).encode_utf16().count(), 200);
        assert_eq!(clip(&emoji, 7).encode_utf16().count(), 6);
        let body = edited(|v| {
            v["defects"][0]["maint"] = emoji.clone().into();
            v["airframe"]["engineLoad"]["lastTakeoff"] = emoji.clone().into();
            v["checks"][0]["name"] = emoji.clone().into();
        });
        let s = built(&body);
        assert!(s.items[0].maint.as_ref().unwrap().encode_utf16().count() <= 200);
        assert!(s.aircraft.unwrap().last_takeoff.unwrap().encode_utf16().count() <= 24);
        assert!(s.checks.unwrap()[0].name.encode_utf16().count() <= 40);
    }

    #[test]
    fn an_unreadable_block_is_sent_as_null() {
        let body = fixture("state-checks-broken.json");
        let s = built(&body);
        assert!(s.aircraft.is_some());
        assert!(s.checks.is_none());
        let v = serde_json::to_value(&s).unwrap();
        assert!(v["checks"].is_null());
        assert!(v.as_object().unwrap().contains_key("checks"));

        let none = build(&parse_state(&body).unwrap(), &Extras::default(), "2.1.2", at(0)).unwrap();
        let v = serde_json::to_value(&none).unwrap();
        assert!(v["aircraft"].is_null() && v["checks"].is_null());
        assert!(v["items"][0]["report"].is_null());
        assert!(v["items"][0].as_object().unwrap().contains_key("maint"));
    }
}
