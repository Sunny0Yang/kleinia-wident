# SPDX-License-Identifier: Apache-2.0
"""快照源契约：产出按时间序的 Snapshot 流。live 只读、fixture 从 JSON 场景加载。"""
from __future__ import annotations

from typing import Iterator, Protocol

from ..model import Snapshot


class SnapshotSource(Protocol):
    def snapshots(self) -> Iterator[Snapshot]:
        ...
