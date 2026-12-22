import copy
import sys
import unittest
from dataclasses import asdict
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from recall import reuse as r

CASES = "repeat shift correction expiry generation clear restore revoked regrant scope purpose held timeout unavailable".split()
FIELDS = {"case", "answer", "evidence", "memory", "held", "hits", "rejected", "queries",
          "revalidations", "elapsed_ns", "reference_bytes", "request_bytes", "timed_out", "route"}


def make_ref(**kw):
    base = dict(scope="s", purpose="p", topic="t", source_id="src", version=1,
                generation=1, permission_epoch=1, expires=10)
    return r.Ref(**{**base, **kw})


def make_state(**kw):
    src = {"id": "src", "version": 1, "scope": "s", "topic": "t", "text": "current"}
    base = {"allowed": True, "scope": "s", "purpose": "p", "topic": "t",
            "permission_epoch": 1, "generation": 1, "sources": {"src": src}}
    for k, v in kw.items():
        if k == "source":
            src.update(v)
        else:
            base[k] = v
    return base


class CacheResolveTests(unittest.TestCase):
    def test_ref_cache_metadata_and_expiry(self):
        ref = make_ref()
        self.assertNotIn("text", asdict(ref))
        with self.assertRaises(AttributeError):
            ref.version = 2
        cache = r.Cache(2)
        a, b, c = (make_ref(topic=t) for t in "abc")
        self.assertEqual(cache.size_bytes(), 0)
        cache.remember(a)
        cache.remember(b)
        self.assertEqual(len(cache), 2)
        self.assertEqual(cache.lookup("s", "p", "a", 0), a)
        cache.remember(c)
        self.assertIsNone(cache.lookup("s", "p", "b", 0))
        self.assertEqual(len(cache), 2)
        self.assertEqual(cache.lookup("s", "p", "a", 9), a)
        self.assertIsNone(cache.lookup("s", "p", "c", 10))
        probes = [r.Cache(1) for _ in range(3)]
        for p, sid in zip(probes, ("x", "source-with-a-long-id", "é")):
            p.remember(make_ref(source_id=sid))
        sizes = [p.size_bytes() for p in probes]
        self.assertGreater(sizes[0], 0)
        self.assertLess(sizes[0], sizes[1])
        self.assertLess(sizes[0], sizes[2])

    def test_resolve_validation_boundaries(self):
        ref, st = make_ref(), make_state()
        self.assertEqual(r.resolve(ref, st, 9), st["sources"]["src"])
        self.assertIsNone(r.resolve(ref, st, 10))
        for kw in ({"source": {"version": 2}}, {"generation": 2},
                   {"permission_epoch": 2}, {"allowed": False}, {"scope": "x"},
                   {"purpose": "x"}, {"topic": "x"}):
            self.assertIsNone(r.resolve(ref, make_state(**kw), 0), kw)
        for kw in ({"scope": "x"}, {"purpose": "x"}, {"topic": "x"}, {"source_id": "other"}):
            self.assertIsNone(r.resolve(make_ref(**kw), st, 0), kw)
        for src in ({"id": "other"}, {"scope": "x"}, {"topic": "x"}):
            self.assertIsNone(r.resolve(ref, make_state(source=src), 0), src)
        regranted = make_state(allowed=True, permission_epoch=2)
        self.assertIsNone(r.resolve(ref, regranted, 0))
        self.assertEqual(r.resolve(make_ref(permission_epoch=2), regranted, 0)["text"], "current")
        for field in ("id", "version", "scope", "topic", "text"):
            bad = make_state()
            del bad["sources"]["src"][field]
            self.assertIsNone(r.resolve(ref, bad, 0), field)


class RunCompareTests(unittest.TestCase):
    def test_a_held_id_requires_previously_delivered_text_still_visible_at_answer(self):
        fresh, reuse = r.run("fresh"), r.run("reuse")
        held = next(x for x in reuse if x["case"] == "held")
        self.assertEqual(held["memory"], [])
        self.assertEqual(held.get("context"), [held["answer"]])
        self.assertEqual(held.get("previous_memory"), [held["answer"]])
        for key in ("context", "previous_memory"):
            with self.subTest(key=key), self.assertRaises(ValueError):
                bad = copy.deepcopy(reuse)
                next(x for x in bad if x["case"] == "held")[key] = []
                r.compare(fresh, bad)

    def test_run_and_compare_baseline(self):
        fresh, reuse = r.run("fresh"), r.run("reuse")
        self.assertEqual([x["case"] for x in fresh], CASES)
        self.assertEqual([x["case"] for x in reuse], CASES)
        for row in fresh + reuse:
            self.assertTrue(FIELDS <= set(row))
            self.assertEqual(len(row["held"]), len(set(row["held"])))
        for a, b in zip(fresh, reuse):
            self.assertEqual((a["answer"], a["route"], a["timed_out"]),
                             (b["answer"], b["route"], b["timed_out"]))
        out = r.compare(fresh, reuse)
        self.assertEqual(set(out), {"avoided_queries", "fresh", "reuse"})
        self.assertGreater(out["avoided_queries"], 0)
        for name, rows in (("fresh", fresh), ("reuse", reuse)):
            m = out[name]
            for k in ("hits", "rejected", "queries", "revalidations",
                      "reference_bytes", "request_bytes"):
                self.assertEqual(m[k], sum(x[k] for x in rows), k)
            self.assertIn("supported", m)
            self.assertEqual(m["timeouts"], sum(x["timed_out"] for x in rows))

    def test_compare_rejects_tampering(self):
        fresh, reuse = r.run("fresh"), r.run("reuse")
        def check(mut):
            bad = copy.deepcopy(reuse)
            mut(bad)
            self.assertRaises(ValueError, r.compare, fresh, bad)
        def poison(rows):
            next(x["evidence"] for x in rows if x["evidence"])["text"] = "stale"
        def drop_receipt(rows):
            ev = next(x["evidence"] for x in rows if x["evidence"])
            del ev["id"]
        def dup_held(rows):
            row = next(x for x in rows if x["held"])
            row["held"].append(row["held"][0])
        def bump_request(rows):
            rows[0]["request_bytes"] = max(x["request_bytes"] for x in fresh) + 1
        for mut in (poison, drop_receipt, dup_held, bump_request):
            check(mut)
        check(lambda rows: rows[0].update(timed_out=not rows[0]["timed_out"]))
        check(lambda rows: rows[0].update(answer="__tampered__"))
        check(lambda rows: rows[0].update(route=str(rows[0]["route"]) + "-x"))
        check(lambda rows: rows.pop())
        check(lambda rows: rows.append(rows[0]))
        check(lambda rows: rows[0].update(queries=-1))

    def test_invalidated_material_cannot_reappear_at_submission(self):
        rows = {row["case"]: row for row in r.run("reuse")}
        for case in ("shift", "correction", "generation", "expiry", "restore", "regrant",
                     "scope", "purpose", "revoked", "clear"):
            self.assertGreater(rows[case]["rejected"], 0, case)
        for case in ("revoked", "clear", "timeout", "unavailable"):
            self.assertIsNone(rows[case]["evidence"], case)
            self.assertIsNone(rows[case]["answer"], case)
        for case in ("scope", "purpose", "revoked"):
            self.assertEqual(rows[case]["queries"], 0)
            self.assertEqual(rows[case]["reference_bytes"], 0)
        self.assertTrue(rows["held"]["held"])
        self.assertFalse(rows["held"]["memory"])
        self.assertNotEqual(rows["correction"]["answer"], rows["repeat"]["answer"])
        self.assertGreater(rows["repeat"]["hits"], 0)


if __name__ == "__main__":
    unittest.main()
