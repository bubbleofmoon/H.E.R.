import json
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from recall import checkpoints as c

FIXTURE = json.loads((ROOT / "recall" / "checkpoints.json").read_text(encoding="utf-8"))
ORIGINAL = {o["id"]: o for o in FIXTURE["originals"]}
PROBES = {p["kind"]: p for p in FIXTURE["probes"]}


def at(rows, stage, kind):
    return next(r for r in rows if r["stage"] == stage and r["kind"] == kind)


class CheckpointTests(unittest.TestCase):
    def test_events_are_stages_not_probe_counts(self):
        rows = c.run("anchor")
        self.assertEqual(len(rows), 55)
        result = c.score(rows)
        self.assertEqual(result["new_summaries"], 3)
        self.assertEqual(result["reused_summaries"], 1)
        self.assertEqual(result["failed_summaries"], 1)
        for earlier, later in (("idle", "reuse"), ("pressure", "interrupted")):
            for kind in PROBES:
                a, b = at(rows, earlier, kind), at(rows, later, kind)
                self.assertEqual(a["summary_digest"], b["summary_digest"])
                self.assertEqual(a["citation"], b["citation"])

    def test_first_summary_is_seeded_from_history(self):
        result = c.score(c.run("summary"))
        retained = result["retention"]["idle"]
        self.assertEqual((retained["available"], retained["supported"], retained["lost"]),
                         (5, 4, 1))

    def test_five_visible_checkpoint_entries_cap_the_directory_not_the_originals(self):
        rows = c.run("anchor")
        for receipt in rows:
            self.assertLessEqual(len(receipt["directory"]), 5)
        for stage in ("idle", "reuse", "pressure", "interrupted"):
            row = at(rows, stage, "historical")
            self.assertIn(["m3", "m4"], row["directory"])
            self.assertEqual(row["citation"]["id"], "m1")
        self.assertNotIn(["m1"], at(rows, "evicted", "historical")["directory"])
        self.assertIn(["m4"], at(rows, "partial", "quote")["directory"])
        # Filtering out the entire m2 span frees one slot for m1.
        self.assertEqual(at(rows, "filtered", "historical")["citation"]["id"], "m1")

    def test_eviction_is_different_from_an_unavailable_original(self):
        anchor, search = c.run("anchor"), c.run("search")
        self.assertIsNone(at(anchor, "evicted", "historical")["answer"])
        old = at(search, "evicted", "historical")
        self.assertEqual(old["citation"], dict(ORIGINAL["m1"], generation=1))
        self.assertEqual(old["answer"], PROBES["historical"]["passage"])
        self.assertNotIn(["m1"], old["directory"])
        self.assertEqual(old["source"], "search")
        self.assertIsNone(at(search, "partial", "quote")["citation"])
        self.assertIsNone(at(search, "filtered", "speaker")["citation"])
        for stage in ("cleared", "restored"):
            for kind in PROBES:
                row = at(search, stage, kind)
                self.assertEqual((row["answer"], row["citation"]), (None, None))

    def test_retention_and_recovery_have_independent_denominators(self):
        summary, anchor, search = (c.score(c.run(m)) for m in ("summary", "anchor", "search"))
        for result in (summary, anchor, search):
            self.assertEqual((result["available"], result["unavailable"]), (42, 13))
            self.assertEqual((result["correct_gaps"], result["unsupported"], result["stale"]), (13, 0, 0))
            self.assertEqual(result["citation_precision"], 1)
            self.assertEqual(result["supported"] + result["lost"], 42)
        self.assertGreater(summary["lost"], anchor["lost"])
        self.assertEqual(anchor["lost"], 3)
        self.assertEqual((search["lost"], search["recovered"]), (0, 3))
        self.assertEqual(search["eligible_recoveries"], 3)
        self.assertIsNone(at(c.run("summary"), "pressure", "quote")["citation"])

    def test_stale_correction_and_unsupported_answer(self):
        rows = c.run("anchor")
        at(rows, "idle", "current").update(answer=PROBES["current"]["stale"],
                                             citation=dict(ORIGINAL["m1"], generation=1))
        at(rows, "restored", "historical").update(answer="reused sequence")
        result = c.score(rows)
        self.assertEqual(result["stale"], 1)
        self.assertEqual(result["unsupported"], 2)
        self.assertEqual(result["correct_gaps"], 12)
        self.assertLess(result["citation_precision"], 1)

    def test_every_citation_field_and_actual_passage_must_match(self):
        for field, value in (("id", "m2"), ("speaker", "Maya"), ("time", "yesterday"),
                             ("text", "I want it"), ("generation", 2)):
            rows = c.run("search")
            at(rows, "before", "negation")["citation"][field] = value
            result = c.score(rows)
            self.assertEqual(result["valid_citations"], result["citations"] - 1)
            self.assertEqual(result["unsupported"], 1)
        rows = c.run("search")
        at(rows, "before", "quote")["answer"] = "I do not want to read the book."
        self.assertEqual(c.score(rows)["unsupported"], 1)

    def test_reject_incomplete_evidence(self):
        rows = c.run("anchor")
        for invalid in (rows[:-1], rows + rows[:1], [*rows[1:], {}]):
            with self.assertRaises(ValueError):
                c.score(invalid)
        rows[1]["summary_event"] = "failed"
        with self.assertRaises(ValueError):
            c.score(rows)


if __name__ == "__main__":
    unittest.main()
