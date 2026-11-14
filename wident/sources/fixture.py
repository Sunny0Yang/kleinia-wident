# SPDX-License-Identifier: Apache-2.0
"""fixture 快照源：从场景目录加载 JSON 帧序列与金标期望。

场景目录结构（fixture 即 Snapshot 的 JSON 序列化）：

  frames.json    {"frames": [Snapshot dict, ...]}   按时间序（≥2 帧供差分）
  expected.json  可选 {"<pid>": "<archetype>"}      金标（供规则引擎测试）

损坏/不完整数据一律抛 ScenarioError（ValueError 子类），消息含文件路径与原因，
绝不静默吞掉。
"""
from __future__ import annotations

import json
from pathlib import Path
from typing import Iterator, Union

from .. import model
from ..taxonomy import ARCHETYPES


class ScenarioError(ValueError):
    """场景数据损坏或不完整。"""


class FixtureSource:
    """按时间序回放场景帧；expected 为 pid -> archetype 金标（可为空）。"""

    name = "fixture"

    def __init__(self, scenario: Union[str, Path]):
        path = Path(scenario)
        if path.is_dir():
            self.path = path
            self.frames_path = path / "frames.json"
            self.expected_path = path / "expected.json"
        else:                       # 也允许直接给 frames.json 文件路径
            self.path = path.parent
            self.frames_path = path
            self.expected_path = path.parent / "expected.json"
        self.frames: list[model.Snapshot] = _load_frames(self.frames_path)
        self.expected: dict[str, str] = (
            _load_expected(self.expected_path) if self.expected_path.is_file() else {}
        )

    def snapshots(self) -> Iterator[model.Snapshot]:
        yield from self.frames


def _load_frames(path: Path) -> list[model.Snapshot]:
    if not path.is_file():
        raise ScenarioError(f"scenario frames file not found: {path}")
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ScenarioError(f"cannot parse {path}: {exc}") from exc
    if not isinstance(raw, dict) or not isinstance(raw.get("frames"), list) \
            or not raw["frames"]:
        raise ScenarioError(
            f"{path}: expected top-level object with a non-empty 'frames' list")
    frames: list[model.Snapshot] = []
    for i, item in enumerate(raw["frames"]):
        if not isinstance(item, dict):
            raise ScenarioError(f"{path}: frame[{i}] is not a JSON object")
        try:
            frames.append(model.Snapshot.from_dict(item))
        except (TypeError, KeyError, ValueError) as exc:
            raise ScenarioError(
                f"{path}: frame[{i}] does not match Snapshot schema: {exc}") from exc
    return frames


def _load_expected(path: Path) -> dict[str, str]:
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ScenarioError(f"cannot parse {path}: {exc}") from exc
    if not isinstance(raw, dict):
        raise ScenarioError(f"{path}: expected an object mapping pid -> archetype")
    out: dict[str, str] = {}
    for pid, archetype in raw.items():
        if not isinstance(pid, str) or not pid.isdigit():
            raise ScenarioError(f"{path}: key {pid!r} is not a pid digit-string")
        if not isinstance(archetype, str) or not archetype:
            raise ScenarioError(
                f"{path}: value for pid {pid} is not a non-empty string")
        if archetype not in ARCHETYPES:
            raise ScenarioError(
                f"{path}: unknown archetype {archetype!r} for pid {pid}; "
                f"valid ids: {sorted(ARCHETYPES)}")
        out[pid] = archetype
    return out
