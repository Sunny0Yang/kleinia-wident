# SPDX-License-Identifier: Apache-2.0
"""桌面特征提取器：focused 窗口 → has_focus / is_fullscreen / wm_class / app_id。

语义：
- snap.desktop 只描述 focused 窗口；desktop 为 None 表示桌面信息不可用
  （live 侧可能拿不到），此时全部已知进程显式 has_focus=false 并记 "_errors"，
  不抛出。
- 遍历 snap.procs：focused 窗口 pids 中的进程得 has_focus=true 并附窗口的
  is_fullscreen / wm_class / app_id；其余已知进程只给显式 has_focus=false
  （规则谓词可判等），不给窗口属性（那属于焦点窗口）。
- focused.pids 中不在 procs 里的 pid 没有进程样本，不产生切片（静默跳过）。
"""
from __future__ import annotations

from typing import Optional

from ..model import Snapshot
from .base import SubjectKey


class DesktopExtractor:
    name = "desktop"

    def extract(self, prev: Optional[Snapshot], snap: Snapshot) -> dict[SubjectKey, dict]:
        result: dict = {}
        errors: list[str] = []
        try:
            win = snap.desktop
            if win is None:
                errors.append(
                    "desktop info unavailable (snap.desktop is None); "
                    "all known processes marked has_focus=false")
                focused_pids: set = set()
            else:
                focused_pids = set(win.pids or [])
            for pid in snap.procs:
                if pid in focused_pids and win is not None:
                    result[("process", str(pid))] = {
                        "has_focus": True,
                        "is_fullscreen": bool(win.fullscreen),
                        "wm_class": win.wm_class,
                        "app_id": win.app_id,
                    }
                else:
                    result[("process", str(pid))] = {"has_focus": False}
        except Exception as exc:  # 契约 §4：异常吞掉记旁路，不抛出
            errors.append(f"unexpected error: {exc!r}")
        if errors:
            result["_errors"] = {self.name: errors}
        return result
