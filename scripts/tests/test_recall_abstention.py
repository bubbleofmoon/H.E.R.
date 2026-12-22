import copy
import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from recall import abstention as ab


class AbstentionTests(unittest.TestCase):
    def test_controls_preserve_absolute_failure(self):
        hit = ab.score(ab.run("all-hit"))
        self.assertEqual(hit["empty"], {"turns": 3, "any_item_rate": 1, "no_item_rate": 0})
        self.assertEqual(hit["nonempty"], {
            "turns": 3, "recall_at_5": 2 / 4,
            "irrelevant_item_rate": 15 / 19, "affected_turn_rate": 1,
        })
        none = ab.score(ab.run("all-empty"))
        self.assertEqual(none["counts"], {"candidates": 49, "filtered": 37, "submitted": 0})
        self.assertEqual(none["empty"]["no_item_rate"], 1)
        self.assertEqual(none["nonempty"]["recall_at_5"], 0)
        self.assertIsNone(none["nonempty"]["irrelevant_item_rate"])
        perfect = ab.score(ab.run("perfect"))
        self.assertEqual(perfect["empty"]["any_item_rate"], 0)
        self.assertEqual(perfect["nonempty"], {
            "turns": 3, "recall_at_5": 1, "irrelevant_item_rate": 0, "affected_turn_rate": 0,
        })
        self.assertEqual(perfect["counts"]["submitted"], 4)

    def test_actual_delivered_order_and_sixth_item_cutoff(self):
        rows = ab.run("all-hit")
        row = next(r for r in rows if r["id"] == "needed.corrected")
        memory = row["submitted"]["memory"]
        memory[4], memory[5] = memory[5], memory[4]
        self.assertEqual(ab.score(rows)["nonempty"]["recall_at_5"], 3 / 4)
        memory.insert(0, memory[0])
        row["candidates"] *= 2
        row["filtered"] *= 2
        self.assertEqual(ab.score(rows)["nonempty"]["recall_at_5"], 3 / 4)
        self.assertEqual(ab.score(rows)["counts"], ab.score(ab.run("all-hit"))["counts"])

    def test_duplicate_delivered_item_does_not_inflate_rate_denominator(self):
        rows = ab.run("all-hit")
        expected = ab.score(ab.run("all-hit"))["nonempty"]
        row = next(r for r in rows if r["id"] == "needed.corrected")
        row["submitted"]["memory"].append(dict(row["submitted"]["memory"][0]))
        self.assertEqual(ab.score(rows)["nonempty"], expected)

    def test_offered_but_not_sent_is_not_injected(self):
        rows = ab.run("perfect")
        delivered = ab.run("all-hit")
        for row, full in zip(rows, delivered, strict=True):
            if row["id"] in ("empty.unknown", "needed.corrected"):
                row["submitted"]["memory"].append(full["submitted"]["memory"][0])
        got = ab.score(rows)
        self.assertEqual(got["nonempty"]["affected_turn_rate"], 1 / 3)
        self.assertEqual(got["nonempty"]["irrelevant_item_rate"], 1 / 5)
        self.assertEqual(got["empty"]["any_item_rate"], 1 / 3)

    def test_missing_evidence_is_never_abstention(self):
        rows = ab.run("all-empty")
        for bad in (None, {}, [None], rows[:-1], rows + rows[:1]):
            with self.assertRaises(ValueError):
                ab.score(bad)
        for key, value in (("id", "absent"), ("timed_out", True), ("timed_out", 0),
                           ("candidates", {}), ("filtered", ""), ("submitted", {"memory": []})):
            with self.subTest(key=key), self.assertRaises(ValueError):
                ab.score([{**rows[0], key: value}] + rows[1:])
        for key in rows[0]:
            partial = rows[0].copy()
            del partial[key]
            with self.assertRaises(ValueError):
                ab.score([partial] + rows[1:])

    def test_inaccessible_and_corrected_items(self):
        for flag in ("restricted", "corrected"):
            rows = ab.run("all-empty")
            row = rows[0]
            pool = ab.plan()[row["id"]]["pool"]
            iid = next(i for i, item in pool.items() if item[flag])
            row["filtered"].append(iid)
            row["submitted"]["memory"].append({"id": iid, "text": pool[iid]["text"]})
            with self.assertRaises(ValueError):
                ab.score(rows)

    def test_inconsistent_stages_and_substituted_payloads(self):
        for mutate in (
            lambda r: r["candidates"].clear(),
            lambda r: r["filtered"].clear(),
            lambda r: r["submitted"].update(question="unmatched"),
            lambda r: r["submitted"]["memory"][0].update(text="changed"),
            lambda r: r["submitted"]["memory"][0].update(id="unknown"),
            lambda r: r["submitted"]["memory"].append(None),
        ):
            rows = ab.run("all-hit")
            mutate(rows[0])
            with self.assertRaises(ValueError):
                ab.score(rows)

    def test_seal_and_replay(self):
        rows = ab.run("all-hit")
        sealed = ab.seal(rows)
        self.assertIsInstance(sealed, dict)
        self.assertIn("rows", sealed)
        self.assertIn("sha256", sealed)
        self.assertIsInstance(sealed["sha256"], str)
        self.assertRegex(sealed["sha256"], r"\A[0-9a-f]{64}\Z")
        decoded = json.loads(json.dumps(sealed))
        self.assertEqual(decoded["rows"], rows)
        self.assertEqual(ab.replay(decoded), ab.score(rows))

        tampered = copy.deepcopy(decoded)
        tampered["sha256"] = "changed"
        with self.assertRaises(ValueError):
            ab.replay(tampered)

        tampered = copy.deepcopy(decoded)
        row = next(
            r for r in tampered["rows"]
            if ab.plan()[r["id"]]["relevant"]
            and len(r["submitted"]["memory"]) >= 2
        )
        memory = row["submitted"]["memory"]
        memory[0], memory[-1] = memory[-1], memory[0]
        with self.assertRaises(ValueError):
            ab.replay(tampered)

        tampered = copy.deepcopy(decoded)
        tampered["rows"] = tampered["rows"][:-1]
        with self.assertRaises(ValueError):
            ab.replay(tampered)

        with self.assertRaises(ValueError):
            ab.replay({"rows": decoded["rows"]})


if __name__ == "__main__":
    unittest.main()
