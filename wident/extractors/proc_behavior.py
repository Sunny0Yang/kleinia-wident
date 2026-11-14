# SPDX-License-Identifier: Apache-2.0
"""进程行为特征提取器（behavior 特征切片）：相邻两帧差分，dt=帧间隔秒。

纯函数契约：prev=None（首帧）时只返回空结果；异常不抛出，
记入 "_errors"（{extractor_name: [msg, ...]}）旁路。
"""
from __future__ import annotations

import math
from typing import Optional

from ..model import Snapshot
from .base import SubjectKey

_MB = 1024.0 * 1024.0


def _diff_features(old, cur, dt: float) -> Optional[dict]:
    """单进程差分特征；计数器回卷（pid 复用/重启）→ None 表示跳过。"""
    d_utime = cur.utime_ms - old.utime_ms
    d_stime = cur.stime_ms - old.stime_ms
    d_read = cur.read_bytes - old.read_bytes
    d_write = cur.write_bytes - old.write_bytes
    d_rchar = cur.rchar - old.rchar
    d_wchar = cur.wchar - old.wchar
    d_majflt = cur.major_faults - old.major_faults
    d_sched = cur.sched_timeslices - old.sched_timeslices
    if min(d_utime, d_stime, d_read, d_write,
           d_rchar, d_wchar, d_majflt, d_sched) < 0:
        return None
    # 单核满载 = 1.0（cpu_util 语义为 0..1/核）
    cpu_util = (d_utime + d_stime) / 1000.0 / dt
    # 顺序度 = 物理字节 / 逻辑字节（分母恒 >= 1 防除零），截断到 0..1
    sequential = (d_read + d_write) / max(1, d_rchar + d_wchar)
    return {
        "cpu_util": cpu_util,
        "cores_saturated": int(math.floor(cpu_util)),
        "io_read_mb_s": d_read / _MB / dt,
        "io_write_mb_s": d_write / _MB / dt,
        "io_sequential_frac": min(1.0, max(0.0, sequential)),
        "major_faults_s": d_majflt / dt,
        # 近似：sched_timeslices 差分 ≈ 时段内被调度次数，作为词汇表 wakeup_hz
        #（主频唤醒估计）的代理；CPU 密集进程同样会有高值，规则使用时需注意。
        "wakeup_hz": d_sched / dt,
    }


class ProcBehaviorExtractor:
    name = "proc_behavior"

    def extract(self, prev: Optional[Snapshot], snap: Snapshot) -> dict[SubjectKey, dict]:
        out: dict = {}
        if prev is None:                      # 首帧：无差分特征（契约允许）
            return out
        dt = snap.ts - prev.ts
        if dt <= 0:
            return {"_errors": {self.name: [f"non-positive frame delta dt={dt}"]}}
        errors: list[str] = []
        for pid, cur in snap.procs.items():
            old = prev.procs.get(pid)
            if old is None:                   # 新进程：无差分
                continue
            try:
                features = _diff_features(old, cur, dt)
            except Exception as exc:          # 单进程异常不拖垮整帧
                errors.append(f"pid {pid}: {exc!r}")
                continue
            if features is not None:
                out[("process", str(pid))] = features
        if errors:
            out["_errors"] = {self.name: errors}
        return out
