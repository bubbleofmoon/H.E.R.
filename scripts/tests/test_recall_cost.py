import copy
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from recall import cost as c

PRICES = (2.0, 5.0, 3.0)
COUNTS = ("turns", "attempts", "completed", "timeouts", "supported")
FIELDS = {"turns", "attempts", "completed", "timeouts", "supported", "bytes", "median", "p95", "maximum", "repeated_share", "overhead", "elapsed_ms", "usage_known", "input_tokens", "output_tokens", "cached_input", "embedding_tokens", "cost"}

class RecallCostTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.rows = c.run("baseline", clock=lambda: 0)
        cls.report = c.report(cls.rows)

    def test_repeated_payload_includes_retry_questions_without_object_framing(self):
        rows = [r for r in self.rows if r["turn"] == 80]
        self.assertEqual(len(rows), 2)
        retry = list(c._measure(rows, None))[1]
        request = rows[0]["request"]
        chunks = [piece for field in ("context", "briefing", "tools", "summaries", "digest")
                  for piece in request[field]]
        self.assertEqual(retry["repeated_bytes"], sum(map(c._size, [*chunks, request["question"]])))

    def test_price_hand_calculated_examples(self):
        self.assertEqual(c.price({"input": 100, "cached_input": 20, "output": 10}, PRICES), 290)
        self.assertEqual(c.price({"input": 100, "cached_input": 100, "output": 0}, PRICES), 500)

    def test_budget_unknowns(self):
        for usage in (None, {"input": 100, "output": 10},
                      {"input": 100, "cached_input": None, "output": 10},
                      {"input": 100, "cached_input": 20}):
            self.assertIsNone(c.price(usage, PRICES))
        with self.assertRaises(ValueError):
            c.price({"input": 100, "cached_input": 101, "output": 10}, PRICES)
        summary = self.report[1000]["cumulative"]
        self.assertEqual(summary["usage_known"], 0)
        for key in ("input_tokens", "output_tokens", "cached_input", "embedding_tokens", "cost"):
            self.assertIsNone(summary[key])

    def test_plan_and_retry_accounting(self):
        plan = c.plan()
        self.assertEqual(len(plan), 1000)
        self.assertEqual(plan, c.plan())
        self.assertEqual([turn["id"] for turn in plan], list(range(1, 1001)))
        rows = c.run("baseline", clock=lambda: 0)
        self.assertEqual(rows, self.rows)
        by_turn = {}
        for row in rows:
            by_turn.setdefault(row["turn"], []).append(row)
        for turn in (80, 450):
            first, second = by_turn[turn]
            self.assertTrue(first["timed_out"])
            self.assertIsNone(first["reply"])
            self.assertFalse(second["timed_out"])
            self.assertTrue(second["reply"]["answer"] and second["reply"]["source"])
        self.assertTrue(all(row["timed_out"] and row["reply"] is None for row in by_turn[97]))
        self.assertEqual(len(rows), 1002)
        self.assertEqual(len({row["attempt_id"] for row in rows}), 1002)
        self.assertTrue(all(row["elapsed_ms"] >= 0 and row["usage"] is None for row in rows))

    def test_horizon_report_and_repeated_controls(self):
        report = self.report
        self.assertEqual(set(report), {100, 500, 1000})
        expected = {100: (100, 101, 99, 2, 99), 500: (500, 502, 499, 3, 499), 1000: (1000, 1002, 999, 3, 999)}
        for horizon, counts in expected.items():
            self.assertEqual(set(report[horizon]), {"cumulative", "incremental"})
            for kind in ("cumulative", "incremental"):
                summary = report[horizon][kind]
                self.assertTrue(FIELDS <= set(summary))
                self.assertEqual(set(summary["overhead"]), {"tools", "summaries", "digest"})
                self.assertTrue(all(type(v) is int and v >= 0 for v in summary["overhead"].values()))
                self.assertGreater(summary["bytes"], 0)
                self.assertLessEqual(sum(summary["overhead"].values()), summary["bytes"])
                self.assertTrue(0.0 <= summary["repeated_share"] <= 1.0)
                self.assertGreaterEqual(summary["elapsed_ms"], 0.0)
                self.assertLessEqual(summary["median"], summary["maximum"])
                self.assertLessEqual(summary["p95"], summary["maximum"])
            self.assertEqual(tuple(report[horizon]["cumulative"][k] for k in COUNTS), counts)
        self.assertEqual(tuple(report[500]["incremental"][k] for k in COUNTS), (400, 401, 400, 1, 400))
        self.assertEqual(tuple(report[1000]["incremental"][k] for k in COUNTS), (500, 500, 500, 0, 500))
        self.assertEqual(report[500]["cumulative"]["bytes"] - report[100]["cumulative"]["bytes"], report[500]["incremental"]["bytes"])
        self.assertEqual(report[1000]["cumulative"]["bytes"] - report[500]["cumulative"]["bytes"], report[1000]["incremental"]["bytes"])
        repeated = c.report(c.run("repeated"))
        self.assertGreater(repeated[1000]["cumulative"]["repeated_share"], report[1000]["cumulative"]["repeated_share"])
        self.assertGreater(repeated[1000]["cumulative"]["bytes"], report[1000]["cumulative"]["bytes"])

    def test_two_charged_attempts_include_cache_only_once(self):
        rows = copy.deepcopy(self.rows)
        for row in rows:
            row["usage"] = {"input": 100, "cached_input": 20, "output": 10}
            row["embedding_tokens"] = 7
        report = c.report(rows, prices=PRICES)[100]["cumulative"]
        self.assertEqual(report["attempts"], 101)
        self.assertEqual(report["input_tokens"], 10100)
        self.assertEqual(report["cached_input"], 2020)
        self.assertEqual(report["output_tokens"], 1010)
        self.assertEqual(report["embedding_tokens"], 707)
        self.assertEqual(report["cost"], 101 * 290)
        rows[0]["usage"].pop("cached_input")
        partial = c.report(rows, prices=PRICES)[100]["cumulative"]
        self.assertIsNone(partial["cached_input"])
        self.assertIsNone(partial["cost"])
        self.assertEqual(partial["input_tokens"], 10100)

    def test_input_distribution_and_incremental_repetition(self):
        rows = c.run("baseline")
        sizes = sorted(len(c._wire(row["request"]).encode("utf-8")) for row in rows)
        full = self.report[1000]["cumulative"]
        self.assertEqual(full["maximum"], sizes[-1])
        self.assertEqual(full["p95"], sizes[951])
        self.assertEqual(full["median"], (sizes[500] + sizes[501]) / 2)
        self.assertEqual(full["bytes"], sum(sizes))
        self.assertEqual(full["repeated_bytes"],
                         sum(h["incremental"]["repeated_bytes"] for h in self.report.values()))
        self.assertGreater(full["output_bytes"], 0)

    def test_missing_retry_or_mutually_wrong_proof_is_invalid(self):
        without_retry = [row for row in self.rows if row["attempt_id"] != "80:1"]
        with self.assertRaises(ValueError):
            c.report(without_retry)
        left, right = copy.deepcopy(self.rows), c.run("repeated")
        for rows in (left, right):
            rows[0]["reply"]["source"] = "unrelated"
        with self.assertRaises(ValueError):
            c.compare(left, right)

    def test_duplicate_ids(self):
        duplicate = copy.deepcopy(self.rows[0])
        self.assertEqual(c.report([self.rows[0], duplicate] + self.rows[1:]), self.report)
        conflicting = copy.deepcopy(self.rows[0])
        conflicting["reply"]["answer"] += " [conflict]"
        with self.assertRaises(ValueError):
            c.report([self.rows[0], conflicting] + self.rows[1:])

    def test_compare_negative_evidence(self):
        c.compare(self.rows, c.run("repeated"))
        for edit in ("missing", "answer", "source", "unmatched"):
            changed = c.run("repeated")
            if edit == "missing":
                changed[-1]["reply"] = None
            elif edit == "answer":
                changed[0]["reply"]["answer"] += "!"
            elif edit == "source":
                changed[0]["reply"]["source"] += "!"
            else:
                changed.pop()
            with self.assertRaises(ValueError, msg=edit):
                c.compare(self.rows, changed)


if __name__ == "__main__":
    unittest.main()
