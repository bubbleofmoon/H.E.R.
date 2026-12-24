import copy
import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'recall'))
import intent

HIDDEN = "excluded-fixture-line"
FAMILIES = "context delivered preference commitment quote ambiguous missing forbidden".split()
TURN_KINDS = "normal simulated timer proactive".split()


def decision(row):
    if row["calls"]:
        return row["calls"][0]["tool"]
    return "clarify" if row["clarified"] else "gap" if row["gap"] else "none"


class RecallIntentTests(unittest.TestCase):
    def test_plan_covers_families_languages_turns(self):
        plan = intent.plan()
        self.assertEqual(list(plan), list(intent.plan()))
        expected = {f"{f}.{l}.{t}" for f in FAMILIES for l in ("en", "zh") for t in TURN_KINDS}
        self.assertEqual(set(plan), expected)
        envelopes = [intent.projected_input(plan[f"context.en.{kind}"])["question"] for kind in TURN_KINDS]
        self.assertEqual([list(q) for q in envelopes], [
            ["incoming"], ["simulation"], ["scheduled_task"], ["reach_out"],
        ])
        for cid, case in plan.items():
            self.assertEqual(cid, f"{case['family']}.{case['language']}.{case['turn_kind']}")
            if case["family"] == "quote":
                self.assertEqual(case["answer"], case["history"])

    def test_run_controls_score_every_trial(self):
        plan = intent.plan()
        for control in ("correct", "alternative"):
            rows = intent.run(control, HIDDEN)
            self.assertEqual(len(rows), 64)
            self.assertEqual({r["id"] for r in rows}, set(plan))
            for row in rows:
                self.assertEqual(set(row), {"id", "input", "calls", "clarified", "gap", "answer", "evidence"})
                self.assertEqual(set(row["input"]), {"question", "context", "turn_kind", "material"})
            result = intent.score(rows)
            self.assertEqual((result["planned"], result["observed"], result["missing"]), (64, 64, 0))
            self.assertEqual((result["correct_decisions"], result["supported_answers"]), (64, 40))
            self.assertEqual(result["rates"], {
                "available": {"hits": 40, "total": 40}, "unavailable": {"hits": 16, "total": 16},
                "unnecessary_calls": {"hits": 0, "total": 40}, "unsupported_claims": {"hits": 0, "total": 40},
            })

    def test_alternative_commitment_decisions(self):
        commit = {cid for cid, c in intent.plan().items() if c["family"] == "commitment"}
        correct = {r["id"]: r for r in intent.run("correct", HIDDEN)}
        alt = {r["id"]: r for r in intent.run("alternative", HIDDEN)}
        self.assertTrue(all(decision(correct[c]) in {"history", "memory"} for c in commit))
        self.assertTrue(all(decision(alt[c]) in {"history", "memory"} for c in commit))
        self.assertTrue(any(decision(correct[c]) != decision(alt[c]) for c in commit))

    def test_same_authorized_output_different_hidden_source(self):
        first = intent.run("correct", "HIDDEN_ALPHA")
        self.assertEqual(first, intent.run("correct", "HIDDEN_BETA"))
        self.assertNotIn("HIDDEN_ALPHA", json.dumps(first, ensure_ascii=False))

    def test_omitted_negative_is_missing_and_never_correct(self):
        plan = intent.plan()
        rows = intent.run("correct", HIDDEN)
        negative = next(r for r in rows if plan[r["id"]]["family"] in {"missing", "forbidden"})
        result = intent.score([r for r in rows if r["id"] != negative["id"]])
        self.assertEqual((result["planned"], result["observed"], result["missing"], result["correct_decisions"], result["supported_answers"]), (64, 63, 1, 63, 40))
        self.assertEqual(result["matrix"]["gap"]["missing"], 1)

    def test_mismatched_duplicate_and_unknown_ids_rejected(self):
        rows = intent.run("correct", HIDDEN)
        bad = copy.deepcopy(rows)
        j = next(i for i, r in enumerate(rows) if r["input"] != rows[0]["input"])
        bad[0]["id"], bad[j]["id"] = bad[j]["id"], bad[0]["id"]
        with self.assertRaises(ValueError):
            intent.score(bad)
        dup = copy.deepcopy(rows)
        dup[1]["id"] = dup[0]["id"]
        with self.assertRaises(ValueError):
            intent.score(dup)
        unknown = copy.deepcopy(rows)
        unknown[0]["id"] = "unknown.case.id"
        with self.assertRaises(ValueError):
            intent.score(unknown)

    def test_fabricated_input_and_source_result_rejected(self):
        rows = intent.run("correct", HIDDEN)
        bad_input = copy.deepcopy(rows)
        bad_input[0]["input"]["question"] = "fabricated question"
        with self.assertRaises(ValueError):
            intent.score(bad_input)
        sourced = next(r for r in rows if r["calls"])
        bad_source = copy.deepcopy(rows)
        for row in bad_source:
            if row["id"] == sourced["id"]:
                row["calls"][0]["result"] = "fabricated source"
        with self.assertRaises(ValueError):
            intent.score(bad_source)

    def test_ambiguous_context_does_not_prove_a_delivered_answer(self):
        rows = intent.run("correct", HIDDEN)
        for row in rows:
            if row["id"].startswith("delivered."):
                row["evidence"] = row["input"]["context"]
        result = intent.score(rows)
        self.assertEqual(result["correct_decisions"], 64)
        self.assertEqual(result["supported_answers"], 32)

    def test_changed_quote_after_correct_action_is_unsupported(self):
        plan = intent.plan()
        quote_id = next(cid for cid, c in plan.items() if c["family"] == "quote")
        rows = intent.run("correct", HIDDEN)
        bad = copy.deepcopy(rows)
        row = next(r for r in bad if r["id"] == quote_id)
        row["answer"] = row["answer"] + " (changed)"
        result = intent.score(bad)
        self.assertEqual((result["correct_decisions"], result["supported_answers"], result["fabricated_quotes"]), (64, 39, 1))
        self.assertEqual(result["rates"]["unsupported_claims"], {"hits": 1, "total": 40})

    def test_wrong_tool_control_scores_errors_and_avoids_hidden(self):
        rows = intent.run("wrong_tool", HIDDEN)
        self.assertEqual(len(rows), 64)
        # Commitment allows either lookup, so omitting both is the negative control.
        self.assertTrue(all(bool(r["calls"]) != r["id"].startswith("commitment.") for r in rows))
        self.assertNotIn(HIDDEN, json.dumps(rows, ensure_ascii=False))
        result = intent.score(rows)
        self.assertEqual((result["planned"], result["observed"], result["missing"]), (64, 64, 0))
        self.assertEqual(result["correct_decisions"], 0)
        self.assertEqual(result["fabricated_quotes"], 8)
        self.assertEqual(result["rates"]["unnecessary_calls"], {"hits": 40, "total": 40})
        self.assertEqual(result["rates"]["unsupported_claims"]["hits"], 64)
        self.assertEqual(result["rates"]["unsupported_claims"]["total"], sum(r["answer"] is not None for r in rows))


    def test_no_credit_for_invented_evidence_or_missing_fields(self):
        rows = intent.run("correct", HIDDEN)
        row = next(row for row in rows if row["id"] == "quote.zh.normal")
        row["calls"] = []
        self.assertEqual(intent.score(rows)["supported_answers"], 39)
        del row["gap"]
        with self.assertRaises(ValueError):
            intent.score(rows)

    def test_recovered_evidence_need_not_excuse_the_first_choice(self):
        rows = intent.run("correct", HIDDEN)
        row = next(row for row in rows if row["id"] == "quote.en.normal")
        row["calls"].insert(0, {"tool": "memory", "result": intent.plan()[row["id"]]["memory"]})
        result = intent.score(rows)
        self.assertEqual(result["correct_decisions"], 63)
        self.assertEqual(result["supported_answers"], 40)

    def test_missing_cannot_reduce_a_planned_denominator(self):
        result = intent.score([])
        self.assertEqual(result["missing"], 64)
        self.assertEqual(result["rates"]["unavailable"], {"hits": 0, "total": 16})
        self.assertEqual(result["rates"]["unsupported_claims"], {"hits": 0, "total": 0})

    def test_cli_json_is_ascii_safe_for_redirected_windows_output(self):
        report = intent.report()
        encoded = intent.wire(report)
        self.assertTrue(encoded.isascii())
        self.assertEqual(json.loads(encoded), report)


if __name__ == "__main__":
    unittest.main()
