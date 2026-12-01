// SPDX-License-Identifier: Apache-2.0
//! A trace: what the signal sources observed, before any judgement.
//!
//! A trace is a JSON Lines file. Each line is one event with the monotonic
//! microsecond it was observed at:
//!
//! ```json
//! {"t":12034000,"e":{"kind":"task_seen","task":{"pid":4242,"start_ticks":987654},"comm":"cs2","exe":"/home/USER/cs2","cgroup":"/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-cs2-4242.scope","env":{"SteamAppId":"730"}}}
//! ```
//!
//! The lines are in time order. Because the events are the raw input of the
//! core, a trace stays useful when rules and state machine change: it is
//! replayed, and the new code is judged against the same truth.

use std::fmt;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use wident_model::Event;

/// One observed event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Monotonic microsecond the event was observed at.
    pub t: u64,
    /// The event.
    pub e: Event,
}

/// Why a trace cannot be read or written.
#[derive(Debug)]
pub struct TraceError {
    path: String,
    /// Line the problem is on, for a reading error.
    line: Option<usize>,
    /// What is wrong.
    reason: String,
    /// The underlying error, when there is one.
    source: Option<std::io::Error>,
}

impl TraceError {
    fn reading(path: &Path, line: usize, reason: impl Into<String>) -> Self {
        Self {
            path: path.display().to_string(),
            line: Some(line),
            reason: reason.into(),
            source: None,
        }
    }

    fn io(path: &Path, error: std::io::Error) -> Self {
        Self {
            path: path.display().to_string(),
            line: None,
            reason: String::new(),
            source: Some(error),
        }
    }
}

impl fmt::Display for TraceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.path)?;
        if let Some(line) = self.line {
            write!(f, ":{line}")?;
        }
        write!(f, ": ")?;
        if !self.reason.is_empty() {
            write!(f, "{}", self.reason)?;
        }
        if let Some(error) = &self.source {
            if !self.reason.is_empty() {
                write!(f, ": ")?;
            }
            write!(f, "{error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for TraceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_ref().map(|error| error as &(dyn std::error::Error + 'static))
    }
}

/// Reads a trace.
///
/// An empty file is an empty trace. Anything that is not one well-formed
/// record per line is an error naming the line; a truncated or corrupt trace
/// is never read partially, because a replay of half a trace proves nothing.
pub fn read(path: &Path) -> Result<Vec<Record>, TraceError> {
    let file = std::fs::File::open(path).map_err(|error| TraceError::io(path, error))?;
    read_from(BufReader::new(file), path)
}

/// Reads a trace from an open reader; see [`read`].
pub fn read_from(reader: impl BufRead, path: &Path) -> Result<Vec<Record>, TraceError> {
    let mut records = Vec::new();
    for (index, line) in reader.lines().enumerate() {
        let line = line.map_err(|error| TraceError::reading(path, index + 1, error.to_string()))?;
        if line.trim().is_empty() {
            continue;
        }
        records.push(parse_line(index + 1, &line).map_err(|reason| TraceError::reading(path, index + 1, reason))?);
    }
    let mut order = None;
    for (index, record) in records.iter().enumerate() {
        if let Some(previous) = order {
            if record.t < previous {
                return Err(TraceError::reading(
                    path,
                    index + 1,
                    format!(
                        "the timestamp {} is earlier than the {} of the line before; a trace is in time order",
                        record.t, previous
                    ),
                ));
            }
        }
        order = Some(record.t);
    }
    Ok(records)
}

/// Parses one line of a trace; the error says what is wrong with it.
pub fn parse_line(line_number: usize, line: &str) -> Result<Record, String> {
    let mut value: serde_json::Value =
        serde_json::from_str(line).map_err(|error| format!("line {line_number} is not JSON: {error}"))?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| format!("line {line_number} is not a JSON object"))?;
    let unknown: Vec<String> = object.keys().filter(|key| key.as_str() != "t" && key.as_str() != "e").cloned().collect();
    if !unknown.is_empty() {
        return Err(format!("line {line_number} has keys other than t and e: {unknown:?}"));
    }
    serde_json::from_value::<Record>(value)
        .map_err(|error| format!("line {line_number} is not a trace record: {error}"))
}

/// Writes a trace, replacing the file.
pub fn write_all(path: &Path, records: &[Record]) -> Result<(), TraceError> {
    let file = std::fs::File::create(path).map_err(|error| TraceError::io(path, error))?;
    let mut writer = Writer::new(BufWriter::new(file));
    for record in records {
        writer.write(record).map_err(|error| TraceError::io(path, error))?;
    }
    writer.finish().map(|_| ()).map_err(|error| TraceError::io(path, error))
}

/// Writes records one line at a time.
pub struct Writer<W: Write> {
    inner: W,
}

impl<W: Write> Writer<W> {
    /// A writer over `inner`.
    pub fn new(inner: W) -> Self {
        Self { inner }
    }

    /// Appends one record as one line.
    pub fn write(&mut self, record: &Record) -> std::io::Result<()> {
        // A record never contains a newline of its own: JSON escapes them.
        serde_json::to_writer(&mut self.inner, record)?;
        self.inner.write_all(b"\n")
    }

    /// Flushes and hands back the underlying writer.
    pub fn finish(self) -> std::io::Result<W> {
        let mut inner = self.inner;
        inner.flush()?;
        Ok(inner)
    }
}

/// Removes what could identify a person or their work from a record.
///
/// * Window titles are dropped: they name documents, web pages and people.
/// * The name of a user's home directory is replaced by `USER`.
///
/// Command lines are not in a record to begin with, and user ids are left
/// alone: they are local numbers, and the subject identifiers depend on
/// them.
pub fn anonymize(record: &mut Record) {
    if let Event::Focus { title, .. } = &mut record.e {
        *title = None;
    }
    let home = replace_home;
    match &mut record.e {
        Event::TaskSeen { exe, cgroup, env, .. } => {
            if let Some(path) = exe {
                *path = home(path);
            }
            *cgroup = home(cgroup);
            for value in env.values_mut() {
                *value = home(value);
            }
        }
        Event::UnitAppeared { cgroup, .. } => *cgroup = home(cgroup),
        Event::RpmOwner { path, .. } => *path = home(path),
        _ => {}
    }
}

/// Replaces the first path component after `/home/` by `USER`.
pub fn replace_home(path: &str) -> String {
    match path.strip_prefix("/home/") {
        Some(rest) => {
            let user_end = rest.find('/').unwrap_or(rest.len());
            format!("/home/USER{}", &rest[user_end..])
        }
        None => path.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wident_model::{Manager, TaskId};

    fn sample_record() -> Record {
        Record {
            t: 12_034_000,
            e: Event::TaskSeen {
                task: TaskId { pid: 4242, start_ticks: 98_765 },
                comm: "cs2".to_owned(),
                exe: Some("/home/player/cs2".to_owned()),
                cgroup: "/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-cs2-4242.scope".to_owned(),
                env: [("SteamAppId".to_owned(), "730".to_owned())].into_iter().collect(),
                cmdline: None,
            },
        }
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("wident-trace-test-{}-{name}.jsonl", std::process::id()))
    }

    #[test]
    fn a_record_is_one_line_with_its_time_and_event() {
        let mut record = sample_record();
        let Event::TaskSeen { cmdline, .. } = &mut record.e else {
            panic!("the sample is a task event");
        };
        *cmdline = Some("/home/player/cs2 -game".to_owned());
        let mut buffer = Vec::new();
        Writer::new(&mut buffer).write(&record).expect("written");
        let line = String::from_utf8(buffer).expect("UTF-8");
        assert!(line.ends_with("\n") && !line[..line.len() - 1].contains('\n'));
        assert!(line.starts_with(r#"{"t":12034000,"e":{"kind":"task_seen","#), "time first, then the event with its kind first: {line}");
        assert!(line.contains(r#""t":12034000"#));
        assert!(!line.contains("cmdline"), "the command line is never recorded");
        let mut expected = record;
        let Event::TaskSeen { cmdline, .. } = &mut expected.e else {
            panic!("the sample is a task event");
        };
        *cmdline = None;
        assert_eq!(parse_line(1, line.trim()).expect("parses"), expected);
    }

    #[test]
    fn a_trace_round_trips_through_a_file() {
        let path = scratch("round-trip");
        let records = vec![
            Record { t: 1, e: Event::ManagerUp { manager: Manager::System } },
            Record { t: 2, e: Event::Resync {} },
            Record { t: 2, e: Event::FocusLost { uid: 1000 } },
        ];
        write_all(&path, &records).expect("written");
        let text = std::fs::read_to_string(&path).expect("read");
        assert_eq!(text.lines().count(), 3);
        assert_eq!(read(&path).expect("read back"), records);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_corrupt_line_names_its_line_and_stops_the_reading() {
        let path = scratch("corrupt");
        let good = r#"{"t":1,"e":{"kind":"resync"}}"#;
        let text = format!("{good}\n\nnot json\n{good}\n");
        std::fs::write(&path, text).expect("written");
        let error = read(&path).expect_err("one line is not JSON");
        assert_eq!(error.to_string(), format!("{}:3: line 3 is not JSON: expected ident at line 1 column 2", path.display()));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn foreign_shapes_are_refused() {
        for (line, needle) in [
            (r#"{"t":1,"e":{"kind":"no-such-event"}}"#, "unknown variant"),
            (r#"{"t":1,"e":{"kind":"focus"}}"#, "missing field"),
            (r#"{"t":"1","e":{"kind":"resync"}}"#, "invalid type"),
            (r#"{"t":1,"x":{},"e":{"kind":"resync"}}"#, "keys other than t and e"),
            (r#"[1,2]"#, "is not a JSON object"),
            (r#"{"e":{"kind":"resync"}}"#, "missing field `t`"),
        ] {
            let error = parse_line(7, line).expect_err(line);
            assert!(error.contains(needle), "{line}: {error}");
            assert!(error.contains("line 7"), "{line}: {error}");
        }
    }

    #[test]
    fn a_trace_out_of_time_order_is_refused() {
        let path = scratch("order");
        let text = "{\"t\":5,\"e\":{\"kind\":\"resync\"}}\n{\"t\":4,\"e\":{\"kind\":\"resync\"}}\n";
        std::fs::write(&path, text).expect("written");
        let error = read(&path).expect_err("out of order");
        assert!(error.to_string().contains("the timestamp 4 is earlier than the 5 of the line before"), "{error}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_empty_trace_is_empty_and_a_missing_one_is_an_error() {
        let path = scratch("empty");
        std::fs::write(&path, "\n \n").expect("written");
        assert_eq!(read(&path).expect("empty"), Vec::<Record>::new());
        let _ = std::fs::remove_file(&path);
        let error = read(&path).expect_err("missing");
        assert!(error.to_string().contains(path.display().to_string().as_str()));
    }

    #[test]
    fn anonymizing_drops_titles_and_home_directories() {
        let mut record = sample_record();
        anonymize(&mut record);
        let Event::TaskSeen { exe, env, .. } = &record.e else { panic!("still a task event") };
        assert_eq!(exe.as_deref(), Some("/home/USER/cs2"));
        assert_eq!(env["SteamAppId"], "730");

        let mut focus = Record {
            t: 1,
            e: Event::Focus {
                uid: 1000,
                pid: Some(4242),
                app_id: Some("cs2".to_owned()),
                title: Some("Quarterly review - Alice.docx".to_owned()),
                fullscreen: true,
            },
        };
        anonymize(&mut focus);
        let Event::Focus { title, .. } = &focus.e else { panic!("still a focus event") };
        assert_eq!(title, &None);
        assert_eq!(replace_home("/home/alice/x/y"), "/home/USER/x/y");
        assert_eq!(replace_home("/home/alice"), "/home/USER");
        assert_eq!(replace_home("/home"), "/home");
        assert_eq!(replace_home("/usr/home/alice"), "/usr/home/alice");
    }
}
