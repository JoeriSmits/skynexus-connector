//! What `--flight-record` asks MSFS for, and how it writes it. Free of FFI,
//! so it compiles and is tested on every platform; the SimConnect half is
//! `msfs/flight_record.rs` (Windows only).
//!
//! The recording answers one question per aircraft: which variables follow
//! what the pilot sees around a take-off and a landing. So it asks for the
//! simulator's own variable and the add-on's side by side.
//!
//! The file is text, one record per line, fields separated by tabs:
//! - `#` a remark for the reader.
//! - `A <ms> <title>` the loaded aircraft.
//! - `S <ms> <0|1>` in the menus, in a flight.
//! - `V <ms> <name> <value>` a variable's first value, then each change.
//! - `C <names...>` the columns of `F`.
//! - `F <ms> <values...>` one simulation frame, only near a runway.
//! - `X <ms> <code> <name>` SimConnect refused a variable.
//!
//! `<ms>` is the time since the recording started.

use super::msfs_proto::{f64d, Datum};

/// One simulation frame, in the order of the block. Every name and unit is
/// from the MSFS SDK: a refused one would shift the rest (see [`frame_row`]).
pub const FRAME_DATUMS: [Datum; 18] = [
    f64d("ABSOLUTE TIME", "seconds", 0.0),
    f64d("PLANE LATITUDE", "degrees", 0.0),
    f64d("PLANE LONGITUDE", "degrees", 0.0),
    f64d("PLANE ALTITUDE", "feet", 0.0),
    f64d("PLANE ALT ABOVE GROUND", "feet", 0.0),
    f64d("PLANE ALT ABOVE GROUND MINUS CG", "feet", 0.0),
    f64d("GROUND VELOCITY", "knots", 0.0),
    f64d("AIRSPEED INDICATED", "knots", 0.0),
    f64d("VERTICAL SPEED", "feet per minute", 0.0),
    f64d("VELOCITY WORLD Y", "feet per second", 0.0),
    f64d("G FORCE", "gforce", 0.0),
    f64d("PLANE PITCH DEGREES", "degrees", 0.0),
    f64d("PLANE BANK DEGREES", "degrees", 0.0),
    f64d("PLANE HEADING DEGREES TRUE", "degrees", 0.0),
    f64d("GPS GROUND TRUE TRACK", "degrees", 0.0),
    f64d("ACCELERATION BODY Z", "feet per second squared", 0.0),
    f64d("ACCELERATION BODY Y", "feet per second squared", 0.0),
    f64d("SIM ON GROUND", "bool", 0.0),
];
const AGL: usize = 4;
const GROUND_SPEED: usize = 6;
const ON_GROUND: usize = 17;

/// Frames are written below this height, or on the ground above this speed.
const FRAME_BELOW_FT: f64 = 300.0;
const FRAME_ABOVE_KT: f64 = 25.0;

/// Asked one by one, once per second, answered when changed: one that MSFS
/// refuses costs only itself.
pub const VARS: &[Datum] = &[
    // The simulator's own.
    f64d("AUTOPILOT MASTER", "bool", 0.0),
    f64d("AUTOPILOT DISENGAGED", "bool", 0.0),
    f64d("AUTOPILOT APPROACH HOLD", "bool", 0.0),
    f64d("AUTOPILOT GLIDESLOPE ACTIVE", "bool", 0.0),
    f64d("AUTOTHROTTLE ACTIVE", "bool", 0.0),
    f64d("AUTO BRAKE SWITCH CB", "number", 0.0),
    f64d("AUTOBRAKES ACTIVE", "bool", 0.0),
    f64d("REJECTED TAKEOFF BRAKES ACTIVE", "bool", 0.0),
    f64d("BRAKE LEFT POSITION", "percent", 2.0),
    f64d("BRAKE RIGHT POSITION", "percent", 2.0),
    f64d("BRAKE PARKING POSITION", "bool", 0.0),
    f64d("SPOILERS ARMED", "bool", 0.0),
    f64d("SPOILERS HANDLE POSITION", "percent", 2.0),
    f64d("SPOILERS LEFT POSITION", "percent", 2.0),
    f64d("SPOILERS RIGHT POSITION", "percent", 2.0),
    f64d("FLAPS HANDLE INDEX", "number", 0.0),
    f64d("TRAILING EDGE FLAPS LEFT ANGLE", "degrees", 0.5),
    f64d("LEADING EDGE FLAPS LEFT ANGLE", "degrees", 0.5),
    f64d("GEAR HANDLE POSITION", "bool", 0.0),
    f64d("GEAR POSITION:0", "percent", 2.0),
    f64d("GEAR POSITION:1", "percent", 2.0),
    f64d("GEAR POSITION:2", "percent", 2.0),
    f64d("GEAR IS ON GROUND:0", "bool", 0.0),
    f64d("GEAR IS ON GROUND:1", "bool", 0.0),
    f64d("GEAR IS ON GROUND:2", "bool", 0.0),
    f64d("TURB ENG REVERSE NOZZLE PERCENT:1", "percent", 2.0),
    f64d("TURB ENG REVERSE NOZZLE PERCENT:2", "percent", 2.0),
    f64d("GENERAL ENG REVERSE THRUST ENGAGED:1", "bool", 0.0),
    f64d("GENERAL ENG REVERSE THRUST ENGAGED:2", "bool", 0.0),
    f64d("GENERAL ENG THROTTLE LEVER POSITION:1", "percent", 2.0),
    f64d("GENERAL ENG THROTTLE LEVER POSITION:2", "percent", 2.0),
    f64d("TURB ENG N1:1", "percent", 1.0),
    f64d("TURB ENG N1:2", "percent", 1.0),
    f64d("PLANE TOUCHDOWN NORMAL VELOCITY", "feet per second", 0.0),
    f64d("PLANE TOUCHDOWN PITCH DEGREES", "degrees", 0.0),
    f64d("PLANE TOUCHDOWN BANK DEGREES", "degrees", 0.0),
    f64d("PLANE TOUCHDOWN LATITUDE", "degrees", 0.0),
    f64d("PLANE TOUCHDOWN LONGITUDE", "degrees", 0.0),
    f64d("AMBIENT WIND DIRECTION", "degrees", 5.0),
    f64d("AMBIENT WIND VELOCITY", "knots", 2.0),
    f64d("AIRCRAFT WIND X", "knots", 2.0),
    f64d("AIRCRAFT WIND Z", "knots", 2.0),
    f64d("AMBIENT TEMPERATURE", "celsius", 1.0),
    f64d("KOHLSMAN SETTING MB", "millibars", 0.5),
    f64d("SURFACE TYPE", "enum", 0.0),
    f64d("SURFACE CONDITION", "enum", 0.0),
    f64d("ON ANY RUNWAY", "bool", 0.0),
    f64d("TOTAL WEIGHT", "pounds", 200.0),
    f64d("DECISION HEIGHT", "feet", 0.0),
    f64d("NAV LOCALIZER:1", "degrees", 0.0),
    f64d("NAV GLIDE SLOPE ERROR:1", "degrees", 0.1),
    f64d("NAV RADIAL ERROR:1", "degrees", 0.1),
    f64d("AIRSPEED INDICATED", "knots", 2.0),
    // Speeds some aircraft share.
    lvar("L:AIRLINER_V1_SPEED"),
    lvar("L:AIRLINER_VR_SPEED"),
    lvar("L:AIRLINER_V2_SPEED"),
    lvar("L:AIRLINER_VAPP_SPEED"),
    // Fenix A319, A320 and A321.
    lvar("L:I_FCU_AP1"),
    lvar("L:I_FCU_AP2"),
    lvar("L:I_FCU_ATHR"),
    lvar("L:I_FCU_APPR"),
    lvar("L:I_FCU_LOC"),
    lvar("L:I_MIP_AUTOBRAKE_LO_L"),
    lvar("L:I_MIP_AUTOBRAKE_MED_L"),
    lvar("L:I_MIP_AUTOBRAKE_MAX_L"),
    lvar("L:I_MIP_AUTOBRAKE_LO_U"),
    lvar("L:I_MIP_AUTOBRAKE_MED_U"),
    lvar("L:I_MIP_AUTOBRAKE_MAX_U"),
    lvar("L:S_MIP_AUTOBRAKE_LO"),
    lvar("L:S_MIP_AUTOBRAKE_MED"),
    lvar("L:S_MIP_AUTOBRAKE_MAX"),
    lvar("L:A320_Engine_Reverser_Left"),
    lvar("L:A320_Engine_Reverser_Right"),
    lvar("L:S_FC_FLAPS"),
    lvar("L:S_MIP_GEAR"),
    lvar("L:A_FC_SPEEDBRAKE"),
    lvar("L:A_FC_THROTTLE_LEFT_INPUT"),
    lvar("L:A_FC_THROTTLE_RIGHT_INPUT"),
    lvar("L:N_MIP_CLOCK_UTC"),
    // FlyByWire A32NX and A380X.
    lvar("L:A32NX_AUTOPILOT_ACTIVE"),
    lvar("L:A32NX_AUTOPILOT_1_ACTIVE"),
    lvar("L:A32NX_AUTOPILOT_2_ACTIVE"),
    lvar("L:A32NX_FMGC_1_AP_ENGAGED"),
    lvar("L:A32NX_FMGC_2_AP_ENGAGED"),
    lvar("L:A32NX_AUTOTHRUST_STATUS"),
    lvar("L:A32NX_AUTOBRAKES_ARMED_MODE"),
    lvar("L:A32NX_AUTOBRAKES_ACTIVE"),
    lvar("L:A32NX_AUTOBRAKES_DECEL_LIGHT"),
    lvar("L:A32NX_FLAPS_HANDLE_INDEX"),
    lvar("L:A32NX_GEAR_HANDLE_POSITION"),
    lvar("L:A32NX_SPOILERS_ARMED"),
    lvar("L:A32NX_SPOILERS_HANDLE_POSITION"),
    lvar("L:A32NX_SPOILERS_GROUND_SPOILERS_ACTIVE"),
    lvar("L:A32NX_REVERSER_1_DEPLOYED"),
    lvar("L:A32NX_REVERSER_2_DEPLOYED"),
    lvar("L:A32NX_REVERSER_3_DEPLOYED"),
    lvar("L:A32NX_FMA_LATERAL_MODE"),
    lvar("L:A32NX_FMA_VERTICAL_MODE"),
    lvar("L:A32NX_SPEEDS_VLS"),
    lvar("L:A32NX_SPEEDS_VAPP"),
    // iniBuilds: the A320neo that comes with MSFS, the A350 and others.
    lvar("L:INI_AP_MASTER"),
    lvar("L:INI_AP1_BUTTON"),
    lvar("L:INI_AP2_BUTTON"),
    lvar("L:INI_AP_DISCONNECTED"),
    lvar("L:INI_AUTOPILOT_CAPABILITY"),
    lvar("L:INI_AUTOBRAKE_LEVEL"),
    lvar("L:INI_AUTOBRAKE_LAST_USED"),
    lvar("L:INI_AUTOBRAKE_ENGAGED"),
    lvar("L:INI_AUTOBRAKE_BRAKING"),
    lvar("L:INI_FLAPS_HANDLE_INDEX"),
    lvar("L:INI_GEAR_HANDLE_STATUS"),
    // PMDG 737: its switches by number. 402 and 403 are CMD A and B, 404 and
    // 405 CWS, 406 the disengage bar, each with its light behind it as xx1;
    // 455 the gear lever, 459 and 460 the autobrake's light and selector, 679
    // the speed brake lever, 680 and 681 the reversers, 714 the flap lever.
    lvar("L:switch_402_73X"),
    lvar("L:switch_4021_73X"),
    lvar("L:switch_403_73X"),
    lvar("L:switch_4031_73X"),
    lvar("L:switch_404_73X"),
    lvar("L:switch_4041_73X"),
    lvar("L:switch_405_73X"),
    lvar("L:switch_4051_73X"),
    lvar("L:switch_406_73X"),
    lvar("L:switch_455_73X"),
    lvar("L:switch_459_73X"),
    lvar("L:switch_460_73X"),
    lvar("L:switch_679_73X"),
    lvar("L:switch_680_73X"),
    lvar("L:switch_681_73X"),
    lvar("L:switch_714_73X"),
];

/// An aircraft's own variable. One that does not exist reads 0.
const fn lvar(name: &'static str) -> Datum {
    f64d(name, "number", 0.01)
}

/// A frame block as numbers; None when MSFS left a variable out, as every
/// one behind it would then be read as another.
pub fn frame_row(d: &[u8]) -> Option<Vec<f64>> {
    if d.len() < FRAME_DATUMS.len() * 8 {
        return None;
    }
    let (rows, _) = d.as_chunks::<8>();
    Some(
        rows.iter()
            .take(FRAME_DATUMS.len())
            .map(|b| f64::from_le_bytes(*b))
            .collect(),
    )
}

/// Whether a frame belongs to a take-off, a landing or a roll.
pub fn near_runway(row: &[f64]) -> bool {
    let fast = row[GROUND_SPEED] > FRAME_ABOVE_KT;
    fast && (row[ON_GROUND] >= 0.5 || row[AGL] < FRAME_BELOW_FT)
}

/// A number without the noise: 7 decimals (a position to the centimetre).
pub fn number(v: f64) -> String {
    let s = format!("{v:.7}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0" } else { s }.to_string()
}

pub fn frame_line(ms: u128, row: &[f64]) -> String {
    let values: Vec<String> = row.iter().map(|v| number(*v)).collect();
    format!("F\t{ms}\t{}\n", values.join("\t"))
}

/// The file's first lines.
pub fn header(started: &str) -> String {
    let columns: Vec<&str> = FRAME_DATUMS.iter().map(|d| d.name).collect();
    format!(
        "# SkyNexus Connector {} flight recording, {started}\n\
         # Stays on this computer; nothing is sent.\n\
         C\t{}\n",
        env!("CARGO_PKG_VERSION"),
        columns.join("\t")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn row(agl: f64, gs: f64, ground: f64) -> Vec<f64> {
        let mut r = vec![0.0; FRAME_DATUMS.len()];
        (r[AGL], r[GROUND_SPEED], r[ON_GROUND]) = (agl, gs, ground);
        r
    }

    #[test]
    fn the_columns_are_where_the_code_looks() {
        assert_eq!(FRAME_DATUMS[AGL].name, "PLANE ALT ABOVE GROUND");
        assert_eq!(FRAME_DATUMS[GROUND_SPEED].name, "GROUND VELOCITY");
        assert_eq!(FRAME_DATUMS[ON_GROUND].name, "SIM ON GROUND");
    }

    #[test]
    fn no_variable_is_asked_twice() {
        let names: HashSet<_> = VARS.iter().map(|d| d.name).collect();
        assert_eq!(names.len(), VARS.len());
        assert!(VARS.iter().all(|d| !d.name.contains(['\t', '\n'])));
    }

    #[test]
    fn frames_only_near_a_runway() {
        assert!(near_runway(&row(50.0, 140.0, 0.0)));
        assert!(near_runway(&row(12.0, 60.0, 1.0)));
        assert!(!near_runway(&row(12.0, 15.0, 1.0)), "taxiing");
        assert!(!near_runway(&row(3_000.0, 220.0, 0.0)));
    }

    #[test]
    fn a_block_with_a_variable_missing_is_no_row() {
        let whole: Vec<u8> = (0..FRAME_DATUMS.len()).flat_map(|i| (i as f64).to_le_bytes()).collect();
        assert_eq!(frame_row(&whole).unwrap()[17], 17.0);
        assert_eq!(frame_row(&whole[8..]), None);
    }

    #[test]
    fn numbers_are_short() {
        assert_eq!(number(1.0), "1");
        assert_eq!(number(-0.000_000_001), "0");
        assert_eq!(number(52.308_613_9), "52.3086139");
        assert_eq!(number(100.0), "100");
        assert_eq!(frame_line(12, &[1.5, 0.0]), "F\t12\t1.5\t0\n");
    }
}
