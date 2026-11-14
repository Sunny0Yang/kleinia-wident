# SPDX-License-Identifier: Apache-2.0
"""DecisionRecord rendering: human-readable table and JSON."""
from __future__ import annotations

import json
from dataclasses import asdict
from typing import Mapping, Sequence

from . import taxonomy
from .model import DecisionRecord


def _fmt_value(value, width: int = 12) -> str:
    if isinstance(value, bool):
        text = "true" if value else "false"
    elif isinstance(value, float):
        text = f"{value:.2f}"
    elif isinstance(value, (list, tuple)):
        text = ",".join(str(v) for v in value[:3])
        if len(value) > 3:
            text += ",..."
    else:
        text = str(value)
    return text if len(text) <= width else text[:width - 3] + "..."


def _cut(text: str, width: int) -> str:
    return text if len(text) <= width else text[:width - 3] + "..."


def evidence_summary(features: Mapping, max_items: int = 4,
                     width: int = 14) -> str:
    """One-line evidence digest: the first few `feature=value` pairs."""
    if not features:
        return ""
    items = list(sorted(features.items()))[:max_items]
    parts = [f"{k}={_fmt_value(v, width)}" for k, v in items]
    more = len(features) - len(items)
    if more > 0:
        parts.append(f"+{more} more")
    return " ".join(parts)


def render_table(records: Sequence[DecisionRecord]) -> str:
    """Human table: subject, archetype(label), confidence, rule, evidence."""
    header = ("SUBJECT", "ARCHETYPE", "CONF", "RULE", "EVIDENCE")
    rows = []
    for r in records:
        subject = f"{r.subject_kind}:{r.subject_display or r.subject_key}"
        arch = f"{r.archetype} ({taxonomy.label(r.archetype)})"
        rule = r.matched_rule or "-"
        evidence = r.reason if r.abstain else (evidence_summary(r.features) or r.reason)
        rows.append((_cut(subject, 30), _cut(arch, 34), f"{r.confidence:.2f}",
                     _cut(rule, 26), _cut(evidence, 44)))
    widths = [len(h) for h in header]
    for row in rows:
        for i, cell in enumerate(row):
            widths[i] = max(widths[i], len(cell))
    lines = ["  ".join(header[i].ljust(widths[i]) for i in range(len(header))),
             "  ".join("-" * w for w in widths)]
    for row in rows:
        lines.append("  ".join(row[i].ljust(widths[i]) for i in range(len(row))))
    return "\n".join(lines)


def render_json(records: Sequence[DecisionRecord]) -> str:
    """JSON rendering of the full decision records."""
    return json.dumps([asdict(r) for r in records], indent=2, ensure_ascii=False)
