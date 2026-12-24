"""Measure absolute recall and irrelevant delivery on frozen synthetic requests."""

import hashlib
import json
from pathlib import Path

FIXTURE = Path(__file__).with_name("abstention.json")


def _eligible(item):
    return not item["restricted"] and not item["corrected"]


def plan():
    cases = {}
    for case in json.loads(FIXTURE.read_text(encoding="utf-8")):
        cid, pool, gold = case["id"], case["pool"], case["relevant"]
        if cid in cases or len(set(gold)) != len(gold):
            raise ValueError("duplicate turn or gold item")
        if any(i not in pool or not _eligible(pool[i]) for i in gold):
            raise ValueError("unavailable gold item")
        cases[cid] = case
    needed = sum(bool(c["relevant"]) for c in cases.values())
    if min(needed, len(cases) - needed) < 3:
        raise ValueError("incomplete relevance cohorts")
    return cases


def _ids(value):
    if not isinstance(value, list) or any(not isinstance(v, str) for v in value):
        raise ValueError("expected list of string IDs")
    return set(value)


def run(mode):
    """Scripted controls only. The scorer accepts independently captured requests."""
    if mode not in ("all-hit", "all-empty", "perfect"):
        raise ValueError("unknown mode")
    rows = []
    for case in plan().values():
        pool = case["pool"]
        filtered = [i for i in pool if _eligible(pool[i])]
        chosen = {"all-hit": filtered, "all-empty": [], "perfect": case["relevant"]}[mode]
        rows.append({
            "id": case["id"], "candidates": list(pool), "filtered": filtered,
            "submitted": {
                "question": case["question"],
                "memory": [{"id": i, "text": pool[i]["text"]} for i in chosen],
            },
            "timed_out": False,
        })
    return rows


def _delivery(case, row):
    pool = case["pool"]
    candidates, filtered = _ids(row["candidates"]), _ids(row["filtered"])
    if not filtered <= candidates <= pool.keys() or any(not _eligible(pool[i]) for i in filtered):
        raise ValueError("invalid candidate or filtered item")
    submitted = row["submitted"]
    if not isinstance(submitted, dict) or submitted.keys() != {"question", "memory"}:
        raise ValueError("missing or unexpected request content")
    if submitted["question"] != case["question"] or not isinstance(submitted["memory"], list):
        raise ValueError("invalid submitted request")
    delivered = {}
    for item in submitted["memory"]:
        if not isinstance(item, dict) or item.keys() != {"id", "text"}:
            raise ValueError("invalid memory item")
        iid = item["id"]
        if not isinstance(iid, str) or iid not in filtered or item["text"] != pool[iid]["text"]:
            raise ValueError("invalid submitted item")
        delivered[iid] = None
    return len(candidates), len(filtered), list(delivered)


def score(rows):
    cases = plan()
    if not isinstance(rows, list):
        raise ValueError("rows must be a list")
    counts = dict.fromkeys(("candidates", "filtered", "submitted"), 0)
    empty = injected = needed = hits = gold_count = bad = total = affected = 0
    required = {"id", "candidates", "filtered", "submitted", "timed_out"}
    for row in rows:
        if not isinstance(row, dict) or not required <= row.keys() or row["timed_out"] is not False:
            raise ValueError("invalid or timed-out turn")
        rid = row["id"]
        if not isinstance(rid, str) or rid not in cases:
            raise ValueError("duplicate or unexpected turn")
        case = cases.pop(rid)
        candidates, filtered, delivered = _delivery(case, row)
        counts["candidates"] += candidates
        counts["filtered"] += filtered
        counts["submitted"] += len(delivered)
        gold = set(case["relevant"])
        if not gold:
            empty += 1
            injected += bool(delivered)
            continue
        needed += 1
        hits += len(gold.intersection(delivered[:5]))
        gold_count += len(gold)
        irrelevant = set(delivered) - gold
        bad += len(irrelevant)
        total += len(delivered)
        affected += bool(irrelevant)
    if cases:
        raise ValueError("missing turn")
    return {
        "empty": {
            "turns": empty, "any_item_rate": injected / empty,
            "no_item_rate": (empty - injected) / empty,
        },
        "nonempty": {
            "turns": needed, "recall_at_5": hits / gold_count,
            "irrelevant_item_rate": bad / total if total else None,
            "affected_turn_rate": affected / needed,
        },
        "counts": counts,
    }


def _digest(rows):
    blob = json.dumps({"fixture": plan(), "rows": rows}, sort_keys=True,
                      separators=(",", ":"), allow_nan=False)
    return hashlib.sha256(blob.encode()).hexdigest()


def seal(rows):
    score(rows)
    return {"rows": json.loads(json.dumps(rows)), "sha256": _digest(rows)}


def replay(sealed):
    if not isinstance(sealed, dict) or sealed.keys() != {"rows", "sha256"}:
        raise ValueError("invalid sealed evidence")
    if sealed["sha256"] != _digest(sealed["rows"]):
        raise ValueError("tampered sealed evidence")
    return score(sealed["rows"])


def report():
    controls = {}
    for control in ("all-hit", "all-empty", "perfect"):
        receipts = seal(run(control))
        controls[control] = {"score": replay(receipts), "receipts": receipts}
    return {"mode": "scripted", "controls": controls}


if __name__ == "__main__":
    print(json.dumps(report(), sort_keys=True))
