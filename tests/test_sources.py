# SPDX-License-Identifier: Apache-2.0
"""sources 测试：fixture 加载/往返/损坏报错 + live 单帧快照 schema 不变性。"""
import json
import os
import pathlib
import tempfile
import unittest

from wident import model
from wident.sources import live
from wident.sources.fixture import FixtureSource, ScenarioError

SCENARIOS = pathlib.Path(__file__).resolve().parent / "fixtures" / "scenarios"
BUNDLED = ("game-steam", "dev-build", "audio-call", "svc-idle")


def _frame_dict(ts: float, pid: int = 42) -> dict:
    return {
        "ts": ts,
        "procs": {
            str(pid): {
                "pid": pid, "ppid": 1, "comm": "demo", "exe": "/usr/bin/demo",
                "cmdline": ["/usr/bin/demo"], "environ": {"SteamAppId": "730"},
                "cgroup": "/user.slice/user.slice/x.scope", "state": "S",
                "utime_ms": 10, "stime_ms": 5, "read_bytes": 0, "write_bytes": 0,
                "rchar": 0, "wchar": 0, "major_faults": 0, "nthreads": 1,
                "sched_timeslices": 0,
            }
        },
        "gpu": {str(pid): {"render_pct": 50.0, "decode_pct": 0.0,
                           "compute_pct": 0.0, "has_context": True}},
        "desktop": {"app_id": "demo", "wm_class": "demo", "fullscreen": True,
                    "pids": [pid]},
        "audio": [{"pid": pid, "role": "game", "capturing": False, "active": True}],
        "psi": {"cpu10": 1.0, "mem10": 2.0, "io10": 3.0},
        "agents": [{"name": "agentd", "cls": "sys", "pids": [pid]}],
    }


def _write_scenario(root: pathlib.Path, frames, expected=None) -> pathlib.Path:
    d = root / "scen"
    d.mkdir()
    (d / "frames.json").write_text(
        json.dumps({"frames": frames}), encoding="utf-8")
    if expected is not None:
        (d / "expected.json").write_text(
            json.dumps(expected), encoding="utf-8")
    return d


class TestFixtureSource(unittest.TestCase):
    def test_roundtrip_and_replay(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = _write_scenario(pathlib.Path(tmp),
                                [_frame_dict(1.0), _frame_dict(2.0, pid=43)])
            src = FixtureSource(d)
            frames = list(src.snapshots())
            self.assertEqual(len(frames), 2)
            self.assertEqual([f.ts for f in frames], [1.0, 2.0])
            first = frames[0]
            self.assertIn(42, first.procs)
            self.assertEqual(first.procs[42].environ, {"SteamAppId": "730"})
            self.assertEqual(first.gpu[42].render_pct, 50.0)
            self.assertTrue(first.desktop.fullscreen)
            self.assertEqual(first.desktop.pids, [42])
            self.assertEqual(first.audio[0].role, "game")
            self.assertEqual(first.psi.mem10, 2.0)
            self.assertEqual(first.agents[0].cls, "sys")
            # 可重复迭代；pid 键还原为 int
            again = list(src.snapshots())
            self.assertEqual(len(again), 2)
            self.assertIsInstance(again[0].procs[42].pid, int)

    def test_accepts_frames_json_path_directly(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = _write_scenario(pathlib.Path(tmp), [_frame_dict(1.0)])
            src = FixtureSource(d / "frames.json")
            self.assertEqual(len(list(src.snapshots())), 1)

    def test_expected_optional(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = _write_scenario(pathlib.Path(tmp), [_frame_dict(1.0)])
            self.assertEqual(FixtureSource(d).expected, {})

    def test_expected_valid(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = _write_scenario(pathlib.Path(tmp), [_frame_dict(1.0)],
                                expected={"42": "game"})
            self.assertEqual(FixtureSource(d).expected, {"42": "game"})

    def _assert_bad(self, tmp, frames=None, raw=None, expected=None,
                    needle="") -> None:
        tmp = pathlib.Path(tmp)
        if raw is not None:
            d = tmp / "scen"
            d.mkdir()
            (d / "frames.json").write_text(raw, encoding="utf-8")
            if expected is not None:
                (d / "expected.json").write_text(
                    json.dumps(expected), encoding="utf-8")
        else:
            d = _write_scenario(pathlib.Path(tmp), frames, expected=expected)
        with self.assertRaises(ScenarioError) as ctx:
            FixtureSource(d)
        self.assertIn(needle, str(ctx.exception))

    def test_missing_frames_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = pathlib.Path(tmp) / "empty"
            d.mkdir()
            with self.assertRaises(ScenarioError) as ctx:
                FixtureSource(d)
            self.assertIn("frames.json", str(ctx.exception))

    def test_broken_json(self):
        with tempfile.TemporaryDirectory() as tmp:
            self._assert_bad(tmp, raw="{not json",
                             needle="frames.json")

    def test_top_level_not_object(self):
        with tempfile.TemporaryDirectory() as tmp:
            self._assert_bad(tmp, raw="[]", needle="frames")

    def test_frames_missing_or_empty(self):
        with tempfile.TemporaryDirectory() as tmp:
            self._assert_bad(tmp, raw='{"frames": []}', needle="frames")
        with tempfile.TemporaryDirectory() as tmp:
            self._assert_bad(tmp, raw='{}', needle="frames")

    def test_frame_not_object(self):
        with tempfile.TemporaryDirectory() as tmp:
            self._assert_bad(tmp, frames=[1.0], needle="frame[0]")

    def test_frame_missing_ts(self):
        frame = _frame_dict(1.0)
        del frame["ts"]
        with tempfile.TemporaryDirectory() as tmp:
            self._assert_bad(tmp, frames=[frame], needle="frame[0]")

    def test_frame_bad_proc_value(self):
        frame = _frame_dict(1.0)
        frame["procs"]["42"] = "oops"
        with tempfile.TemporaryDirectory() as tmp:
            self._assert_bad(tmp, frames=[frame], needle="frame[0]")

    def test_expected_bad_key(self):
        with tempfile.TemporaryDirectory() as tmp:
            self._assert_bad(tmp, frames=[_frame_dict(1.0)],
                             expected={"not-a-pid": "game"}, needle="pid")

    def test_expected_bad_archetype(self):
        with tempfile.TemporaryDirectory() as tmp:
            self._assert_bad(tmp, frames=[_frame_dict(1.0)],
                             expected={"42": "gamer"}, needle="archetype")

    def test_expected_not_object(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = _write_scenario(pathlib.Path(tmp), [_frame_dict(1.0)])
            (d / "expected.json").write_text("[]", encoding="utf-8")
            with self.assertRaises(ScenarioError):
                FixtureSource(d)


class TestBundledScenarios(unittest.TestCase):
    """自带场景数据的自查：≥2 帧、时序/计数器单调、expected 覆盖全部 pid。"""

    COUNTERS = ("utime_ms", "stime_ms", "read_bytes", "write_bytes",
                "rchar", "wchar", "major_faults", "sched_timeslices")

    def test_all_bundled_scenarios(self):
        for name in BUNDLED:
            with self.subTest(scenario=name):
                src = FixtureSource(SCENARIOS / name)
                frames = list(src.snapshots())
                self.assertGreaterEqual(len(frames), 2, name)
                seen_pids: set[str] = set()
                for prev, cur in zip(frames, frames[1:]):
                    self.assertGreater(cur.ts, prev.ts, name)
                    for pid, proc in cur.procs.items():
                        seen_pids.add(str(pid))
                        old = prev.procs.get(pid)
                        if old is None:
                            continue
                        for counter in self.COUNTERS:
                            self.assertGreaterEqual(
                                getattr(proc, counter), getattr(old, counter),
                                f"{name} pid {pid} {counter} 回退")
                self.assertTrue(src.expected, name)
                missing = seen_pids - set(src.expected)
                self.assertFalse(missing, f"{name} expected 缺 pid: {missing}")
                # JSON 往返无损
                rt = model.Snapshot.from_dict(frames[0].to_dict())
                self.assertEqual(rt.ts, frames[0].ts)
                self.assertEqual(set(rt.procs), set(frames[0].procs))

    def test_scenario_feature_sanity(self):
        """关键数值能让规则得出 expected：game 的 GPU、dev-build 的 CPU/IO、
        audio-call 的 comms 采集、svc-idle 的 system.slice。"""
        from wident.extractors.proc_behavior import ProcBehaviorExtractor
        from wident.extractors.proc_identity import ProcIdentityExtractor
        ident = ProcIdentityExtractor()
        behave = ProcBehaviorExtractor()

        game = list(FixtureSource(SCENARIOS / "game-steam").snapshots())
        self.assertEqual(game[1].gpu[4242].render_pct, 62.0)
        self.assertTrue(game[1].desktop.fullscreen)
        feats = ident.extract(None, game[1])
        self.assertTrue(feats[("process", "4242")]["is_steam_game"])
        self.assertEqual(feats[("process", "4242")]["unit_kind"], "user_app")
        self.assertEqual(feats[("process", "1500")]["unit_kind"], "service")
        self.assertEqual(game[1].audio[0].role, "game")

        dev = list(FixtureSource(SCENARIOS / "dev-build").snapshots())
        dfeats = ident.extract(None, dev[1])
        for pid in ("5001", "5002", "5003"):
            self.assertTrue(dfeats[("process", pid)]["is_build_tool"], pid)
        bfeats = behave.extract(dev[0], dev[1])
        gcc2 = bfeats[("process", "5002")]
        gcc3 = bfeats[("process", "5003")]
        total_cores = gcc2["cores_saturated"] + gcc3["cores_saturated"]
        self.assertEqual(total_cores, 2)            # 两个 gcc 合计饱和 2 核
        self.assertGreaterEqual(gcc2["io_sequential_frac"], 0.9)   # 顺序读为主
        self.assertGreater(gcc2["major_faults_s"], 0.0)

        call = list(FixtureSource(SCENARIOS / "audio-call").snapshots())
        self.assertEqual(call[1].audio[0].role, "comms")
        self.assertTrue(call[1].audio[0].capturing)

        svc = list(FixtureSource(SCENARIOS / "svc-idle").snapshots())
        sfeats = ident.extract(None, svc[1])
        for pid in ("7100", "7200"):
            self.assertEqual(sfeats[("process", pid)]["unit_kind"], "service")
        sbfeats = behave.extract(svc[0], svc[1])
        self.assertLess(sbfeats[("process", "7100")]["cpu_util"], 0.1)


class TestLiveSnapshot(unittest.TestCase):
    """live 单帧：任何环境下 procs 可为空，但结构必须合法（schema 不变性）。"""

    @classmethod
    def setUpClass(cls):
        cls.snap = live.collect_snapshot()

    def test_toplevel_schema(self):
        s = self.snap
        self.assertIsInstance(s, model.Snapshot)
        self.assertIsInstance(s.ts, float)
        self.assertGreater(s.ts, 0.0)
        self.assertIsInstance(s.procs, dict)
        self.assertIsInstance(s.gpu, dict)
        self.assertIsNone(s.desktop)          # live 桌面采集为后续工作
        self.assertEqual(s.audio, [])         # live 音频采集为后续工作
        self.assertIsInstance(s.agents, list)
        self.assertTrue(s.psi is None or isinstance(s.psi, model.PsiSnapshot))

    def test_proc_samples_schema(self):
        for pid, proc in self.snap.procs.items():
            self.assertEqual(proc.pid, pid)
            self.assertIsInstance(pid, int)
            self.assertGreaterEqual(proc.ppid, 0)
            self.assertIsInstance(proc.comm, str)
            self.assertIsInstance(proc.exe, str)
            self.assertIsInstance(proc.cmdline, list)
            self.assertIsInstance(proc.environ, dict)
            self.assertGreaterEqual(proc.utime_ms, 0)
            self.assertGreaterEqual(proc.stime_ms, 0)
            self.assertGreaterEqual(proc.nthreads, 1)
            self.assertGreaterEqual(proc.sched_timeslices, 0)
            for key in proc.environ:         # 只保留白名单键
                self.assertIn(key, live.ENVIRON_WHITELIST, key)

    def test_self_process_visible(self):
        self.assertIn(os.getpid(), self.snap.procs)
        self.assertTrue(self.snap.procs[os.getpid()].cmdline)

    def test_gpu_schema(self):
        for pid, gpu in self.snap.gpu.items():
            self.assertIsInstance(pid, int)
            self.assertIsInstance(gpu, model.GpuInfo)
            for pct in (gpu.render_pct, gpu.decode_pct, gpu.compute_pct):
                self.assertGreaterEqual(pct, 0.0)
                self.assertLessEqual(pct, 100.0)

    def test_psi_ranges(self):
        psi = self.snap.psi
        if psi is not None:
            for value in (psi.cpu10, psi.mem10, psi.io10):
                self.assertGreaterEqual(value, 0.0)
                self.assertLessEqual(value, 100.0)

    def test_json_roundtrip(self):
        restored = model.Snapshot.from_dict(self.snap.to_dict())
        self.assertEqual(restored.ts, self.snap.ts)
        self.assertEqual(set(restored.procs), set(self.snap.procs))
        self.assertEqual(set(restored.gpu), set(self.snap.gpu))

    def test_live_source_stream(self):
        src = live.LiveSource(interval_s=0.0, max_frames=2)
        frames = list(src.snapshots())
        self.assertEqual(len(frames), 2)
        self.assertGreaterEqual(frames[1].ts, frames[0].ts)


if __name__ == "__main__":
    unittest.main()
