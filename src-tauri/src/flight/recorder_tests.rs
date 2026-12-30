use super::*;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const START: u64 = 1_800_000_000_000;

/// A simulator to fly the recorder with: plain, or as bad as can be.
struct Flight {
    rec: Recorder,
    ms: u64,
    row: Vec<f64>,
}

impl Flight {
    fn new() -> Self {
        let mut rec = Recorder::new(vec![
            var("GEAR HANDLE POSITION"),
            var("L:AP"),
            var("L:NEVER"),
            var("L:ZERO"),
        ]);
        rec.title("Fenix A320 CFM");
        rec.var(0, 1.0);
        rec.var(1, 0.0);
        rec.var(3, 0.0);
        rec.refused(2, 7);
        let mut row = vec![0.0; 18];
        (row[col::LAT], row[col::LON], row[col::GROUND]) = (52.3, 4.7, 1.0);
        Flight { rec, ms: START, row }
    }

    /// `s` seconds at this state; the feed gives what the recorder asks for.
    fn fly(&mut self, s: f64, gs: f64, agl: f64, ground: bool) {
        let until = self.ms + (s * 1000.0) as u64;
        while self.ms < until {
            self.ms += if self.rec.pace() == Pace::Frame { 33 } else { 1000 };
            self.row[col::ABS] = self.ms as f64 / 1000.0;
            self.row[col::LAT] += gs / 3600.0 / 60.0 / 30.0;
            (self.row[col::GS], self.row[col::IAS]) = (gs, gs + 5.0);
            (self.row[col::AGL], self.row[col::GROUND]) = (agl, f64::from(u8::from(ground)));
            (self.row[col::G], self.row[col::PITCH]) = (1.0, -2.5);
            let row = self.row.clone();
            self.rec.frame(self.ms, &row);
        }
    }

    fn take_off(&mut self) {
        self.fly(30.0, 0.0, 10.0, true);
        for i in 1..=30 {
            self.fly(1.0, f64::from(i) * 5.0, 10.0, true);
        }
        self.fly(4.0, 150.0, 40.0, false);
        self.rec.var(0, 0.0);
        self.fly(30.0, 170.0, 1500.0, false);
        self.rec.var(1, 1.0);
    }

    fn approach(&mut self) {
        self.fly(400.0, 160.0, 3000.0, false);
        self.rec.var(0, 1.0);
        self.fly(60.0, 140.0, 800.0, false);
        self.rec.var(1, 0.0);
        self.fly(15.0, 138.0, 60.0, false);
    }

    fn land(&mut self) {
        self.row[col::G] = 1.0;
        for i in 0..25 {
            self.fly(1.0, 135.0 - f64::from(i) * 5.0, 10.0, true);
        }
    }

    fn kinds(&mut self) -> Vec<String> {
        self.rec
            .take()
            .iter()
            .map(|v| v["kind"].as_str().unwrap().to_string())
            .collect()
    }
}

fn var(name: &str) -> Var {
    Var {
        name: name.into(),
        unit: "number".into(),
        epsilon: 0.0,
    }
}

fn column(v: &Value, name: &str) -> Vec<f64> {
    let i = v["cols"].as_array().unwrap().iter().position(|c| c == name).unwrap();
    let rows = v["rows"].as_array().unwrap();
    rows.iter().map(|r| r[i].as_f64().unwrap_or(f64::NAN)).collect()
}

#[test]
fn a_whole_flight_gives_a_takeoff_a_landing_and_a_log() {
    let mut f = Flight::new();
    f.take_off();
    assert!(f.kinds().is_empty(), "the climb is still being kept");
    f.fly(300.0, 250.0, 9000.0, false);
    let out = f.rec.take();
    assert_eq!(out.len(), 1);
    let t = &out[0];
    assert_eq!(
        (t["kind"].as_str(), t["aircraft"].as_str()),
        (Some("takeoff"), Some("Fenix A320 CFM"))
    );
    let (s, gs) = (column(t, "s"), column(t, "gs"));
    assert!(s[0] < -28.0 && s[0] > -33.0, "from the start of the roll: {}", s[0]);
    assert!(gs[0] < 5.0);
    assert!((230.0..=250.0).contains(s.last().unwrap()));
    let lift = column(t, "ground").iter().position(|g| *g == 0.0).unwrap();
    assert_eq!(s[lift], 0.0);
    let at = t["at"].as_u64().unwrap();
    assert!((START + 59_000..START + 62_000).contains(&at), "{}", at - START);
    // Up went the gear, and the autopilot came on.
    assert_eq!(t["vars"]["GEAR HANDLE POSITION"].as_array().unwrap().len(), 2);
    assert_eq!(t["vars"]["L:AP"][1][1], 1.0);
    assert!(t["vars"].get("L:ZERO").is_none() && t["vars"].get("L:NEVER").is_none());

    f.approach();
    f.land();
    let out = f.rec.take();
    assert_eq!(out.len(), 1);
    let l = &out[0];
    assert_eq!(l["kind"], "landing");
    let s = column(l, "s");
    assert!(s.windows(2).all(|w| w[0] < w[1]), "in order");
    assert!(s[0] <= -470.0 && s[0] >= -480.0, "{}", s[0]);
    let fine = s.iter().filter(|s| (-5.0..5.0).contains(*s)).count();
    assert!((90..=110).contains(&fine), "ten a second around the touchdown: {fine}");
    assert_eq!(column(l, "pitch")[0], 2.5, "nose up is positive");
    assert!(l.to_string().len() < 60_000, "{}", l.to_string().len());

    f.fly(300.0, 0.0, 10.0, true);
    let out = f.rec.take();
    assert_eq!(out.len(), 1, "one log, however long it stands there");
    let log = &out[0];
    assert_eq!(log["kind"], "log");
    assert_eq!(log["marks"], json!([[0.0, "takeoff"], [log["marks"][1][0], "landing"]]));
    assert_eq!(log["vars"]["L:NEVER"], json!({ "refused": 7 }));
    assert_eq!(log["vars"]["L:ZERO"]["changes"], 0);
    assert_eq!(log["vars"]["GEAR HANDLE POSITION"]["changes"], 2);
    // Nothing of where or when.
    assert!(log.get("at").is_none());
    assert_eq!(log["frame"]["lat"]["range"], Value::Null);
    f.fly(600.0, 0.0, 10.0, true);
    f.rec.end();
    assert!(f.rec.take().is_empty());
}

#[test]
fn a_bounce_is_one_landing_and_a_touch_and_go_none() {
    let mut f = Flight::new();
    f.take_off();
    f.approach();
    f.fly(0.4, 135.0, 10.0, true);
    f.fly(2.0, 133.0, 12.0, false);
    f.land();
    assert_eq!(f.kinds(), ["takeoff", "landing"]);

    let mut f = Flight::new();
    f.take_off();
    f.approach();
    f.fly(5.0, 130.0, 10.0, true);
    f.fly(60.0, 160.0, 1200.0, false);
    assert_eq!(f.kinds(), ["takeoff"]);
    f.approach();
    f.land();
    f.rec.end();
    let out = f.rec.take();
    assert_eq!(out[0]["kind"], "landing");
    let marks: Vec<_> = out[1]["marks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m[1].clone())
        .collect();
    assert_eq!(marks, ["takeoff", "touch-and-go", "landing"]);
}

#[test]
fn a_hop_on_the_roll_is_no_takeoff() {
    let mut f = Flight::new();
    f.fly(10.0, 0.0, 10.0, true);
    f.fly(10.0, 120.0, 10.0, true);
    f.fly(1.0, 125.0, 11.0, false);
    f.fly(5.0, 130.0, 10.0, true);
    f.fly(250.0, 170.0, 2000.0, false);
    let out = f.rec.take();
    assert_eq!(out.len(), 1);
    assert!(
        column(&out[0], "s")[0] < -15.0,
        "the roll from before the hop is still there"
    );
}

#[test]
fn loading_in_the_air_or_slewing_makes_no_takeoff() {
    let mut f = Flight::new();
    f.fly(300.0, 250.0, 9000.0, false);
    f.approach();
    f.land();
    assert_eq!(f.kinds(), ["landing"]);

    let mut f = Flight::new();
    f.fly(30.0, 0.0, 10.0, true);
    f.row[col::LAT] += 3.0;
    f.fly(300.0, 250.0, 9000.0, false);
    assert!(f.kinds().is_empty());
}

#[test]
fn a_pause_stops_the_clock() {
    let mut f = Flight::new();
    f.take_off();
    let t = f.rec.clock;
    let row = f.row.clone();
    for _ in 0..600 {
        f.ms += 1000;
        f.rec.frame(f.ms, &row);
    }
    assert_eq!(f.rec.clock, t);
    f.fly(10.0, 170.0, 2000.0, false);
    assert!(f.rec.clock - t < 15.0);
}

#[test]
fn the_highest_g_of_a_tenth_stays() {
    let mut f = Flight::new();
    f.take_off();
    f.approach();
    for g in [1.1, 1.62, 1.2, 1.0] {
        f.ms += 20;
        f.row[col::ABS] = f.ms as f64 / 1000.0;
        (f.row[col::G], f.row[col::GROUND]) = (g, 1.0);
        let row = f.row.clone();
        f.rec.frame(f.ms, &row);
    }
    f.land();
    let out = f.rec.take();
    let g = column(&out[1], "g");
    assert_eq!(g.iter().copied().fold(0.0, f64::max), 1.62);
}

#[test]
fn two_frames_a_second_still_give_both() {
    let mut f = Flight::new();
    let mut all = Vec::new();
    // The same flight on a computer that shows two frames a second.
    for (s, gs, agl, ground) in [
        (30.0, 0.0, 10.0, true),
        (40.0, 120.0, 10.0, true),
        (260.0, 200.0, 4000.0, false),
        (40.0, 140.0, 200.0, false),
        (20.0, 100.0, 10.0, true),
        (10.0, 10.0, 10.0, true),
    ] {
        let until = f.ms + (s * 1000.0) as u64;
        while f.ms < until {
            f.ms += 500;
            f.row[col::ABS] = f.ms as f64 / 1000.0;
            (f.row[col::GS], f.row[col::AGL], f.row[col::GROUND]) = (gs, agl, f64::from(u8::from(ground)));
            let row = f.row.clone();
            f.rec.frame(f.ms, &row);
        }
        all.extend(f.kinds());
    }
    assert_eq!(all, ["takeoff", "landing"]);
}

#[test]
fn a_value_that_is_no_number_is_left_out() {
    let mut f = Flight::new();
    f.row[col::BANK] = f64::NAN;
    f.row[col::HDG] = f64::INFINITY;
    f.rec.var(1, f64::NAN);
    f.take_off();
    f.approach();
    f.land();
    f.rec.end();
    let out = f.rec.take();
    assert_eq!(out.len(), 3);
    assert!(column(&out[1], "bank").iter().all(|v| v.is_nan()));
    assert_eq!(out[2]["vars"]["L:AP"]["odd"], 1);
    assert_eq!(out[2]["frame"]["bank"]["range"], Value::Null);
}

/// Anything at all comes in: it never panics, never grows without end and
/// never writes an upload the server would refuse.
#[test]
fn nonsense_never_breaks_it() {
    for seed in 0..60 {
        let mut rng = StdRng::seed_from_u64(seed);
        let vars: Vec<Var> = (0..300)
            .map(|i| var(&format!("L:A_LONG_NAME_FOR_A_VARIABLE_{i}")))
            .collect();
        let mut rec = Recorder::new(vars);
        let mut ms = START;
        let odd = [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
            f64::MIN,
            -0.0,
            1e300,
            -1.0,
        ];
        for i in 0..20_000 {
            match rng.random_range(0..100) {
                0 => rec.title(["", "A", "\u{0}\n", "Ünïcode 🛩", &"x".repeat(5000)][rng.random_range(0..5)]),
                1 if seed % 3 == 0 => rec.end(),
                2..=30 => {
                    let v = if rng.random_bool(0.1) {
                        odd[rng.random_range(0..odd.len())]
                    } else {
                        rng.random_range(-1e6..1e6)
                    };
                    rec.var(rng.random_range(0..400), v);
                }
                31 => rec.short_frame(),
                32 => rec.refused(rng.random_range(0..400), rng.random()),
                _ => {
                    // Mostly a flight, so every phase is reached.
                    let air = (i / 700) % 2 == 1;
                    let mut row = vec![0.0; 18];
                    row[col::ABS] = i as f64;
                    row[col::GS] = rng.random_range(0.0..200.0);
                    row[col::AGL] = rng.random_range(0.0..400.0);
                    row[col::GROUND] = f64::from(u8::from(!air));
                    row[col::IAS] = 1.0 / 3.0 * i as f64;
                    if rng.random_bool(0.02) {
                        let at = rng.random_range(0..18);
                        row[at] = odd[rng.random_range(0..odd.len())];
                    }
                    if rng.random_bool(0.005) {
                        row.truncate(rng.random_range(0..18));
                    }
                    // Time stands still, jumps ahead or runs back.
                    ms = match rng.random_range(0..200) {
                        0 => ms.saturating_sub(5_000),
                        1 => ms + 86_400_000,
                        2 => ms,
                        _ => ms + rng.random_range(5..1500),
                    };
                    rec.frame(ms, &row);
                }
            }
            for v in rec.take() {
                assert!(v.to_string().len() <= MAX_BODY);
                assert!(!v.to_string().contains("NaN"));
            }
        }
        assert!(rec.roll.0.len() < 2_000 && rec.approach.0.len() < 1_000 && rec.fine.0.len() < 500);
        rec.end();
    }
}
