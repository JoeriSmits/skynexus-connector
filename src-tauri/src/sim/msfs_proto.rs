//! SimConnect constants, message layouts and decoding, kept free of FFI so
//! it compiles and is tested on every platform. The FFI half is `msfs.rs`
//! (Windows only).
//!
//! Layouts follow `SimConnect.h` from the MSFS SDK, which packs structs to
//! 1 byte (`#pragma pack(push, 1)`), so every read here is unaligned.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::rate::RateMode;
use super::SimExtras;
use crate::frame::units::LB_TO_KG;
use crate::frame::{infer_on_ground, valid_position, Own, Traffic};

pub const SIMCONNECT_DLL: &str = "SimConnect.dll";

/// The status line when the DLL is not beside the exe.
pub const MISSING_DLL_HINT: &str = "SimConnect.dll missing next to the app; reinstall the SkyNexus Connector";

/// The only place `SimConnect.dll` is ever loaded from: the folder of the
/// running exe, as an absolute path. A relative or parentless exe path gives
/// None, so the loader never falls back to the current directory or `PATH`
/// (DLL search-order hijacking).
pub fn simconnect_path(exe: &Path) -> Option<PathBuf> {
    if !exe.is_absolute() {
        return None;
    }
    let dir = exe.parent().filter(|d| !d.as_os_str().is_empty())?;
    Some(dir.join(SIMCONNECT_DLL))
}

// SIMCONNECT_RECV_ID
pub const RECV_ID_NULL: u32 = 0;
pub const RECV_ID_EXCEPTION: u32 = 1;
pub const RECV_ID_OPEN: u32 = 2;
pub const RECV_ID_QUIT: u32 = 3;
pub const RECV_ID_EVENT: u32 = 4;
pub const RECV_ID_EVENT_FILENAME: u32 = 6;
pub const RECV_ID_SIMOBJECT_DATA: u32 = 8;
pub const RECV_ID_SIMOBJECT_DATA_BYTYPE: u32 = 9;
pub const RECV_ID_SYSTEM_STATE: u32 = 15;

/// The system state that tells a flight from the menus: `dwInteger` is 1
/// while the user is in control of an aircraft, 0 in the menus and while a
/// flight loads.
pub const SYSTEM_STATE_SIM: &str = "Sim";

// SIMCONNECT_DATATYPE
pub const DATATYPE_FLOAT64: u32 = 4;
pub const DATATYPE_STRING8: u32 = 5;
pub const DATATYPE_STRING32: u32 = 6;
pub const DATATYPE_STRING64: u32 = 7;
pub const DATATYPE_STRING256: u32 = 9;

// SIMCONNECT_PERIOD
pub const PERIOD_SECOND: u32 = 4;
pub const PERIOD_VISUAL_FRAME: u32 = 2;

/// Visual frames skipped between own-aircraft samples at `--hz 2` in the
/// air (SimConnect's `interval`: 0 is every frame, 1 every other): every
/// 11th frame is 3 to 5 Hz at 30 to 60 fps, and the pacer trims it to 2 Hz.
pub const VISUAL_FRAME_INTERVAL: u32 = 10;

/// The same on the ground and slow, where the pacer sends 4 Hz: every 3rd
/// frame is 5 Hz at 15 fps and 20 Hz at 60 fps, so even a busy airport
/// that drags the sim down to 15 fps gives a fresh sample for each frame.
/// The driver polls every 50 ms, so at most about 20 samples a second are
/// read; the pacer trims them to 4 Hz.
pub const GROUND_VISUAL_FRAME_INTERVAL: u32 = 2;
// Every (interval + 1)th frame must give 4 Hz or more at 15 fps.
const _: () = assert!(15 >= 4 * (GROUND_VISUAL_FRAME_INTERVAL + 1));

/// The own-aircraft request period and interval: on the ground and slow,
/// every 3rd visual frame (SimConnect has no sub-second fixed period); in
/// the air, once per second at 1 Hz and every 11th visual frame at 2 Hz.
/// The CHANGED flag stays on in all of them.
pub fn own_request_period(air_hz: u32, mode: RateMode) -> (u32, u32) {
    match mode {
        RateMode::Ground => (PERIOD_VISUAL_FRAME, GROUND_VISUAL_FRAME_INTERVAL),
        RateMode::Air if air_hz <= 1 => (PERIOD_SECOND, 0),
        RateMode::Air => (PERIOD_VISUAL_FRAME, VISUAL_FRAME_INTERVAL),
    }
}

/// A traffic target this close to the own aircraft is the own aircraft
/// itself (or its shadow from a pilot client): 30 m and 100 ft.
pub const OWN_ECHO_M: f64 = 30.0;
pub const OWN_ECHO_FT: f64 = 100.0;

/// Drops targets that sit on the own aircraft.
pub fn drop_own_echo(traffic: Vec<Traffic>, own: &Own) -> Vec<Traffic> {
    traffic
        .into_iter()
        .filter(|t| {
            let dlat = (t.lat - own.lat).to_radians();
            let dlon = (t.lon - own.lon).to_radians() * ((t.lat + own.lat) / 2.0).to_radians().cos();
            let metres = 6_371_000.0 * dlat.hypot(dlon);
            !(metres < OWN_ECHO_M && (t.alt_ft - own.alt_ft).abs() < OWN_ECHO_FT)
        })
        .collect()
}

// SIMCONNECT_DATA_REQUEST_FLAG
pub const DATA_REQUEST_FLAG_CHANGED: u32 = 0x1;

// SIMCONNECT_SIMOBJECT_TYPE
pub const SIMOBJECT_TYPE_AIRCRAFT: u32 = 2;
pub const SIMOBJECT_TYPE_HELICOPTER: u32 = 3;

pub const OBJECT_ID_USER: u32 = 0;
pub const UNUSED: u32 = 0xFFFF_FFFF;

/// The user aircraft's object id inside by-type answers.
pub const USER_OBJECT_IN_BYTYPE: u32 = 1;

// Our ids.
pub const DEF_OWN: u32 = 1;
pub const DEF_TRAFFIC: u32 = 2;
pub const REQ_OWN: u32 = 1;
pub const REQ_TRAFFIC_AIRCRAFT: u32 = 2;
pub const REQ_TRAFFIC_HELICOPTER: u32 = 3;
pub const REQ_SIM_STATE: u32 = 4;
pub const DEF_TITLE: u32 = 3;
pub const REQ_TITLE: u32 = 5;
pub const DEF_GSX: u32 = 4;
pub const REQ_GSX: u32 = 6;
pub const DEF_WEIGHT: u32 = 5;
pub const REQ_WEIGHT: u32 = 7;
pub const DEF_DEICING: u32 = 6;
pub const REQ_DEICING: u32 = 8;
pub const DEF_CLOCK: u32 = 7;
pub const REQ_CLOCK: u32 = 9;
pub const DEF_DETAILS: u32 = 8;
pub const REQ_DETAILS_AIRCRAFT: u32 = 10;
pub const REQ_DETAILS_HELICOPTER: u32 = 11;

// Our ids of the sim's system events.
pub const EVENT_FLIGHT_LOADED: u32 = 1;
pub const EVENT_POSITION_CHANGED: u32 = 2;
pub const EVENT_CRASHED: u32 = 3;
/// The events that say the sim, not the pilot, moved the aircraft, and a crash.
pub const SYSTEM_EVENTS: [(u32, &str); 3] = [
    (EVENT_FLIGHT_LOADED, "FlightLoaded"),
    (EVENT_POSITION_CHANGED, "PositionChanged"),
    (EVENT_CRASHED, "Crashed"),
];

/// Traffic radius in metres (the API maximum is 200 000).
pub const TRAFFIC_RADIUS_M: u32 = 80_000;
pub const TRAFFIC_EVERY: Duration = Duration::from_secs(2);
/// What traffic is and where it goes hardly ever changes.
pub const DETAILS_EVERY: Duration = Duration::from_secs(10);
/// Details of an aircraft that did not come again for this long are dropped.
const DETAILS_KEPT: Duration = Duration::from_secs(60);

/// A datum: simvar name, units, type, epsilon for the changed-only flag.
pub struct Datum {
    pub name: &'static str,
    pub units: Option<&'static str>,
    pub datatype: u32,
    pub epsilon: f32,
}

pub const fn f64d(name: &'static str, units: &'static str, epsilon: f32) -> Datum {
    Datum {
        name,
        units: Some(units),
        datatype: DATATYPE_FLOAT64,
        epsilon,
    }
}

const ATC_ID: Datum = Datum {
    name: "ATC ID",
    units: None,
    datatype: DATATYPE_STRING32,
    epsilon: 0.0,
};

/// Own aircraft, in definition order: 10 doubles then a 32-byte string.
/// The latitude and longitude epsilon matches the frame's 6 decimals (about
/// 0.1 m), so a docking aircraft creeping at walking pace still reports
/// every step.
pub const OWN_DATUMS: [Datum; 11] = [
    f64d("PLANE LATITUDE", "degrees", 0.000_001),
    f64d("PLANE LONGITUDE", "degrees", 0.000_001),
    f64d("PLANE ALTITUDE", "feet", 1.0),
    f64d("GROUND VELOCITY", "knots", 0.5),
    f64d("PLANE HEADING DEGREES TRUE", "degrees", 0.5),
    f64d("GPS GROUND TRUE TRACK", "degrees", 0.5),
    f64d("VERTICAL SPEED", "feet per minute", 20.0),
    f64d("SIM ON GROUND", "bool", 0.0),
    f64d("PLANE ALT ABOVE GROUND", "feet", 1.0),
    // Total fuel on board. A coarse epsilon: the frame keeps whole kilograms
    // and fuel alone never makes the driver send a frame.
    f64d("FUEL TOTAL QUANTITY WEIGHT", "pounds", 5.0),
    ATC_ID,
];
pub const OWN_DATA_LEN: usize = 10 * 8 + 32;

/// Traffic, in definition order: 7 doubles then a 32-byte string.
pub const TRAFFIC_DATUMS: [Datum; 8] = [
    f64d("PLANE LATITUDE", "degrees", 0.0),
    f64d("PLANE LONGITUDE", "degrees", 0.0),
    f64d("PLANE ALTITUDE", "feet", 0.0),
    f64d("GROUND VELOCITY", "knots", 0.0),
    f64d("PLANE HEADING DEGREES TRUE", "degrees", 0.0),
    f64d("SIM ON GROUND", "bool", 0.0),
    f64d("PLANE ALT ABOVE GROUND", "feet", 0.0),
    ATC_ID,
];
pub const TRAFFIC_DATA_LEN: usize = 7 * 8 + 32;

/// What traffic is and where it flies, in a definition of its own: one that
/// is refused or comes short costs no positions.
pub const DETAILS_DATUMS: [Datum; 3] = [
    text("ATC MODEL", DATATYPE_STRING64),
    text("AI TRAFFIC FROMAIRPORT", DATATYPE_STRING8),
    text("AI TRAFFIC TOAIRPORT", DATATYPE_STRING8),
];
pub const DETAILS_DATA_LEN: usize = 64 + 8 + 8;

const fn text(name: &'static str, datatype: u32) -> Datum {
    Datum {
        name,
        units: None,
        datatype,
        epsilon: 0.0,
    }
}

/// An aircraft's type and route, as far as the sim knows them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Details {
    pub kind: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
}

/// None for a block of another size: a sim leaves a refused datum out, and
/// everything behind it would be read as another.
pub fn decode_details(d: &[u8]) -> Option<Details> {
    if d.len() != DETAILS_DATA_LEN {
        return None;
    }
    let airport = |off| {
        str_at(d, off, 8)
            .map(|s| s.to_ascii_uppercase())
            .filter(|s| s.len() == 4 && s.bytes().all(|c| c.is_ascii_alphanumeric()))
    };
    Some(Details {
        kind: str_at(d, 0, 64).and_then(|s| type_designator(&s)),
        from: airport(64),
        to: airport(72),
    })
}

/// The ICAO type designator in an `ATC MODEL`: plain ("A20N"), or inside the
/// name of a translated text ("TT:ATCCOM.AC_MODEL_A320.0.text", with a space
/// or an underscore). None for anything that does not look like one
/// ("A320neo", "738"): the map then draws its standard aircraft.
pub fn type_designator(model: &str) -> Option<String> {
    let s = model.trim().to_ascii_uppercase();
    let s = match s.split_once("AC_MODEL") {
        Some((_, rest)) => rest.trim_start_matches(['_', ' ']).split('.').next()?.trim(),
        None => s.trim_start_matches("$$:").trim(),
    };
    let ok = (2..=4).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_uppercase())
        && s.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    ok.then(|| s.to_string())
}

/// The latest details per sim object.
#[derive(Debug, Default)]
pub struct DetailsBook(HashMap<u32, (Details, Instant)>);

impl DetailsBook {
    pub fn push(&mut self, msg: &ObjectData<'_>, now: Instant) {
        if msg.object_id == USER_OBJECT_IN_BYTYPE {
            return;
        }
        if let Some(d) = decode_details(msg.data) {
            self.0.insert(msg.object_id, (d, now));
        }
    }

    pub fn forget_old(&mut self, now: Instant) {
        self.0.retain(|_, (_, at)| now.duration_since(*at) <= DETAILS_KEPT);
    }

    pub fn fill(&self, traffic: &mut [Traffic]) {
        for t in traffic {
            let known = t.id.parse().ok().and_then(|id: u32| self.0.get(&id));
            if let Some((d, _)) = known {
                (t.kind, t.from, t.to) = (d.kind.clone(), d.from.clone(), d.to.clone());
            }
        }
    }
}

/// The loaded aircraft's title (for example "FenixA320 Fenix House Livery"),
/// in a definition of its own: asked once per second with the changed-only
/// flag, so it costs one message per aircraft, not 256 bytes per frame.
pub const TITLE_DATUMS: [Datum; 1] = [Datum {
    name: "TITLE",
    units: None,
    datatype: DATATYPE_STRING256,
    epsilon: 0.0,
}];
pub const TITLE_DATA_LEN: usize = 256;

/// The title from a `TITLE_DATUMS` block; None when empty.
pub fn decode_title(d: &[u8]) -> Option<String> {
    let raw = d.get(..TITLE_DATA_LEN)?;
    let end = raw.iter().position(|c| *c == 0).unwrap_or(raw.len());
    let s = String::from_utf8_lossy(&raw[..end]).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// GSX Pro's L:vars, in a definition of their own so that a failure here
/// never touches own-ship reading: couatl started, passengers boarding in
/// total, passengers, cargo boarding percent. L:vars are added by name with
/// the `L:` prefix (SU12+).
pub const GSX_DATUMS: [Datum; 4] = [
    f64d("L:FSDT_GSX_COUATL_STARTED", "number", 0.0),
    f64d("L:FSDT_GSX_NUMPASSENGERS_BOARDING_TOTAL", "number", 0.0),
    f64d("L:FSDT_GSX_NUMPASSENGERS", "number", 0.0),
    f64d("L:FSDT_GSX_BOARDING_CARGO_PERCENT", "number", 0.0),
];
pub const GSX_DATA_LEN: usize = GSX_DATUMS.len() * 8;

/// A GSX L:var block. Counts are rounded and clamped, the percentage to
/// 100; NaN or negative reads as 0. All None when the block is too short.
pub fn decode_gsx(d: &[u8]) -> SimExtras {
    if d.len() < GSX_DATA_LEN {
        return SimExtras::default();
    }
    let count = |off: usize| {
        let v = f64_at(d, off)?;
        Some(if v.is_finite() && v > 0.0 {
            v.round().min(u32::MAX as f64) as u32
        } else {
            0
        })
    };
    SimExtras {
        couatl_started: f64_at(d, 0).map(|v| v >= 0.5),
        pax_board: count(8),
        pax_total: count(16),
        cargo_pct: count(24).map(|p| p.min(100) as u8),
        // Comes on its own ([`decode_deicing`]).
        deicing_type: None,
    }
}

/// The de-icing fluid, in a definition of its own: a sim drops a datum it
/// refuses from the block, and with this one behind the four above a block
/// without one of those would have their size.
pub const DEICING_DATUMS: [Datum; 1] = [f64d("L:FSDT_GSX_DEICING_TYPE", "number", 0.0)];
pub const DEICING_DATA_LEN: usize = 8;

/// The fluid from a de-icing block, 1 to 4; None for anything else.
pub fn decode_deicing(d: &[u8]) -> Option<u8> {
    let v = f64_at(d, 0)?.round();
    (1.0..=4.0).contains(&v).then_some(v as u8)
}

/// The weight of the whole aircraft, in a definition of its own: the blocks
/// above stay as they are, and a sim that refuses it costs nothing else.
pub const WEIGHT_DATUMS: [Datum; 1] = [f64d("TOTAL WEIGHT", "pounds", 0.0)];
pub const WEIGHT_DATA_LEN: usize = 8;

/// Seconds between the answers of the slow requests (GSX's L:vars, the
/// weight), as SimConnect's interval: this many are left out in between.
pub const SLOW_INTERVAL: u32 = 4;

/// A weight block in kilograms.
pub fn decode_weight(d: &[u8]) -> Option<f64> {
    f64_at(d, 0).map(|lb| lb * LB_TO_KG).filter(|kg| kg.is_finite())
}

/// The simulator's own UTC clock, seconds since midnight, in a definition of
/// its own for the same reason.
pub const CLOCK_DATUMS: [Datum; 1] = [f64d("ZULU TIME", "seconds", 0.0)];
pub const CLOCK_DATA_LEN: usize = 8;

/// The sim clock from its block.
pub fn decode_clock(d: &[u8]) -> Option<f64> {
    f64_at(d, 0).filter(|s| s.is_finite())
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn f64_at(b: &[u8], off: usize) -> Option<f64> {
    Some(f64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

fn str_at(b: &[u8], off: usize, len: usize) -> Option<String> {
    let raw = b.get(off..off + len)?;
    let s: String = raw
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as char)
        .collect::<String>()
        .trim()
        .to_string();
    (!s.is_empty()).then_some(s)
}

/// `SIMCONNECT_RECV`: dwSize, dwVersion, dwID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecvHeader {
    pub size: u32,
    pub version: u32,
    pub id: u32,
}

pub fn parse_header(b: &[u8]) -> Option<RecvHeader> {
    Some(RecvHeader {
        size: u32_at(b, 0)?,
        version: u32_at(b, 4)?,
        id: u32_at(b, 8)?,
    })
}

/// `SIMCONNECT_RECV_SIMOBJECT_DATA` (and `_BYTYPE`, same layout): the header,
/// then dwRequestID, dwObjectID, dwDefineID, dwFlags, dwentrynumber, dwoutof,
/// dwDefineCount, then the data block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectData<'a> {
    pub request_id: u32,
    pub object_id: u32,
    pub define_id: u32,
    pub entry: u32,
    pub out_of: u32,
    pub data: &'a [u8],
}

pub const OBJECT_DATA_OFFSET: usize = 12 + 7 * 4;

pub fn parse_object_data(b: &[u8]) -> Option<ObjectData<'_>> {
    Some(ObjectData {
        request_id: u32_at(b, 12)?,
        object_id: u32_at(b, 16)?,
        define_id: u32_at(b, 20)?,
        entry: u32_at(b, 28)?,
        out_of: u32_at(b, 32)?,
        data: b.get(OBJECT_DATA_OFFSET..)?,
    })
}

/// `SIMCONNECT_RECV_EXCEPTION`: dwException, dwSendID, dwIndex.
pub fn parse_exception(b: &[u8]) -> Option<(u32, u32, u32)> {
    Some((u32_at(b, 12)?, u32_at(b, 16)?, u32_at(b, 20)?))
}

/// `SIMCONNECT_RECV_EVENT` (and `_FILENAME`, which adds to its end):
/// uGroupID, uEventID, dwData. The event's id.
pub fn parse_event(b: &[u8]) -> Option<u32> {
    u32_at(b, 16)
}

/// `SIMCONNECT_RECV_SYSTEM_STATE`: dwRequestID, dwInteger (then fFloat and
/// szString, unused here).
pub fn parse_system_state(b: &[u8]) -> Option<(u32, u32)> {
    Some((u32_at(b, 12)?, u32_at(b, 16)?))
}

pub fn decode_own(d: &[u8]) -> Option<Own> {
    if d.len() < OWN_DATA_LEN {
        return None;
    }
    let v = |i: usize| f64_at(d, i * 8);
    let (lat, lon) = (v(0)?, v(1)?);
    // 0,0 is what an object without a position reports.
    if !valid_position(lat, lon) || (lat == 0.0 && lon == 0.0) {
        return None;
    }
    Some(Own {
        lat,
        lon,
        alt_ft: v(2)?,
        gs_kt: v(3)?,
        hdg: v(4)?,
        trk: v(5)?,
        vs_fpm: v(6)?,
        on_ground: v(7)? >= 0.5,
        fuel_kg: Some(v(9)? * LB_TO_KG),
        // Comes on its own ([`decode_weight`]).
        gw_kg: None,
        // As the weight ([`decode_clock`]).
        zulu_sec: None,
        // Come as events ([`SYSTEM_EVENTS`]).
        placed_at: None,
        crashed_at: None,
        callsign: str_at(d, 10 * 8, 32),
        tl: None,
    })
}

pub fn decode_traffic(object_id: u32, d: &[u8]) -> Option<Traffic> {
    if d.len() < TRAFFIC_DATA_LEN {
        return None;
    }
    let v = |i: usize| f64_at(d, i * 8);
    let (lat, lon) = (v(0)?, v(1)?);
    // 0,0 is what an object without a position reports.
    if !valid_position(lat, lon) || (lat == 0.0 && lon == 0.0) {
        return None;
    }
    let gs_kt = v(3)?;
    // vPilot never sets SIM ON GROUND for injected aircraft, so also infer it.
    let on_ground = v(5)? >= 0.5 || infer_on_ground(v(6)?, gs_kt);
    Some(Traffic {
        id: object_id.to_string(),
        callsign: str_at(d, 7 * 8, 32),
        lat,
        lon,
        alt_ft: v(2)?,
        gs_kt,
        hdg: v(4)?,
        on_ground: Some(on_ground),
        // Come on their own ([`DetailsBook`]).
        kind: None,
        from: None,
        to: None,
    })
}

/// Collects by-type answers (one message per object, `entry` of `out_of`)
/// into snapshots per request, and merges aircraft and helicopters.
#[derive(Debug, Default)]
pub struct TrafficAssembler {
    pending: HashMap<u32, Vec<Traffic>>,
    done: HashMap<u32, (Vec<Traffic>, Instant)>,
}

impl TrafficAssembler {
    /// Feeds one by-type message. Returns the merged snapshot when a request
    /// completed with it.
    pub fn push(&mut self, msg: &ObjectData<'_>, now: Instant) -> Option<Vec<Traffic>> {
        if msg.entry <= 1 {
            self.pending.insert(msg.request_id, Vec::new());
        }
        let list = self.pending.entry(msg.request_id).or_default();
        if msg.object_id != USER_OBJECT_IN_BYTYPE {
            if let Some(t) = decode_traffic(msg.object_id, msg.data) {
                list.push(t);
            }
        }
        if msg.out_of == 0 || msg.entry >= msg.out_of {
            let snapshot = self.pending.remove(&msg.request_id).unwrap_or_default();
            self.done.insert(msg.request_id, (snapshot, now));
            return Some(self.merged(now));
        }
        None
    }

    /// Every completed request younger than 5 s (a request with no objects
    /// may never answer, so old snapshots age out).
    pub fn merged(&self, now: Instant) -> Vec<Traffic> {
        let mut keys: Vec<&u32> = self.done.keys().collect();
        keys.sort();
        keys.into_iter()
            .filter_map(|k| self.done.get(k))
            .filter(|(_, at)| now.duration_since(*at) <= Duration::from_secs(5))
            .flat_map(|(list, _)| list.iter().cloned())
            .collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn own_block(lat: f64, lon: f64, on_ground: f64, callsign: &str) -> Vec<u8> {
        let mut d = Vec::new();
        for v in [lat, lon, 364.0, 12.0, 249.0, 250.0, 0.0, on_ground, 0.0, 22_046.226_2] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        let mut s = [0u8; 32];
        s[..callsign.len()].copy_from_slice(callsign.as_bytes());
        d.extend_from_slice(&s);
        d
    }

    pub fn traffic_block(lat: f64, gs: f64, sim_on_ground: f64, agl: f64, callsign: &str) -> Vec<u8> {
        let mut d = Vec::new();
        for v in [lat, 8.6, 3000.0, gs, 70.0, sim_on_ground, agl] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        let mut s = [0u8; 32];
        s[..callsign.len()].copy_from_slice(callsign.as_bytes());
        d.extend_from_slice(&s);
        d
    }

    /// A whole `SIMCONNECT_RECV_SIMOBJECT_DATA[_BYTYPE]` message.
    pub fn object_message(id: u32, req: u32, obj: u32, def: u32, entry: u32, out_of: u32, data: &[u8]) -> Vec<u8> {
        let mut m = Vec::new();
        let size = (OBJECT_DATA_OFFSET + data.len()) as u32;
        for v in [size, 6, id, req, obj, def, 0, entry, out_of, 1] {
            m.extend_from_slice(&v.to_le_bytes());
        }
        m.extend_from_slice(data);
        m
    }

    fn details_block(model: &str, from: &str, to: &str) -> Vec<u8> {
        let mut d = Vec::new();
        for (s, len) in [(model, 64), (from, 8), (to, 8)] {
            let mut field = vec![0u8; len];
            field[..s.len()].copy_from_slice(s.as_bytes());
            d.extend(field);
        }
        d
    }

    #[test]
    fn a_type_is_read_from_every_form_or_not_at_all() {
        for (model, want) in [
            ("A20N", Some("A20N")),
            (" b738 ", Some("B738")),
            ("TT:ATCCOM.AC_MODEL_A320.0.text", Some("A320")),
            ("TT:ATCCOM.AC_MODEL B78X.0.text", Some("B78X")),
            ("ATCCOM.AC_MODEL C172.0.text", Some("C172")),
            ("$$:DH8D", Some("DH8D")),
            ("A320neo", None),
            ("738", None),
            ("TT:ATCCOM.AC_MODEL_.0.text", None),
            ("<b>", None),
            ("", None),
        ] {
            assert_eq!(type_designator(model).as_deref(), want, "{model}");
        }
    }

    #[test]
    fn details_join_their_aircraft_and_age_out() {
        let now = Instant::now();
        let mut book = DetailsBook::default();
        let push = |book: &mut DetailsBook, obj: u32, data: &[u8]| {
            let m = object_message(9, REQ_DETAILS_AIRCRAFT, obj, DEF_DETAILS, 1, 1, data);
            book.push(&parse_object_data(&m).unwrap(), now);
        };
        push(&mut book, 7, &details_block("A20N", "EHAM", "eglc"));
        push(&mut book, 8, &details_block("", "", "X"));
        // A datum refused: the block is short, and none of it is read.
        push(&mut book, 9, &details_block("A20N", "EHAM", "EGLC")[..72]);
        push(&mut book, USER_OBJECT_IN_BYTYPE, &details_block("A20N", "EHAM", "EGLC"));

        let block = traffic_block(50.0, 200.0, 0.0, 9000.0, "KLM1");
        let mut list: Vec<Traffic> = [7, 8, 9, 10]
            .iter()
            .filter_map(|id| decode_traffic(*id, &block))
            .collect();
        book.fill(&mut list);
        let of = |t: &Traffic| (t.kind.clone(), t.from.clone(), t.to.clone());
        let s = |v: &str| Some(v.to_string());
        assert_eq!(of(&list[0]), (s("A20N"), s("EHAM"), s("EGLC")));
        assert!(list[1..].iter().all(|t| of(t) == (None, None, None)));

        book.forget_old(now + DETAILS_KEPT + Duration::from_secs(1));
        assert!(book.0.is_empty());
    }

    #[test]
    fn an_event_gives_its_id() {
        let words = |list: &[u32]| list.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
        let m = words(&[24, 6, RECV_ID_EVENT, UNUSED, EVENT_CRASHED, 0]);
        assert_eq!(parse_event(&m), Some(EVENT_CRASHED));
        assert_eq!(parse_event(&m[..16]), None);
    }

    #[test]
    fn gsx_block_decodes_and_clamps() {
        let bytes = |vals: [f64; 4]| vals.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
        let want = |started, board, total, pct| SimExtras {
            couatl_started: Some(started),
            pax_board: Some(board),
            pax_total: Some(total),
            cargo_pct: Some(pct),
            deicing_type: None,
        };
        let d = bytes([1.0, 12.4, -3.0, 34.6]);
        assert_eq!(decode_gsx(&d), want(true, 12, 0, 35));
        assert_eq!(
            decode_gsx(&bytes([0.0, 1.0, 2.0, 250.0])),
            want(false, 1, 2, 100),
            "at most 100"
        );
        assert_eq!(
            decode_gsx(&bytes([0.0, f64::NAN, f64::INFINITY, f64::NAN])),
            want(false, 0, 0, 0)
        );
        assert_eq!(decode_gsx(&d[..24]), SimExtras::default(), "too short");
        // One of the four refused: the block is short, and none of it is read.
        assert_eq!(
            decode_gsx(&bytes([1.0, 2.0, 3.0, 4.0])[..GSX_DATA_LEN - 8]),
            SimExtras::default()
        );
        let names: Vec<&str> = GSX_DATUMS.iter().map(|d| d.name).collect();
        assert!(!names.contains(&DEICING_DATUMS[0].name), "it would fill the gap");
    }

    #[test]
    fn the_fluid_is_1_to_4_and_an_l_var_nobody_set_is_none() {
        for (v, fluid) in [
            (0.0, None),
            (0.4, None),
            (1.0, Some(1)),
            (2.0, Some(2)),
            (3.0, Some(3)),
            (4.0, Some(4)),
            (5.0, None),
            (-1.0, None),
            (f64::NAN, None),
            (f64::INFINITY, None),
        ] {
            assert_eq!(decode_deicing(&f64::to_le_bytes(v)), fluid, "{v}");
        }
        assert_eq!(decode_deicing(&f64::to_le_bytes(4.0)[..7]), None, "short block");
        assert_eq!(decode_deicing(&[]), None, "refused");
    }

    #[test]
    fn the_weight_has_a_block_of_its_own_and_leaves_the_others_alone() {
        let lb = 141_800.0_f64;
        let m = object_message(
            RECV_ID_SIMOBJECT_DATA,
            REQ_WEIGHT,
            OBJECT_ID_USER,
            DEF_WEIGHT,
            1,
            1,
            &lb.to_le_bytes(),
        );
        let od = parse_object_data(&m).unwrap();
        assert_eq!((od.request_id, od.define_id), (REQ_WEIGHT, DEF_WEIGHT));
        assert!(
            (decode_weight(od.data).unwrap() - 64_319.4).abs() < 0.1,
            "pounds become kilograms"
        );
        assert_eq!(decode_weight(&od.data[..7]), None, "short block");
        for bad in [f64::NAN, f64::INFINITY] {
            assert_eq!(decode_weight(&bad.to_le_bytes()), None);
        }
        // Another block is never taken for it, nor it for another.
        assert!(decode_own(od.data).is_none());
        assert_eq!(decode_gsx(od.data), SimExtras::default());
        let mut defs = [
            DEF_OWN,
            DEF_TRAFFIC,
            DEF_TITLE,
            DEF_GSX,
            DEF_WEIGHT,
            DEF_DEICING,
            DEF_CLOCK,
        ];
        let mut reqs = [
            REQ_OWN,
            REQ_TRAFFIC_AIRCRAFT,
            REQ_TRAFFIC_HELICOPTER,
            REQ_SIM_STATE,
            REQ_TITLE,
            REQ_GSX,
            REQ_WEIGHT,
            REQ_DEICING,
            REQ_CLOCK,
        ];
        defs.sort();
        reqs.sort();
        assert!(defs.windows(2).all(|w| w[0] < w[1]) && reqs.windows(2).all(|w| w[0] < w[1]));
        assert_eq!((OWN_DATA_LEN, TRAFFIC_DATA_LEN, GSX_DATA_LEN), (112, 88, 32));
        assert_eq!(decode_own(&own_block(50.0, 8.0, 0.0, "")).unwrap().gw_kg, None);
    }

    #[test]
    fn reads_the_sim_clock() {
        assert_eq!(decode_clock(&69_300.25f64.to_le_bytes()), Some(69_300.25));
        assert_eq!(decode_clock(&[0u8; 7]), None, "short block");
        assert_eq!(decode_clock(&f64::NAN.to_le_bytes()), None);
        assert_eq!(decode_own(&own_block(50.0, 8.0, 0.0, "")).unwrap().zulu_sec, None);
    }

    #[test]
    fn simconnect_is_only_resolved_beside_an_absolute_exe() {
        // temp_dir() is absolute on every platform (C:\... on Windows, /... elsewhere).
        let dir = std::env::temp_dir().join("SkyNexus Connector");
        let exe = dir.join("skynexus-connector.exe");
        let dll = simconnect_path(&exe).unwrap();
        assert!(dll.is_absolute());
        assert_eq!(dll, dir.join("SimConnect.dll"));
        assert_eq!(dll.parent(), exe.parent());

        assert_eq!(
            simconnect_path(Path::new("skynexus-connector.exe")),
            None,
            "bare name: would search"
        );
        assert_eq!(
            simconnect_path(Path::new("bin/skynexus-connector.exe")),
            None,
            "relative"
        );
        assert_eq!(simconnect_path(Path::new("")), None);
        // a filesystem root has no parent folder to look in
        let root = exe.ancestors().last().unwrap();
        assert_eq!(simconnect_path(root), None);
    }

    #[test]
    fn data_lengths_match_the_definitions() {
        let len = |ds: &[Datum]| -> usize {
            ds.iter()
                .map(|d| match d.datatype {
                    DATATYPE_FLOAT64 => 8,
                    DATATYPE_STRING256 => 256,
                    _ => 32,
                })
                .sum()
        };
        assert_eq!(len(&OWN_DATUMS), OWN_DATA_LEN);
        assert_eq!(len(&TRAFFIC_DATUMS), TRAFFIC_DATA_LEN);
        assert_eq!(len(&TITLE_DATUMS), TITLE_DATA_LEN);
        assert_eq!(len(&WEIGHT_DATUMS), WEIGHT_DATA_LEN);
        assert_eq!(len(&GSX_DATUMS), GSX_DATA_LEN);
        assert_eq!(len(&DEICING_DATUMS), DEICING_DATA_LEN);
    }

    fn title_block(title: &str) -> Vec<u8> {
        let mut d = vec![0u8; TITLE_DATA_LEN];
        d[..title.len()].copy_from_slice(title.as_bytes());
        d
    }

    #[test]
    fn decodes_the_aircraft_title() {
        let t = "FenixA320 Fenix House Livery";
        let m = object_message(
            RECV_ID_SIMOBJECT_DATA,
            REQ_TITLE,
            OBJECT_ID_USER,
            DEF_TITLE,
            1,
            1,
            &title_block(t),
        );
        let od = parse_object_data(&m).unwrap();
        assert_eq!(od.request_id, REQ_TITLE);
        assert_eq!(decode_title(od.data).as_deref(), Some(t));
        assert_eq!(decode_title(&title_block("  ")), None, "blank");
        assert_eq!(decode_title(&title_block("")), None);
        assert_eq!(decode_title(&[0u8; 10]), None, "short block");
        let full = vec![b'A'; TITLE_DATA_LEN];
        assert_eq!(decode_title(&full).unwrap().len(), 256, "no NUL");
        let utf8 = decode_title(&title_block("Airbus A320 Néo"));
        assert_eq!(utf8.as_deref(), Some("Airbus A320 Néo"));
    }

    #[test]
    fn decodes_own_aircraft_messages() {
        let m = object_message(
            RECV_ID_SIMOBJECT_DATA,
            REQ_OWN,
            OBJECT_ID_USER,
            DEF_OWN,
            1,
            1,
            &own_block(50.0379, 8.5622, 1.0, "DEMO01"),
        );
        let h = parse_header(&m).unwrap();
        assert_eq!(h.id, RECV_ID_SIMOBJECT_DATA);
        assert_eq!(h.size as usize, m.len());
        let od = parse_object_data(&m).unwrap();
        assert_eq!((od.request_id, od.define_id), (REQ_OWN, DEF_OWN));
        let own = decode_own(od.data).unwrap();
        assert_eq!(own.lat, 50.0379);
        assert!(own.on_ground);
        assert_eq!(own.trk, 250.0);
        assert_eq!(own.callsign.as_deref(), Some("DEMO01"));
        assert!(
            (own.fuel_kg.unwrap() - 10_000.0).abs() < 0.01,
            "pounds become kilograms"
        );
        assert!(decode_own(&od.data[..50]).is_none(), "short block");
        assert!(decode_own(&own_block(f64::NAN, 8.0, 0.0, "")).is_none());
        assert_eq!(decode_own(&own_block(50.0, 8.0, 0.0, "")).unwrap().callsign, None);
    }

    #[test]
    fn null_island_is_not_a_position() {
        assert!(decode_own(&own_block(0.0, 0.0, 0.0, "")).is_none());
        assert!(decode_traffic(17, &traffic_block_at(0.0, 0.0)).is_none());
        assert!(
            decode_traffic(17, &traffic_block_at(0.0, 8.6)).is_some(),
            "the equator is fine"
        );
    }

    fn traffic_block_at(lat: f64, lon: f64) -> Vec<u8> {
        let mut d = Vec::new();
        for v in [lat, lon, 3000.0, 200.0, 70.0, 0.0, 3000.0] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d.extend_from_slice(&[0u8; 32]);
        d
    }

    #[test]
    fn own_echo_is_dropped() {
        let own = decode_own(&own_block(50.0, 8.6, 0.0, "")).unwrap(); // alt 364 ft
        let at = |dlat_m: f64, alt_ft: f64| Traffic {
            id: "x".into(),
            callsign: None,
            lat: 50.0 + dlat_m / 111_195.0,
            lon: 8.6,
            alt_ft,
            gs_kt: 0.0,
            hdg: 0.0,
            on_ground: None,
            kind: None,
            from: None,
            to: None,
        };
        let kept = drop_own_echo(vec![at(10.0, 380.0), at(50.0, 364.0), at(10.0, 1000.0)], &own);
        assert_eq!(kept.len(), 2, "10 m and 16 ft away is the own aircraft");
        assert!((kept[0].lat - 50.0 - 50.0 / 111_195.0).abs() < 1e-9);
    }

    #[test]
    fn own_request_rate() {
        assert_eq!(own_request_period(1, RateMode::Air), (PERIOD_SECOND, 0));
        assert_eq!(
            own_request_period(2, RateMode::Air),
            (PERIOD_VISUAL_FRAME, VISUAL_FRAME_INTERVAL)
        );
        for hz in [1, 2] {
            assert_eq!(
                own_request_period(hz, RateMode::Ground),
                (PERIOD_VISUAL_FRAME, GROUND_VISUAL_FRAME_INTERVAL),
                "taxiing at --hz {hz}"
            );
        }
    }

    #[test]
    fn exception_layout() {
        let mut m = Vec::new();
        for v in [24u32, 6, RECV_ID_EXCEPTION, 7, 3, 2] {
            m.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(parse_exception(&m), Some((7, 3, 2)));
    }

    #[test]
    fn system_state_layout() {
        // header, dwRequestID, dwInteger, fFloat, then szString[260]
        let mut m = Vec::new();
        for v in [24u32 + 260, 6, RECV_ID_SYSTEM_STATE, REQ_SIM_STATE, 1] {
            m.extend_from_slice(&v.to_le_bytes());
        }
        m.extend_from_slice(&0f32.to_le_bytes());
        m.extend_from_slice(&[0u8; 260]);
        assert_eq!(parse_header(&m).unwrap().id, RECV_ID_SYSTEM_STATE);
        assert_eq!(parse_system_state(&m), Some((REQ_SIM_STATE, 1)));
        assert_eq!(parse_system_state(&m[..18]), None, "short message");
    }

    #[test]
    fn assembles_by_type_snapshots_and_skips_the_user() {
        let t0 = Instant::now();
        let mut a = TrafficAssembler::default();
        let msg = |req, obj, entry, out_of, data: Vec<u8>| {
            object_message(
                RECV_ID_SIMOBJECT_DATA_BYTYPE,
                req,
                obj,
                DEF_TRAFFIC,
                entry,
                out_of,
                &data,
            )
        };
        let m1 = msg(
            REQ_TRAFFIC_AIRCRAFT,
            1,
            1,
            3,
            traffic_block(50.0, 0.0, 1.0, 0.0, "DEMO01"),
        );
        let m2 = msg(
            REQ_TRAFFIC_AIRCRAFT,
            17,
            2,
            3,
            traffic_block(50.1, 12.0, 0.0, 3.0, "TEST11"),
        );
        let m3 = msg(
            REQ_TRAFFIC_AIRCRAFT,
            18,
            3,
            3,
            traffic_block(50.2, 250.0, 0.0, 3000.0, "TEST22"),
        );
        assert!(a.push(&parse_object_data(&m1).unwrap(), t0).is_none());
        assert!(a.push(&parse_object_data(&m2).unwrap(), t0).is_none());
        let snap = a.push(&parse_object_data(&m3).unwrap(), t0).unwrap();
        assert_eq!(snap.len(), 2, "the user (object 1) is not traffic");
        assert_eq!(snap[0].id, "17");
        assert_eq!(snap[0].on_ground, Some(true), "vPilot: inferred from AGL and speed");
        assert_eq!(snap[1].on_ground, Some(false));
        assert_eq!(snap[1].callsign.as_deref(), Some("TEST22"));

        let h = msg(
            REQ_TRAFFIC_HELICOPTER,
            30,
            1,
            1,
            traffic_block(50.3, 90.0, 0.0, 500.0, "TEST33"),
        );
        let snap = a
            .push(&parse_object_data(&h).unwrap(), t0 + Duration::from_secs(1))
            .unwrap();
        assert_eq!(snap.len(), 3, "aircraft and helicopters merged");

        // six seconds later the aircraft snapshot has aged out
        assert_eq!(a.merged(t0 + Duration::from_secs(6)).len(), 1);
    }
}
