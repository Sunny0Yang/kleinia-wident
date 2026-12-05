// SPDX-License-Identifier: Apache-2.0
//! `wident lint`: checking rule packs without a running system.
//!
//! Every check the daemon makes when it loads the packs is made here, by
//! the same code: that a pack is shaped as the format says, that the axes,
//! profiles and scenarios it names are known, that what a rule refers to is
//! defined, and that no two name rules of one specificity can match one
//! subject. A pack that fails any of it is refused, and the refusal says
//! which pack, from which file, and why. Nothing is warned about and then
//! used anyway.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::json;
use wident_model::RejectedPack;
use wident_rules::RuleSet;

use crate::args::Parsed;
use crate::Failure;

/// How the command is written.
pub const USAGE: &str = "wident lint [--rules-dir DIR]... [--pack FILE] [--json]";

/// Checks the packs and says what it found; `Ok(())` when every pack is in
/// effect and nothing conflicts.
pub fn run(parsed: &Parsed, dirs: &[PathBuf], out: &mut dyn Write) -> Result<(), Failure> {
    let (rules, refused) = match parsed.value("--pack") {
        Some(file) => RuleSet::load_file(Path::new(file)),
        None => RuleSet::load(dirs),
    };
    let conflicts = rules.conflicts();
    let written = if parsed.flag("--json") {
        let report = json!({
            "ok": refused.is_empty() && conflicts.is_empty(),
            "loaded": rules.packs(),
            "refused": refused,
            "conflicts": conflicts,
        });
        writeln!(out, "{}", serde_json::to_string_pretty(&report).expect("a report is plain data"))
    } else {
        written(&rules, &refused, &conflicts, out)
    };
    written.map_err(|error| Failure::Usage(format!("the report cannot be written: {error}")))?;
    let problems = refused.len() + conflicts.len();
    match problems {
        0 => Ok(()),
        _ => Err(Failure::Check(format!(
            "{} pack(s) refused, {} conflict(s)",
            refused.len(),
            conflicts.len()
        ))),
    }
}

fn written(rules: &RuleSet, refused: &[RejectedPack], conflicts: &[wident_rules::Conflict], out: &mut dyn Write) -> io::Result<()> {
    for pack in rules.packs() {
        writeln!(out, "ok       {} ({})", pack.id, pack.path)?;
    }
    for pack in refused {
        writeln!(out, "refused  {} ({}): {}", pack.pack, pack.path, pack.reason)?;
    }
    for conflict in conflicts {
        writeln!(out, "conflict {} and {} both match when {} is {:?}", conflict.first, conflict.second, conflict.key, conflict.value)?;
    }
    writeln!(out, "{} pack(s) in effect, {} refused, {} conflict(s)", rules.packs().len(), refused.len(), conflicts.len())
}
