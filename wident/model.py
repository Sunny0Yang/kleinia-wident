# SPDX-License-Identifier: Apache-2.0
"""数据契约：快照与决策记录。

sources 产出 Snapshot，extractors/engine 消费；全部为纯数据，可 JSON 往返
（fixture 即 Snapshot 的 JSON 序列化，数组=按时间序多帧，供差分）。
决策记录对同一帧的每个 process/app 主体各出一条；unknown（弃权）也输出并附原因，
system 级主体只参与特征合并不产出记录。
"""
from __future__ import annotations

from dataclasses import dataclass, field, asdict
from typing import Optional


@dataclass
class ProcSample:
    pid: int
    ppid: int
    comm: str
    exe: str = ""
    cmdline: list[str] = field(default_factory=list)
    environ: dict[str, str] = field(default_factory=dict)   # 筛选后的子集（SteamAppId 等）
    cgroup: str = ""                                        # /proc/<pid>/cgroup 第 0 行路径
    state: str = ""
    utime_ms: int = 0
    stime_ms: int = 0
    read_bytes: int = 0
    write_bytes: int = 0
    rchar: int = 0
    wchar: int = 0
    major_faults: int = 0
    nthreads: int = 1
    sched_timeslices: int = 0      # /proc/<pid>/schedstat[2]，差分得唤醒率


@dataclass
class WindowInfo:
    app_id: str = ""
    wm_class: str = ""
    fullscreen: bool = False
    pids: list[int] = field(default_factory=list)


@dataclass
class AudioStream:
    pid: int = 0
    role: str = "none"      # music|game|comms|video|none
    capturing: bool = False
    active: bool = False


@dataclass
class GpuInfo:
    render_pct: float = 0.0
    decode_pct: float = 0.0
    compute_pct: float = 0.0
    has_context: bool = False


@dataclass
class PsiSnapshot:
    cpu10: float = 0.0
    mem10: float = 0.0
    io10: float = 0.0


@dataclass
class AgentInfo:
    name: str
    cls: str = "app"        # app|sys
    pids: list[int] = field(default_factory=list)


@dataclass
class Snapshot:
    ts: float
    procs: dict[int, ProcSample] = field(default_factory=dict)
    gpu: dict[int, GpuInfo] = field(default_factory=dict)
    desktop: Optional[WindowInfo] = None      # 仅 focused 窗口；None = 桌面信息不可用
    audio: list[AudioStream] = field(default_factory=list)
    psi: Optional[PsiSnapshot] = None
    agents: list[AgentInfo] = field(default_factory=list)

    def to_dict(self) -> dict:
        return asdict(self)

    @staticmethod
    def from_dict(d: dict) -> "Snapshot":
        procs = {int(k): ProcSample(**v) for k, v in d.get("procs", {}).items()}
        gpu = {int(k): GpuInfo(**v) for k, v in d.get("gpu", {}).items()}
        desktop = WindowInfo(**d["desktop"]) if d.get("desktop") else None
        audio = [AudioStream(**s) for s in d.get("audio", [])]
        psi = PsiSnapshot(**d["psi"]) if d.get("psi") else None
        agents = [AgentInfo(**a) for a in d.get("agents", [])]
        return Snapshot(ts=d["ts"], procs=procs, gpu=gpu, desktop=desktop,
                        audio=audio, psi=psi, agents=agents)


@dataclass
class DecisionRecord:
    ts: float
    subject_kind: str                       # process|app
    subject_key: str                        # pid 或 app 标识
    subject_display: str                    # 人读（comm/app_id）
    archetype: str                          # taxonomy id；unknown = 弃权
    confidence: float = 0.0
    matched_rule: str = ""                  # 命中规则 id；unknown 为空
    abstain: bool = False
    reason: str = ""
    features: dict = field(default_factory=dict)   # 命中相关的特征快照
