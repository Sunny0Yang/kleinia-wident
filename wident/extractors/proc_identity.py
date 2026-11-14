# SPDX-License-Identifier: Apache-2.0
"""进程身份特征提取器（identity 特征切片）。单帧即可，无需差分。

纯函数契约：只读入参、无 I/O；单进程异常不抛出，
记入返回 dict 的 "_errors"（{extractor_name: [msg, ...]}）旁路。
"""
from __future__ import annotations

import os
from typing import Optional

from ..model import Snapshot
from .base import SubjectKey

BUILD_TOOLS = frozenset({
    "make", "ninja", "cmake", "meson", "gcc", "cc", "c++", "clang", "clang++",
    "ld", "rustc", "cargo", "go", "ld.lld", "mold", "ar",
})
CONTAINER_RUNTIMES = frozenset({"containerd", "dockerd", "podman", "conmon", "crun", "runc"})
INFERENCE_BINARIES = frozenset({"llama-server", "llama-cli", "ollama", "vllm"})

# environ 白名单键 → 词汇表 marker 名（env_markers）
_ENV_MARKERS = (
    ("SteamAppId", "steam_appid"),
    ("SteamGameId", "steam_gameid"),
    ("FLATPAK_ID", "flatpak"),
    ("GAMEMODERUNEXEC", "gamemode"),
    ("container", "container"),
    ("podman_runtime", "podman"),
)


def _exe_basename(proc) -> str:
    """exe 基名；exe 不可得（内核线程/权限被拒）时退回 comm。"""
    return os.path.basename(proc.exe) if getattr(proc, "exe", "") else (proc.comm or "")


def _env_markers(environ: dict) -> list[str]:
    return [marker for key, marker in _ENV_MARKERS if key in environ]


def _is_steam_game(procs: dict, pid: int) -> bool:
    """自身或沿 ppid 链任一祖先的 environ 含 SteamAppId（环/断链安全）。"""
    seen: set[int] = set()
    current = pid
    while current not in seen:
        seen.add(current)
        proc = procs.get(current)
        if proc is None:
            return False
        if "SteamAppId" in proc.environ:
            return True
        if proc.ppid <= 0 or proc.ppid == current:
            return False
        current = proc.ppid
    return False


def _unit_kind(cgroup: str) -> str:
    """cgroup → unit_kind；优先级 system.slice > app.slice/*.scope > user.slice。"""
    if "system.slice" in cgroup:
        return "service"
    last = cgroup.rstrip("/").rsplit("/", 1)[-1]
    if "app.slice" in cgroup or last.endswith(".scope"):
        return "user_app"
    if "user.slice" in cgroup:
        return "user_bg"
    return "unknown"


def _is_vm(basename: str) -> bool:
    return "qemu" in basename or basename.startswith("kvm")


def _is_inference_engine(basename: str, cmdline: list) -> bool:
    if basename in INFERENCE_BINARIES:
        return True
    # cmdline 含 llama.cpp 线索（如 python -m llama.cpp.server / 路径引用）
    return any("llama.cpp" in arg for arg in cmdline)


class ProcIdentityExtractor:
    name = "proc_identity"

    def extract(self, prev: Optional[Snapshot], snap: Snapshot) -> dict[SubjectKey, dict]:
        out: dict = {}
        errors: list[str] = []
        sys_pids = {pid for agent in snap.agents if agent.cls == "sys" for pid in agent.pids}
        for pid, proc in snap.procs.items():
            try:
                basename = _exe_basename(proc)
                out[("process", str(pid))] = {
                    "exe_name": basename,
                    "exe_path": proc.exe,
                    "env_markers": _env_markers(proc.environ),
                    "is_steam_game": _is_steam_game(snap.procs, pid),
                    "unit_kind": _unit_kind(proc.cgroup),
                    "cgroup_path": proc.cgroup,
                    "is_build_tool": basename in BUILD_TOOLS,
                    "is_vm": _is_vm(basename),
                    "is_container_runtime": basename in CONTAINER_RUNTIMES,
                    "is_inference_engine": _is_inference_engine(basename, proc.cmdline),
                    "is_agent_sys": pid in sys_pids,
                }
            except Exception as exc:     # 单进程异常不拖垮整帧
                errors.append(f"pid {pid}: {exc!r}")
        if errors:
            out["_errors"] = {self.name: errors}
        return out
