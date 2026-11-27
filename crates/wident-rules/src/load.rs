// SPDX-License-Identifier: Apache-2.0
//! Loading rule packs from disk and merging them into one rule set.
//!
//! A pack is merged into a copy of the rule set. The copy replaces the rule
//! set only when every check passes, so a pack that is refused leaves no
//! trace: the entries it would have replaced are still there. Every refusal
//! carries the pack, its path and all the reasons found, because a rule that
//! silently does not fire is worse than a file that is loudly rejected.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use wident_model::{key, RejectedPack};

use crate::file::{PackFile, ProfileFile, RuleFile, ScenarioFile, ThresholdsFile, TimingFile};
use crate::{
    BUILTIN_CORE, Detector, Effects, NameRule, PackInfo, Predicate, ProfileDef, RuleSet,
    ScenarioDef,
};

/// A pack file the builder has accepted to consider, kept so that the rule
/// set can be rebuilt when a later pack replaces an earlier one.
struct Attempt {
    id: String,
    path: String,
    bytes: Vec<u8>,
    builtin: bool,
}

/// Accumulates packs into a rule set.
///
/// A pack whose id is the id of an earlier pack takes that pack's place
/// entirely, and the rule set is then merged again from the beginning:
/// thresholds, timing and every section end up exactly as if the replaced
/// pack had never existed.
pub(crate) struct Builder {
    attempts: Vec<Attempt>,
    set: RuleSet,
    /// Refusals of the last merge, in load order.
    rejected: Vec<RejectedPack>,
    /// Directories and files that could not even be read.
    unreadable: Vec<RejectedPack>,
}

impl Builder {
    /// A builder holding the built-in core pack.
    pub(crate) fn start() -> Self {
        let mut builder = Self {
            attempts: Vec::new(),
            set: RuleSet::empty(),
            rejected: Vec::new(),
            unreadable: Vec::new(),
        };
        builder.add("<builtin>", BUILTIN_CORE.as_bytes(), true);
        builder
    }

    /// Adds every rule pack of one directory.
    pub(crate) fn add_directory(mut self, dir: &Path) -> Self {
        match json_files(dir) {
            Ok(files) => {
                for path in files {
                    match std::fs::read(&path) {
                        Ok(bytes) => self.add(&path.display().to_string(), &bytes, false),
                        Err(error) => self.unreadable.push(RejectedPack {
                            pack: "<unreadable>".to_owned(),
                            path: path.display().to_string(),
                            reason: format!("cannot read the file: {error}"),
                        }),
                    }
                }
            }
            Err(error) => self.unreadable.push(RejectedPack {
                pack: "<directory>".to_owned(),
                path: dir.display().to_string(),
                reason: format!("cannot list the directory: {error}"),
            }),
        }
        self
    }

    /// Adds the pack of one file.
    pub(crate) fn add_file(mut self, path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => self.add(&path.display().to_string(), &bytes, false),
            Err(error) => self.unreadable.push(RejectedPack {
                pack: "<unreadable>".to_owned(),
                path: path.display().to_string(),
                reason: format!("cannot read the file: {error}"),
            }),
        }
        self
    }

    /// Adds one pack. `path` is how it is reported and `builtin` marks the
    /// pack compiled into the daemon.
    fn add(&mut self, path: &str, bytes: &[u8], builtin: bool) {
        let value: serde_json::Value = match serde_json::from_slice(bytes) {
            Ok(value) => value,
            Err(error) => {
                self.unreadable.push(RejectedPack {
                    pack: "<unparsed>".to_owned(),
                    path: path.to_owned(),
                    reason: format!("not a rule pack: {error}"),
                });
                return;
            }
        };
        // The id is taken from the raw value so that a pack whose rules are
        // malformed is still reported under its name.
        let id = value
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !id.is_empty() {
            self.attempts.retain(|attempt| attempt.id != id);
        }
        self.attempts.push(Attempt {
            id,
            path: path.to_owned(),
            bytes: bytes.to_owned(),
            builtin,
        });
        self.rebuild();
    }

    /// Merges every considered pack again, in load order.
    fn rebuild(&mut self) {
        let mut set = RuleSet::empty();
        let mut rejected = Vec::new();
        for attempt in &self.attempts {
            let file: PackFile = match serde_json::from_slice(&attempt.bytes) {
                Ok(file) => file,
                Err(error) => {
                    rejected.push(RejectedPack {
                        pack: if attempt.id.is_empty() {
                            "<unparsed>".to_owned()
                        } else {
                            attempt.id.clone()
                        },
                        path: attempt.path.clone(),
                        reason: format!("not a rule pack: {error}"),
                    });
                    continue;
                }
            };
            match apply(&set, &file) {
                Ok(next) => {
                    set = next;
                    set.packs.push(PackInfo {
                        id: attempt.id.clone(),
                        path: attempt.path.clone(),
                        builtin: attempt.builtin,
                    });
                }
                Err(reasons) => rejected.push(RejectedPack {
                    pack: attempt.id.clone(),
                    path: attempt.path.clone(),
                    reason: reasons.join("; "),
                }),
            }
        }
        self.set = set;
        self.rejected = rejected;
    }

    /// Hands over the rule set and the packs that were refused on the way.
    pub(crate) fn finish(mut self) -> (RuleSet, Vec<RejectedPack>) {
        let mut rejected = std::mem::take(&mut self.unreadable);
        rejected.extend(std::mem::take(&mut self.rejected));
        (self.set, rejected)
    }
}

/// Everything that can go wrong with one pack, applied to a copy.
fn apply(current: &RuleSet, file: &PackFile) -> Result<RuleSet, Vec<String>> {
    let mut next = current.clone();
    let mut reasons = Vec::new();

    if file.schema != 1 {
        reasons.push(format!("schema is {}, only 1 is known", file.schema));
    }
    if !is_valid_name(&file.id) {
        reasons.push(format!(
            "id {:?} is not a name: lower-case letters, digits, dots, underscores and hyphens, \
             starting with a letter or digit, at most 64 characters",
            file.id
        ));
    }
    reasons.extend(apply_thresholds(&mut next.thresholds, &file.thresholds));
    reasons.extend(apply_timing(&mut next.timing, &file.timing));

    // Whole-array replacements come first, then the pack's own entries, so a
    // pack may replace a section and add to it at once.
    if let Some(list) = &file.override_profiles {
        next.profiles = compile_profiles(list, &mut reasons);
    }
    if let Some(list) = &file.override_scenarios {
        next.scenarios = compile_scenarios(list, &file.id, &mut reasons);
    }
    for profile in compile_profiles(&file.profiles, &mut reasons) {
        let id = profile.id.clone();
        replace_or_push(&mut next.profiles, &id, |entry: &ProfileDef| &entry.id, profile);
    }
    for scenario in compile_scenarios(&file.scenarios, &file.id, &mut reasons) {
        let declared = next.scenarios.iter().any(|entry| entry.id == scenario.id);
        // A declaration of a name that exists already changes nothing.
        if declared && scenario.detectors.is_empty() {
            continue;
        }
        let id = scenario.id.clone();
        replace_or_push(&mut next.scenarios, &id, |entry: &ScenarioDef| &entry.id, scenario);
    }

    if let Some(list) = &file.override_apps {
        next.apps = compile_name_rules(list, &file.id, "override.apps", &next, &mut reasons);
    }
    if let Some(list) = &file.override_fallbacks {
        next.fallbacks =
            compile_detectors(list, &file.id, "override.fallbacks", false, &next, &mut reasons);
    }
    for rule in compile_name_rules(&file.apps, &file.id, "apps", &next, &mut reasons) {
        let id = rule.id.clone();
        replace_or_push(&mut next.apps, &id, |entry: &NameRule| &entry.id, rule);
    }
    for rule in compile_detectors(&file.fallbacks, &file.id, "fallbacks", false, &next, &mut reasons) {
        let id = rule.id.clone();
        replace_or_push(&mut next.fallbacks, &id, |entry: &Detector| &entry.id, rule);
    }

    reasons.extend(validate(&next));
    if reasons.is_empty() {
        Ok(next)
    } else {
        Err(reasons)
    }
}

/// The `*.json` files of a directory, in byte order of their names.
fn json_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let is_pack = entry
            .metadata()
            .map(|metadata| metadata.is_file() && name.as_encoded_bytes().ends_with(b".json"))
            .unwrap_or(false);
        if is_pack {
            files.push(dir.join(name));
        }
    }
    files.sort();
    Ok(files)
}

/// Whether `name` is a valid pack id, rule id, scenario or profile name.
fn is_valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    match bytes.first() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    bytes.len() <= 64
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(byte))
}

/// Replaces the entry with the same id, moving the replacement to the end so
/// that the later-loaded entry wins, or appends. The check is by id alone,
/// so a rule of a later pack overrides a rule of an earlier pack that has
/// the same id.
fn replace_or_push<T>(list: &mut Vec<T>, id: &str, id_of: impl Fn(&T) -> &str, entry: T) {
    if let Some(position) = list.iter().position(|entry| id_of(entry) == id) {
        list.remove(position);
    }
    list.push(entry);
}

/// Reads the confidence of an entry that has an effect.
fn confidence_of(value: Option<f64>, context: &dyn Fn(String) -> String) -> Result<f64, String> {
    match value {
        Some(value) if value.is_finite() && (0.0..=1.0).contains(&value) => Ok(value),
        Some(_) => Err(context("confidence must be a number from 0 to 1".to_owned())),
        None => Err(context("declares an effect but no confidence".to_owned())),
    }
}

/// Compiles the conditions of an entry and returns them with the position of
/// the most specific attribute they test.
fn compile_conditions(
    all: Option<&crate::file::Conditions>,
    any: Option<&[crate::file::Conditions]>,
    identity_only: bool,
    context: &dyn Fn(String) -> String,
) -> Result<(Predicate, usize), Vec<String>> {
    let mut reasons = Vec::new();
    let predicate = match Predicate::compile(all, any) {
        Ok(predicate) => Some(predicate),
        Err(reason) => {
            reasons.push(context(reason));
            None
        }
    };
    let mut specificity = key::IDENTITY.len();
    for attribute in predicate.iter().flat_map(Predicate::keys) {
        if !key::is_known(attribute) {
            reasons.push(context(format!("unknown attribute {attribute:?}")));
        } else if let Some(position) = key::specificity(attribute) {
            specificity = specificity.min(position);
        } else if identity_only {
            reasons.push(context(format!("attribute {attribute:?} is not an identity attribute")));
        }
    }
    match predicate {
        Some(predicate) if reasons.is_empty() => Ok((predicate, specificity)),
        _ => Err(reasons),
    }
}

/// The needs an entry declares directly.
fn declared_needs(needs: &crate::file::NeedsFile) -> crate::Needs {
    crate::Needs {
        cpu: needs.cpu,
        io: needs.io,
        mem: needs.mem,
    }
}

fn compile_name_rules(
    rules: &[RuleFile],
    pack: &str,
    section: &str,
    registry: &RuleSet,
    reasons: &mut Vec<String>,
) -> Vec<NameRule> {
    let mut compiled = Vec::new();
    for (index, rule) in rules.iter().enumerate() {
        let context = |reason: String| format!("{section}[{index}] rule {:?}: {reason}", rule.id);
        match compile_rule(rule, pack, true, registry, &context) {
            Ok((id, reference, specificity, predicate, effects, confidence)) => compiled.push(NameRule {
                id,
                reference,
                specificity,
                predicate,
                effects,
                confidence,
            }),
            Err(rule_reasons) => reasons.extend(rule_reasons),
        }
    }
    compiled
}

fn compile_detectors(
    rules: &[RuleFile],
    pack: &str,
    section: &str,
    identity_only: bool,
    registry: &RuleSet,
    reasons: &mut Vec<String>,
) -> Vec<Detector> {
    let mut compiled = Vec::new();
    for (index, rule) in rules.iter().enumerate() {
        let context = |reason: String| format!("{section}[{index}] rule {:?}: {reason}", rule.id);
        match compile_rule(rule, pack, identity_only, registry, &context) {
            Ok((id, reference, _, predicate, effects, confidence)) => compiled.push(Detector {
                id,
                reference,
                predicate,
                effects,
                confidence,
                dwell_ms: rule.dwell_ms,
            }),
            Err(rule_reasons) => reasons.extend(rule_reasons),
        }
    }
    compiled
}

fn compile_rule(
    rule: &RuleFile,
    pack: &str,
    identity_only: bool,
    registry: &RuleSet,
    context: &dyn Fn(String) -> String,
) -> Result<(String, String, usize, Predicate, Effects, f64), Vec<String>> {
    let mut reasons = Vec::new();
    if !is_valid_name(&rule.id) {
        reasons.push(context("the id is not a valid name".to_owned()));
    }
    if !rule.has_conditions() {
        reasons.push(context(
            "needs a non-empty match object or at least one match_any alternative".to_owned(),
        ));
    }
    if !rule.has_effect() {
        reasons.push(context("declares no scenario, profile or need".to_owned()));
    }
    let confidence = match confidence_of(rule.confidence, context) {
        Ok(confidence) => Some(confidence),
        Err(reason) => {
            reasons.push(reason);
            None
        }
    };
    let predicate = match compile_conditions(rule.all.as_ref(), rule.any.as_deref(), identity_only, context) {
        Ok(compiled) => Some(compiled),
        Err(predicate_reasons) => {
            reasons.extend(predicate_reasons);
            None
        }
    };
    if let Some(scenario) = &rule.scenario {
        if !is_valid_name(scenario) {
            reasons.push(context(format!("scenario {scenario:?} is not a valid name")));
        } else if !registry.has_scenario(scenario) {
            reasons.push(context(format!(
                "scenario {scenario:?} is not declared by an earlier pack or by this one"
            )));
        }
    }
    if let Some(profile) = &rule.profile {
        if !is_valid_name(profile) {
            reasons.push(context(format!("profile {profile:?} is not a valid name")));
        } else if registry.profile_needs(profile).is_none() {
            reasons.push(context(format!(
                "profile {profile:?} is not declared by an earlier pack or by this one"
            )));
        }
    }
    match (reasons.is_empty(), confidence, predicate) {
        (true, Some(confidence), Some((predicate, specificity))) => Ok((
            rule.id.clone(),
            format!("{pack}/{}", rule.id),
            specificity,
            predicate,
            Effects {
                scenario: rule.scenario.clone(),
                profile: rule.profile.clone(),
                needs: declared_needs(&rule.needs),
            },
            confidence,
        )),
        _ => Err(reasons),
    }
}

fn compile_scenarios(
    scenarios: &[ScenarioFile],
    pack: &str,
    reasons: &mut Vec<String>,
) -> Vec<ScenarioDef> {
    let mut compiled = Vec::new();
    for (index, scenario) in scenarios.iter().enumerate() {
        let context = |reason: String| format!("scenarios[{index}] {:?}: {reason}", scenario.id);
        match compile_scenario(scenario, pack, &context) {
            Ok(scenario) => compiled.push(scenario),
            Err(scenario_reasons) => reasons.extend(scenario_reasons),
        }
    }
    compiled
}

fn compile_scenario(
    scenario: &ScenarioFile,
    pack: &str,
    context: &dyn Fn(String) -> String,
) -> Result<ScenarioDef, Vec<String>> {
    let mut reasons = Vec::new();
    if !is_valid_name(&scenario.id) {
        reasons.push(context("the id is not a valid name".to_owned()));
    }
    if !scenario.has_conditions() {
        if scenario.profile.is_some() || !declared_needs(&scenario.needs).is_empty() {
            reasons.push(context(
                "declares needs or a profile but has no conditions".to_owned(),
            ));
        }
        if scenario.confidence.is_some() || scenario.dwell_ms.is_some() {
            reasons.push(context(
                "gives a confidence or a dwell time but has no conditions".to_owned(),
            ));
        }
        return match reasons.is_empty() {
            true => Ok(ScenarioDef {
                id: scenario.id.clone(),
                detectors: Vec::new(),
            }),
            false => Err(reasons),
        };
    }
    let confidence = match confidence_of(scenario.confidence, context) {
        Ok(confidence) => Some(confidence),
        Err(reason) => {
            reasons.push(reason);
            None
        }
    };
    let predicate = match compile_conditions(
        scenario.all.as_ref(),
        scenario.any.as_deref(),
        false,
        context,
    ) {
        Ok((predicate, _)) => Some(predicate),
        Err(predicate_reasons) => {
            reasons.extend(predicate_reasons);
            None
        }
    };
    match (reasons.is_empty(), confidence, predicate) {
        (true, Some(confidence), Some(predicate)) => Ok(ScenarioDef {
            id: scenario.id.clone(),
            detectors: vec![Detector {
                id: scenario.id.clone(),
                reference: format!("{pack}/{}", scenario.id),
                predicate,
                effects: Effects {
                    scenario: Some(scenario.id.clone()),
                    profile: scenario.profile.clone(),
                    needs: declared_needs(&scenario.needs),
                },
                confidence,
                dwell_ms: scenario.dwell_ms,
            }],
        }),
        _ => Err(reasons),
    }
}

fn compile_profiles(profiles: &[ProfileFile], reasons: &mut Vec<String>) -> Vec<ProfileDef> {
    let mut compiled = Vec::new();
    for (index, profile) in profiles.iter().enumerate() {
        let context = |reason: String| format!("profiles[{index}] {:?}: {reason}", profile.id);
        let needs = declared_needs(&profile.needs);
        let mut profile_reasons = Vec::new();
        if !is_valid_name(&profile.id) {
            profile_reasons.push(context("the id is not a valid name".to_owned()));
        }
        if profile.extends.is_none() && needs.is_empty() {
            profile_reasons.push(context(
                "neither extends a profile nor declares a need".to_owned(),
            ));
        }
        if let Some(parent) = &profile.extends {
            if !is_valid_name(parent) {
                profile_reasons.push(context(format!("extends {parent:?}, which is not a valid name")));
            }
        }
        match profile_reasons.is_empty() {
            true => compiled.push(ProfileDef {
                id: profile.id.clone(),
                extends: profile.extends.clone(),
                needs,
            }),
            false => reasons.extend(profile_reasons),
        }
    }
    compiled
}

/// Reads the thresholds a pack overrides into `target`. Each value must be a
/// positive number, and paired thresholds must keep their order.
fn apply_thresholds(target: &mut crate::Thresholds, file: &ThresholdsFile) -> Vec<String> {
    let mut reasons = Vec::new();
    macro_rules! take {
        ($($field:ident),* $(,)?) => {$(
            if let Some(value) = file.$field {
                if value.is_finite() && value > 0.0 {
                    target.$field = value;
                } else {
                    reasons.push(format!("threshold {} must be a positive number", stringify!($field)));
                }
            }
        )*};
    }
    take!(
        cpu_idle_cores,
        cpu_multi_cores,
        io_light_mb_s,
        io_heavy_mb_s,
        io_direction_share,
        io_sequential_kib,
        mem_grow_mb_s,
        gpu_active,
        gpu_busy,
        psi_some_pct,
        psi_high_pct,
    );
    for (name, value) in [
        ("io_direction_share", target.io_direction_share),
        ("gpu_active", target.gpu_active),
        ("gpu_busy", target.gpu_busy),
    ] {
        if value > 1.0 {
            reasons.push(format!("threshold {name} must not exceed 1"));
        }
    }
    for (lower, low, high) in [
        ("cpu_idle_cores", target.cpu_idle_cores, target.cpu_multi_cores),
        ("io_light_mb_s", target.io_light_mb_s, target.io_heavy_mb_s),
        ("gpu_active", target.gpu_active, target.gpu_busy),
        ("psi_some_pct", target.psi_some_pct, target.psi_high_pct),
    ] {
        if low >= high {
            reasons.push(format!("threshold {lower} must be below the threshold above it"));
        }
    }
    reasons
}

/// Reads the timing values a pack overrides into `target`.
fn apply_timing(target: &mut crate::Timing, file: &TimingFile) -> Vec<String> {
    let mut reasons = Vec::new();
    macro_rules! take {
        ($($field:ident),* $(,)?) => {$(
            if let Some(value) = file.$field {
                if value > 0 {
                    target.$field = value;
                } else {
                    reasons.push(format!("timing {} must be at least 1", stringify!($field)));
                }
            }
        )*};
    }
    take!(
        new_unit_step_ms,
        new_unit_max_ms,
        undecided_ms,
        heartbeat_ms,
        gpu_refresh_ms,
        psi_window_ms,
        psi_threshold_us,
    );
    macro_rules! take_or_zero {
        ($($field:ident),* $(,)?) => {$(
            if let Some(value) = file.$field {
                target.$field = value;
            }
        )*};
    }
    take_or_zero!(fallback_dwell_ms, cooldown_ms, quiet_ms, system_dwell_ms);
    if target.new_unit_step_ms > target.new_unit_max_ms {
        reasons.push("timing new_unit_step_ms must not exceed new_unit_max_ms".to_owned());
    }
    if target.psi_window_ms > 10_000 {
        reasons.push("timing psi_window_ms must not exceed 10000".to_owned());
    }
    if target.psi_window_ms % 2000 != 0 {
        reasons.push("timing psi_window_ms must be a multiple of 2000".to_owned());
    }
    if target.psi_threshold_us > target.psi_window_ms * 1000 {
        reasons.push("timing psi_threshold_us must not exceed the pressure window".to_owned());
    }
    reasons
}

/// Checks the merged rule set as a whole: unique ids, profiles that resolve
/// without a cycle, and references that still exist.
fn validate(set: &RuleSet) -> Vec<String> {
    let mut reasons = Vec::new();

    let mut ids = BTreeSet::new();
    for id in set.apps.iter().map(|rule| &rule.id) {
        if !ids.insert(id) {
            reasons.push(format!("two name rules share the id {id:?}"));
        }
    }
    let mut ids = BTreeSet::new();
    for id in set.fallbacks.iter().map(|rule| &rule.id) {
        if !ids.insert(id) {
            reasons.push(format!("two behaviour rules share the id {id:?}"));
        }
    }
    for (name, ids) in [
        ("scenario", set.scenarios.iter().map(|entry| &entry.id).collect::<Vec<_>>()),
        ("profile", set.profiles.iter().map(|entry| &entry.id).collect::<Vec<_>>()),
    ] {
        let mut seen = BTreeSet::new();
        for id in ids {
            if !seen.insert(id) {
                reasons.push(format!("two {name} entries share the id {id:?}"));
            }
        }
    }

    for profile in &set.profiles {
        if let Some(parent) = &profile.extends {
            if !set.profiles.iter().any(|entry| &entry.id == parent) {
                reasons.push(format!(
                    "profile {:?} extends {parent:?}, which is not declared",
                    profile.id
                ));
            } else if set.profile_needs(&profile.id).is_none() {
                reasons.push(format!(
                    "profile {:?} is part of a cycle of extends",
                    profile.id
                ));
            }
        }
    }
    let every = set
        .apps
        .iter()
        .map(|rule| (&rule.reference, &rule.effects))
        .chain(set.fallbacks.iter().map(|rule| (&rule.reference, &rule.effects)));
    for (reference, effects) in every {
        if let Some(scenario) = &effects.scenario {
            if !set.has_scenario(scenario) {
                reasons.push(format!("{reference}: scenario {scenario:?} is no longer declared"));
            }
        }
        if let Some(profile) = &effects.profile {
            if set.profile_needs(profile).is_none() {
                reasons.push(format!("{reference}: profile {profile:?} is no longer declared"));
            }
        }
    }
    reasons
}
