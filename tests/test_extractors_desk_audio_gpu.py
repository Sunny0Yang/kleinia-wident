# SPDX-License-Identifier: Apache-2.0
"""desktop / audio / gpu 提取器单元测试：合成快照（直接构造 model 对象）。

覆盖：焦点窗口多 pid / 无桌面 / 音频多流去重与采集 / GPU 越界防御 /
缺 pid 流容错 / 异常通路 "_errors"。全部走 Extractor 契约（纯函数、不抛出）。
"""
import unittest

from wident import model
from wident.extractors.audio import AudioExtractor
from wident.extractors.desktop import DesktopExtractor
from wident.extractors.gpu import GpuExtractor


def _proc(pid: int, comm: str = "proc") -> model.ProcSample:
    return model.ProcSample(pid=pid, ppid=1, comm=comm)


def _snap(**kw) -> model.Snapshot:
    base = dict(ts=1.0, procs={}, gpu={}, desktop=None, audio=[], psi=None, agents=[])
    base.update(kw)
    return model.Snapshot(**base)


def _errors_of(result: dict, name: str) -> list:
    self_msgs = result.get("_errors", {}).get(name)
    return self_msgs if self_msgs is not None else []


class TestDesktopExtractor(unittest.TestCase):
    def setUp(self):
        self.ext = DesktopExtractor()
        self.assertEqual(self.ext.name, "desktop")

    def test_focused_window_multi_pid(self):
        snap = _snap(
            procs={42: _proc(42, "game"), 43: _proc(43, "helper"), 44: _proc(44, "bg")},
            desktop=model.WindowInfo(
                app_id="game.desktop", wm_class="Game", fullscreen=True, pids=[42, 43]),
        )
        res = self.ext.extract(None, snap)
        for pid in (42, 43):
            feat = res[("process", str(pid))]
            self.assertIs(feat["has_focus"], True)
            self.assertIs(feat["is_fullscreen"], True)
            self.assertEqual(feat["wm_class"], "Game")
            self.assertEqual(feat["app_id"], "game.desktop")
        # 非焦点进程：只有显式 has_focus=false，不给窗口属性
        self.assertEqual(res[("process", "44")], {"has_focus": False})
        self.assertNotIn("_errors", res)

    def test_focused_pid_not_in_procs_is_skipped(self):
        snap = _snap(procs={42: _proc(42)}, desktop=model.WindowInfo(pids=[42, 99]))
        res = self.ext.extract(None, snap)
        self.assertNotIn(("process", "99"), res)
        self.assertIs(res[("process", "42")]["has_focus"], True)
        self.assertNotIn("_errors", res)

    def test_desktop_none_marks_all_unfocused_and_records_error(self):
        snap = _snap(procs={42: _proc(42), 43: _proc(43)}, desktop=None)
        res = self.ext.extract(None, snap)
        self.assertEqual(res[("process", "42")], {"has_focus": False})
        self.assertEqual(res[("process", "43")], {"has_focus": False})
        msgs = _errors_of(res, "desktop")
        self.assertEqual(len(msgs), 1)
        self.assertIn("unavailable", msgs[0])

    def test_no_window_fullscreen_false_passthrough(self):
        snap = _snap(
            procs={7: _proc(7)},
            desktop=model.WindowInfo(
                app_id="", wm_class="X", fullscreen=False, pids=[7]),
        )
        feat = self.ext.extract(snap, snap)[("process", "7")]  # prev 非 None 也可用
        self.assertIs(feat["is_fullscreen"], False)
        self.assertEqual(feat["wm_class"], "X")

    def test_broken_desktop_records_error_without_raising(self):
        snap = _snap(procs={42: _proc(42)}, desktop=object())  # 无 pids 属性
        res = self.ext.extract(None, snap)
        msgs = _errors_of(res, "desktop")
        self.assertEqual(len(msgs), 1)
        self.assertIn("unexpected error", msgs[0])


class TestAudioExtractor(unittest.TestCase):
    def setUp(self):
        self.ext = AudioExtractor()
        self.assertEqual(self.ext.name, "audio")

    def test_multi_stream_role_dedup(self):
        snap = _snap(
            procs={42: _proc(42), 45: _proc(45)},
            audio=[
                model.AudioStream(pid=42, role="music", active=True),
                model.AudioStream(pid=42, role="comms", active=True),
                model.AudioStream(pid=42, role="music", active=True),  # 重复
                model.AudioStream(pid=45, role="music", active=True),
            ],
        )
        res = self.ext.extract(None, snap)
        self.assertEqual(res[("process", "42")]["audio_roles"], ["music", "comms"])
        self.assertIs(res[("process", "42")]["is_capturing_mic"], False)
        self.assertEqual(res[("process", "45")]["audio_roles"], ["music"])
        self.assertNotIn("_errors", res)

    def test_capturing_requires_active(self):
        snap = _snap(
            procs={42: _proc(42), 43: _proc(43)},
            audio=[
                model.AudioStream(pid=42, role="comms", capturing=True, active=True),
                model.AudioStream(pid=43, role="comms", capturing=True, active=False),
            ],
        )
        res = self.ext.extract(None, snap)
        self.assertIs(res[("process", "42")]["is_capturing_mic"], True)
        self.assertNotIn(("process", "43"), res)  # 只有非活跃流 → 无切片

    def test_role_none_yields_empty_list(self):
        snap = _snap(
            procs={42: _proc(42)},
            audio=[model.AudioStream(pid=42, role="none", active=True)],
        )
        feat = self.ext.extract(None, snap)[("process", "42")]
        self.assertEqual(feat["audio_roles"], [])
        self.assertIs(feat["is_capturing_mic"], False)

    def test_stream_pid_missing_from_procs_is_ignored_with_error(self):
        snap = _snap(
            procs={42: _proc(42)},
            audio=[
                model.AudioStream(pid=999, role="music", active=True),
                model.AudioStream(pid=42, role="video", active=True),
            ],
        )
        res = self.ext.extract(None, snap)
        self.assertNotIn(("process", "999"), res)
        self.assertEqual(res[("process", "42")]["audio_roles"], ["video"])
        msgs = _errors_of(res, "audio")
        self.assertEqual(len(msgs), 1)
        self.assertIn("999", msgs[0])

    def test_broken_audio_records_error_without_raising(self):
        snap = _snap(procs={42: _proc(42)}, audio=123)  # 不可迭代
        res = self.ext.extract(None, snap)
        self.assertIn("unexpected error", _errors_of(res, "audio")[0])


class TestGpuExtractor(unittest.TestCase):
    def setUp(self):
        self.ext = GpuExtractor()
        self.assertEqual(self.ext.name, "gpu")

    def test_clamp_out_of_range_values(self):
        snap = _snap(gpu={
            42: model.GpuInfo(render_pct=150.0, decode_pct=-5.0,
                              compute_pct=42.5, has_context=True),
        })
        feat = self.ext.extract(None, snap)[("process", "42")]
        self.assertEqual(feat["gpu_render_pct"], 100.0)
        self.assertEqual(feat["gpu_decode_pct"], 0.0)
        self.assertEqual(feat["gpu_compute_pct"], 42.5)
        self.assertIs(feat["has_gpu_context"], True)

    def test_nan_and_garbage_values_defended(self):
        snap = _snap(gpu={
            42: model.GpuInfo(render_pct=float("nan"), decode_pct=None),  # type: ignore[arg-type]
        })
        feat = self.ext.extract(None, snap)[("process", "42")]
        self.assertEqual(feat["gpu_render_pct"], 0.0)
        self.assertEqual(feat["gpu_decode_pct"], 0.0)

    def test_no_context_vs_no_data(self):
        snap = _snap(procs={42: _proc(42), 43: _proc(43)}, gpu={
            42: model.GpuInfo(has_context=False),  # 有条目但无上下文
        })
        res = self.ext.extract(snap, snap)  # prev 非 None 也可用
        # 有条目：显式 has_gpu_context=False + 三个 0
        self.assertEqual(res[("process", "42")],
                         {"gpu_render_pct": 0.0, "gpu_decode_pct": 0.0,
                          "gpu_compute_pct": 0.0, "has_gpu_context": False})
        # 无条目（43 在 procs 但不在 gpu）：切片 absent，绝不给全 0
        self.assertNotIn(("process", "43"), res)

    def test_gpu_pid_not_in_procs_still_passed_through(self):
        # 语义选择：gpu 来自 drm fdinfo 独立采样，不按 procs 过滤
        snap = _snap(gpu={77: model.GpuInfo(render_pct=10.0, has_context=True)})
        feat = self.ext.extract(None, snap)[("process", "77")]
        self.assertEqual(feat["gpu_render_pct"], 10.0)

    def test_broken_gpu_records_error_without_raising(self):
        snap = _snap(gpu=[1, 2, 3])  # 无 items()
        res = self.ext.extract(None, snap)
        self.assertIn("unexpected error", _errors_of(res, "gpu")[0])


if __name__ == "__main__":
    unittest.main()
