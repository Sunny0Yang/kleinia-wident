# SPDX-License-Identifier: Apache-2.0
"""proc_identity / proc_behavior / psi 提取器测试：合成快照直接喂入，
逐特征断言（顺序差分、除零、缺字段容错、_errors 通路）。"""
import unittest

from wident import model
from wident.extractors.proc_behavior import ProcBehaviorExtractor
from wident.extractors.proc_identity import ProcIdentityExtractor
from wident.extractors.psi import PsiExtractor

MB = 1024 * 1024


def _proc(pid, ppid=1, comm="p", exe="", cmdline=None, environ=None, cgroup="",
          utime=0, stime=0, read=0, write=0, rchar=0, wchar=0,
          majflt=0, sched=0):
    return model.ProcSample(
        pid=pid, ppid=ppid, comm=comm, exe=exe, cmdline=cmdline if cmdline is not None else [],
        environ=environ or {}, cgroup=cgroup, utime_ms=utime, stime_ms=stime,
        read_bytes=read, write_bytes=write, rchar=rchar, wchar=wchar,
        major_faults=majflt, sched_timeslices=sched)


def _snap(ts=1.0, procs=None, psi=None, agents=None):
    return model.Snapshot(ts=ts, procs=procs or {}, psi=psi,
                          agents=agents or [])


class _BrokenProc:
    """指定属性读取即抛异常的伪 ProcSample（验证 _errors 通路）。"""

    def __init__(self, pid=99, break_on="exe"):
        self._break_on = break_on
        self.pid = pid
        self.ppid = 1
        self.comm = "broken"
        self.exe = "/bin/broken"
        self.cmdline = []
        self.environ = {}
        self.cgroup = ""
        self.state = "S"
        self.utime_ms = self.stime_ms = 0
        self.read_bytes = self.write_bytes = 0
        self.rchar = self.wchar = 0
        self.major_faults = 0
        self.nthreads = 1
        self.sched_timeslices = 0

    def __getattribute__(self, name):
        if name == object.__getattribute__(self, "_break_on"):
            raise RuntimeError("boom")
        return object.__getattribute__(self, name)


class TestProcIdentity(unittest.TestCase):
    def setUp(self):
        self.ext = ProcIdentityExtractor()

    def _features(self, snap, pid):
        return self.ext.extract(None, snap)[("process", str(pid))]

    def test_empty_snapshot(self):
        self.assertEqual(self.ext.extract(None, _snap()), {})

    def test_exe_name_and_path(self):
        snap = _snap(procs={10: _proc(10, comm="demo", exe="/usr/bin/demo")})
        feats = self._features(snap, 10)
        self.assertEqual(feats["exe_name"], "demo")
        self.assertEqual(feats["exe_path"], "/usr/bin/demo")
        # exe 不可得（内核线程/权限）退回 comm
        snap2 = _snap(procs={11: _proc(11, comm="kworker/0:1", exe="")})
        self.assertEqual(self._features(snap2, 11)["exe_name"], "kworker/0:1")

    def test_env_markers(self):
        snap = _snap(procs={12: _proc(12, environ={
            "SteamAppId": "730", "FLATPAK_ID": "com.demo", "PATH": "/usr/bin"})})
        markers = self._features(snap, 12)["env_markers"]
        self.assertIn("steam_appid", markers)
        self.assertIn("flatpak", markers)
        self.assertNotIn("container", markers)     # 未在白名单/未出现

    def test_is_steam_game_self_and_ancestor(self):
        procs = {
            50: _proc(50, ppid=1, environ={"SteamAppId": "730"}),   # steam 主进程
            100: _proc(100, ppid=50),
            200: _proc(200, ppid=100),                              # 深层子进程
            300: _proc(300, ppid=1),
        }
        snap = _snap(procs=procs)
        self.assertTrue(self._features(snap, 50)["is_steam_game"])   # 自身
        self.assertTrue(self._features(snap, 200)["is_steam_game"])  # 祖先链
        self.assertFalse(self._features(snap, 300)["is_steam_game"])

    def test_is_steam_game_cycle_safe(self):
        procs = {1: _proc(1, ppid=2), 2: _proc(2, ppid=1)}          # ppid 环
        feats = self.ext.extract(None, _snap(procs=procs))
        self.assertFalse(feats[("process", "1")]["is_steam_game"])

    def test_unit_kind_branches(self):
        cases = {
            "/system.slice/systemd-resolved.service": "service",
            "/user.slice/user-1000.slice/user@1000.service/app.slice/x.service": "user_app",
            "/user.slice/user-1000.slice/user@1000.service/session-2.scope": "user_app",
            "/user.slice/user-1000.slice/user@1000.service/user.slice/pipewire.service": "user_bg",
            "/": "unknown",
            "": "unknown",
        }
        for i, (cgroup, expected) in enumerate(cases.items()):
            snap = _snap(procs={1000 + i: _proc(1000 + i, cgroup=cgroup)})
            feats = self._features(snap, 1000 + i)
            self.assertEqual(feats["unit_kind"], expected, cgroup)
            self.assertEqual(feats["cgroup_path"], cgroup)

    def test_is_build_tool(self):
        cases = {"/usr/bin/gcc": True, "/usr/bin/make": True,
                 "/usr/local/bin/ninja": True, "/usr/bin/rustc": True,
                 "/usr/bin/mold": True, "/usr/bin/vim": False}
        for i, (exe, expected) in enumerate(cases.items()):
            snap = _snap(procs={2000 + i: _proc(2000 + i, exe=exe)})
            self.assertEqual(self._features(snap, 2000 + i)["is_build_tool"],
                             expected, exe)
        # exe 缺失时用 comm 判断
        snap = _snap(procs={2100: _proc(2100, comm="make", exe="")})
        self.assertTrue(self._features(snap, 2100)["is_build_tool"])

    def test_is_vm(self):
        cases = {"qemu-system-x86_64": True, "qemu-ga": True, "kvm": True,
                 "kvm-worker": True, "firefox": False}
        for i, (name, expected) in enumerate(cases.items()):
            snap = _snap(procs={2200 + i: _proc(2200 + i, comm=name,
                                                exe=f"/usr/bin/{name}")})
            self.assertEqual(self._features(snap, 2200 + i)["is_vm"], expected, name)

    def test_is_container_runtime(self):
        snap = _snap(procs={2300: _proc(2300, comm="dockerd",
                                        exe="/usr/bin/dockerd"),
                            2301: _proc(2301, comm="crun", exe="/usr/bin/crun"),
                            2302: _proc(2302, comm="bash", exe="/bin/bash")})
        out = self.ext.extract(None, snap)
        self.assertTrue(out[("process", "2300")]["is_container_runtime"])
        self.assertTrue(out[("process", "2301")]["is_container_runtime"])
        self.assertFalse(out[("process", "2302")]["is_container_runtime"])

    def test_is_inference_engine(self):
        snap = _snap(procs={
            2400: _proc(2400, comm="ollama", exe="/usr/local/bin/ollama"),
            2401: _proc(2401, comm="python3", exe="/usr/bin/python3",
                        cmdline=["/usr/bin/python3", "-m",
                                 "llama.cpp.server"]),
            2402: _proc(2402, comm="python3", exe="/usr/bin/python3",
                        cmdline=["/usr/bin/python3", "train.py"]),
        })
        out = self.ext.extract(None, snap)
        self.assertTrue(out[("process", "2400")]["is_inference_engine"])
        self.assertTrue(out[("process", "2401")]["is_inference_engine"])  # cmdline 线索
        self.assertFalse(out[("process", "2402")]["is_inference_engine"])

    def test_is_agent_sys(self):
        snap = _snap(procs={2500: _proc(2500), 2501: _proc(2501), 2502: _proc(2502)},
                     agents=[model.AgentInfo(name="agentd", cls="sys", pids=[2500, 2501]),
                             model.AgentInfo(name="editor", cls="app", pids=[2502])])
        out = self.ext.extract(None, snap)
        self.assertTrue(out[("process", "2500")]["is_agent_sys"])
        self.assertTrue(out[("process", "2501")]["is_agent_sys"])
        self.assertFalse(out[("process", "2502")]["is_agent_sys"])

    def test_broken_proc_goes_to_errors(self):
        snap = _snap(procs={99: _BrokenProc(), 2600: _proc(2600, comm="ok")})
        out = self.ext.extract(None, snap)
        self.assertIn("_errors", out)
        self.assertIn("proc_identity", out["_errors"])
        self.assertTrue(any("99" in msg for msg in out["_errors"]["proc_identity"]))
        self.assertIn(("process", "2600"), out)     # 其它进程不受影响

    def test_prev_irrelevant(self):
        snap = _snap(procs={2700: _proc(2700, exe="/usr/bin/gcc")})
        self.assertEqual(self.ext.extract(_snap(ts=0.0), snap),
                         self.ext.extract(None, snap))


class TestProcBehavior(unittest.TestCase):
    def setUp(self):
        self.ext = ProcBehaviorExtractor()

    def test_first_frame_returns_empty(self):
        snap = _snap(ts=1.0, procs={10: _proc(10, utime=100)})
        self.assertEqual(self.ext.extract(None, snap), {})

    def test_exact_deltas(self):
        prev = _snap(ts=10.0, procs={20: _proc(
            20, utime=1000, stime=500, read=1 * MB, rchar=2 * MB,
            majflt=5, sched=100)})
        cur = _snap(ts=11.0, procs={20: _proc(
            20, utime=2500, stime=700, read=41 * MB, rchar=44 * MB,
            majflt=10, sched=220)})
        out = self.ext.extract(prev, cur)
        feats = out[("process", "20")]
        # Δutime+Δstime = 1700ms，dt=1s → 1.7 核
        self.assertAlmostEqual(feats["cpu_util"], 1.7, places=12)
        self.assertEqual(feats["cores_saturated"], 1)
        self.assertAlmostEqual(feats["io_read_mb_s"], 40.0, places=12)
        self.assertAlmostEqual(feats["io_write_mb_s"], 0.0, places=12)
        # 物理读 40MB / 逻辑读 42MB
        self.assertAlmostEqual(feats["io_sequential_frac"], 40 / 42, places=12)
        self.assertAlmostEqual(feats["major_faults_s"], 5.0, places=12)
        self.assertAlmostEqual(feats["wakeup_hz"], 120.0, places=12)

    def test_dt_fractional(self):
        prev = _snap(ts=5.0, procs={21: _proc(21, utime=0, stime=0)})
        cur = _snap(ts=5.5, procs={21: _proc(21, utime=500, stime=0)})
        feats = self.ext.extract(prev, cur)[("process", "21")]
        self.assertAlmostEqual(feats["cpu_util"], 1.0, places=12)

    def test_cores_saturated_floor(self):
        prev = _snap(ts=0.0, procs={22: _proc(22, utime=0)})
        cur = _snap(ts=1.0, procs={22: _proc(22, utime=2000, stime=0)})
        feats = self.ext.extract(prev, cur)[("process", "22")]
        self.assertAlmostEqual(feats["cpu_util"], 2.0, places=12)
        self.assertEqual(feats["cores_saturated"], 2)

    def test_sequential_frac_clamped(self):
        prev = _snap(ts=0.0, procs={23: _proc(23, utime=0)})
        cur = _snap(ts=1.0, procs={23: _proc(23, utime=10, read=10, rchar=4)})
        feats = self.ext.extract(prev, cur)[("process", "23")]
        self.assertEqual(feats["io_sequential_frac"], 1.0)

    def test_zero_io_no_division_error(self):
        prev = _snap(ts=0.0, procs={24: _proc(24, utime=0)})
        cur = _snap(ts=1.0, procs={24: _proc(24, utime=100)})
        feats = self.ext.extract(prev, cur)[("process", "24")]
        self.assertEqual(feats["io_sequential_frac"], 0.0)
        self.assertEqual(feats["io_read_mb_s"], 0.0)
        self.assertEqual(feats["io_write_mb_s"], 0.0)

    def test_new_pid_and_vanished_pid(self):
        prev = _snap(ts=0.0, procs={30: _proc(30, utime=100)})
        cur = _snap(ts=1.0, procs={30: _proc(30, utime=200),
                                   31: _proc(31, utime=50)})   # 31 是新进程
        out = self.ext.extract(prev, cur)
        self.assertIn(("process", "30"), out)
        self.assertNotIn(("process", "31"), out)

    def test_counter_rollback_skips_pid(self):
        # pid 复用导致计数器回卷 → 跳过且不算错误
        prev = _snap(ts=0.0, procs={32: _proc(32, utime=9000)})
        cur = _snap(ts=1.0, procs={32: _proc(32, utime=10)})
        out = self.ext.extract(prev, cur)
        self.assertNotIn(("process", "32"), out)
        self.assertNotIn("_errors", out)

    def test_zero_dt_reports_error(self):
        snap = _snap(ts=3.0, procs={33: _proc(33, utime=1)})
        out = self.ext.extract(_snap(ts=3.0, procs={33: _proc(33)}), snap)
        self.assertIn("_errors", out)
        self.assertIn("proc_behavior", out["_errors"])

    def test_empty_procs(self):
        self.assertEqual(self.ext.extract(_snap(ts=0.0), _snap(ts=1.0)), {})

    def test_broken_proc_goes_to_errors(self):
        prev = _snap(ts=0.0, procs={99: _BrokenProc(break_on="utime_ms"), 34: _proc(34)})
        cur = _snap(ts=1.0, procs={99: _BrokenProc(break_on="utime_ms"),
                                   34: _proc(34, utime=50)})
        out = self.ext.extract(prev, cur)
        self.assertIn(("process", "34"), out)
        self.assertIn("proc_behavior", out["_errors"])

    def test_missing_optional_snapshot_fields(self):
        # 缺 procs/gpu/... 键的帧：from_dict 给默认值，提取器不崩
        snap = model.Snapshot.from_dict({"ts": 2.0})
        out = self.ext.extract(model.Snapshot.from_dict({"ts": 1.0}), snap)
        self.assertEqual(out, {})


class _BrokenPsi:
    @property
    def cpu10(self):
        raise RuntimeError("boom")

    mem10 = 1.0
    io10 = 1.0


class TestPsi(unittest.TestCase):
    def setUp(self):
        self.ext = PsiExtractor()

    def test_values(self):
        snap = _snap(psi=model.PsiSnapshot(cpu10=3.5, mem10=4.5, io10=5.5))
        out = self.ext.extract(None, snap)
        self.assertEqual(out[("system", "")],
                         {"psi_cpu10": 3.5, "psi_mem10": 4.5, "psi_io10": 5.5})

    def test_psi_absent(self):
        self.assertEqual(self.ext.extract(None, _snap(psi=None)), {})

    def test_broken_psi_goes_to_errors(self):
        out = self.ext.extract(None, _snap(psi=_BrokenPsi()))
        self.assertIn("_errors", out)
        self.assertIn("psi", out["_errors"])


if __name__ == "__main__":
    unittest.main()
