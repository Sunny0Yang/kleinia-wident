// SPDX-License-Identifier: Apache-2.0
//! The commands that talk to the daemon over D-Bus: `show`, `stats`,
//! `resolve` and `reload`.
//!
//! They use the daemon's interface as any other client would
//! (`io.kleinia.Wident`, `/io/kleinia/Wident`, `io.kleinia.Classify1`), on
//! the system bus unless `--bus-address` names another one. What a profile
//! or the system state contains is printed as the daemon told it: the tool
//! knows the shape of a profile only as far as it takes to lay it out.

use std::collections::HashMap;
use std::io::Write;

use wident_model::{Profile, Vocabulary};
use zbus::zvariant::OwnedValue;

use crate::args::Parsed;
use crate::Failure;

/// How `show` is written.
pub const SHOW: &str = "wident show [UNIT] [--json] [--bus-address=ADDRESS]";
/// How `stats` is written.
pub const STATS: &str = "wident stats [--json] [--bus-address=ADDRESS]";
/// How `resolve` is written.
pub const RESOLVE: &str = "wident resolve KEY=VALUE... [--bus-address=ADDRESS]";
/// How `reload` is written.
pub const RELOAD: &str = "wident reload [--bus-address=ADDRESS]";

#[zbus::proxy(
    interface = "io.kleinia.Classify1",
    default_service = "io.kleinia.Wident",
    default_path = "/io/kleinia/Wident",
    gen_blocking = false
)]
trait Classify {
    /// Every tracked subject.
    fn list_subjects(&self) -> zbus::Result<Vec<String>>;

    /// The profile of one subject, as JSON.
    fn get_profile(&self, unit: &str) -> zbus::Result<String>;

    /// The system-wide state, as JSON.
    fn get_system_state(&self) -> zbus::Result<String>;

    /// What the daemon did and what it cost.
    fn get_stats(&self) -> zbus::Result<HashMap<String, OwnedValue>>;

    /// The profile a subject with these identity attributes would have.
    fn resolve(&self, keys: HashMap<String, String>) -> zbus::Result<String>;

    /// Reads the rule packs again; the daemon lets only root.
    fn reload(&self) -> zbus::Result<()>;
}

/// Prints every subject's profile as a table, or one subject's profile as
/// JSON.
pub fn show(parsed: &Parsed, out: &mut dyn Write) -> Result<(), Failure> {
    if parsed.operands().len() > 1 {
        return Err(Failure::Usage("show takes one subject at most".to_owned()));
    }
    let asked: Vec<String> = parsed.operands().to_vec();
    let (state, profiles): (serde_json::Value, Vec<(String, Profile)>) = zbus::block_on(async {
        let daemon = ClassifyProxy::new(&connect(parsed).await?).await.map_err(said)?;
        let state: serde_json::Value = serde_json::from_str(&daemon.get_system_state().await.map_err(said)?)
            .map_err(|error| Failure::Check(format!("what the daemon told about the system is not its state: {error}")))?;
        let units = match asked.is_empty() {
            true => daemon.list_subjects().await.map_err(said)?,
            false => asked,
        };
        let mut profiles = Vec::with_capacity(units.len());
        for unit in units {
            let json = daemon.get_profile(&unit).await.map_err(|error| said_about(&error, &unit))?;
            let profile: Profile = serde_json::from_str(&json)
                .map_err(|error| Failure::Check(format!("what the daemon told about {unit} is not a profile: {error}")))?;
            profiles.push((unit, profile));
        }
        Ok((state, profiles))
    })?;
    if parsed.flag("--json") {
        let whole = if profiles.len() == 1 {
            serde_json::to_value(&profiles[0].1)
        } else {
            serde_json::to_value(
                profiles.iter().map(|(unit, profile)| serde_json::json!({ "unit": unit, "profile": profile })).collect::<Vec<_>>(),
            )
        }
        .expect("a profile is plain data");
        writeln!(out, "{}", serde_json::to_string_pretty(&whole).expect("a profile is plain data"))
            .map_err(|error| Failure::Usage(format!("nothing can be written: {error}")))?;
        return Ok(());
    }
    writeln!(out, "{}", system_line(&state)).map_err(|error| Failure::Usage(format!("nothing can be written: {error}")))?;
    writeln!(out, "{:<48} {:<15} {:<10} {:<12} {:<15} {:<9} {}", "subject", "launch", "attention", "cpu", "io", "mem", "scenario")
        .map_err(|error| Failure::Usage(format!("nothing can be written: {error}")))?;
    for (unit, profile) in &profiles {
        writeln!(out, "{}", row(unit, profile)).map_err(|error| Failure::Usage(format!("nothing can be written: {error}")))?;
    }
    Ok(())
}

/// One line about the system as a whole: the scenario that drives the
/// policy once there is one, what has the focus, how much is tracked, and
/// which signal sources deliver less than they should.
fn system_line(state: &serde_json::Value) -> String {
    let text = |at: &str| state[at].as_str().map_or("-".to_owned(), |text| text.to_owned());
    let number = |at: &str| state[at].as_u64().map_or("-".to_owned(), |number| number.to_string());
    let down: Vec<String> = state["sources"]
        .as_object()
        .map(|sources| {
            sources
                .iter()
                .filter(|(_, status)| status["health"] != "ok")
                .map(|(source, status)| format!("{source} ({})", status["health"].as_str().unwrap_or("?")))
                .collect()
        })
        .unwrap_or_default();
    format!(
        "system: dominant {}; focus {}; {} subjects, {} tasks; not whole: {}",
        text("dominant/scenario"),
        text("focus"),
        number("subjects"),
        number("tasks"),
        if down.is_empty() { "none".to_owned() } else { down.join(", ") },
    )
}

/// One line of the table: the subject and the parts of its profile that the
/// policy domains ask for.
fn row(unit: &str, profile: &Profile) -> String {
    let launch = profile.identity.launch.map(|launch| launch.as_str()).unwrap_or("-");
    format!(
        "{unit:<48} {launch:<15} {:<10} {:<12} {:<15} {:<9} {}",
        profile.attention.state.as_str(),
        word(&profile.axes.cpu.value),
        word(&profile.axes.io.value),
        word(&profile.axes.mem.value),
        profile.scenario.as_deref().unwrap_or("-"),
    )
}

/// The wire word of an axis value; `unknown` when the axis has none.
fn word<T: Vocabulary>(value: &Option<T>) -> &'static str {
    value.map_or("unknown", |value| value.as_str())
}

/// Prints the daemon's figures, one to a line.
pub fn stats(parsed: &Parsed, out: &mut dyn Write) -> Result<(), Failure> {
    let stats: Vec<(String, serde_json::Value)> = zbus::block_on(async {
        let daemon = ClassifyProxy::new(&connect(parsed).await?).await.map_err(said)?;
        let stats = daemon.get_stats().await.map_err(said)?;
        let mut listed = Vec::with_capacity(stats.len());
        for (key, value) in stats {
            listed.push((key, plain(&value)));
        }
        listed.sort_by(|(first, _), (other, _)| first.cmp(other));
        Ok(listed)
    })?;
    let as_json = parsed.flag("--json");
    let whole = serde_json::Map::from_iter(stats.iter().cloned());
    if as_json {
        writeln!(out, "{}", serde_json::to_string_pretty(&whole).expect("figures are plain data"))
            .map_err(|error| Failure::Usage(format!("nothing can be written: {error}")))?;
    } else {
        for (key, value) in &stats {
            writeln!(out, "{key}: {value}").map_err(|error| Failure::Usage(format!("nothing can be written: {error}")))?;
        }
    }
    Ok(())
}

/// Asks the daemon what a subject with the given identity would be.
pub fn resolve(parsed: &Parsed, out: &mut dyn Write) -> Result<(), Failure> {
    let mut keys = HashMap::new();
    for operand in parsed.operands() {
        let (key, value) = operand
            .split_once('=')
            .ok_or_else(|| Failure::Usage(format!("{operand:?} is not KEY=VALUE")))?;
        keys.insert(key.to_owned(), value.to_owned());
    }
    if keys.is_empty() {
        return Err(Failure::Usage("resolve needs at least one KEY=VALUE".to_owned()));
    }
    let profile: serde_json::Value = zbus::block_on(async {
        let daemon = ClassifyProxy::new(&connect(parsed).await?).await.map_err(said)?;
        let json = daemon.resolve(keys).await.map_err(said)?;
        serde_json::from_str(&json).map_err(|error| Failure::Check(format!("what the daemon told is not a profile: {error}")))
    })?;
    writeln!(out, "{}", serde_json::to_string_pretty(&profile).expect("a profile is plain data"))
        .map_err(|error| Failure::Usage(format!("nothing can be written: {error}")))?;
    Ok(())
}

/// Asks the daemon to read the rule packs again.
pub fn reload(parsed: &Parsed, out: &mut dyn Write) -> Result<(), Failure> {
    zbus::block_on(async {
        let daemon = ClassifyProxy::new(&connect(parsed).await?).await.map_err(said)?;
        daemon.reload().await.map_err(|error| said_about(&error, "the rule packs"))
    })?;
    writeln!(out, "reloaded").map_err(|error| Failure::Usage(format!("nothing can be written: {error}")))
}

/// A figure of the daemon as plain JSON: a number is a number, a text is a
/// text, a dictionary an object. The wire form it arrives in says how each
/// is encoded, which is the daemon's business and not the reader's.
fn plain(value: &zbus::zvariant::Value<'_>) -> serde_json::Value {
    use serde_json::json;
    use zbus::zvariant::Value;
    match value {
        Value::U8(value) => json!(value),
        Value::Bool(value) => json!(value),
        Value::U16(value) => json!(value),
        Value::I16(value) => json!(value),
        Value::U32(value) => json!(value),
        Value::I32(value) => json!(value),
        Value::U64(value) => json!(value),
        Value::I64(value) => json!(value),
        Value::F64(value) => json!(value),
        Value::Str(value) => json!(value),
        Value::Value(value) => plain(value),
        Value::Array(array) => json!(array.iter().map(plain).collect::<Vec<_>>()),
        Value::Dict(dict) => serde_json::Map::from_iter(
            dict.iter()
                .map(|(key, value)| {
                    let key = match key {
                        Value::Str(text) => text.to_string(),
                        other => panic!("the key of a figure is a text, not {other:?}"),
                    };
                    (key, plain(&value))
                })
                .collect::<Vec<_>>(),
        )
        .into(),
        other => json!(other.to_string()),
    }
}

/// The bus the command was pointed at: the system's, or one at an address.
async fn connect(parsed: &Parsed) -> Result<zbus::Connection, Failure> {
    let address = parsed.value("--bus-address");
    let builder = match address {
        None => zbus::connection::Builder::system(),
        Some(address) => zbus::connection::Builder::address(
            address
                .parse::<zbus::Address>()
                .map_err(|error| Failure::Usage(format!("--bus-address is not a bus address: {error}")))?,
        ),
    };
    builder
        .map_err(|error| Failure::Check(format!("the bus cannot be reached: {error}")))?
        .build()
        .await
        .map_err(|error| {
            Failure::Check(match address {
                Some(address) => format!("the bus at {address} cannot be reached: {error}"),
                None => format!("the daemon cannot be reached on the system bus: {error}"),
            })
        })
}

/// What the daemon said, when it refused or failed.
fn said(error: zbus::Error) -> Failure {
    Failure::Check(error.to_string())
}

/// What the daemon said about `what`: its own words when it sent any, since
/// a refusal names what it was asked about.
fn said_about(error: &zbus::Error, what: &str) -> Failure {
    let words = match error {
        zbus::Error::MethodError(_, Some(text), _) => Some(text.as_str()),
        _ => None,
    };
    Failure::Check(match words {
        Some(text) => format!("{what}: {text}"),
        None => format!("{what}: {error}"),
    })
}
