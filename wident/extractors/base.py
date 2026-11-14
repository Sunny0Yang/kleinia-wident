# SPDX-License-Identifier: Apache-2.0
"""Extractor 契约：纯函数，快照对 → {(subject_kind, key): 特征切片}。

规则：只读入参、无 I/O；只填本切片特征键、不得覆盖他人键；异常不得抛出，
记入返回 dict 的 "_errors" 键（{"extractor": [msg, ...]}）。
"""
from __future__ import annotations

from typing import Optional, Protocol

from ..model import Snapshot

SubjectKey = tuple[str, str]      # ("process", "1234") / ("app", "firefox")


class Extractor(Protocol):
    name: str

    def extract(self, prev: Optional[Snapshot], snap: Snapshot) -> dict[SubjectKey, dict]:
        ...
