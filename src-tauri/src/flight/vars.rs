//! The variables of one flight: the built-in list, plus and minus what the
//! server says, so an aircraft can be looked at without a new release.

#![cfg_attr(
    not(test),
    deny(clippy::indexing_slicing, clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use crate::sim::flight_vars::VARS;

/// The most variables ever asked for.
pub const MAX_VARS: usize = 300;
const MAX_NAME: usize = 64;
/// The units the server may ask for a variable in.
const UNITS: [&str; 14] = [
    "number",
    "bool",
    "enum",
    "percent",
    "position",
    "degrees",
    "feet",
    "feet per minute",
    "feet per second",
    "knots",
    "pounds",
    "celsius",
    "millibars",
    "seconds",
];

#[derive(Debug, Clone, PartialEq)]
pub struct Var {
    pub name: String,
    pub unit: String,
    /// The smallest change MSFS reports.
    pub epsilon: f32,
}

pub fn built_in() -> Vec<Var> {
    VARS.iter()
        .map(|d| Var {
            name: d.name.to_string(),
            unit: d.units.unwrap_or("number").to_string(),
            epsilon: d.epsilon,
        })
        .collect()
}

/// Letters, digits and what a simulation variable's name can hold. Only ever
/// read: a definition cannot set anything.
fn is_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_NAME && s.chars().all(|c| c.is_ascii_alphanumeric() || " _:.-".contains(c))
}

/// The built-in list with the server's `{add: [{name, unit, epsilon?}], drop:
/// [name]}`. An entry that is not understood costs only itself.
pub fn with_server(answer: &serde_json::Value) -> Vec<Var> {
    let list = |key: &str| answer.get(key).and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let dropped = list("drop");
    let mut out = built_in();
    out.retain(|v| !dropped.iter().any(|d| d.as_str() == Some(v.name.as_str())));
    for v in list("add") {
        let text = |key: &str| v.get(key).and_then(|x| x.as_str()).map(str::trim);
        let (Some(name), Some(unit)) = (text("name"), text("unit")) else {
            continue;
        };
        if !is_name(name) || !UNITS.contains(&unit) || out.iter().any(|o| o.name == name) {
            continue;
        }
        let epsilon = v.get("epsilon").and_then(serde_json::Value::as_f64).unwrap_or(0.0);
        out.push(Var {
            name: name.to_string(),
            unit: unit.to_string(),
            epsilon: if (0.0..=1000.0).contains(&epsilon) {
                epsilon as f32
            } else {
                0.0
            },
        });
    }
    out.truncate(MAX_VARS);
    out
}

/// Asked for at every simulation frame near a runway instead of once a second.
pub fn is_fast(name: &str) -> bool {
    [
        "GEAR IS ON GROUND",
        "TURB ENG REVERSE",
        "GENERAL ENG REVERSE",
        "BRAKE LEFT",
        "BRAKE RIGHT",
        "SPOILERS LEFT",
        "AUTOPILOT MASTER",
        "AUTOBRAKES ACTIVE",
    ]
    .iter()
    .any(|p| name.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_server_adds_and_drops() {
        let base = built_in();
        let got = with_server(&json!({
            "drop": ["L:INI_AP_MASTER", 7],
            "add": [
                { "name": "L:NEW_AP", "unit": "number" },
                { "name": "L:NEW_AP", "unit": "number" },
                { "name": "GEAR HANDLE POSITION", "unit": "bool" },
                { "name": "L:BAD\u{0}NAME", "unit": "number" },
                { "name": "L:OTHER", "unit": "furlongs" },
                { "name": "L:EPS", "unit": "number", "epsilon": -4 },
                "nonsense", null
            ]
        }));
        assert_eq!(got.len(), base.len() + 1);
        assert!(!got.iter().any(|v| v.name == "L:INI_AP_MASTER"));
        assert_eq!(got.last().unwrap().name, "L:EPS");
        assert_eq!(got.last().unwrap().epsilon, 0.0);
    }

    #[test]
    fn an_odd_answer_leaves_the_built_in_list() {
        for v in [json!(null), json!([]), json!("x"), json!({ "add": 1, "drop": {} })] {
            assert_eq!(with_server(&v), built_in());
        }
        let many: Vec<_> = (0..1000)
            .map(|i| json!({ "name": format!("L:V{i}"), "unit": "number" }))
            .collect();
        assert_eq!(with_server(&json!({ "add": many })).len(), MAX_VARS);
    }

    #[test]
    fn every_built_in_variable_is_one_the_rules_allow() {
        for v in built_in() {
            assert!(is_name(&v.name), "{}", v.name);
            assert!(
                UNITS.contains(&v.unit.as_str()) || v.unit == "feet per second squared",
                "{} {}",
                v.name,
                v.unit
            );
        }
        assert!(is_fast("GEAR IS ON GROUND:1") && !is_fast("GEAR HANDLE POSITION"));
    }
}
