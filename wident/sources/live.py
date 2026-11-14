# SPDX-License-Identifier: Apache-2.0
"""live 只读快照源：每次调用采集一帧 /proc 快照，多次调用即成流。

只读边界：仅被动读 /proc（stat/comm/exe/cmdline/environ/cgroup/io/schedstat、
/proc/pressure/*、/proc/*/fdinfo/* 的 drm 计数）；绝不 ptrace、绝不 PMU、
绝不写任何路径、绝不安装/启动进程。逐进程、逐文件容错：读失败即跳过，不抛出。

desktop 与 audio 的 live 采集是后续工作（Wayland/portal、PipeWire 查询），
本模块统一置 desktop=None / audio=[]；agents（ACB agentfs 枚举）同为后续工作。

GPU v1 近似（重要）：live 单帧内部没有上一帧，无法对 drm-engine-* 的累计 ns
做差分归一。本版本把同帧内所有进程同类引擎的累计 ns 归一为相对占比
（各进程同引擎占比之和 = 100%），表达"谁的 GPU 上下文更重"，**不是**真实瞬时
利用率（长期运行的进程会持续占大头）。后续版本应改为相邻两帧差分/区间归一。
"""
from __future__ import annotations

import os
import re
import time
from typing import Iterator, Optional

from ..model import GpuInfo, ProcSample, PsiSnapshot, Snapshot

PROC = "/proc"

# environ 只保留白名单键（"筛选后子集"），避免泄露任意环境变量
ENVIRON_WHITELIST = frozenset({
    "SteamAppId", "SteamGameId", "GAMEMODERUNEXEC",
    "FLATPAK_ID", "container", "podman_runtime",
})

# drm-engine-<name> 的 name（去掉 .0.0 之类的实例后缀）→ 引擎类别。
# 任务描述用 "drm-engine-3d"，实测 i915 为 "drm-engine-render"、amdgpu 常为
# "drm-engine-gfx"，此处一并映射；video-enhance 属后处理，不计入 decode。
_ENGINE_CATEGORY = {
    "render": "render", "3d": "render", "gfx": "render",
    "video": "decode", "decode": "decode",
    "compute": "compute",
}

_PSI_SOME_RE = re.compile(r"^some\s+avg10=([0-9.]+)", re.MULTILINE)

_clk_tck_cache = 0


def _clk_tck() -> int:
    """时钟滴答率（SC_CLK_TCK），失败时退回常见的 100。"""
    global _clk_tck_cache
    if _clk_tck_cache <= 0:
        try:
            _clk_tck_cache = os.sysconf("SC_CLK_TCK") or 100
        except (ValueError, OSError):
            _clk_tck_cache = 100
    return _clk_tck_cache


def _read(path: str) -> Optional[str]:
    """读文本文件；任何 OSError（消失/权限）→ None。"""
    try:
        with open(path, "rb") as fh:
            return fh.read().decode("utf-8", "replace")
    except OSError:
        return None


def _parse_stat(text: str) -> Optional[dict]:
    """解析 /proc/<pid>/stat。comm 可能含空格/括号，用最后一个 ')' 切分。"""
    end = text.rfind(")")
    if end < 0:
        return None
    head = text[:end]
    try:
        pid = int(head.split("(", 1)[0].strip())
        comm = head.split("(", 1)[1].strip()
    except (IndexError, ValueError):
        return None
    rest = text[end + 1:].split()
    if len(rest) < 18:            # 至少要覆盖 num_threads（field 20）
        return None
    try:
        return {
            "pid": pid,
            "comm": comm,
            "state": rest[0],                       # field 3
            "ppid": int(rest[1]),                   # field 4
            "majflt": int(rest[9]),                 # field 12
            "utime_ticks": int(rest[11]),           # field 14
            "stime_ticks": int(rest[12]),           # field 15
            "nthreads": int(rest[17]),              # field 20
        }
    except ValueError:
        return None


def _split_nul(text: str) -> list[str]:
    return [part for part in text.split("\0") if part]


def _whitelist_env(text: str) -> dict[str, str]:
    out: dict[str, str] = {}
    for item in text.split("\0"):
        key, sep, val = item.partition("=")
        if sep and key in ENVIRON_WHITELIST:
            out[key] = val
    return out


def _cgroup_path(text: str) -> str:
    """/proc/<pid>/cgroup 第 0 行，取路径段（"0::/user.slice/..." → "/user.slice/..."）。"""
    line = text.splitlines()[0].strip() if text else ""
    if not line:
        return ""
    parts = line.split(":", 2)
    return parts[2].strip() if len(parts) == 3 else line


def _parse_io(text: str) -> dict[str, int]:
    out: dict[str, int] = {}
    for line in text.splitlines():
        key, sep, val = line.partition(":")
        key = key.strip()
        if not sep:
            continue
        try:
            out[key] = int(val.strip())
        except ValueError:
            continue
    return out


def _parse_schedstat(text: str) -> int:
    """第 3 个字段 = timeslices（时段内被调度次数），差分得唤醒率代理。"""
    fields = text.split()
    if len(fields) >= 3:
        try:
            return int(fields[2])
        except ValueError:
            pass
    return 0


def _readlink(path: str) -> str:
    try:
        target = os.readlink(path)
    except OSError:
        return ""
    # 内核对已删除映像追加 " (deleted)"
    return target[:-len(" (deleted)")] if target.endswith(" (deleted)") else target


def _sample_process(pid: int) -> Optional[ProcSample]:
    stat = _parse_stat(_read(f"{PROC}/{pid}/stat") or "")
    if stat is None:               # 进程消失/解析失败：跳过该进程
        return None
    comm = (_read(f"{PROC}/{pid}/comm") or "").strip() or stat["comm"]
    io = _parse_io(_read(f"{PROC}/{pid}/io") or "")
    tick_ms = 1000.0 / _clk_tck()
    return ProcSample(
        pid=pid,
        ppid=stat["ppid"],
        comm=comm,
        exe=_readlink(f"{PROC}/{pid}/exe"),
        cmdline=_split_nul(_read(f"{PROC}/{pid}/cmdline") or ""),
        environ=_whitelist_env(_read(f"{PROC}/{pid}/environ") or ""),
        cgroup=_cgroup_path(_read(f"{PROC}/{pid}/cgroup") or ""),
        state=stat["state"],
        utime_ms=round(stat["utime_ticks"] * tick_ms),
        stime_ms=round(stat["stime_ticks"] * tick_ms),
        read_bytes=io.get("read_bytes", 0),
        write_bytes=io.get("write_bytes", 0),
        rchar=io.get("rchar", 0),
        wchar=io.get("wchar", 0),
        major_faults=stat["majflt"],
        nthreads=stat["nthreads"],
        sched_timeslices=_parse_schedstat(_read(f"{PROC}/{pid}/schedstat") or ""),
    )


def _parse_fdinfo_engines(text: str) -> tuple[Optional[tuple], dict[str, int]]:
    """返回 (drm client 标识, {类别: 累计 ns})；无 drm-engine 键则 ({}, 空dict)。"""
    client: Optional[tuple] = None
    engines: dict[str, int] = {}
    for line in text.splitlines():
        key, sep, val = line.partition(":")
        if not sep:
            continue
        key = key.strip()
        if key == "drm-client-id":
            client = ("drm", val.strip())
        elif key.startswith("drm-engine-"):
            engine = key[len("drm-engine-"):].split(".", 1)[0]
            category = _ENGINE_CATEGORY.get(engine)
            if category is None:
                continue
            tokens = val.strip().split()
            try:
                ns = int(tokens[0]) if tokens else -1
            except ValueError:
                continue
            if ns > 0:
                engines[category] = max(engines.get(category, 0), ns)
    return client, engines


def _collect_gpu() -> dict[int, GpuInfo]:
    """遍历 /proc/*/fdinfo/*，按进程聚合 drm 引擎占用（v1 近似，见模块 docstring）。

    同一 drm client 可能被同进程的多个 fd 引用，按 client-id 去重（无 client-id
    时按 fd 记），避免重复累计。
    """
    per_pid: dict[int, dict[tuple, dict[str, int]]] = {}
    try:
        proc_entries = os.listdir(PROC)
    except OSError:
        return {}
    for name in proc_entries:
        if not name.isdigit():
            continue
        pid = int(name)
        base = f"{PROC}/{pid}/fdinfo"
        try:
            fds = os.listdir(base)
        except OSError:
            continue
        for fd in fds:
            text = _read(f"{base}/{fd}")
            if text is None or "drm-engine" not in text:
                continue
            client, engines = _parse_fdinfo_engines(text)
            if not engines:
                continue
            slot = per_pid.setdefault(pid, {})
            key = client if client is not None else ("fd", fd)
            acc = slot.setdefault(key, {})
            for category, ns in engines.items():
                acc[category] = max(acc.get(category, 0), ns)
    totals = {"render": 0, "decode": 0, "compute": 0}
    for slot in per_pid.values():
        for engines in slot.values():
            for category, ns in engines.items():
                totals[category] += ns
    out: dict[int, GpuInfo] = {}
    for pid, slot in per_pid.items():
        agg = {"render": 0, "decode": 0, "compute": 0}
        for engines in slot.values():
            for category, ns in engines.items():
                agg[category] += ns
        out[pid] = GpuInfo(
            render_pct=agg["render"] / totals["render"] * 100.0 if totals["render"] else 0.0,
            decode_pct=agg["decode"] / totals["decode"] * 100.0 if totals["decode"] else 0.0,
            compute_pct=agg["compute"] / totals["compute"] * 100.0 if totals["compute"] else 0.0,
            has_context=True,
        )
    return out


def _psi_avg10(name: str) -> Optional[float]:
    text = _read(f"{PROC}/pressure/{name}")
    if text is None:
        return None
    match = _PSI_SOME_RE.search(text)
    return float(match.group(1)) if match else None


def _collect_psi() -> Optional[PsiSnapshot]:
    """some avg10（10s 窗口）；全部不可读 → None（契约允许）。"""
    cpu = _psi_avg10("cpu")
    mem = _psi_avg10("memory")
    io = _psi_avg10("io")
    if cpu is None and mem is None and io is None:
        return None
    return PsiSnapshot(cpu10=cpu or 0.0, mem10=mem or 0.0, io10=io or 0.0)


def collect_snapshot() -> Snapshot:
    """采集一帧只读快照（不抛出；进程读取逐个容错）。"""
    procs: dict[int, ProcSample] = {}
    try:
        proc_entries = os.listdir(PROC)
    except OSError:
        proc_entries = []
    for name in proc_entries:
        if not name.isdigit():
            continue
        sample = _sample_process(int(name))
        if sample is not None:
            procs[sample.pid] = sample
    return Snapshot(
        ts=time.time(),
        procs=procs,
        gpu=_collect_gpu(),
        desktop=None,      # live 桌面焦点采集（Wayland/portal）为后续工作
        audio=[],          # live 音频流角色采集（PipeWire）为后续工作
        psi=_collect_psi(),
        agents=[],         # ACB agentfs 枚举为后续工作
    )


class LiveSource:
    """live 快照流：max_frames=None 时无限产出；interval_s 为帧间休眠秒数。"""

    name = "live"

    def __init__(self, interval_s: float = 1.0, max_frames: Optional[int] = None):
        self.interval_s = interval_s
        self.max_frames = max_frames

    def snapshots(self) -> Iterator[Snapshot]:
        produced = 0
        while self.max_frames is None or produced < self.max_frames:
            if produced and self.interval_s > 0:
                time.sleep(self.interval_s)
            yield collect_snapshot()
            produced += 1
