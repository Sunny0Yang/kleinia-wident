# SPDX-License-Identifier: Apache-2.0
"""闭集原型注册表。新增原型 = 改本表 + 补 rules.d/ 规则；规则不得输出表外原型，
unknown 仅由引擎在全部规则未命中时兜底产生。"""
from __future__ import annotations

# id -> (label, 判定要点提示)
ARCHETYPES: dict[str, tuple[str, str]] = {
    "game":            ("Game (3D/fullscreen interactive)", "fullscreen+focus, GPU 3D engine, steam/game identity"),
    "video_playback":  ("Video playback", "GPU decode engine or frame-cadence wakeups"),
    "audio_call":      ("Audio/video call", "comms audio role (+capture/encode)"),
    "audio_playback":  ("Audio playback", "music role, low cpu"),
    "interactive_app": ("Interactive foreground app", "focus + input-correlated cpu"),
    "dev_build":       ("Development build", "build-tool process tree, bursty multicore"),
    "batch_compute":   ("Throughput batch compute", "no focus, sustained core saturation"),
    "inference":       ("LLM/inference", "known inference engine binaries"),
    "io_transfer":     ("Bulk IO transfer", "sequential large io, low cpu"),
    "vm":              ("Virtual machine", "QEMU/KVM identity"),
    "container":       ("Container workload", "container runtime subtree"),
    "service":         ("System service", "system.slice membership"),
    "agent_sys":       ("ACB SYS agent", "agentfs membership, class sys"),
    "unknown":         ("Unknown (abstain)", "no rule matched; maps to default policy"),
}


def is_valid(archetype: str) -> bool:
    return archetype in ARCHETYPES


def label(archetype: str) -> str:
    return ARCHETYPES.get(archetype, ("?", ""))[0]
