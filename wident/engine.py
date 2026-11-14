# SPDX-License-Identifier: Apache-2.0
"""Core pipeline: merge extractor slices -> group apps -> evaluate rules -> records.

Pure functions reusable by the CLI and tests. Rules are data-driven:
rules.d/*.json are merged by filename and WIDENT_RULES_DIR replaces the
default set wholesale; each process/app subject is tried against rules in
descending priority, first match wins and is recorded, no match abstains
to unknown. Every subject gets one DecisionRecord per frame.
run_inspect() is the only entry point doing I/O (fixture read, tolerant live
source import). Extractor implementations live in wident.extractors.* and are
discovered tolerantly so this module works while they are still in flight.
"""
from __future__ import annotations

import importlib
import json
import os
import pathlib
import sys
from dataclasses import dataclass
from typing import Mapping, Sequence

from . import grouping, report, taxonomy
from .model import DecisionRecord, Snapshot

SubjectKey = tuple[str, str]

VALUE_OPS = frozenset({"==", "!=", "<", "<=", ">", ">=", "contains", "in"})
NOVALUE_OPS = frozenset({"absent", "present"})
ALL_OPS = VALUE_OPS | NOVALUE_OPS
VALID_SUBJECTS = frozenset({"process", "app"})

# Fixed merge order of extractor modules under wident.extractors (both the
# vocabulary-class aliases and the concrete module names are listed; missing
# modules are skipped silently).
EXTRACTOR_ORDER: tuple[str, ...] = ("identity", "proc_identity", "desktop",
                                    "audio", "gpu", "behavior", "proc_behavior",
                                    "psi")

# Candidate factories for the live source (wident.sources.live), tried in
# order; the module itself is accepted when it exposes snapshots().
_LIVE_FACTORY_NAMES = ("LiveSource", "LiveSnapshotSource", "Live", "source",
                       "make_source", "load")


class RuleError(ValueError):
    """Invalid rule file/entry; message carries file and rule context."""


class SourceUnavailableError(RuntimeError):
    """Snapshot source (e.g. live) cannot be loaded right now."""


# --------------------------------------------------------------------------- rules

@dataclass(frozen=True)
class Rule:
    id: str
    priority: float
    subject: str
    archetype: str
    confidence: float
    all_: tuple = ()
    any_: tuple = ()
    none_: tuple = ()
    note: str = ""
    order: int = 0           # load order; stable tie-break at equal priority

    @property
    def referenced_features(self) -> tuple[str, ...]:
        names: list[str] = []
        for pred in self.all_ + self.any_ + self.none_:
            if pred[0] not in names:
                names.append(pred[0])
        return tuple(names)


def _normalize_predicate(pred, ctx: str) -> tuple:
    """Validate and normalize a predicate to (feature, op, value).

    Accepts the 3-element form [feature, op, value?] and the 2-element
    shorthand [feature, value] ≡ [feature, "==", value]
    (e.g. ["is_steam_game", true] == ["is_steam_game", "==", true]); a 2-element
    second item that is a valid op name is treated as the op form.
    """
    if not isinstance(pred, (list, tuple)) or not 2 <= len(pred) <= 3:
        raise RuleError(f"{ctx}: predicate must be [feature, op, value?], got {pred!r}")
    name = pred[0]
    if not isinstance(name, str) or not name or name.startswith("_"):
        raise RuleError(f"{ctx}: bad feature name {name!r}")
    if len(pred) == 3:
        op = pred[1]
        if op not in ALL_OPS:
            raise RuleError(f"{ctx}: unknown op {op!r} (valid: {sorted(ALL_OPS)})")
        if op in NOVALUE_OPS:
            raise RuleError(f"{ctx}: op {op!r} takes no value")
        return (name, op, pred[2])
    second = pred[1]
    if isinstance(second, str) and second in ALL_OPS:
        if second in VALUE_OPS:
            raise RuleError(f"{ctx}: op {second!r} requires a value")
        return (name, second, None)
    return (name, "==", second)


def parse_rule(raw, order: int, ctx: str) -> Rule:
    """Validate and compile one rule entry; raise RuleError with context."""
    if not isinstance(raw, dict):
        raise RuleError(f"{ctx}: rule must be a JSON object, got {type(raw).__name__}")
    rid = raw.get("id")
    if not isinstance(rid, str) or not rid:
        raise RuleError(f"{ctx}: missing or invalid 'id'")
    rctx = f"{ctx}: rule {rid!r}"
    for req in ("priority", "subject", "archetype", "confidence"):
        if req not in raw:
            raise RuleError(f"{rctx}: missing field {req!r}")
    priority = raw["priority"]
    if isinstance(priority, bool) or not isinstance(priority, (int, float)):
        raise RuleError(f"{rctx}: 'priority' must be numeric")
    subject = raw["subject"]
    if subject not in VALID_SUBJECTS:
        raise RuleError(f"{rctx}: subject must be one of {sorted(VALID_SUBJECTS)}, got {subject!r}")
    archetype = raw["archetype"]
    if not taxonomy.is_valid(archetype):
        raise RuleError(f"{rctx}: unknown archetype {archetype!r}")
    if archetype == "unknown":
        raise RuleError(f"{rctx}: 'unknown' is the engine fallback, not a rule target")
    confidence = raw["confidence"]
    if isinstance(confidence, bool) or not isinstance(confidence, (int, float)) \
            or not 0.0 <= float(confidence) <= 1.0:
        raise RuleError(f"{rctx}: 'confidence' must be a number in [0, 1], got {confidence!r}")
    combos: dict[str, tuple] = {}
    for kind in ("all", "any", "none"):
        preds = raw.get(kind, [])
        if not isinstance(preds, list):
            raise RuleError(f"{rctx}: {kind!r} must be a list of predicates")
        combos[kind] = tuple(_normalize_predicate(p, rctx) for p in preds)
    note = raw.get("note", "")
    if not isinstance(note, str):
        note = str(note)
    return Rule(id=rid, priority=float(priority), subject=subject,
                archetype=archetype, confidence=float(confidence),
                all_=combos["all"], any_=combos["any"], none_=combos["none"],
                note=note, order=order)


def load_rules_dir(dirpath) -> list[Rule]:
    """Load and validate all *.json rule files in a directory (name order)."""
    d = pathlib.Path(dirpath)
    if not d.is_dir():
        raise RuleError(f"rules dir not found: {d}")
    files = sorted(d.glob("*.json"))
    if not files:
        raise RuleError(f"no *.json rule files in {d}")
    rules: list[Rule] = []
    order = 0
    for f in files:
        try:
            data = json.loads(f.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            raise RuleError(f"{f.name}: cannot load rules: {exc}") from exc
        if not isinstance(data, dict) or not isinstance(data.get("rules"), list):
            raise RuleError(f'{f.name}: expected {{"rules": [...]}}')
        for raw in data["rules"]:
            rules.append(parse_rule(raw, order, f"{f.name} rule #{order}"))
            order += 1
    return rules


def load_rules(env: Mapping[str, str] | None = None) -> list[Rule]:
    """Default rules from the package rules.d/; WIDENT_RULES_DIR replaces all."""
    env = os.environ if env is None else env
    custom = env.get("WIDENT_RULES_DIR")
    if custom:
        return load_rules_dir(custom)
    return load_rules_dir(pathlib.Path(__file__).resolve().parent / "rules.d")


def sorted_for_eval(rules: Sequence[Rule]) -> list[Rule]:
    """Priority descending; stable on load order for equal priority."""
    return sorted(rules, key=lambda r: (-r.priority, r.order))


# ----------------------------------------------------------------- predicate eval

def eval_predicate(feats: Mapping, pred) -> bool:
    """Evaluate one predicate against a feature slice.

    Accepts normalized 3-tuples as well as the raw 2-element equality
    shorthand. Missing feature => False for every value op; `absent`/
    `present` are the explicit presence tests. Numeric comparisons defend
    against non-numeric operands (they evaluate False instead of raising).
    """
    if len(pred) == 3:
        name, op, val = pred
    else:
        name, second = pred
        if isinstance(second, str) and second in ALL_OPS:
            op, val = second, None
        else:
            op, val = "==", second
    present = name in feats and feats[name] is not None
    if op == "absent":
        return not present
    if op == "present":
        return present
    if not present:
        return False
    v = feats[name]
    if op == "==":
        return v == val
    if op == "!=":
        return v != val
    if op == "contains":
        if isinstance(v, (list, tuple, set)):
            try:
                return val in v
            except TypeError:
                return False
        if isinstance(v, str) and isinstance(val, str):
            return val in v
        return False
    if op == "in":
        if isinstance(val, (list, tuple, set)):
            try:
                return v in val
            except TypeError:
                return False
        return False
    if op in ("<", "<=", ">", ">="):
        try:
            a, b = float(v), float(val)
        except (TypeError, ValueError):
            return False
        if op == "<":
            return a < b
        if op == "<=":
            return a <= b
        if op == ">":
            return a > b
        return a >= b
    return False


def rule_matches(rule: Rule, feats: Mapping) -> bool:
    """all (AND) + any (OR, empty passes) + none (NOR, empty passes)."""
    if not all(eval_predicate(feats, p) for p in rule.all_):
        return False
    if rule.any_ and not any(eval_predicate(feats, p) for p in rule.any_):
        return False
    if any(eval_predicate(feats, p) for p in rule.none_):
        return False
    return True


# -------------------------------------------------------------- extractor merge

def _absorb_errors(errs, name: str, errors: dict[str, list[str]]) -> None:
    """Merge a "_errors" side-channel value into the global error summary."""
    if isinstance(errs, dict):
        for k, v in errs.items():
            bucket = errors.setdefault(str(k), [])
            if isinstance(v, (list, tuple)):
                bucket.extend(str(x) for x in v)
            else:
                bucket.append(str(v))
    elif isinstance(errs, (list, tuple)):
        errors.setdefault(name, []).extend(str(x) for x in errs)


def merge_extractors(extractors: Sequence, prev, snap) -> tuple[dict[SubjectKey, dict],
                                                                dict[str, list[str]]]:
    """Run extractors in the given (fixed) order and merge their slices.

    First writer wins on a colliding feature key (extractors must not
    overwrite each other's keys). Extractor exceptions are swallowed and
    recorded; "_errors" side channels are summarized.
    """
    merged: dict[SubjectKey, dict] = {}
    errors: dict[str, list[str]] = {}
    for ext in extractors:
        name = str(getattr(ext, "name", None) or repr(ext))
        try:
            out = ext.extract(prev, snap)
        except Exception as exc:                       # noqa: BLE001 contract
            errors.setdefault(name, []).append(f"extractor raised: {exc!r}")
            continue
        if not isinstance(out, dict):
            errors.setdefault(name, []).append(
                f"extractor returned {type(out).__name__}, expected dict")
            continue
        _absorb_errors(out.get("_errors"), name, errors)
        for key, slice_ in out.items():
            if key == "_errors":
                continue
            # Subject keys are (kind, key) tuples; process/app carry decisions,
            # other kinds (e.g. system-level psi slices) are kept for
            # completeness but never decided.
            if not (isinstance(key, tuple) and len(key) == 2
                    and isinstance(key[0], str) and key[0]
                    and isinstance(key[1], str)):
                errors.setdefault(name, []).append(f"malformed subject key {key!r}, skipped")
                continue
            if not isinstance(slice_, dict):
                errors.setdefault(name, []).append(f"slice for {key!r} is not a dict, skipped")
                continue
            target = merged.setdefault(key, {})
            for fk, fv in slice_.items():
                if isinstance(fk, str) and not fk.startswith("_"):
                    target.setdefault(fk, fv)
    return merged, errors


# ------------------------------------------------------------------- decisions

def decide_subject(rules: Sequence[Rule], kind: str, key: str, display: str,
                   feats: Mapping, ts: float) -> DecisionRecord:
    """First matching rule (priority desc, load order) wins; else unknown."""
    for rule in sorted_for_eval(rules):
        if rule.subject != kind:
            continue
        if rule_matches(rule, feats):
            snapshot = {name: feats[name]
                        for name in rule.referenced_features if name in feats}
            return DecisionRecord(
                ts=ts, subject_kind=kind, subject_key=key, subject_display=display,
                archetype=rule.archetype, confidence=rule.confidence,
                matched_rule=rule.id, abstain=False,
                reason=f"rule '{rule.id}' matched (priority {rule.priority:g})",
                features=snapshot)
    return DecisionRecord(
        ts=ts, subject_kind=kind, subject_key=key, subject_display=display,
        archetype="unknown", confidence=0.0, matched_rule="", abstain=True,
        reason="no rule matched", features={})


def decide_frame(prev, snap: Snapshot, extractors: Sequence,
                 rules: Sequence[Rule]) -> tuple[list[DecisionRecord],
                                                 dict[str, list[str]]]:
    """One frame: extract -> merge -> group apps -> decide every subject."""
    merged, errors = merge_extractors(extractors, prev, snap)
    units = grouping.build_app_units(snap, merged)
    for u in units:
        slot = merged.setdefault(("app", u.key), {})
        for fk, fv in u.features.items():
            slot.setdefault(fk, fv)

    eval_rules = sorted_for_eval(rules)
    records: list[DecisionRecord] = []
    for pid in sorted(snap.procs or {}):
        sample = snap.procs[pid]
        feats = merged.get(("process", str(pid)), {})
        records.append(decide_subject(eval_rules, "process", str(pid),
                                      sample.comm or str(pid), feats, snap.ts))
    for u in units:
        feats = merged.get(("app", u.key), {})
        records.append(decide_subject(eval_rules, "app", u.key, u.display,
                                      feats, snap.ts))
    return records, errors


def run_frames(frames: Sequence[Snapshot], extractors: Sequence,
               rules: Sequence[Rule]) -> list[list[DecisionRecord]]:
    """Decide every frame in order; behavior features come from frame pairs."""
    out: list[list[DecisionRecord]] = []
    prev = None
    for snap in frames:
        records, _ = decide_frame(prev, snap, extractors, rules)
        out.append(records)
        prev = snap
    return out


# --------------------------------------------------------------- extractor discovery

def discover_extractors() -> tuple[list, list[str]]:
    """Discover extractors in wident.extractors (tolerant).

    Convention: within each module of EXTRACTOR_ORDER, every object carrying
    a str `name` and a callable `extract(prev, snap)` is an Extractor --
    module-level instances are used as-is, extractor classes are
    instantiated with no arguments. Missing modules (parallel development)
    are skipped silently; modules that fail to import produce a note for the
    caller to surface.
    """
    found: list = []
    notes: list[str] = []
    seen_names: set[str] = set()
    for mod_name in EXTRACTOR_ORDER:
        try:
            mod = importlib.import_module(f".{mod_name}", "wident.extractors")
        except ImportError:
            continue
        except Exception as exc:                        # noqa: BLE001
            notes.append(f"extractor module '{mod_name}' failed to import: {exc!r}")
            continue
        picked = []
        for obj in vars(mod).values():
            if isinstance(obj, type):
                if isinstance(getattr(obj, "name", None), str) \
                        and callable(getattr(obj, "extract", None)):
                    try:
                        picked.append(obj())
                    except Exception as exc:            # noqa: BLE001
                        notes.append(f"cannot instantiate {obj.__name__}: {exc!r}")
            elif isinstance(getattr(obj, "name", None), str) \
                    and callable(getattr(obj, "extract", None)):
                picked.append(obj)
        for obj in sorted(picked, key=lambda o: o.name):
            if obj.name not in seen_names:
                seen_names.add(obj.name)
                found.append(obj)
    return found, notes


# ------------------------------------------------------------------------- inspect

def _load_live_source():
    """Import wident.sources.live tolerantly and return a SnapshotSource."""
    try:
        from .sources import live
    except ImportError as exc:
        raise SourceUnavailableError(
            f"cannot import wident.sources.live ({exc})") from exc
    if callable(getattr(live, "snapshots", None)):
        return live                                   # module is the source
    for name in _LIVE_FACTORY_NAMES:
        obj = getattr(live, name, None)
        if obj is None:
            continue
        try:
            inst = obj() if callable(obj) else obj
        except Exception:                             # noqa: BLE001
            continue
        if callable(getattr(inst, "snapshots", None)):
            return inst
    raise SourceUnavailableError(
        "wident.sources.live exposes no SnapshotSource (snapshots()) implementation")


def _frames_for_source(args) -> tuple[list[Snapshot], str | None]:
    """Resolve the snapshot stream for run_inspect; error message on failure."""
    if args.source == "live":
        try:
            src = _load_live_source()
        except SourceUnavailableError as exc:
            return [], f"inspect: source unavailable: {exc}"
        frames: list[Snapshot] = []
        for snap in src.snapshots():
            frames.append(snap)
            if len(frames) >= 2:                      # prev + current is enough
                break
        if not frames:
            return [], "inspect: live source produced no snapshot"
        return frames, None

    if not args.path:
        return [], "inspect: --path is required for --source fixture"
    p = pathlib.Path(args.path)
    if p.is_dir():
        p = p / "frames.json"
    if not p.is_file():
        return [], f"inspect: fixture not found: {args.path}"
    try:
        data = json.loads(p.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        return [], f"inspect: cannot read fixture {p}: {exc}"
    if isinstance(data, dict) and isinstance(data.get("frames"), list):
        data = data["frames"]          # {"frames": [...]} scenario wrapper
    elif isinstance(data, dict):
        data = [data]
    if not isinstance(data, list):
        return [], f"inspect: fixture must be a JSON array of snapshots: {p}"
    frames = []
    for i, item in enumerate(data):
        try:
            frames.append(Snapshot.from_dict(item))
        except Exception as exc:                      # noqa: BLE001
            return [], f"inspect: bad snapshot #{i} in {p}: {exc}"
    if not frames:
        return [], f"inspect: fixture has no frames: {p}"
    return frames, None


def run_inspect(args) -> int:
    """CLI entry: decide all frames, print the last frame's decisions."""
    try:
        rules = load_rules()
    except RuleError as exc:
        print(f"inspect: {exc}", file=sys.stderr)
        return 2

    extractors, notes = discover_extractors()
    if not extractors:
        notes = ["no extractors available (wident.extractors pending); "
                 "all subjects will abstain"] + notes

    frames, err = _frames_for_source(args)
    if err:
        print(err, file=sys.stderr)
        return 2

    per_frame: list[list[DecisionRecord]] = []
    all_errors: dict[str, list[str]] = {}
    prev = None
    for snap in frames:
        records, errors = decide_frame(prev, snap, extractors, rules)
        for name, msgs in errors.items():
            all_errors.setdefault(name, []).extend(msgs)
        per_frame.append(records)
        prev = snap
    records = per_frame[-1]

    for note in notes:
        print(f"note: {note}", file=sys.stderr)
    for name, msgs in all_errors.items():
        print(f"warning: extractor {name}: {'; '.join(msgs)}", file=sys.stderr)

    if getattr(args, "json", False):
        print(report.render_json(records))
    else:
        print(report.render_table(records))
    return 0
