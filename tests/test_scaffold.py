# SPDX-License-Identifier: Apache-2.0
"""骨架自检：契约文件可加载、原型集合法、规则 JSON 合法、模型可 JSON 往返。"""
import json
import pathlib
import unittest

from wident import model, taxonomy

ROOT = pathlib.Path(__file__).resolve().parent.parent


class TestScaffold(unittest.TestCase):
    def test_taxonomy_closed_set(self):
        self.assertIn("unknown", taxonomy.ARCHETYPES)
        self.assertEqual(len(taxonomy.ARCHETYPES), len(set(taxonomy.ARCHETYPES)))
        self.assertTrue(all(taxonomy.is_valid(a) for a in taxonomy.ARCHETYPES))

    def test_default_rules_valid(self):
        rules = json.loads((ROOT / "wident" / "rules.d" / "default.json").read_text())["rules"]
        self.assertTrue(rules)
        for r in rules:
            self.assertIn(r["archetype"], taxonomy.ARCHETYPES, r["id"])
            self.assertIn("priority", r)
            self.assertIn("all", r)

    def test_snapshot_roundtrip(self):
        snap = model.Snapshot(
            ts=1.0,
            procs={42: model.ProcSample(pid=42, ppid=1, comm="demo", exe="/usr/bin/demo",
                                        environ={"SteamAppId": "730"})},
            gpu={42: model.GpuInfo(render_pct=55.0, has_context=True)},
            desktop=model.WindowInfo(app_id="demo.desktop", wm_class="demo", fullscreen=True, pids=[42]),
            audio=[model.AudioStream(pid=42, role="game", active=True)],
            psi=model.PsiSnapshot(cpu10=3.2),
            agents=[model.AgentInfo(name="agentd", cls="sys", pids=[7])],
        )
        restored = model.Snapshot.from_dict(snap.to_dict())
        self.assertEqual(restored.procs[42].environ["SteamAppId"], "730")
        self.assertTrue(restored.desktop.fullscreen)
        self.assertEqual(restored.audio[0].role, "game")
        self.assertEqual(restored.agents[0].cls, "sys")


if __name__ == "__main__":
    unittest.main()
