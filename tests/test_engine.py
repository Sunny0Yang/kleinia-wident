# SPDX-License-Identifier: Apache-2.0
"""Engine tests: predicates (all ops, absent semantics), priority/first-match,
rule loading & WIDENT_RULES_DIR replacement, bad-rule errors, unknown abstain,
frame pipeline, and the inspect entry points."""
from __future__ import annotations

import io
import json
import os
import pathlib
import tempfile
import unittest
from contextlib import redirect_stdout, redirect_stderr
from types import SimpleNamespace
from unittest import mock

from wident import cli, engine, model, taxonomy

ROOT = pathlib.Path(__file__).resolve().parent.parent


class FakeExtractor:
    """Contract-shaped fake: fixed slices, optional error side-channel/crash."""

    name = "fake"

    def __init__(self, slices=None, error=None, crash=False):
        self.slices = dict(slices or {})
        self.error = error
        self.crash = crash

    def extract(self, prev, snap):
        if self.crash:
            raise RuntimeError("boom")
        out = dict(self.slices)
        if self.error:
            out["_errors"] = {"fake": [self.error]}
        return out


def write_rules(dirpath, *rules, name="r.json"):
    dirpath = pathlib.Path(dirpath)
    dirpath.mkdir(parents=True, exist_ok=True)
    (dirpath / name).write_text(json.dumps({"rules": list(rules)}), encoding="utf-8")


def one_snap(**kw):
    procs = kw.pop("procs", {42: model.ProcSample(pid=42, ppid=1, comm="demo")})
    return model.Snapshot(ts=10.0, procs=procs, **kw)


class TestPredicates(unittest.TestCase):
    F = {"num": 5, "s": "abc", "lst": ["a", "b"], "b": True, "f": 1.5,
         "strnum": "high"}

    def check(self, cases):
        for pred, expected in cases:
            with self.subTest(pred=pred):
                self.assertIs(engine.eval_predicate(self.F, tuple(pred)), expected)

    def test_ops(self):
        self.check([
            (["num", "==", 5], True), (["num", "==", 6], False),
            (["num", "!=", 5], False), (["num", "!=", 6], True),
            (["num", "<", 6], True), (["num", "<", 5], False),
            (["num", "<=", 5], True), (["num", ">", 5], False),
            (["num", ">=", 5], True),
            (["s", "contains", "b"], True), (["s", "contains", "z"], False),
            (["lst", "contains", "a"], True), (["lst", "contains", "z"], False),
            (["lst", "contains", 1], False),      # unhashable-safe miss
            (["s", "in", ["abc", "x"]], True), (["s", "in", ["x"]], False),
            (["s", "in", "abc"], False),          # value must be a container
            (["b", "==", True], True), (["f", "<", 2], True),
        ])

    def test_two_element_equality_shorthand(self):
        # binary shorthand: ["is_steam_game", true] == ["==", true]
        self.assertIs(engine.eval_predicate(self.F, ("b", True)), True)
        self.assertIs(engine.eval_predicate(self.F, ("b", False)), False)
        self.assertIs(engine.eval_predicate({}, ("b", True)), False)
        rule = engine.parse_rule(
            {"id": "sh", "priority": 1, "subject": "process", "archetype": "game",
             "confidence": 0.5, "all": [["num", 5]]}, 0, "t")
        self.assertTrue(engine.rule_matches(rule, self.F))
        # ["x", "absent"] stays the op form, not equality with "absent"
        self.assertIs(engine.eval_predicate({}, ("x", "absent")), True)

    def test_missing_feature_is_false_for_value_ops(self):
        for pred in (["missing", "==", 1], ["missing", "!=", 1], ["missing", "<", 5],
                     ["missing", ">=", 0], ["missing", "contains", "x"],
                     ["missing", "in", [1]]):
            self.assertIs(engine.eval_predicate({}, tuple(pred)), False)

    def test_absent_and_present(self):
        self.assertIs(engine.eval_predicate({}, ("missing", "absent")), True)
        self.assertIs(engine.eval_predicate({}, ("missing", "present")), False)
        self.assertIs(engine.eval_predicate(self.F, ("num", "absent")), False)
        self.assertIs(engine.eval_predicate(self.F, ("num", "present")), True)
        # explicit None counts as absent
        self.assertIs(engine.eval_predicate({"n": None}, ("n", "absent")), True)

    def test_numeric_defense(self):
        self.assertIs(engine.eval_predicate(self.F, ("strnum", "<", 3)), False)
        self.assertIs(engine.eval_predicate(self.F, ("num", "<", "x")), False)
        self.assertIs(engine.eval_predicate(self.F, ("lst", ">", 0)), False)


class TestRuleLoading(unittest.TestCase):
    def test_default_rules_load_and_cover_taxonomy(self):
        rules = engine.load_rules({})
        self.assertGreaterEqual(len(rules), 20)
        covered = {r.archetype for r in rules}
        self.assertEqual(covered, set(taxonomy.ARCHETYPES) - {"unknown"})
        self.assertTrue(all(r.note for r in rules))
        self.assertTrue(all(r.subject in ("process", "app") for r in rules))

    def test_priority_sort_stable_on_load_order(self):
        rules = [
            engine.parse_rule({"id": "late", "priority": 50, "subject": "process",
                               "archetype": "game", "confidence": 0.5,
                               "all": [["is_steam_game", True]]}, 1, "t"),
            engine.parse_rule({"id": "early", "priority": 50, "subject": "process",
                               "archetype": "vm", "confidence": 0.5,
                               "all": [["is_steam_game", True]]}, 0, "t"),
            engine.parse_rule({"id": "top", "priority": 90, "subject": "process",
                               "archetype": "vm", "confidence": 0.5,
                               "all": [["is_steam_game", True]]}, 2, "t"),
        ]
        ordered = [r.id for r in engine.sorted_for_eval(rules)]
        self.assertEqual(ordered, ["top", "early", "late"])

    def test_filename_order_merges(self):
        with tempfile.TemporaryDirectory() as d:
            write_rules(d, {"id": "b", "priority": 10, "subject": "process",
                            "archetype": "vm", "confidence": 0.5,
                            "all": [["x", "present"]]}, name="b.json")
            write_rules(d, {"id": "a", "priority": 10, "subject": "process",
                            "archetype": "game", "confidence": 0.5,
                            "all": [["x", "present"]]}, name="a.json")
            rules = engine.load_rules_dir(d)
            self.assertEqual([r.id for r in rules if r.priority == 10],
                             ["a", "b"])

    def test_wident_rules_dir_replaces_defaults(self):
        with tempfile.TemporaryDirectory() as d:
            write_rules(d, {"id": "only", "priority": 1, "subject": "process",
                            "archetype": "service", "confidence": 0.4,
                            "all": [["unit_kind", "==", "service"]]})
            rules = engine.load_rules({"WIDENT_RULES_DIR": d})
            self.assertEqual([r.id for r in rules], ["only"])

    def test_wident_rules_dir_via_environ(self):
        with tempfile.TemporaryDirectory() as d:
            write_rules(d, {"id": "env", "priority": 1, "subject": "process",
                            "archetype": "service", "confidence": 0.4,
                            "all": []})
            with mock.patch.dict(os.environ, {"WIDENT_RULES_DIR": d}):
                self.assertEqual([r.id for r in engine.load_rules()], ["env"])

    def test_missing_rules_dir_is_error(self):
        with self.assertRaises(engine.RuleError):
            engine.load_rules({"WIDENT_RULES_DIR": "/nonexistent/rules-dir"})

    def test_empty_rules_dir_is_error(self):
        with tempfile.TemporaryDirectory() as d:
            with self.assertRaises(engine.RuleError):
                engine.load_rules({"WIDENT_RULES_DIR": d})

    def test_bad_rules_report_clear_errors(self):
        base = {"id": "r", "priority": 1, "subject": "process", "confidence": 0.5}
        bad = [
            {**base, "archetype": "not-a-thing", "all": []},
            {**base, "archetype": "game", "all": [["x", "~~", 1]]},
            {**base, "archetype": "game", "all": [["x", ">"]]},
            {**base, "archetype": "game", "all": [["x", "absent", 1]]},
            {**base, "archetype": "game", "all": [["x", "=="]]},
            {**base, "archetype": "game", "all": ["x"]},
            {**base, "archetype": "game", "all": [["_errors", "present"]]},
            {**base, "archetype": "unknown", "all": []},
            {**base, "archetype": "game", "all": [], "subject": "daemon"},
            {**base, "archetype": "game", "all": [], "confidence": 2.0},
            {**base, "archetype": "game", "all": [], "priority": "high"},
            {"archetype": "game", "all": []},                       # no id
            "not-a-dict",
        ]
        for raw in bad:
            with self.subTest(raw=raw):
                with self.assertRaises(engine.RuleError):
                    engine.parse_rule(raw, 0, "t.json")

    def test_bad_json_file_is_error(self):
        with tempfile.TemporaryDirectory() as d:
            pathlib.Path(d, "broken.json").write_text("{not json", encoding="utf-8")
            with self.assertRaises(engine.RuleError):
                engine.load_rules_dir(d)

    def test_wrong_toplevel_shape_is_error(self):
        with tempfile.TemporaryDirectory() as d:
            pathlib.Path(d, "bad.json").write_text('{"rules": 5}', encoding="utf-8")
            with self.assertRaises(engine.RuleError):
                engine.load_rules_dir(d)


class TestEvaluation(unittest.TestCase):
    def rule(self, **kw):
        raw = {"id": kw.pop("id", "r"), "priority": kw.pop("priority", 50),
               "subject": kw.pop("subject", "process"),
               "archetype": kw.pop("archetype", "game"),
               "confidence": kw.pop("confidence", 0.9)}
        raw.update(kw)
        return engine.parse_rule(raw, 0, "t.json")

    def test_first_match_by_priority(self):
        rules = [self.rule(id="low", priority=10, archetype="interactive_app",
                           all=[["is_steam_game", True]]),
                 self.rule(id="high", priority=80, archetype="vm",
                           all=[["is_steam_game", True]])]
        rec = engine.decide_subject(rules, "process", "1", "p",
                                    {"is_steam_game": True}, 1.0)
        self.assertEqual(rec.matched_rule, "high")
        self.assertEqual(rec.archetype, "vm")
        self.assertFalse(rec.abstain)

    def test_equal_priority_load_order_wins(self):
        rules = [self.rule(id="first", priority=50, archetype="vm",
                           all=[["x", "==", 1]]),
                 self.rule(id="second", priority=50, archetype="game",
                           all=[["x", "==", 1]])]
        rec = engine.decide_subject(rules, "process", "1", "p", {"x": 1}, 1.0)
        self.assertEqual(rec.matched_rule, "first")

    def test_unknown_abstains(self):
        rules = [self.rule(all=[["x", "==", 1]])]
        rec = engine.decide_subject(rules, "process", "1", "p", {"x": 2}, 1.0)
        self.assertEqual(rec.archetype, "unknown")
        self.assertTrue(rec.abstain)
        self.assertEqual(rec.reason, "no rule matched")
        self.assertEqual(rec.matched_rule, "")

    def test_all_any_none_combinators(self):
        feats = {"a": 1, "b": 2}
        r_and = self.rule(id="and", all=[["a", "==", 1], ["b", "==", 2]])
        r_bad_and = self.rule(id="badand", all=[["a", "==", 1], ["b", "==", 3]])
        r_any = self.rule(id="any", any=[["a", "==", 9], ["b", "==", 2]])
        r_bad_any = self.rule(id="badany", any=[["a", "==", 9], ["b", "==", 9]])
        r_none = self.rule(id="none", none=[["a", "==", 9]])
        r_bad_none = self.rule(id="badnone", none=[["a", "==", 1]])
        self.assertTrue(engine.rule_matches(r_and, feats))
        self.assertFalse(engine.rule_matches(r_bad_and, feats))
        self.assertTrue(engine.rule_matches(r_any, feats))
        self.assertFalse(engine.rule_matches(r_bad_any, feats))
        self.assertTrue(engine.rule_matches(r_none, feats))
        self.assertFalse(engine.rule_matches(r_bad_none, feats))

    def test_features_snapshot_only_referenced(self):
        rules = [self.rule(id="ref", all=[["cpu_util", ">", 0.1]])]
        feats = {"cpu_util": 0.5, "exe_name": "x", "unrelated": 42}
        rec = engine.decide_subject(rules, "process", "1", "p", feats, 1.0)
        self.assertEqual(rec.features, {"cpu_util": 0.5})

    def test_subject_kind_isolation(self):
        rules = [self.rule(subject="app", archetype="game",
                           all=[["is_steam_game", True]])]
        rec = engine.decide_subject(rules, "process", "1", "p",
                                    {"is_steam_game": True}, 1.0)
        self.assertTrue(rec.abstain)          # app rule never hits a process


class TestFramePipeline(unittest.TestCase):
    def test_decide_frame_covers_process_and_app(self):
        ext = FakeExtractor(slices={
            ("process", "100"): {"has_focus": True, "cpu_util": 0.3},
        })
        snap = one_snap(procs={100: model.ProcSample(pid=100, ppid=1, comm="ed",
                                                     cgroup="app-x.scope"),
                               1: model.ProcSample(pid=1, ppid=0, comm="init")},
                        desktop=model.WindowInfo(app_id="ed", wm_class="ed",
                                                 fullscreen=False, pids=[100]))
        rules = [engine.parse_rule({"id": "ia", "priority": 10, "subject": "process",
                                    "archetype": "interactive_app", "confidence": 0.6,
                                    "all": [["has_focus", True]]}, 0, "t")]
        records, errors = engine.decide_frame(None, snap, [ext], rules)
        self.assertEqual(errors, {})
        kinds = {(r.subject_kind, r.subject_key): r for r in records}
        self.assertIn(("process", "100"), kinds)
        self.assertIn(("app", "ed"), kinds)
        self.assertEqual(kinds[("process", "100")].archetype, "interactive_app")

    def test_merge_first_writer_wins_and_errors_summarized(self):
        e1 = FakeExtractor(slices={("process", "1"): {"a": 1, "b": 1}})
        e2 = FakeExtractor(slices={("process", "1"): {"a": 2, "c": 2}},
                           error="oops")
        merged, errors = engine.merge_extractors([e1, e2], None, one_snap())
        self.assertEqual(merged[("process", "1")], {"a": 1, "b": 1, "c": 2})
        self.assertEqual(errors, {"fake": ["oops"]})

    def test_crashing_extractor_recorded_not_raised(self):
        e = FakeExtractor(crash=True)
        merged, errors = engine.merge_extractors([e], None, one_snap())
        self.assertEqual(merged, {})
        self.assertIn("boom", errors["fake"][0])

    def test_system_level_slice_merged_not_decided(self):
        # e.g. psi extractor emits ("system", "") slices (system-level psi)
        e = FakeExtractor(slices={("system", ""): {"psi_cpu10": 5.0},
                                  ("process", "42"): {"psi_cpu10": 5.0}})
        merged, errors = engine.merge_extractors([e], None, one_snap())
        self.assertEqual(errors, {})
        self.assertIn(("system", ""), merged)

        def rule(**kw):
            raw = {"id": "sysrule", "priority": 1, "subject": "process",
                   "archetype": "service", "confidence": 0.5,
                   "all": [["psi_cpu10", ">", 1]]}
            raw.update(kw)
            return engine.parse_rule(raw, 0, "t")

        records, _ = engine.decide_frame(None, one_snap(), [e], [rule()])
        kinds = {r.subject_kind for r in records}
        self.assertEqual(kinds, {"process", "app"})   # system never decided

    def test_run_frames_uses_prev_for_diff(self):
        class CpuExt:
            name = "cpu"

            def extract(self, prev, snap):
                p = prev.procs.get(42) if prev else None
                s = snap.procs[42]
                if p is None or snap.ts - prev.ts <= 0:
                    return {}
                util = (s.utime_ms - p.utime_ms) / 1000.0 / (snap.ts - prev.ts)
                return {("process", "42"): {"cpu_util": util}}

        rules = [engine.parse_rule({"id": "busy", "priority": 10, "subject": "process",
                                    "archetype": "batch_compute", "confidence": 0.5,
                                    "all": [["cpu_util", ">", 0.05]]}, 0, "t")]
        f1 = one_snap()
        f1.procs[42].utime_ms = 100
        f2 = one_snap()
        f2.ts = 11.0
        f2.procs[42].utime_ms = 200
        per_frame = engine.run_frames([f1, f2], [CpuExt()], rules)
        self.assertEqual(len(per_frame), 2)
        self.assertEqual(per_frame[0][0].archetype, "unknown")   # no diff on frame 1
        self.assertEqual(per_frame[1][0].archetype, "batch_compute")

    def test_discover_extractors_tolerant(self):
        found, notes = engine.discover_extractors()
        self.assertIsInstance(found, list)
        self.assertIsInstance(notes, list)


class TestRunInspect(unittest.TestCase):
    def make_fixture(self, d):
        f = one_snap()
        f.procs[42].comm = "demo"
        frames = [f.to_dict()]
        f2 = one_snap()
        f2.ts = 11.0
        f2.procs[42].utime_ms = 100
        frames.append(f2.to_dict())
        pathlib.Path(d).mkdir(parents=True, exist_ok=True)
        pathlib.Path(d, "frames.json").write_text(json.dumps(frames), encoding="utf-8")

    def test_fixture_json_output(self):
        with tempfile.TemporaryDirectory() as d:
            self.make_fixture(d)
            args = SimpleNamespace(source="fixture", path=d, json=True)
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                rc = engine.run_inspect(args)
            self.assertEqual(rc, 0)
            payload = json.loads(out.getvalue())
            self.assertTrue(any(r["subject_key"] == "42" for r in payload))

    def test_fixture_table_output(self):
        with tempfile.TemporaryDirectory() as d:
            self.make_fixture(d)
            args = SimpleNamespace(source="fixture", path=d, json=False)
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                rc = engine.run_inspect(args)
            self.assertEqual(rc, 0)
            self.assertIn("SUBJECT", out.getvalue())
            self.assertIn("ARCHETYPE", out.getvalue())

    def test_missing_path_errors(self):
        args = SimpleNamespace(source="fixture", path=None, json=True)
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = engine.run_inspect(args)
        self.assertEqual(rc, 2)
        self.assertIn("--path", err.getvalue())

    def test_live_unavailable(self):
        try:
            from wident.sources import live  # noqa: F401
            self.skipTest("wident.sources.live exists (P1 landed); skip unavailable-path")
        except ImportError:
            pass
        args = SimpleNamespace(source="live", path=None, json=True)
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = engine.run_inspect(args)
        self.assertEqual(rc, 2)
        self.assertIn("source unavailable", err.getvalue())

    def test_cli_main_dispatch(self):
        with tempfile.TemporaryDirectory() as d:
            self.make_fixture(d)
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                rc = cli.main(["inspect", "--source", "fixture", "--path", d, "--json"])
            self.assertEqual(rc, 0)

    def test_cli_watch_stub(self):
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            self.assertEqual(cli.main(["watch"]), 2)


if __name__ == "__main__":
    unittest.main()
