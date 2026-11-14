# SPDX-License-Identifier: Apache-2.0
"""PSI 系统级特征提取器（psi 特征切片），subject = ("system", "")。

纯函数契约：PSI 不可用（snap.psi is None）时特征保持 absent；
异常不抛出，记入 "_errors" 旁路。
"""
from __future__ import annotations

from typing import Optional

from ..model import Snapshot
from .base import SubjectKey


class PsiExtractor:
    name = "psi"

    def extract(self, prev: Optional[Snapshot], snap: Snapshot) -> dict[SubjectKey, dict]:
        out: dict = {}
        try:
            psi = snap.psi
            if psi is None:
                return out
            out[("system", "")] = {
                "psi_cpu10": psi.cpu10,
                "psi_mem10": psi.mem10,
                "psi_io10": psi.io10,
            }
        except Exception as exc:
            out["_errors"] = {self.name: [repr(exc)]}
        return out
