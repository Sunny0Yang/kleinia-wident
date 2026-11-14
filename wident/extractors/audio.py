# SPDX-License-Identifier: Apache-2.0
"""音频特征提取器：活跃音频流按 pid 聚合 → audio_roles / is_capturing_mic。

语义：
- 只聚合 active=True 的流；只有非活跃流的 pid 不出切片（特征缺省 absent）。
- audio_roles：该 pid 全部活跃流 role 的去重列表（保持首见顺序）；
  role="none" 视为未分类、不计入 → 无有效角色时为空列表。
- is_capturing_mic：该 pid 存在 capturing 且 active 的流（仅 capturing 不 active
  不算）。
- 流指向的 pid 不在 snap.procs 里 → 忽略该流并记 "_errors"。
"""
from __future__ import annotations

from typing import Optional

from ..model import Snapshot
from .base import SubjectKey


class AudioExtractor:
    name = "audio"

    def extract(self, prev: Optional[Snapshot], snap: Snapshot) -> dict[SubjectKey, dict]:
        result: dict = {}
        errors: list[str] = []
        try:
            known = set(snap.procs)
            roles_by_pid: dict = {}
            capturing_by_pid: dict = {}
            for stream in snap.audio or []:
                pid = stream.pid
                if pid not in known:
                    errors.append(
                        f"audio stream references pid={pid} not in procs; stream ignored")
                    continue
                if not stream.active:
                    continue
                roles = roles_by_pid.setdefault(pid, [])
                if stream.role and stream.role != "none" and stream.role not in roles:
                    roles.append(stream.role)
                if stream.capturing:
                    capturing_by_pid[pid] = True
            for pid, roles in roles_by_pid.items():
                result[("process", str(pid))] = {
                    "audio_roles": roles,
                    "is_capturing_mic": capturing_by_pid.get(pid, False),
                }
        except Exception as exc:  # 契约 §4：异常吞掉记旁路，不抛出
            errors.append(f"unexpected error: {exc!r}")
        if errors:
            result["_errors"] = {self.name: errors}
        return result
