# SPDX-License-Identifier: Apache-2.0
"""Grouping: process tree -> application units.

Subjects exist at both the process level and the app level; grouping also
emits the app-level aggregate features (member_pids, worker_children_ratio,
app_cpu_util, app_gpu_*). Pure functions with fault tolerance: broken ppid
chains, cycles, missing feature slices or absent desktop info degrade
gracefully instead of raising.
"""
from __future__ import annotations

from dataclasses import dataclass, field
from typing import Mapping

from .model import ProcSample, Snapshot

SubjectKey = tuple[str, str]

# A process whose cgroup path contains any of these markers terminates the
# walk-up and becomes the app-unit representative; pid 1 terminates it too.
SCOPE_MARKERS: tuple[str, ...] = (".scope", "app.slice")

# Identity booleans propagated from members to the app unit (any-true).
PROPAGATED_BOOLS: tuple[str, ...] = (
    "is_steam_game",
    "is_container_runtime",
    "is_vm",
    "is_inference_engine",
    "is_build_tool",
    "is_agent_sys",
)

# Numeric per-process features summed into app-level aggregates
# (app_cpu_util, app_gpu_*).
SUMMED_NUMERIC: tuple[tuple[str, str], ...] = (
    ("cpu_util", "app_cpu_util"),
    ("gpu_render_pct", "app_gpu_render_pct"),
    ("gpu_decode_pct", "app_gpu_decode_pct"),
    ("gpu_compute_pct", "app_gpu_compute_pct"),
)


@dataclass
class AppUnit:
    """One application unit: representative process plus aggregated members."""

    rep_pid: int
    key: str                     # subject key: focused app_id, else str(rep_pid)
    display: str                 # human readable (app_id or representative comm)
    members: list[int] = field(default_factory=list)
    features: dict = field(default_factory=dict)


def is_scope_stop(sample: ProcSample) -> bool:
    """True if the process itself terminates the app-unit walk-up."""
    cgroup = sample.cgroup or ""
    return any(marker in cgroup for marker in SCOPE_MARKERS)


def find_representative(pid: int, procs: Mapping[int, ProcSample]) -> int:
    """Walk up the ppid chain until a ".scope"/"app.slice" process or pid 1.

    The stop point is the app-unit representative. Tolerates missing parents
    (chain break) and ppid cycles: the last resolvable pid becomes the rep.
    """
    cur = pid
    seen: set[int] = set()
    rep = pid
    while cur in procs and cur not in seen:
        seen.add(cur)
        rep = cur
        sample = procs[cur]
        if cur == 1 or is_scope_stop(sample):
            return cur
        nxt = sample.ppid
        if nxt == cur:            # self-parent garbage
            return cur
        cur = nxt
    return rep


def _numeric(value) -> float | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return float(value)


def build_app_units(snap: Snapshot,
                    proc_features: Mapping[SubjectKey, Mapping]) -> list[AppUnit]:
    """Aggregate snapshot processes into app units with app-level features."""
    procs = snap.procs or {}
    focus = snap.desktop
    focus_pids: set[int] = set(focus.pids) if focus else set()

    groups: dict[int, list[int]] = {}
    for pid in procs:
        rep = find_representative(pid, procs)
        groups.setdefault(rep, []).append(pid)

    units: list[AppUnit] = []
    for rep in sorted(groups):
        members = sorted(groups[rep])
        rep_sample = procs.get(rep)

        # subject_key: the representative's app_id when desktop focus covers
        # it, otherwise the representative pid as a string.
        app_id = ""
        if focus and focus.app_id and rep in focus_pids:
            app_id = focus.app_id
        key = app_id or str(rep)
        display = app_id or (rep_sample.comm if rep_sample else str(rep))

        features: dict = {"member_pids": list(members)}
        if members:
            off_focus = sum(1 for m in members if m not in focus_pids)
            features["worker_children_ratio"] = off_focus / len(members)

        slices = []
        for m in members:
            sl = proc_features.get(("process", str(m)))
            if isinstance(sl, Mapping):
                slices.append(sl)

        for src, dst in SUMMED_NUMERIC:
            total = 0.0
            for sl in slices:
                v = _numeric(sl.get(src))
                if v is not None:
                    total += v
            features[dst] = total

        for flag in PROPAGATED_BOOLS:
            features[flag] = any(sl.get(flag) is True for sl in slices)

        units.append(AppUnit(rep_pid=rep, key=key, display=display,
                             members=members, features=features))
    return units


def app_feature_slices(units: list[AppUnit]) -> dict[SubjectKey, dict]:
    """App units as extractor-style slices: {("app", key): features}."""
    return {("app", u.key): u.features for u in units}
