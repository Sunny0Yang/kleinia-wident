# SPDX-License-Identifier: Apache-2.0
"""Golden tests.

Two layers:
1. Synthetic scenarios: two-frame snapshots crafted so the default rules must
   produce specific archetypes; features are filled by a minimal test
   extractor (GoldenExtractor) that implements the stable feature
   vocabulary (feature names are a contract; unextracted ones stay absent).
2. Fixture scenarios under tests/fixtures/scenarios/<name>/ (P1 output):
   frames.json + expected.json drive the very same pipeline. Scenarios that
   are missing or incomplete are skipped gracefully, never failed.
"""
from __future__ import annotations

import dataclasses
import json
import pathlib
import unittest

from wident import engine, model, taxonomy

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCENARIOS_DIR = ROOT / "tests" / "fixtures" / "scenarios"

SCOPE_APP = "user.slice/user-1000.slice/user@1000.service/app.slice/app-{0}.scope"
PLAIN_CG = "user.slice/user-1000.slice/user@1000.service/background.service"

BUILD_TOOLS = {"make", "ninja", "gcc", "g++", "cc", "c++", "clang", "clang++",
               "cargo", "rustc", "cmake", "meson", "ld", "cc1", "javac"}
VM_HINTS = ("qemu", "kvm", "vmware", "virtualbox", "bochs")
CONTAINER_HINTS = ("docker", "containerd", "podman", "crio")
INFERENCE_HINTS = ("ollama", "llama", "vllm", "ggml", "tensorrt")


class GoldenExtractor:
    """Minimal contract-shaped extractor used by golden tests.

    Computes every feature the default rules reference, straight from raw
    snapshots (identity/desktop/audio/gpu per frame, behavior from the
    previous-frame diff), so the same code drives synthetic scenarios and
    P1's fixture frames once they land.
    """

    name = "golden"

    def extract(self, prev, snap):
        out: dict = {}
        try:
            for key, feats in self._static(snap).items():
                out[key] = feats
            if prev is not None:
                for key, feats in self._behavior(prev, snap).items():
                    out.setdefault(key, {}).update(feats)
        except Exception as exc:                        # noqa: BLE001 contract
            out["_errors"] = {self.name: [f"golden extractor error: {exc!r}"]}
        return out

    # -- single-frame features -------------------------------------------------

    def _static(self, snap):
        out: dict = {}
        focus = snap.desktop
        focus_pids = set(focus.pids) if focus else set()
        sys_agent_pids = {p for a in snap.agents if a.cls == "sys" for p in a.pids}
        for pid, s in snap.procs.items():
            exe = s.exe or ""
            base = exe.rsplit("/", 1)[-1]
            low = exe.lower()
            environ = s.environ or {}
            markers = []
            if any(k.lower() == "steamappid" for k in environ):
                markers.append("steam_appid")
            if any(k.lower().startswith("flatpak") for k in environ):
                markers.append("flatpak")
            cg = s.cgroup or ""
            if "/system.slice/" in cg:
                unit_kind = "service"
            elif "app.slice" in cg or ".scope" in cg:
                unit_kind = "user_app"
            elif "/user.slice/" in cg:
                unit_kind = "user_bg"
            else:
                unit_kind = "unknown"

            f = {
                "exe_name": base,
                "exe_path": exe,
                "cgroup_path": cg,
                "env_markers": markers,
                "is_steam_game": ("steam" in low) or ("steam_appid" in markers),
                "is_vm": any(h in low for h in VM_HINTS),
                "is_container_runtime": any(h in low for h in CONTAINER_HINTS),
                "is_inference_engine": any(h in low for h in INFERENCE_HINTS),
                "is_build_tool": base.lower() in BUILD_TOOLS,
                "is_agent_sys": pid in sys_agent_pids,
                "unit_kind": unit_kind,
                "audio_roles": sorted({a.role for a in snap.audio
                                       if a.pid == pid and a.active and a.role != "none"}),
                "is_capturing_mic": any(a.pid == pid and a.capturing for a in snap.audio),
            }
            if focus:
                f["has_focus"] = pid in focus_pids
                if f["has_focus"]:
                    f["is_fullscreen"] = bool(focus.fullscreen)
                    if focus.wm_class:
                        f["wm_class"] = focus.wm_class
                    if focus.app_id:
                        f["app_id"] = focus.app_id
            g = snap.gpu.get(pid)
            if g is not None:
                f["gpu_render_pct"] = float(g.render_pct)
                f["gpu_decode_pct"] = float(g.decode_pct)
                f["gpu_compute_pct"] = float(g.compute_pct)
                f["has_gpu_context"] = bool(g.has_context)
            out[("process", str(pid))] = f
        return out

    # -- two-frame behavior diff ----------------------------------------------

    def _behavior(self, prev, snap):
        out: dict = {}
        dt = snap.ts - prev.ts
        if dt <= 0:
            return out
        for pid, s in snap.procs.items():
            p = prev.procs.get(pid)
            if p is None:
                continue
            dcpu = max(0, (s.utime_ms - p.utime_ms) + (s.stime_ms - p.stime_ms))
            util = dcpu / 1000.0 / dt
            dr = max(0, s.read_bytes - p.read_bytes)
            dw = max(0, s.write_bytes - p.write_bytes)
            dl = max(0, s.rchar - p.rchar) + max(0, s.wchar - p.wchar)
            f = {
                "cpu_util": util,
                "cores_saturated": int(util + 0.5),
                "io_read_mb_s": dr / 1e6 / dt,
                "io_write_mb_s": dw / 1e6 / dt,
                "major_faults_s": max(0, s.major_faults - p.major_faults) / dt,
                "wakeup_hz": max(0, s.sched_timeslices - p.sched_timeslices) / dt,
            }
            if dl > 0:
                f["io_sequential_frac"] = min(1.0, (dr + dw) / dl)
            out[("process", str(pid))] = f
        return out


# ------------------------------------------------------------------ builders

def P(pid, ppid=1, comm="p", exe="", cgroup="", utime_ms=0, stime_ms=0,
      read_bytes=0, write_bytes=0, rchar=0, wchar=0, sched_timeslices=0, environ=None):
    return model.ProcSample(pid=pid, ppid=ppid, comm=comm, exe=exe, cgroup=cgroup,
                            utime_ms=utime_ms, stime_ms=stime_ms,
                            read_bytes=read_bytes, write_bytes=write_bytes,
                            rchar=rchar, wchar=wchar,
                            sched_timeslices=sched_timeslices,
                            environ=environ or {})


def frame(ts, procs, gpu=None, desktop=None, audio=None, agents=None):
    return model.Snapshot(ts=ts,
                          procs={p.pid: p for p in procs},
                          gpu={pid: g for pid, g in (gpu or [])},
                          desktop=desktop, audio=audio or [], agents=agents or [])


def advance(snap, deltas):
    """Second frame one second later with per-pid counter increments."""
    procs = {}
    for pid, p in snap.procs.items():
        d = deltas.get(pid, {})
        kw = {fld: getattr(p, fld) + dv for fld, dv in d.items()}
        procs[pid] = dataclasses.replace(p, **kw)
    return dataclasses.replace(snap, ts=snap.ts + 1.0, procs=procs)


def win(app_id, pids, fullscreen=False):
    return model.WindowInfo(app_id=app_id, wm_class=app_id, fullscreen=fullscreen,
                            pids=list(pids))


# ------------------------------------------------------------------ scenarios

def scenario_game_steam():
    cg = SCOPE_APP.format("cs2")
    f1 = frame(100.0,
               [P(100, 1, "cs2", "/home/u/.local/share/Steam/steamapps/common/CS2/cs2",
                  cg, utime_ms=20000, stime_ms=2000, sched_timeslices=400,
                  environ={"SteamAppId": "730"}),
                P(101, 100, "cs2-helper", "/opt/steam/cs2_helper", PLAIN_CG,
                  utime_ms=5000, stime_ms=500, sched_timeslices=100)],
               gpu=[(100, model.GpuInfo(render_pct=55.0, has_context=True)),
                    (101, model.GpuInfo(render_pct=10.0, has_context=True))],
               desktop=win("cs2", [100], fullscreen=True))
    return [f1, advance(f1, {100: {"utime_ms": 1000, "sched_timeslices": 60},
                             101: {"utime_ms": 300}})], {
        ("process", "100"): "game",
        ("app", "cs2"): "game",
    }


def scenario_video_decode():
    cg = SCOPE_APP.format("mpv")
    f1 = frame(100.0,
               [P(200, 1, "mpv", "/usr/bin/mpv", cg, utime_ms=3000,
                  sched_timeslices=200)],
               gpu=[(200, model.GpuInfo(decode_pct=45.0, has_context=True))],
               desktop=win("mpv", [200]))
    return [f1, advance(f1, {200: {"utime_ms": 300}})], {
        ("process", "200"): "video_playback",
        ("app", "mpv"): "video_playback",
    }


def scenario_video_cadence():
    cg = SCOPE_APP.format("mplayer")
    f1 = frame(100.0,
               [P(1500, 1, "mplayer", "/usr/bin/mplayer", cg, utime_ms=1000, sched_timeslices=70)])
    return [f1, advance(f1, {1500: {"utime_ms": 300, "sched_timeslices": 30}})], {
        ("process", "1500"): "video_playback",
    }


def scenario_audio_call():
    cg = SCOPE_APP.format("zoom")
    f1 = frame(100.0,
               [P(300, 1, "zoom", "/opt/zoom/zoom", cg, utime_ms=5000)],
               desktop=win("us.zoom", [300]),
               audio=[model.AudioStream(pid=300, role="comms", capturing=True,
                                        active=True)])
    return [f1, advance(f1, {300: {"utime_ms": 100}})], {
        ("process", "300"): "audio_call",
    }


def scenario_audio_playback():
    cg = SCOPE_APP.format("music")
    f1 = frame(100.0,
               [P(400, 1, "spotify", "/usr/bin/spotify", cg, utime_ms=2000)],
               audio=[model.AudioStream(pid=400, role="music", active=True)])
    return [f1, advance(f1, {400: {"utime_ms": 50}})], {
        ("process", "400"): "audio_playback",
    }


def scenario_dev_build():
    cg = SCOPE_APP.format("build")
    procs = [P(500, 1, "make", "/usr/bin/make", cg, utime_ms=200)]
    procs += [P(501 + i, 500, "gcc", "/usr/bin/gcc", PLAIN_CG, utime_ms=1000)
              for i in range(4)]
    f1 = frame(100.0, procs)
    return [f1, advance(f1, {500: {"utime_ms": 100},
                             501: {"utime_ms": 1000}, 502: {"utime_ms": 1000},
                             503: {"utime_ms": 1000}, 504: {"utime_ms": 1000}})], {
        ("process", "501"): "dev_build",
        ("app", "500"): "dev_build",
    }


def scenario_batch_compute():
    cg = SCOPE_APP.format("render")
    f1 = frame(100.0, [P(600, 1, "blenderheadless", "/usr/bin/bheadless", cg,
                         utime_ms=10000)])
    return [f1, advance(f1, {600: {"utime_ms": 4000}})], {
        ("process", "600"): "batch_compute",
        ("app", "600"): "batch_compute",
    }


def scenario_inference():
    cg = SCOPE_APP.format("ollama")
    f1 = frame(100.0, [P(700, 1, "ollama", "/usr/bin/ollama", cg, utime_ms=8000)],
               gpu=[(700, model.GpuInfo(compute_pct=80.0, has_context=True))])
    return [f1, advance(f1, {700: {"utime_ms": 800}})], {
        ("process", "700"): "inference",
        ("app", "700"): "inference",
    }


def scenario_io_rsync():
    cg = SCOPE_APP.format("rsync")
    f1 = frame(100.0, [P(800, 1, "rsync", "/usr/bin/rsync", cg,
                         read_bytes=100_000_000, rchar=110_000_000)])
    return [f1, advance(f1, {800: {"utime_ms": 30,
                                   "read_bytes": 200_000_000,
                                   "rchar": 210_000_000}})], {
        ("process", "800"): "io_transfer",
    }


def scenario_service():
    f1 = frame(100.0, [P(1, 0, "systemd", ""),
                       P(900, 1, "sshd", "/usr/sbin/sshd",
                         "/system.slice/sshd.service", utime_ms=500)])
    return [f1, advance(f1, {900: {"utime_ms": 20}})], {
        ("process", "900"): "service",
    }


def scenario_vm():
    cg = SCOPE_APP.format("vm")
    f1 = frame(100.0, [P(1000, 1, "qemu", "/usr/bin/qemu-system-x86_64", cg,
                         utime_ms=9000)])
    return [f1, advance(f1, {1000: {"utime_ms": 3000}})], {
        ("process", "1000"): "vm",
        ("app", "1000"): "vm",
    }


def scenario_container():
    f1 = frame(100.0, [P(1100, 1, "containerd", "/usr/bin/containerd",
                         "/system.slice/containerd.service", utime_ms=4000)])
    return [f1, advance(f1, {1100: {"utime_ms": 100}})], {
        ("process", "1100"): "container",   # identity P90 beats service P20
    }


def scenario_agent_sys():
    f1 = frame(100.0, [P(1200, 1, "acd", "/usr/lib/acd/acd",
                         "/agentfs/acd.slice/acd.service", utime_ms=300)],
               agents=[model.AgentInfo(name="acd", cls="sys", pids=[1200])])
    return [f1, advance(f1, {1200: {"utime_ms": 50}})], {
        ("process", "1200"): "agent_sys",
    }


def scenario_interactive_editor():
    cg = SCOPE_APP.format("editor")
    f1 = frame(100.0, [P(1300, 1, "gnome-text-editor",
                         "/usr/bin/gnome-text-editor", cg, utime_ms=10000)],
               desktop=win("org.gnome.TextEditor", [1300]))
    return [f1, advance(f1, {1300: {"utime_ms": 300}})], {
        ("process", "1300"): "interactive_app",
        ("app", "org.gnome.TextEditor"): "interactive_app",
    }


def scenario_unknown_abstain():
    cg = SCOPE_APP.format("mystery")
    f1 = frame(100.0, [P(1400, 1, "mystery", "", cg, utime_ms=10000)])
    return [f1, advance(f1, {1400: {"utime_ms": 5}})], {
        ("process", "1400"): "unknown",
        ("app", "1400"): "unknown",
    }


SYNTHETIC_SCENARIOS = [
    ("game-steam", scenario_game_steam),
    ("video-decode", scenario_video_decode),
    ("video-cadence", scenario_video_cadence),
    ("audio-call", scenario_audio_call),
    ("audio-playback", scenario_audio_playback),
    ("dev-build", scenario_dev_build),
    ("batch-compute", scenario_batch_compute),
    ("inference", scenario_inference),
    ("io-rsync", scenario_io_rsync),
    ("service", scenario_service),
    ("vm-qemu", scenario_vm),
    ("container", scenario_container),
    ("agent-sys", scenario_agent_sys),
    ("interactive-editor", scenario_interactive_editor),
    ("unknown-abstain", scenario_unknown_abstain),
]


def run_last_frame(frames):
    rules = engine.load_rules({})
    per_frame = engine.run_frames(frames, [GoldenExtractor()], rules)
    return per_frame[-1]


class TestSyntheticGolden(unittest.TestCase):
    def test_scenarios(self):
        for name, builder in SYNTHETIC_SCENARIOS:
            with self.subTest(scenario=name):
                frames, expected = builder()
                self.assertGreaterEqual(len(frames), 2)
                records = run_last_frame(frames)
                by_subject = {(r.subject_kind, r.subject_key): r for r in records}
                self.assertTrue(records)
                for (kind, key), archetype in expected.items():
                    self.assertIn((kind, key), by_subject,
                                  f"{name}: subject {(kind, key)} missing")
                    rec = by_subject[(kind, key)]
                    self.assertEqual(rec.archetype, archetype,
                                     f"{name}: {(kind, key)} -> {rec.archetype} "
                                     f"(rule {rec.matched_rule!r})")

    def test_unknown_records_abstain_with_reason(self):
        frames, _ = scenario_unknown_abstain()
        records = run_last_frame(frames)
        rec = next(r for r in records if r.subject_key == "1400"
                   and r.subject_kind == "process")
        self.assertTrue(rec.abstain)
        self.assertEqual(rec.reason, "no rule matched")
        self.assertEqual(rec.matched_rule, "")
        self.assertEqual(rec.confidence, 0.0)

    def test_matched_records_carry_evidence(self):
        frames, _ = scenario_game_steam()
        records = run_last_frame(frames)
        rec = next(r for r in records if r.subject_kind == "process"
                   and r.subject_key == "100")
        self.assertEqual(rec.matched_rule, "steam-fullscreen-3d")
        for feat in ("is_steam_game", "is_fullscreen", "gpu_render_pct"):
            self.assertIn(feat, rec.features)


# ----------------------------------------------------------- fixture scenarios

def parse_expected(data):
    """Best-effort parse of expected.json -> list[(kind|None, key, archetype)].

    Accepted shapes: {"key": "arch", ...}, {"process": {...}, "app": {...}},
    [{"kind", "key"/"subject"/"pid", "archetype"}, ...], optionally wrapped
    under "decisions"/"expected"/"expect"/"subjects". Returns None when the
    shape is unrecognized (test then skips instead of guessing).
    """

    def from_flat(m):
        if not m or not all(isinstance(k, str) and isinstance(v, str)
                            for k, v in m.items()):
            return None
        return [(None, k, v) for k, v in m.items()]

    def from_kinded(d):
        out = []
        for kind, sub in d.items():
            if not isinstance(sub, dict):
                return None
            for k, v in sub.items():
                if not isinstance(v, str):
                    return None
                out.append((kind, str(k), v))
        return out or None

    def from_list(lst):
        out = []
        for item in lst:
            if not isinstance(item, dict):
                return None
            arch = item.get("archetype")
            key = item.get("key", item.get("subject", item.get("pid")))
            if not isinstance(arch, str) or key is None:
                return None
            kind = item.get("kind") or item.get("subject_kind")
            out.append((kind if isinstance(kind, str) else None, str(key), arch))
        return out or None

    if isinstance(data, list):
        return from_list(data)
    if isinstance(data, dict):
        for wrapper in ("decisions", "expected", "expect", "subjects"):
            if wrapper in data:
                inner = data[wrapper]
                if isinstance(inner, list):
                    parsed = from_list(inner)
                elif isinstance(inner, dict):
                    parsed = from_flat(inner) or from_kinded(inner)
                else:
                    parsed = None
                if parsed:
                    return parsed
        if data and all(isinstance(v, str) for v in data.values()):
            return from_flat(data)
        return from_kinded(data)
    return None


class TestFixtureGolden(unittest.TestCase):
    def test_scenarios(self):
        if not SCENARIOS_DIR.is_dir():
            self.skipTest("tests/fixtures/scenarios/ not yet available (P1 pending)")
        dirs = sorted(p for p in SCENARIOS_DIR.iterdir() if p.is_dir())
        if not dirs:
            self.skipTest("tests/fixtures/scenarios/ has no scenario directories")

        ran, skipped, problems = 0, [], []
        for sc in dirs:
            frames_f, expected_f = sc / "frames.json", sc / "expected.json"
            if not frames_f.is_file():
                skipped.append(f"{sc.name}: no frames.json")
                continue
            if not expected_f.is_file():
                skipped.append(f"{sc.name}: no expected.json (P1 pending)")
                continue
            try:
                raw_frames = json.loads(frames_f.read_text(encoding="utf-8"))
                raw_expected = json.loads(expected_f.read_text(encoding="utf-8"))
            except (OSError, json.JSONDecodeError) as exc:
                problems.append(f"{sc.name}: unreadable fixture: {exc}")
                continue
            if isinstance(raw_frames, dict) and isinstance(raw_frames.get("frames"), list):
                raw_frames = raw_frames["frames"]
            elif isinstance(raw_frames, dict):
                raw_frames = [raw_frames]
            expected = parse_expected(raw_expected)
            if expected is None:
                skipped.append(f"{sc.name}: unrecognized expected.json format")
                continue
            try:
                frames = [model.Snapshot.from_dict(d) for d in raw_frames]
            except Exception as exc:                       # noqa: BLE001
                problems.append(f"{sc.name}: bad frames.json: {exc}")
                continue

            records = run_last_frame(frames)
            index: dict[tuple, list] = {}
            for r in records:
                index.setdefault((r.subject_kind, r.subject_key), []).append(r)
            for kind, key, arch in expected:
                if not taxonomy.is_valid(arch):
                    problems.append(f"{sc.name}: expected archetype {arch!r} "
                                    f"not in taxonomy")
                    continue
                hits = (index.get((kind, key), []) if kind
                        else index.get(("process", key), [])
                        + index.get(("app", key), []))
                if not hits:
                    problems.append(f"{sc.name}: subject {kind or ''}:{key} "
                                    f"missing from decisions")
                elif not any(h.archetype == arch for h in hits):
                    got = ", ".join(f"{h.subject_kind}:{h.subject_key}="
                                    f"{h.archetype}" for h in hits)
                    problems.append(f"{sc.name}: {kind or ''}:{key} expected "
                                    f"{arch}, got [{got}]")
            ran += 1

        if problems:
            self.fail("fixture golden mismatches:\n  " + "\n  ".join(problems))
        if ran == 0:
            self.skipTest("no complete scenario yet: " + "; ".join(skipped))


if __name__ == "__main__":
    unittest.main()
