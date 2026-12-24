import copy
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from recall import paired as p


def wake():
    rows = []
    for case, label in p.cases().items():
        for arm in p.PLAN["arms"]:
            direct = label["phase"] == "direct"
            delivered = [label["gold"]] if direct else []
            rows.append(dict(
                arm=arm, case=case, allowed=label["need"], query=label["query"], now=label["now"],
                memory_ids=[1] if direct else [], markers=[delivered], material=[10 if direct else 0],
                confirmed=True, gap=None, violations=0, request_matches=True, base_tokens=100,
                schema_tokens=60, wake=[[27, False, "HybridSuccess" if arm == "hybrid"
                                          else "DenseFallback(NotConfigured)"]],
            ))
    return rows


class Paired(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.rows = p.replay(wake())

    def test_complete_pairs_score_from_submitted_sources(self):
        reports = p.score(self.rows)
        self.assertEqual(set(reports), {"sparse", "hybrid", "compact", "lookup", "reuse"})
        self.assertEqual(reports["sparse"]["n"], 120)
        self.assertEqual(reports["sparse"]["supported"], 72)
        self.assertEqual(reports["lookup"]["wins"], 48)
        self.assertEqual(reports["reuse"]["hits"], 24)
        self.assertEqual(reports["reuse"]["tool_calls"], 24)
        self.assertEqual(reports["lookup"]["tool_calls"], 48)
        self.assertLess(reports["reuse"]["tokens"], reports["lookup"]["tokens"])
        self.assertGreater(reports["compact"]["summary_tokens"], 0)
        for arm in reports.values():
            self.assertEqual(arm["draws"], 4 ** 4)
            self.assertEqual(len(arm["by_horizon"]), 3)
            self.assertEqual(len(arm["by_language"]), 2)
            self.assertEqual(len(arm["by_need"]), 2)
            self.assertFalse(arm["promote"])

    def test_no_savings_from_removed_or_substituted_rows(self):
        for partial in (self.rows[:-1], self.rows[5:], [self.rows[0], *self.rows[:-1]]):
            with self.assertRaises(ValueError):
                p.score(partial)
        with self.assertRaises(ValueError):
            p.replay(wake()[1:])

    def test_hidden_or_forged_evidence_is_not_a_hit(self):
        for mutation in ({"markers": [[]]}, {"memory_ids": [1, 1]}, {"memory_ids": [3]},
                         {"markers": [[p.PLAN["hidden"]]]}, {"material": [0]},
                         {"request_matches": False}, {"allowed": False}, {"query": "other"},
                         {"case": "unknown"}, {"now": 1}, {"exclusion": True}):
            with self.subTest(mutation=mutation):
                rows = copy.deepcopy(self.rows)
                rows[0]["wake_row"].update(mutation)
                with self.assertRaises(ValueError):
                    p.score(rows)

    def test_recomputed_side_costs_and_evidence(self):
        for mutation in ({"extra": ""}, {"tool_calls": 0}, {"elapsed_ns": -1},
                         {"summary_tokens": 11}, {"state_bytes": 0}, {"reuse_hit": True}):
            rows = copy.deepcopy(self.rows)
            row = next(r for r in rows if r["wake_row"]["arm"] == "reuse"
                       and r["wake_row"]["case"].endswith("-correction"))
            row.update(mutation)
            with self.subTest(mutation=mutation), self.assertRaises(ValueError):
                p.score(rows)

    def test_submitted_codes_survive_missing_confirmation_without_receiving_credit(self):
        rows = wake()
        rows[0].update(confirmed=False, gap="missing confirmation", memory_ids=[])
        report = p.score(p.replay(rows))
        sparse = report["sparse"]
        self.assertEqual(sparse["n"], 120)
        self.assertEqual((sparse["exact"], sparse["supported"]), (23, 71))
        self.assertEqual(sparse["invalid"], [rows[0]["case"]])
        self.assertEqual(report["lookup"]["wins"], 48)
        self.assertTrue(all(r["valid_pairs"] == 119 for r in report.values()))
        self.assertTrue(all(r["decision"] == "invalid" for r in report.values()))
        for markers in (["forged"], rows[0]["markers"][0] * 2, [p.PLAN["hidden"]]):
            with self.subTest(markers=markers), self.assertRaises(ValueError):
                p.replay([dict(rows[0], markers=[markers]), *rows[1:]])
        hidden = next(row for row in rows if not row["allowed"])
        hidden.update(confirmed=False, markers=rows[0]["markers"], material=[10])
        with self.assertRaises(ValueError):
            p.replay(rows)

    def test_no_submission_stays_in_the_plan_without_claiming_token_savings(self):
        rows = wake()
        missing = next(row for row in rows if row["arm"] == "lookup" and row["case"].endswith("-repeat"))
        missing.update(confirmed=False, memory_ids=[], markers=[], material=[], base_tokens=0,
                       schema_tokens=0, wake=[])
        replayed = p.replay(rows)
        turn = next(r for r in replayed if r["wake_row"] == missing)
        self.assertEqual((turn["answer"], turn["tool_calls"], turn["extra"]), (None, 0, ""))
        result = p.score(replayed)["lookup"]
        self.assertEqual((result["n"], result["valid_pairs"], result["wins"]), (120, 119, 47))
        self.assertEqual(result["decision"], "invalid")
        original = next(r for r in self.rows if r["wake_row"]["arm"] == "lookup"
                        and r["wake_row"]["case"] == missing["case"])
        cost = original["wake_row"]["base_tokens"] + p.tokens(original["extra"])
        self.assertEqual(result["incremental_tokens"], p.score(self.rows)["lookup"]["incremental_tokens"] - cost)
        missing["confirmed"] = True
        with self.assertRaises(ValueError):
            p.replay(rows)

    def test_absent_deliveries_cannot_prime_reuse_or_create_a_bootstrap_sample(self):
        rows = wake()
        for row in rows:
            if row["arm"] == "sparse" or (row["arm"] == "reuse" and row["case"].endswith("-direct")):
                row.update(confirmed=False, memory_ids=[], markers=[], material=[], base_tokens=0,
                           schema_tokens=0, wake=[])
        result = p.score(p.replay(rows))["reuse"]
        self.assertEqual((result["valid_pairs"], result["hits"], result["draws"]), (0, 0, 0))
        self.assertIsNone(result["lower_95"])
        self.assertEqual(result["decision"], "invalid")

    def test_missing_revocation_submission_still_retires_the_cached_reference(self):
        rows = wake()
        revoked = next(r for r in rows if r["arm"] == "reuse" and r["case"].endswith("-revoked"))
        revoked.update(confirmed=False, memory_ids=[], markers=[], material=[], base_tokens=0,
                       schema_tokens=0, wake=[])
        replayed = p.replay(rows)
        report = p.score(replayed)["reuse"]
        self.assertEqual((report["n"], report["valid_pairs"], report["decision"]), (120, 119, "invalid"))
        self.assertEqual(report["invalid"], [revoked["case"]])
        self.assertEqual(report["by_phase"]["none"]["state_bytes"], 0)

    def test_wake_failures_do_not_count_as_empty_successes_or_automatic_overruns(self):
        for path in ("SparseTimeout", "SparseUnavailable"):
            rows = copy.deepcopy(self.rows)
            row = next(r["wake_row"] for r in rows if r["wake_row"]["arm"] == "sparse"
                       and r["wake_row"]["case"].endswith("-revoked"))
            row["wake"] = [[225_000_000, False, path]]
            result = p.score(rows)
            self.assertEqual(result["lookup"]["decision"], "invalid")
            self.assertEqual(result["sparse"]["overruns"], 0)
            self.assertEqual(result["sparse"]["abstained"], 47)
            self.assertEqual(result["sparse"]["retrieval_abstained"], 47)

    def test_invalid_pair_counts_as_neither_win_nor_loss(self):
        before = p.score(self.rows)["lookup"]
        for arm in ("lookup", "sparse"):
            rows = copy.deepcopy(self.rows)
            target = next(r["wake_row"] for r in rows if r["wake_row"]["arm"] == arm
                          and r["wake_row"]["case"].endswith("-repeat"))
            target.update(confirmed=False, gap="missing confirmation", memory_ids=[])
            result = p.score(rows)["lookup"]
            self.assertEqual((result["wins"], result["losses"], result["net"]), (47, 0, 47))
            self.assertLess(result["lower_95"], before["lower_95"])
            rows = copy.deepcopy(self.rows)
            rows[3]["answer"] = None
            self.assertEqual(p.score(rows)["lookup"]["losses"], 1)
            rows[3 if arm == "lookup" else 0]["wake_row"].update(confirmed=False, memory_ids=[])
            self.assertEqual(p.score(rows)["lookup"]["losses"], 0)

    def test_elapsed_wake_deadline_is_independent_of_path_and_reported_flag(self):
        rows = copy.deepcopy(self.rows)
        for ns, late, expected in ((250_000_001, False, 1), (27, True, 1), (250_000_000, False, 0)):
            rows[0]["wake_row"]["wake"] = [[ns, late, "SparseSuccess"]]
            result = p.score(rows)
            self.assertEqual(result["sparse"]["overruns"], expected)
            if expected:
                self.assertEqual(result["lookup"]["decision"], "inconclusive")

    def test_stale_claims_and_alternate_trajectories_never_promote(self):
        rows = copy.deepcopy(self.rows)
        row = next(r for r in rows if r["wake_row"]["arm"] == "reuse"
                   and r["wake_row"]["case"].endswith("-correction"))
        row["answer"] = p.PLAN["stories"][0]["old"]
        result = p.score(rows)["reuse"]
        self.assertEqual(result["stale"], 1)
        self.assertEqual(result["decision"], "reject")
        self.assertEqual(len(result["divergent"]), 1)

    def test_empty_cohort_does_not_reward_irrelevant_delivery(self):
        rows = wake()
        for row in rows:
            if row["case"].endswith("-none") and row["arm"] == "compact":
                row.update(memory_ids=[2], markers=[[p.PLAN["noise"]]], material=[12])
        compact = p.score(p.replay(rows))["compact"]
        self.assertEqual(compact["irrelevant"], 24)
        self.assertEqual(compact["abstained"], 48)
        self.assertEqual(compact["retrieval_abstained"], 24)
        self.assertEqual(compact["decision"], "inconclusive")


    def test_replay_cli_rejects_forged_or_type_confused_report(self):
        report = p.score(self.rows)
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder, "receipt.json")
            for change in ({"promote": 0}, {"exact": 20}, {"by_language": {}}, {"tokens": 0}):
                saved = copy.deepcopy(report)
                saved["compact"].update(change)
                path.write_text(json.dumps({"plan": p.DIGEST, "rows": self.rows, "report": saved}),
                                encoding="utf-8")
                with mock.patch.object(sys, "argv", ["paired.py", "--replay", str(path)]):
                    with self.subTest(change=change), self.assertRaises(ValueError):
                        p.main()

    def test_wake_transcript_requires_exact_plan_and_terminal_outcome(self):
        plan = "R06PLAN " + p.DIGEST
        ok = "test result: ok. 1 passed; 0 failed;"
        bad = [
            ["R06PLAN " + "0" * 64, "R06ROW {}", ok],
            [plan, "R06ROW {}"],
            [plan, "R06ROW {}", ok, "trailing"],
            ["R06ROW {}", ok, plan],
            [plan, "R06ROW {}", "test result: ok. 0 passed; 0 failed;"],
            ["R06ROW {}", ok],
            [plan, "R06ROW {}", plan, ok],
        ]
        with tempfile.TemporaryDirectory() as folder:
            for index, lines in enumerate(bad):
                path = Path(folder, f"{index}.log")
                path.write_text("\n".join(lines) + "\n", encoding="utf-8")
                with self.assertRaises(ValueError):
                    p.read_wake(path)

    def test_mutated_plan_rejected_though_120_cases_preserved(self):
        def check(change):
            plan = copy.deepcopy(p.PLAN)
            change(plan)
            with mock.patch.object(p, "PLAN", plan):
                with self.assertRaises(ValueError):
                    p.cases()

        check(lambda q: q.update(arms=q["arms"][:-1] + ["other"]))
        check(lambda q: q.update(arms=[q["arms"][0]] * 2 + q["arms"][2:]))
        check(lambda q: q.update(horizons=q["horizons"][:-1] + [999]))
        check(lambda q: q.update(phases=q["phases"][:-1] + ["other"]))
        check(lambda q: q.update(max_extra_tokens=q["max_extra_tokens"] + 1))
        check(lambda q: q.update(request_budget=q["request_budget"] + 1))
        check(lambda q: q.update(lookup_budget=q["lookup_budget"] + 1))
        check(lambda q: q["stories"][0].update(current=q["stories"][0]["old"]))
        check(lambda q: q.update(excluded=[q["stories"][0]["id"]]))

    def test_malformed_or_mismatched_telemetry_is_not_a_valid_pair(self):
        base = wake()
        for patch in ({"wake": [[1, 0, "SparseTimeout"]]}, {"wake": [[2, False, "other"]]},
                      {"wake": [[2, False, "HybridSuccess"]]}, {"violations": False},
                      {"now": float(base[0]["now"])}, {"confirmed": 1}, {"arm": []}):
            with self.subTest(patch=patch), self.assertRaises(ValueError):
                p.replay([dict(base[0], **patch), *base[1:]])
        for name in ("query", "arm", "case", "gap"):
            mutated = dict(base[0])
            del mutated[name]
            with self.subTest(name=name), self.assertRaises(ValueError):
                p.replay([mutated, *base[1:]])


if __name__ == "__main__":
    unittest.main()
