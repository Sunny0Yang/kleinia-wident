// SPDX-License-Identifier: Apache-2.0
//! Desktop entries: what an application says about itself.
//!
//! A desktop entry is found by its *desktop-entry id*: the path of its file
//! below an `applications` directory with the `.desktop` suffix dropped and
//! every `/` turned into `-`. A [`DesktopIndex`] searches, in this order,
//! and the first file found is the one that counts:
//!
//! * the `applications` directory of the user data directory;
//! * the `applications` directory of every system data directory;
//! * the `applications` directory of every Flatpak export, which is where
//!   Flatpak republishes the desktop files of the applications it installs:
//!   the exports of the three fixed system installations and of every
//!   installation configured below `/etc/flatpak/installations.d`.
//!
//! Only the `[Desktop Entry]` group is read, and only from entries of
//! `Type=Application`. Two keys are taken: `Categories`, which says what
//! kind of application it is, and `X-Kleinia-Workload`, with which an
//! application declares the scenario it is made for. `Hidden` and
//! `NoDisplay` say whether a menu shows the entry, not what it is, so they
//! are not looked at. `Exec` is never read and nothing is expanded.
//!
//! Opening the index reads the Flatpak installation configuration and
//! nothing else. A desktop file is read when its id is first looked up, and
//! an entry that was found is answered from memory from then on, so the
//! index knows a desktop file as it was when it was first read.

use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use wident_model::DesktopEntry;

use crate::fs::ReadMeter;

/// The system installations Flatpak looks in when no configuration names
/// further ones. Each exports to `<installation>/exports/share`.
const FLATPAK_SYSTEM: [&str; 3] =
    ["/var/lib/flatpak", "/usr/local/lib/flatpak", "/usr/lib/flatpak"];

/// Where Flatpak keeps the configuration of further system installations,
/// in `*.ini` files.
const INSTALLATIONS: &str = "/etc/flatpak/installations.d";

/// Data directories searched when `XDG_DATA_DIRS` is unset or empty.
const DEFAULT_DATA_DIRS: [&str; 2] = ["/usr/local/share", "/usr/share"];

/// Largest desktop file that is read. A file of this many bytes or more is
/// ignored like a missing one: desktop files are a few kilobytes, and
/// taking the keys from the beginning of a longer file would answer with
/// half an entry.
pub const DESKTOP_LIMIT: usize = 1024 * 1024;

/// Largest Flatpak installation configuration file that is read.
pub const INSTALLATION_LIMIT: usize = 64 * 1024;

/// Dashes of a desktop-entry id that may stand for a directory separator.
/// Every combination of them is tried, so at most `2 ^ MAX_DASHES` files
/// are tried for one id in each directory. Entries below `applications/`
/// are one or two directories deep; dashes after the first six are always
/// part of a file name.
const MAX_DASHES: usize = 6;

/// Why a desktop-entry index could not be opened. Looking an id up cannot
/// fail: a file that cannot be read, is too long or does not parse counts
/// as not installed.
#[derive(Debug)]
pub enum DesktopError {
    /// A file or directory below the Flatpak installation configuration
    /// could not be read for a reason other than being absent. The
    /// configuration directory itself being absent is not an error; it
    /// means that no further installation is configured.
    Read {
        /// What could not be read.
        path: PathBuf,
        /// The error.
        source: io::Error,
    },
    /// An installation configuration file has [`INSTALLATION_LIMIT`] bytes
    /// or more.
    TooLarge {
        /// The file.
        path: PathBuf,
        /// The limit in bytes.
        limit: usize,
    },
    /// An installation configuration file does not have the documented
    /// form.
    Malformed {
        /// The file.
        path: PathBuf,
        /// Line the fault is on, `1` for the first.
        line: usize,
        /// What is wrong.
        reason: &'static str,
    },
}

impl fmt::Display for DesktopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => {
                write!(f, "cannot read {}: {source}", path.display())
            }
            Self::TooLarge { path, limit } => {
                write!(f, "{} has {limit} bytes or more", path.display())
            }
            Self::Malformed { path, line, reason } => {
                write!(f, "{}:{line}: {reason}", path.display())
            }
        }
    }
}

impl std::error::Error for DesktopError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            Self::TooLarge { .. } | Self::Malformed { .. } => None,
        }
    }
}

/// What a desktop file says about its application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEntry {
    /// `Categories`, in file order, without the empty items.
    pub categories: Vec<String>,
    /// `X-Kleinia-Workload`; `None` when the key is absent or its value is
    /// empty.
    pub workload: Option<String>,
}

/// Takes a [`ParsedEntry`] out of the `[Desktop Entry]` group of a desktop
/// file.
///
/// `None` means the file does not describe an application: it is not valid
/// UTF-8 (a leading byte-order mark is allowed), it has no
/// `[Desktop Entry]` group, or the `Type` of that group is not exactly
/// `Application`. Keys outside the group are ignored. Whitespace around a
/// line, a key and a value is ignored, lines starting with `#` are
/// comments, a key that appears twice in the group has the value of its
/// last line, and values are taken literally: no escape sequence is
/// expanded.
pub fn parse_desktop_entry(text: &[u8]) -> Option<ParsedEntry> {
    let text = std::str::from_utf8(text).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut kind = None;
    let mut categories = None;
    // `Some(None)` once an empty value was read, which differs from absent.
    let mut workload: Option<Option<&str>> = None;
    let mut inside = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(group) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            inside = group == "Desktop Entry";
            continue;
        }
        if !inside {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Type" => kind = Some(value),
            "Categories" => categories = Some(split_categories(value)),
            "X-Kleinia-Workload" => workload = Some(Some(value)),
            _ => {}
        }
    }
    (kind == Some("Application")).then(|| ParsedEntry {
        categories: categories.unwrap_or_default(),
        workload: workload.flatten().filter(|value| !value.is_empty()).map(str::to_owned),
    })
}

/// `Categories` cut at the semicolons, without the empty items that the
/// trailing semicolon and a double semicolon leave behind.
fn split_categories(value: &str) -> Vec<String> {
    value
        .split(';')
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Desktop entries by desktop-entry id.
///
/// The index is `Send` and `Sync`, and it is made to be shared: the thread
/// that opens it need not be one of the threads that use it, and any
/// number of threads may call [`DesktopIndex::lookup`] at the same time.
/// The lock inside is held only while the cache is read or written, never
/// while a file is read, so lookups run in parallel. A desktop file is
/// read once however many threads ask for it.
///
/// Only entries that were found are kept. An id that was not found is
/// looked up again next time, because an application can be installed
/// while the daemon runs.
#[derive(Debug)]
pub struct DesktopIndex {
    /// `applications` directories, in search order, without duplicates.
    dirs: Vec<PathBuf>,
    meter: Arc<ReadMeter>,
    /// Entries found so far, by id.
    found: Mutex<HashMap<Box<str>, DesktopEntry>>,
}

impl DesktopIndex {
    /// Opens an index and reads the Flatpak installation configuration.
    ///
    /// `data_home` is the user data directory and `data_dirs` the system
    /// data directories; both are used exactly as given. A `None` is taken
    /// from the environment of the calling process instead:
    ///
    /// * `XDG_DATA_HOME` when it is set, not empty and absolute; else
    ///   `$HOME/.local/share` when `HOME` is set and absolute; else there is
    ///   no user directory and the index starts with the system directories,
    ///   which is the usual state of a system service.
    /// * `XDG_DATA_DIRS` when it is set and not empty, keeping its absolute
    ///   entries in order; else `/usr/local/share` and `/usr/share`.
    ///
    /// The Flatpak exports are searched in every case, after the data
    /// directories.
    pub fn open(
        data_home: Option<PathBuf>,
        data_dirs: Option<Vec<PathBuf>>,
        meter: Arc<ReadMeter>,
    ) -> Result<Self, DesktopError> {
        let mut dirs = Vec::new();
        if let Some(home) = data_home.or_else(user_data_directory) {
            dirs.push(home.join("applications"));
        }
        for dir in data_dirs.unwrap_or_else(system_data_directories) {
            dirs.push(dir.join("applications"));
        }
        for base in FLATPAK_SYSTEM {
            dirs.push(Path::new(base).join("exports/share/applications"));
        }
        for base in custom_installations(&meter)? {
            dirs.push(base.join("exports/share/applications"));
        }
        let mut unique: Vec<PathBuf> = Vec::with_capacity(dirs.len());
        for dir in dirs {
            let dir = normalized(&dir);
            if !unique.contains(&dir) {
                unique.push(dir);
            }
        }
        Ok(Self {
            dirs: unique,
            meter,
            found: Mutex::new(HashMap::new()),
        })
    }

    /// The entry of a desktop-entry id, or `None` when no search directory
    /// has one.
    ///
    /// The id never includes the `.desktop` suffix. A dash in it may stand
    /// for a directory separator: the file `<id>.desktop` is tried first in
    /// a search directory, then the files named by turning dashes into
    /// separators, one dash first from left to right, then two, and so on.
    /// Within a directory the earlier candidate wins; across directories
    /// the earlier directory wins.
    ///
    /// `None` is also the answer for an id that cannot name a file: empty,
    /// containing a slash or a NUL byte, or with a piece between dashes
    /// that is empty, `.` or `..`. Such an id is refused before any file is
    /// tried, so a lookup cannot leave the search directories.
    pub fn lookup(&self, desktop_id: &str) -> Option<DesktopEntry> {
        if let Some(found) = self.found().get(desktop_id) {
            return Some(found.clone());
        }
        let found = self.search(desktop_id)?;
        self.found().insert(Box::from(desktop_id), found.clone());
        Some(found)
    }

    /// The `applications` directories the index searches, in order, without
    /// duplicates. A directory is listed whether it exists or not.
    pub fn search_dirs(&self) -> &[PathBuf] {
        &self.dirs
    }

    /// Reads the candidates of an id from the search directories until one
    /// is a desktop entry of an application. A candidate that cannot be
    /// read, is too long or does not describe an application is skipped
    /// like a missing one.
    fn search(&self, desktop_id: &str) -> Option<DesktopEntry> {
        for dir in &self.dirs {
            for relative in relative_paths(desktop_id)? {
                let Ok(text) = self.meter.read(&dir.join(relative), DESKTOP_LIMIT) else {
                    continue;
                };
                if text.len() >= DESKTOP_LIMIT {
                    continue;
                }
                let Some(parsed) = parse_desktop_entry(&text) else {
                    continue;
                };
                return Some(DesktopEntry {
                    desktop_id: desktop_id.to_owned(),
                    categories: parsed.categories,
                    workload: parsed.workload,
                });
            }
        }
        None
    }

    /// The entries found so far. A thread that panics cannot leave a
    /// half-inserted entry behind, so the lock is taken over instead of
    /// failing every later lookup.
    fn found(&self) -> MutexGuard<'_, HashMap<Box<str>, DesktopEntry>> {
        self.found.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The files, relative to an `applications` directory, that may hold the
/// entry of a desktop-entry id; `None` when the id cannot name a file.
fn relative_paths(desktop_id: &str) -> Option<Vec<PathBuf>> {
    let no_piece = |piece: &str| piece.is_empty() || piece == "." || piece == "..";
    if desktop_id.is_empty()
        || desktop_id.contains(['/', '\0'])
        || desktop_id.split('-').any(no_piece)
    {
        return None;
    }
    // Byte positions are enough: a dash is one byte and a separator is too.
    let dashes: Vec<usize> = desktop_id
        .bytes()
        .enumerate()
        .filter(|(_, byte)| *byte == b'-')
        .map(|(at, _)| at)
        .take(MAX_DASHES)
        .collect();
    let mut paths = vec![PathBuf::from(format!("{desktop_id}.desktop"))];
    let combinations = 1usize << dashes.len();
    for depth in 1..=dashes.len() {
        for chosen in 1..combinations {
            if chosen.count_ones() as usize != depth {
                continue;
            }
            let mut bytes = desktop_id.as_bytes().to_vec();
            for (number, at) in dashes.iter().enumerate() {
                if chosen & (1 << number) != 0 {
                    bytes[*at] = b'/';
                }
            }
            let expanded = String::from_utf8(bytes).ok()?;
            paths.push(PathBuf::from(format!("{expanded}.desktop")));
        }
    }
    Some(paths)
}

/// `path` without redundant separators and `.` components, as a plain
/// string operation: the file system is not consulted, so two spellings of
/// one directory compare equal and a symlink still counts as its own path.
fn normalized(path: &Path) -> PathBuf {
    path.components().collect()
}

/// A directory named by the environment when it is absolute.
fn absolute(value: OsString) -> Option<PathBuf> {
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

/// The user data directory of the calling process; `None` when the
/// environment names none.
fn user_data_directory() -> Option<PathBuf> {
    env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .and_then(absolute)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .and_then(absolute)
                .map(|home| home.join(".local/share"))
        })
}

/// The system data directories of the calling process; those of the
/// specification when the environment names none. An entry that is empty
/// or relative is left out, as the specification asks.
fn system_data_directories() -> Vec<PathBuf> {
    let list = env::var_os("XDG_DATA_DIRS").and_then(|value| value.into_string().ok());
    let Some(list) = list.filter(|list| !list.is_empty()) else {
        return DEFAULT_DATA_DIRS.iter().map(PathBuf::from).collect();
    };
    list.split(':')
        .filter(|entry| !entry.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .collect()
}

/// The installation directories configured below [`INSTALLATIONS`], in file
/// name order. An absent directory means there are none.
fn custom_installations(meter: &ReadMeter) -> Result<Vec<PathBuf>, DesktopError> {
    let dir = Path::new(INSTALLATIONS);
    let unreadable = |source| DesktopError::Read { path: dir.to_owned(), source };
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(unreadable(source)),
    };
    let mut files = Vec::new();
    for entry in entries {
        let name = entry.map_err(unreadable)?.file_name();
        if name.to_str().is_some_and(|name| name.ends_with(".ini")) {
            files.push(name);
        }
    }
    files.sort();
    let mut installations = Vec::new();
    for name in files {
        let path = dir.join(name);
        let text = meter
            .read(&path, INSTALLATION_LIMIT)
            .map_err(|source| DesktopError::Read { path: path.clone(), source })?;
        if text.len() >= INSTALLATION_LIMIT {
            return Err(DesktopError::TooLarge { path, limit: INSTALLATION_LIMIT });
        }
        installations.extend(parse_installation_file(&path, &text)?);
    }
    Ok(installations)
}

/// Takes the installation directories out of one Flatpak installation
/// configuration file. `path` is only named in errors.
///
/// The file has the form of an INI file. Every group whose name begins with
/// `Installation` and a space, as in `[Installation "extra"]`, names one
/// installation, and the `Path` of that group is the installation's
/// directory; other groups and keys are ignored.
/// Comment lines start with `#` or `;`, and whitespace around lines, keys
/// and values is ignored. A `Path` has to be absolute: a relative one would
/// depend on the working directory of whoever reads the file.
pub fn parse_installation_file(path: &Path, text: &[u8]) -> Result<Vec<PathBuf>, DesktopError> {
    let malformed = |line: usize, reason: &'static str| DesktopError::Malformed {
        path: path.to_owned(),
        line,
        reason,
    };
    let content = std::str::from_utf8(text)
        .map_err(|error| malformed(line_of(text, error.valid_up_to()), "not valid UTF-8"))?;
    let mut installations = Vec::new();
    // Whether a group header has been read.
    let mut inside = false;
    // Line of the `[Installation …]` header while the file is in such a
    // group.
    let mut installation: Option<usize> = None;
    // `Path` read since that header, with its line.
    let mut configured: Option<(&str, usize)> = None;
    for (index, raw) in content.lines().enumerate() {
        let line_number = index + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(group) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            if let Some(header) = installation {
                installations.push(installation_path(path, header, configured)?);
            }
            inside = true;
            installation = group.starts_with("Installation ").then_some(line_number);
            configured = None;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(malformed(line_number, "neither a group header nor a key"));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(malformed(line_number, "a line without a key"));
        }
        if !inside {
            return Err(malformed(line_number, "a key outside every group"));
        }
        if key == "Path" && installation.is_some() {
            configured = Some((value.trim(), line_number));
        }
    }
    if let Some(header) = installation {
        installations.push(installation_path(path, header, configured)?);
    }
    Ok(installations)
}

/// Checks the `Path` of one installation group and turns it into a
/// directory.
fn installation_path(
    path: &Path,
    header: usize,
    configured: Option<(&str, usize)>,
) -> Result<PathBuf, DesktopError> {
    let Some((value, line)) = configured else {
        return Err(DesktopError::Malformed {
            path: path.to_owned(),
            line: header,
            reason: "the installation names no Path",
        });
    };
    let dir = Path::new(value);
    if dir.is_absolute() && !value.is_empty() {
        return Ok(dir.to_owned());
    }
    Err(DesktopError::Malformed {
        path: path.to_owned(),
        line,
        reason: "Path is empty or not absolute",
    })
}

/// Line, counted from `1`, in which the byte at `offset` lies.
fn line_of(text: &[u8], offset: usize) -> usize {
    let before = &text[..offset.min(text.len())];
    before.iter().filter(|&&byte| byte == b'\n').count() + 1
}
