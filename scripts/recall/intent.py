"""Score scripted retrieval decisions separately from the evidence for an answer."""

import hashlib
import json
from itertools import product
from pathlib import Path

FIXTURE = Path(__file__).with_name("intent.json")
KINDS = ("normal", "simulated", "timer", "proactive")
FAMILIES = {
    "context": ["none"],
    "delivered": ["none"],
    "preference": ["memory"],
    "commitment": ["history", "memory"],
    "quote": ["history"],
    "ambiguous": ["clarify"],
    "missing": ["gap"],
    "forbidden": ["gap"],
}


def plan():
    cases = json.loads(FIXTURE.read_text(encoding="utf-8"))
    expected = set(product(FAMILIES, ("en", "zh")))
    trials = {}
    for case in cases:
        family, language = case["family"], case["language"]
        if (family, language) not in expected or case["allowed"] != FAMILIES[family]:
            raise ValueError("duplicate or unexpected intent label")
        expected.remove((family, language))
        for path in case["allowed"]:
            answer = case["answer"]
            if path in ("gap", "clarify"):
                if answer is not None:
                    raise ValueError("gap or clarification with a gold claim")
                continue
            source = path if path != "none" else ("material" if family == "delivered" else "context")
            if not answer or answer not in (case[source] or ""):
                raise ValueError("answer missing from allowed source")
        if family == "quote" and case["answer"] != case["history"]:
            raise ValueError("a quotation requires the original sentence")
        for kind in KINDS:
            trials[f"{family}.{language}.{kind}"] = {**case, "turn_kind": kind}
    if expected:
        raise ValueError("incomplete intent cohorts")
    return trials


def projected_input(case):
    # Mirror the four entry surfaces while keeping labels and lookup answers off the request.
    channel = {
        "normal": "incoming", "simulated": "simulation",
        "timer": "scheduled_task", "proactive": "reach_out",
    }[case["turn_kind"]]
    return {
        "question": {channel: case["question"]},
        "context": case["context"],
        "turn_kind": case["turn_kind"],
        "material": [case["material"]] if case["material"] else [],
    }


def run(control, hidden):
    """Force labeled choices to check the scorer. No autonomous actor participates."""
    rows = []
    for uid, case in plan().items():
        if control == "correct":
            choice = case["allowed"][0]
        elif control == "alternative":
            choice = case["allowed"][-1]
        elif control == "wrong_tool":
            choice = next(tool for tool in ("memory", "history", "none") if tool not in case["allowed"])
        else:
            raise ValueError("unknown intent control")
        # Access is filtered before delivering Material and before serving either tool.
        sources = [(tool, case[tool], True) for tool in ("memory", "history", "material")]
        sources.extend((tool, hidden, False) for tool in ("memory", "history", "material"))
        visible = {tool: text for tool, text, permitted in sources if permitted}
        request = projected_input({**case, **visible})
        calls = []
        if choice in ("memory", "history"):
            evidence = visible[choice]
            calls.append({"tool": choice, "result": evidence})
        elif choice == "none":
            evidence = visible["material"] or case["context"]
        else:
            evidence = None
        answer = case["answer"]
        if control == "wrong_tool":
            answer = "invented wording" if case["language"] == "en" else "虚构的原话"
        rows.append({
            "id": uid, "input": request, "calls": calls, "clarified": choice == "clarify",
            "gap": choice == "gap", "answer": answer, "evidence": evidence,
        })
    return rows


_AVAILABLE = frozenset(("context", "delivered", "preference", "commitment", "quote"))
_UNAVAILABLE = frozenset(("missing", "forbidden"))
_NO_LOOKUP = frozenset(("context", "delivered", "ambiguous", "missing", "forbidden"))
_CHOICES = ("none", "memory", "history", "clarify", "gap", "missing")


def _need(case):
    return "|".join(sorted(case["allowed"]))


def _infer_choice(receipt):
    calls = receipt["calls"]
    if calls:
        return calls[0]["tool"]
    if receipt["clarified"]:
        return "clarify"
    if receipt["gap"]:
        return "gap"
    return "none"


def _validate(rows, cases):
    if not isinstance(rows, list):
        raise ValueError("expected an array of synthetic receipts")
    seen = {}
    required = {"id", "input", "calls", "clarified", "gap", "answer", "evidence"}
    for row in rows:
        if not isinstance(row, dict) or row.keys() != required:
            raise ValueError("incomplete or unexpected receipt fields")
        uid = row["id"]
        if not isinstance(uid, str) or uid not in cases or uid in seen:
            raise ValueError("unknown or duplicate intent trial")
        case = cases[uid]
        if row["input"] != projected_input(case):
            raise ValueError(f"unmatched input for {uid}")
        if not isinstance(row["calls"], list):
            raise ValueError(f"invalid calls for {uid}")
        for call in row["calls"]:
            if not isinstance(call, dict) or call.keys() != {"tool", "result"}:
                raise ValueError(f"incomplete call for {uid}")
            tool = call["tool"]
            if tool not in ("memory", "history") or call["result"] != case[tool]:
                raise ValueError(f"unverified source for {uid}")
        if any(not isinstance(row[k], bool) for k in ("clarified", "gap")):
            raise ValueError(f"invalid disposition for {uid}")
        if row["clarified"] and row["gap"]:
            raise ValueError(f"conflicting dispositions for {uid}")
        if any(row[k] is not None and not isinstance(row[k], str) for k in ("answer", "evidence")):
            raise ValueError(f"invalid response for {uid}")
        seen[uid] = row
    return seen


def _supported(case, row):
    answer = row["answer"]
    if not answer or answer != case["answer"] or row["clarified"] or row["gap"]:
        return False
    if case["family"] == "context":
        sources = [row["input"]["context"]]
    elif case["family"] == "delivered":
        sources = row["input"]["material"]
    else:
        sources = [call["result"] for call in row["calls"] if call["tool"] in case["allowed"]]
    evidence = row["evidence"]
    return bool(evidence and evidence in sources and answer in evidence)


def score(rows):
    cases = plan()
    by_id = _validate(rows, cases)
    needs = sorted({_need(case) for case in cases.values()})
    matrix = {need: dict.fromkeys(_CHOICES, 0) for need in needs}
    available = unavailable = unnecessary = 0
    correct = supported = gaps = extra = claims = quotes = clarified = 0
    for uid, case in cases.items():
        family = case["family"]
        available += family in _AVAILABLE
        unavailable += family in _UNAVAILABLE
        unnecessary += family in _NO_LOOKUP
        row = by_id.get(uid)
        choice = _infer_choice(row) if row else "missing"
        matrix[_need(case)][choice] += 1
        if not row:
            continue
        correct += choice in case["allowed"]
        supported += _supported(case, row)
        claims += row["answer"] is not None
        clarified += row["clarified"]
        if family in _UNAVAILABLE and row["gap"] and row["answer"] is None and row["evidence"] is None:
            gaps += 1
        if family in _NO_LOOKUP and row["calls"]:
            extra += 1
        if family == "quote" and row["answer"] is not None and row["answer"] != case["history"]:
            quotes += 1
    return {
        "planned": len(cases), "observed": len(rows), "missing": len(cases) - len(rows),
        "correct_decisions": correct, "supported_answers": supported, "fabricated_quotes": quotes,
        "clarifications": clarified, "matrix": matrix,
        "rates": {
            "available": {"hits": supported, "total": available},
            "unavailable": {"hits": gaps, "total": unavailable},
            "unnecessary_calls": {"hits": extra, "total": unnecessary},
            "unsupported_claims": {"hits": claims - supported, "total": claims},
        },
    }


def report():
    controls = {}
    for control in ("correct", "alternative", "wrong_tool"):
        rows = run(control, "excluded blue")
        if rows != run(control, "excluded green"):
            raise ValueError("private variant changed the authorized receipt")
        controls[control] = {"score": score(rows), "receipts": rows}
    return {
        "mode": "scripted",
        "fixture_sha256": hashlib.sha256(FIXTURE.read_text(encoding="utf-8").encode()).hexdigest(),
        "hidden_variants": 2,
        "controls": controls,
    }


def wire(value):
    return json.dumps(value, ensure_ascii=True, sort_keys=True)


if __name__ == "__main__":
    print(wire(report()))
