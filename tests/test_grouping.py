# SPDX-License-Identifier: Apache-2.0
"""Grouping tests: tree aggregation, scope stop points, focus propagation, tolerance."""
from __future__ import annotations

import unittest

from wident import grouping, model

SCOPE_CG = ("user.slice/user-1000.slice/user@1000.service/app.slice/"
            "app-org.foo@1234.scope")
APP_SLICE_CG = "user.slice/user-1000.slice/user@1000.service/app.slice/app-bar@x.service"
PLAIN_CG = "user.slice/user-1000.slice/user@1000.service/background.service"
SYSTEM_CG = "/system.slice/sshd.service"


def P(pid, ppid, comm="p", cgroup="", **kw):
    return model.ProcSample(pid=pid, ppid=ppid, comm=comm, cgroup=cgroup, **kw)


def snap(procs, desktop=None):
    return model.Snapshot(ts=1.0, procs={p.pid: p for p in procs}, desktop=desktop)


def focused(app_id="org.foo", pids=(100,), fullscreen=True):
    return model.WindowInfo(app_id=app_id, wm_class="foo", fullscreen=fullscreen,
                            pids=list(pids))


class TestFindRepresentative(unittest.TestCase):
    def test_pid1_is_stop(self):
        procs = {1: P(1, 0, "systemd", "")}
        self.assertEqual(grouping.find_representative(1, procs), 1)

    def test_stops_at_scope_process(self):
        procs = {1: P(1, 0), 100: P(100, 1, cgroup=SCOPE_CG),
                 101: P(101, 100, cgroup=PLAIN_CG)}
        self.assertEqual(grouping.find_representative(101, procs), 100)
        self.assertEqual(grouping.find_representative(100, procs), 100)

    def test_app_slice_marker_stops(self):
        procs = {1: P(1, 0), 200: P(200, 1, cgroup=APP_SLICE_CG),
                 201: P(201, 200, cgroup=PLAIN_CG)}
        self.assertEqual(grouping.find_representative(201, procs), 200)

    def test_walks_to_pid1_when_no_scope(self):
        procs = {1: P(1, 0), 500: P(500, 1, cgroup=SYSTEM_CG)}
        self.assertEqual(grouping.find_representative(500, procs), 1)

    def test_missing_parent_breaks_chain(self):
        procs = {50: P(50, 999, cgroup=PLAIN_CG)}   # parent not in snapshot
        self.assertEqual(grouping.find_representative(50, procs), 50)

    def test_ppid_cycle_tolerated(self):
        procs = {7: P(7, 8), 8: P(8, 7)}
        rep = grouping.find_representative(7, procs)
        self.assertIn(rep, (7, 8))

    def test_self_parent_tolerated(self):
        procs = {9: P(9, 9)}
        self.assertEqual(grouping.find_representative(9, procs), 9)

    def test_empty_procs(self):
        self.assertEqual(grouping.find_representative(42, {}), 42)


class TestBuildAppUnits(unittest.TestCase):
    def test_empty_snapshot(self):
        self.assertEqual(grouping.build_app_units(snap([]), {}), [])

    def test_single_scope_process(self):
        s = snap([P(100, 1, cgroup=SCOPE_CG)])
        units = grouping.build_app_units(s, {})
        self.assertEqual(len(units), 1)
        self.assertEqual((units[0].rep_pid, units[0].key, units[0].members),
                         (100, "100", [100]))

    def test_tree_aggregates_to_scope_rep(self):
        s = snap([P(100, 1, cgroup=SCOPE_CG),
                  P(101, 100, cgroup=PLAIN_CG),
                  P(102, 100, cgroup=PLAIN_CG),
                  P(103, 102, cgroup=PLAIN_CG)])
        units = grouping.build_app_units(s, {})
        self.assertEqual(len(units), 1)
        u = units[0]
        self.assertEqual(u.rep_pid, 100)
        self.assertEqual(u.members, [100, 101, 102, 103])
        self.assertEqual(u.features["member_pids"], [100, 101, 102, 103])

    def test_nested_scope_boundary_splits_units(self):
        s = snap([P(200, 1, cgroup=SCOPE_CG),
                  P(201, 200, cgroup=APP_SLICE_CG)])
        units = grouping.build_app_units(s, {})
        self.assertEqual(sorted(u.rep_pid for u in units), [200, 201])
        by_rep = {u.rep_pid: u for u in units}
        self.assertEqual(by_rep[200].members, [200])
        self.assertEqual(by_rep[201].members, [201])

    def test_service_aggregates_to_pid1(self):
        s = snap([P(1, 0), P(500, 1, cgroup=SYSTEM_CG)])
        units = grouping.build_app_units(s, {})
        self.assertEqual([u.members for u in units], [[1, 500]])

    def test_focus_app_id_used_as_key(self):
        s = snap([P(100, 1, cgroup=SCOPE_CG)], focused(app_id="org.foo", pids=[100]))
        u = grouping.build_app_units(s, {})[0]
        self.assertEqual((u.key, u.display), ("org.foo", "org.foo"))

    def test_unfocused_key_is_rep_pid_string(self):
        s = snap([P(100, 1, cgroup=SCOPE_CG)])
        u = grouping.build_app_units(s, {})[0]
        self.assertEqual((u.key, u.display), ("100", "p"))

    def test_focus_not_covering_rep_keeps_pid_key(self):
        s = snap([P(100, 1, cgroup=SCOPE_CG), P(101, 100, cgroup=PLAIN_CG)],
                 focused(app_id="org.foo", pids=[101]))
        u = grouping.build_app_units(s, {})[0]
        self.assertEqual(u.key, "100")   # rep 100 not in focus pids

    def test_worker_children_ratio(self):
        s = snap([P(100, 1, cgroup=SCOPE_CG),
                  P(101, 100, cgroup=PLAIN_CG),
                  P(102, 100, cgroup=PLAIN_CG),
                  P(103, 100, cgroup=PLAIN_CG)],
                 focused(pids=[100]))
        u = grouping.build_app_units(s, {})[0]
        self.assertAlmostEqual(u.features["worker_children_ratio"], 0.75)

    def test_worker_ratio_without_desktop(self):
        s = snap([P(100, 1, cgroup=SCOPE_CG), P(101, 100, cgroup=PLAIN_CG)])
        u = grouping.build_app_units(s, {})[0]
        self.assertAlmostEqual(u.features["worker_children_ratio"], 1.0)

    def test_numeric_sums(self):
        feats = {("process", "100"): {"cpu_util": 0.25, "gpu_render_pct": 55.0,
                                      "gpu_decode_pct": 5.0},
                 ("process", "101"): {"cpu_util": 0.5, "gpu_render_pct": 10.0},
                 ("process", "102"): {"cpu_util": "junk"}}   # non-numeric ignored
        s = snap([P(100, 1, cgroup=SCOPE_CG), P(101, 100, cgroup=PLAIN_CG),
                  P(102, 100, cgroup=PLAIN_CG)])
        u = grouping.build_app_units(s, feats)[0]
        self.assertAlmostEqual(u.features["app_cpu_util"], 0.75)
        self.assertAlmostEqual(u.features["app_gpu_render_pct"], 65.0)
        self.assertAlmostEqual(u.features["app_gpu_decode_pct"], 5.0)
        self.assertAlmostEqual(u.features["app_gpu_compute_pct"], 0.0)

    def test_identity_bool_propagation_any_true(self):
        feats = {("process", "101"): {"is_steam_game": True, "is_vm": False}}
        s = snap([P(100, 1, cgroup=SCOPE_CG), P(101, 100, cgroup=PLAIN_CG)])
        u = grouping.build_app_units(s, feats)[0]
        self.assertIs(u.features["is_steam_game"], True)
        self.assertIs(u.features["is_vm"], False)
        self.assertIs(u.features["is_inference_engine"], False)

    def test_missing_slices_tolerated(self):
        s = snap([P(100, 1, cgroup=SCOPE_CG), P(101, 100, cgroup=PLAIN_CG)])
        u = grouping.build_app_units(s, {("process", "100"): "not-a-dict",
                                         ("bad", 100): {}})[0]
        self.assertAlmostEqual(u.features["app_cpu_util"], 0.0)
        self.assertIs(u.features["is_steam_game"], False)

    def test_app_feature_slices_keys(self):
        s = snap([P(100, 1, cgroup=SCOPE_CG)], focused(pids=[100]))
        slices = grouping.app_feature_slices(grouping.build_app_units(s, {}))
        self.assertIn(("app", "org.foo"), slices)
        self.assertIn("member_pids", slices[("app", "org.foo")])


if __name__ == "__main__":
    unittest.main()
