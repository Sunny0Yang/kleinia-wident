# SPDX-License-Identifier: Apache-2.0
"""GPU 特征提取器：snap.gpu 归一透传 → gpu_*_pct / has_gpu_context。

语义选择（与"给全 0"方案二选一，此处选 absent 方）：
- 只对出现在 snap.gpu 里的 pid 出切片：**没数据（不在 dict，切片 absent）与
  没上下文（在 dict 但 has_context=False，显式 has_gpu_context=False + 三个 0）
  是两种状态**，规则可用 present/absent 区分，绝不给无信息进程全 0 切片。
- 百分比归一到 [0,100]：负数与非数值（含 NaN、非 float）防御性取 0，越界钳 100。
- 不按 snap.procs 过滤：gpu 键来自 drm fdinfo 独立采样，按契约原样透传。
"""
from __future__ import annotations

from typing import Optional

from ..model import Snapshot
from .base import SubjectKey


def _clamp_pct(value: object) -> float:
    """把任意输入防御性归一成 [0,100] 的 float（NaN/非数值 → 0）。"""
    try:
        v = float(value)  # type: ignore[arg-type]
    except (TypeError, ValueError):
        return 0.0
    if v != v:  # NaN
        return 0.0
    return max(0.0, min(100.0, v))


class GpuExtractor:
    name = "gpu"

    def extract(self, prev: Optional[Snapshot], snap: Snapshot) -> dict[SubjectKey, dict]:
        result: dict = {}
        errors: list[str] = []
        try:
            for pid, info in (snap.gpu or {}).items():
                result[("process", str(pid))] = {
                    "gpu_render_pct": _clamp_pct(info.render_pct),
                    "gpu_decode_pct": _clamp_pct(info.decode_pct),
                    "gpu_compute_pct": _clamp_pct(info.compute_pct),
                    "has_gpu_context": bool(info.has_context),
                }
        except Exception as exc:  # 契约 §4：异常吞掉记旁路，不抛出
            errors.append(f"unexpected error: {exc!r}")
        if errors:
            result["_errors"] = {self.name: errors}
        return result
