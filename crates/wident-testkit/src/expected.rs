// SPDX-License-Identifier: Apache-2.0
//! Profiles frozen at the middle of every labelled interval.
//!
//! An `expected.json` holds, for each labelled interval of one trace, the
//! profile the core had published at the middle of the interval. It is
//! captured once from a replay that was checked against the labels by hand,
//! and from then on it catches regressions: a replay must publish the same
//! profiles again. It proves nothing about correctness; the labels do.
//!
//! Not everything of a profile is compared, only what two replays of the
//! same trace must agree on. Left out are the parts that follow from the
//! exact history rather than from the conclusion: `stable_ms` and
//! `evidence`; the confidence and the `stable_ms` of each axis; the
//! executable and process-name lists of the identity with their counts;
//! and the GPU utilisation figures, of which only whether an engine class
//! is busy at all remains.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use wident_model::Profile;

use crate::labels::Labels;
use crate::replay::Replay;

/// The frozen profiles of one trace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Expected {
    /// Format version; only 1 exists.
    pub schema: u32,
    /// File name of the trace.
    pub trace: String,
    /// The profile at the middle of a labelled interval, by the key
    /// [`key`] gives for it.
    pub profiles: BTreeMap<String, Profile>,
}

/// The key of the profile at `mid_ms`: the subject and the time.
pub fn key(unit: &str, mid_ms: u64) -> String {
    format!("{unit} @{mid_ms}ms")
}

/// Why an expected file cannot be read or written.
#[derive(Debug)]
pub struct ExpectedError {
    path: String,
    reason: String,
}

impl fmt::Display for ExpectedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.reason)
    }
}

impl std::error::Error for ExpectedError {}

impl Expected {
    /// Reads an expected file.
    pub fn load(path: &Path) -> Result<Self, ExpectedError> {
        let text = std::fs::read_to_string(path).map_err(|error| ExpectedError {
            path: path.display().to_string(),
            reason: error.to_string(),
        })?;
        let expected: Expected = serde_json::from_str(&text).map_err(|error| ExpectedError {
            path: path.display().to_string(),
            reason: format!("not an expected file: {error}"),
        })?;
        if expected.schema != 1 {
            return Err(ExpectedError {
                path: path.display().to_string(),
                reason: format!("schema is {}, only 1 is known", expected.schema),
            });
        }
        Ok(expected)
    }

    /// Writes an expected file with sorted keys and one profile per line.
    pub fn save(&self, path: &Path) -> Result<(), ExpectedError> {
        let mut text = String::new();
        text.push_str("{\n  \"schema\": ");
        text.push_str(&self.schema.to_string());
        text.push_str(",\n  \"trace\": ");
        text.push_str(&serde_json::to_string(&self.trace).unwrap_or_else(|_| "\"\"".to_owned()));
        text.push_str(",\n  \"profiles\": {\n");
        let last = self.profiles.len().saturating_sub(1);
        for (index, (key, profile)) in self.profiles.iter().enumerate() {
            text.push_str("    ");
            text.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned()));
            text.push_str(": ");
            text.push_str(&serde_json::to_string(profile).unwrap_or_else(|_| "null".to_owned()));
            text.push_str(if index == last { "\n" } else { ",\n" });
        }
        text.push_str("  }\n}\n");
        std::fs::write(path, text).map_err(|error| ExpectedError {
            path: path.display().to_string(),
            reason: error.to_string(),
        })
    }

    /// Captures the profiles at the middle of every labelled interval of a
    /// replay. An interval in the middle of which nothing was published for
    /// its subject is left out.
    pub fn capture(trace: &str, labels: &Labels, replay: &Replay) -> Self {
        let mut profiles = BTreeMap::new();
        for interval in &labels.labels {
            let middle = interval.from_us() + (interval.to_us() - interval.from_us()) / 2;
            let at = replay.timeline.base_us + middle;
            if let Some(profile) = replay.profile_at(&interval.unit, at) {
                profiles.insert(key(&interval.unit, (interval.from_ms + interval.to_ms) / 2), profile.clone());
            }
        }
        Self {
            schema: 1,
            trace: trace.to_owned(),
            profiles,
        }
    }
}

/// Describes how two expected files differ; an empty list means they agree.
pub fn differences(expected: &Expected, actual: &Expected) -> Vec<String> {
    let mut found = Vec::new();
    for (key, profile) in &expected.profiles {
        match actual.profiles.get(key) {
            None => found.push(format!("{key}: missing")),
            Some(other) => {
                let left = comparable(profile);
                let right = comparable(other);
                for field in ["unit", "identity", "attention", "axes", "devices", "scenario"] {
                    if left[field] != right[field] {
                        found.push(format!("{key}: {field} differs: expected {}, published {}", left[field], right[field]));
                    }
                }
            }
        }
    }
    for key in actual.profiles.keys() {
        if !expected.profiles.contains_key(key) {
            found.push(format!("{key}: unexpected"));
        }
    }
    found
}

/// A profile reduced to the parts two replays must agree on; see the
/// module text for what is left out and why.
fn comparable(profile: &Profile) -> serde_json::Map<String, serde_json::Value> {
    use serde_json::Value;
    let mut whole = serde_json::to_value(profile).expect("a profile always serialises");
    let object = whole.as_object_mut().expect("a profile serialises to an object");
    for history in ["stable_ms", "evidence"] {
        object.remove(history);
    }
    if let Some(axes) = object.get_mut("axes").and_then(Value::as_object_mut) {
        for axis in axes.values_mut().filter_map(Value::as_object_mut) {
            axis.remove("stable_ms");
            axis.remove("confidence");
        }
    }
    if let Some(identity) = object.get_mut("identity").and_then(Value::as_object_mut) {
        for list in ["exe", "names", "exe_count", "names_count"] {
            identity.remove(list);
        }
    }
    let gpu = object.get_mut("devices").and_then(|devices| devices.get_mut("gpu")).and_then(Value::as_object_mut);
    if let Some(engines) = gpu {
        for busy in engines.values_mut() {
            *busy = Value::Bool(busy.as_f64().is_some_and(|share| share > 0.0));
        }
    }
    match whole {
        serde_json::Value::Object(fields) => fields,
        _ => unreachable!("a profile serialises to an object"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wident_model::{Attention, AttentionState, Launch};

    fn profile(launch: Launch, focused: bool, cpu: wident_model::CpuNeed) -> Profile {
        let profile = Profile {
            schema: 1,
            unit: String::new(),
            identity: wident_model::Identity {
                launch: Some(launch),
                desktop_id: None,
                desktop_categories: Vec::new(),
                flatpak_id: None,
                steam_appid: None,
                rpm: None,
                exe: Vec::new(),
                exe_count: 0,
                names: Vec::new(),
                names_count: 0,
                agent_class: None,
            },
            attention: AttentionState {
                state: if focused { Attention::Focused } else { Attention::Background },
                fullscreen: false,
            },
            axes: wident_model::Axes {
                cpu: wident_model::AxisState { value: Some(cpu), confidence: 0.5, source: Some("io.kleinia.core/x".to_owned()), stable_ms: 10 },
                io: wident_model::AxisState::unknown(),
                mem: wident_model::AxisState::unknown(),
            },
            devices: wident_model::Devices { gpu: None, audio: None },
            scenario: None,
            stable_ms: 10,
            evidence: Vec::new(),
        };
        profile
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("wident-expected-test-{}-{name}", std::process::id()))
    }

    #[test]
    fn the_middle_of_every_labelled_interval_is_captured() {
        let labels: Labels = serde_json::from_str(
            r#"{"schema":1,"trace":"t.jsonl","labels":[
                {"unit":"a","from_ms":0,"to_ms":2000,"cpu":"interactive"},
                {"unit":"ghost","from_ms":0,"to_ms":1000,"cpu":"idle"}]}"#,
        )
        .expect("labels");
        let mut first = profile(Launch::UserApp, false, wident_model::CpuNeed::Background);
        first.stable_ms = 1;
        first.unit = "a".to_owned();
        let mut second = profile(Launch::UserApp, true, wident_model::CpuNeed::Interactive);
        second.stable_ms = 9000;
        second.unit = "a".to_owned();
        let replay = Replay::from_publication(
            5_000_000,
            7_000_000,
            vec![(5_000_000, "a".to_owned(), first), (6_500_000, "a".to_owned(), second)],
        );
        let expected = Expected::capture("t.jsonl", &labels, &replay);
        assert_eq!(expected.profiles.len(), 1, "nothing was published for the ghost");
        let middle = &expected.profiles["a @1000ms"];
        assert_eq!(middle.axes.cpu.value, Some(wident_model::CpuNeed::Background), "the middle of the interval is at 6000 us absolute");
        assert_eq!(expected.trace, "t.jsonl");
    }

    #[test]
    fn an_expected_file_round_trips_with_one_profile_per_line() {
        let mut expected = Expected { schema: 1, trace: "t.jsonl".to_owned(), profiles: BTreeMap::new() };
        expected.profiles.insert(key("a", 1000), profile(Launch::UserApp, true, wident_model::CpuNeed::Interactive));
        let path = scratch("round-trip.json");
        expected.save(&path).expect("saved");
        let text = std::fs::read_to_string(&path).expect("read");
        assert_eq!(text.lines().filter(|line| line.starts_with("    \"a @1000ms\"")).count(), 1);
        assert!(text.ends_with("  }\n}\n"));
        assert_eq!(Expected::load(&path).expect("loaded"), expected);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn differences_ignore_volatile_parts_and_name_the_field() {
        let mut left = profile(Launch::UserApp, true, wident_model::CpuNeed::Interactive);
        left.stable_ms = 1;
        let mut right = profile(Launch::UserApp, true, wident_model::CpuNeed::Interactive);
        right.stable_ms = 999_999;
        right.scenario = Some("game".to_owned());
        // History that does not change the conclusion: ignored.
        right.axes.cpu.confidence = 0.9;
        right.axes.cpu.stable_ms = 4242;
        right.identity.exe = vec!["/usr/bin/game".to_owned()];
        right.identity.exe_count = 1;
        let expected = Expected {
            schema: 1,
            trace: "t".to_owned(),
            profiles: [(key("a", 0), left.clone()), (key("gone", 0), left.clone())].into_iter().collect(),
        };
        let actual = Expected {
            schema: 1,
            trace: "t".to_owned(),
            profiles: [(key("a", 0), right), (key("new", 0), left)].into_iter().collect(),
        };
        let found = differences(&expected, &actual);
        assert_eq!(found.len(), 3, "{found:#?}");
        assert!(found.iter().any(|line| line == "a @0ms: scenario differs: expected null, published \"game\""), "{found:#?}");
        assert!(differences(&expected, &expected).is_empty());
        // A GPU that is busy stays busy, whatever the exact figure.
        let mut busy = profile(Launch::UserApp, true, wident_model::CpuNeed::Interactive);
        busy.devices.gpu = Some(wident_model::GpuUsage { render: 0.5, decode: 0.0, compute: 0.0 });
        let mut busier = busy.clone();
        busier.devices.gpu = Some(wident_model::GpuUsage { render: 0.9, decode: 0.0, compute: 0.0 });
        let one = Expected { schema: 1, trace: "t".to_owned(), profiles: [(key("a", 0), busy)].into_iter().collect() };
        let other = Expected { schema: 1, trace: "t".to_owned(), profiles: [(key("a", 0), busier)].into_iter().collect() };
        assert!(differences(&one, &other).is_empty());
        let decoding = Expected { schema: 1, trace: "t".to_owned(), profiles: [(key("a", 0), profile(Launch::UserApp, true, wident_model::CpuNeed::Interactive))].into_iter().collect() };
        assert_eq!(
            differences(&one, &decoding),
            ["a @0ms: devices differs: expected {\"audio\":null,\"gpu\":{\"compute\":false,\"decode\":false,\"render\":true}}, published {\"audio\":null,\"gpu\":null}"]
        );
        assert!(found.iter().any(|line| line == "gone @0ms: missing"));
        assert!(found.iter().any(|line| line == "new @0ms: unexpected"));
    }

    #[test]
    fn a_broken_file_is_refused() {
        for (text, needle) in [
            ("{\"schema\":2,\"trace\":\"t\",\"profiles\":{}}", "schema is 2"),
            ("{\"trace\":\"t\",\"profiles\":{}}", "not an expected file"),
            ("not json", "not an expected file"),
        ] {
            let path = scratch("broken.json");
            std::fs::write(&path, text).expect("written");
            let error = Expected::load(&path).expect_err(text);
            assert!(error.to_string().contains(needle), "{text}: {error}");
            let _ = std::fs::remove_file(&path);
        }
    }
}
