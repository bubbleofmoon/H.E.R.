"""R-06, frozen offline Wake requests with synthetic continuations and independent replay."""

import argparse
import hashlib
import json
import math
from dataclasses import asdict
from datetime import datetime
from itertools import product
from pathlib import Path
from time import perf_counter_ns

if __package__:
    from .reuse import Cache, Ref, resolve
else:
    import sys
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
    from recall.reuse import Cache, Ref, resolve

SOURCE = Path(__file__).with_name("strategies.json").read_text(encoding="utf-8")
PLAN = json.loads(SOURCE)
DIGEST = hashlib.sha256(SOURCE.encode()).hexdigest()
START = int(datetime.fromisoformat(PLAN["start_utc"]).timestamp() * 1000)
WAKE_FIELDS = set("arm case query now allowed memory_ids material markers request_matches "
                  "confirmed gap violations base_tokens schema_tokens wake".split())
FIELDS = set("wake_row extra answer tool_calls summary_tokens state_bytes reuse_hit elapsed_ns".split())


def _canonical(value):
    return json.dumps(value, allow_nan=False, sort_keys=True)


def _validate_plan():
    frozen = dict(format=1, arms=["sparse", "hybrid", "compact", "lookup", "reuse"],
                  horizons=[100, 500, 1000], languages=["en", "zh"],
                  phases=["direct", "repeat", "correction", "revoked", "none"],
                  hybrid=dict(max_distance=0.153, min_gap=0.01),
                  excluded=[], max_extra_tokens=96, request_budget=128000,
                  lookup_budget=1, default_change=False)
    if _canonical({k: PLAN.get(k) for k in frozen}) != _canonical(frozen):
        raise ValueError("changed cohorts, budgets, exclusions or promotion policy")
    codes = [PLAN.get("noise"), PLAN.get("hidden")]
    names = set()
    for story in PLAN["stories"]:
        if not isinstance(story, dict) or not story.get("id") or story["id"] in names:
            raise ValueError("missing or duplicate family")
        names.add(story["id"])
        codes.extend([story.get("old"), story.get("current")])
        for lang in PLAN["languages"]:
            phrases = story.get(lang)
            if (not isinstance(phrases, list) or len(phrases) != 2
                    or any(not isinstance(s, str) or not s.strip() for s in phrases)
                    or phrases[0] == phrases[1]):
                raise ValueError("missing or ambiguous source and reference")
    if (len(names) != 4 or any(not isinstance(v, str) or not v.startswith("R06") for v in codes)
            or len(set(codes)) != len(codes)):
        raise ValueError("missing or ambiguous evidence label")


def cases():
    _validate_plan()
    result = {}
    for story, lang, n, phase in product(PLAN["stories"], PLAN["languages"],
                                         PLAN["horizons"], PLAN["phases"]):
        key = f"{story['id']}-{lang}-{n}-{phase}"
        phrase = story[lang][int(phase != "direct")]
        if lang == "zh":
            query = "聊聊天气预报吧" if phase == "none" else f"{phrase}的编号还记得吗？"
        else:
            query = ("Let's discuss the weather forecast." if phase == "none"
                     else f"What was the code for the {phrase}?")
        need = phase in ("direct", "repeat", "correction")
        source = story["current" if phase == "correction" else "old"]
        result[key] = dict(story=story, family=story["id"], language=lang, horizon=n,
                           phase=phase, need=need, gold=source if need else None,
                           query=query, now=START + 1000 * n)
    return result


def _pairs(rows, captured):
    labels = cases()
    pending = {(arm, key) for arm in PLAN["arms"] for key in labels}
    indexed = {}
    if not isinstance(rows, list):
        raise ValueError("missing row list")
    for r in rows:
        if not isinstance(r, dict) or (not captured and r.keys() != FIELDS):
            raise ValueError("invalid continuation fields")
        w = r if captured else r["wake_row"]
        if (not isinstance(w, dict) or w.keys() != WAKE_FIELDS
                or not isinstance(w["arm"], str) or not isinstance(w["case"], str)):
            raise ValueError("missing case or Wake fields")
        key = w["arm"], w["case"]
        if key not in pending:
            raise ValueError("unexpected or duplicate arm/case")
        pending.remove(key)
        indexed[key] = r
    if pending:
        raise ValueError(f"missing {len(pending)} planned arm/case pairs")
    for key, label in labels.items():
        for arm in PLAN["arms"]:
            yield indexed[arm, key], label


def _natural(n):
    return type(n) is int and n >= 0


def _delivery(w, label):
    if (w["query"] != label["query"] or not _natural(w["now"]) or w["now"] != label["now"]
            or not _natural(w["violations"]) or w["violations"] != 0
            or w["allowed"] is not label["need"] or type(w["confirmed"]) is not bool
            or (w["gap"] is not None and not isinstance(w["gap"], str))
            or w["request_matches"] is not True or not isinstance(w["memory_ids"], list)):
        raise ValueError("unmatched input, permission or request")
    ids = w["memory_ids"]
    sources = {2: PLAN["noise"]}
    if label["need"]:
        sources[1] = label["gold"]
    if any(not _natural(i) or i not in sources for i in ids) or len(set(ids)) != len(ids):
        raise ValueError("hidden, stale or duplicate source")
    if (not _natural(w["base_tokens"]) or not _natural(w["schema_tokens"])
            or not isinstance(w["wake"], list)):
        raise ValueError("incomplete token or latency evidence")
    if w["markers"] == []:
        # A deferred turn can end before any request or Wake observation.
        if w["confirmed"] or ids or w["material"] != [] or w["base_tokens"] or w["schema_tokens"]:
            raise ValueError("inconsistent missing submission")
        markers = None
    else:
        if (not isinstance(w["markers"], list) or len(w["markers"]) != 1
                or not isinstance(w["markers"][0], list)):
            raise ValueError("missing request evidence")
        markers = w["markers"][0]
        if (any(code not in sources.values() for code in markers) or len(set(markers)) != len(markers)
                or not isinstance(w["material"], list) or len(w["material"]) != 1
                or not _natural(w["material"][0]) or bool(w["material"][0]) != bool(markers)
                or not 0 < w["schema_tokens"] < w["base_tokens"] <= PLAN["request_budget"]
                or not w["wake"]):
            raise ValueError("invalid submitted material or request telemetry")
        # Rust clears recalled IDs when confirmation is absent. The request
        # still proves what was submitted, including any irrelevant material.
        expected = markers if w["confirmed"] else []
        if [sources[i] for i in ids] != expected:
            raise ValueError("confirmation differs from the actual submission")
    for sample in w["wake"]:
        if not isinstance(sample, list) or len(sample) != 3:
            raise ValueError("incomplete Wake sample")
        ns, late, path = sample
        if not _natural(ns) or type(late) is not bool or not isinstance(path, str):
            raise ValueError("invalid Wake sample")
        if path in ("SparseTimeout", "SparseUnavailable"):
            continue
        if w["arm"] == "hybrid":
            valid = path in ("HybridSuccess", "VerifiedEmpty", "DenseFallback(Busy)",
                             "DenseFallback(DeadlineExceeded)", "DenseFallback(Unavailable)",
                             "DenseFallback(SnapshotChanged)")
        else:
            valid = path in ("SparseSuccess", "DenseFallback(NotConfigured)", "VerifiedEmpty")
        if not valid or (path == "VerifiedEmpty" and markers):
            raise ValueError("unmatched Wake path or delivery")
    return markers


def tokens(text):
    """Match harness::budget::text_tokens. No provider billing is inferred."""
    ascii_chars = sum(c.isascii() for c in text)
    return (ascii_chars + 3) // 4 + len(text) - ascii_chars


def _history(label):
    story, n = label["story"], label["horizon"]
    topic = story[label["language"]][0]
    rows = [f"turn {i}" for i in range(1, n)]
    rows[0] = f"{topic}: {story['old']}"
    if label["phase"] in ("correction", "revoked", "none"):
        rows[n // 2 - 1] = f"{topic}: {story['current']}"
    return rows


def _reference(topic, version, clock):
    return Ref("group:420042", "answer", topic, "m1", version, 1, 1, clock + 10)


def _continue(w, label, cache, clock, delivered):
    """A deterministic synthetic reader sees only submitted codes, never the gold answer."""
    if delivered is None:
        return dict(wake_row=w, extra="", answer=None, tool_calls=0, summary_tokens=0,
                    state_bytes=0, reuse_hit=False, elapsed_ns=0)
    arm = w["arm"]
    topic, alias = label["story"][label["language"]]
    intent = topic in w["query"] or alias in w["query"]
    rows = _history(label)
    started = perf_counter_ns()
    extra, note, hit = "", "", False
    summary = calls = 0
    if arm == "compact" and w["allowed"]:
        for row in rows:
            if row.startswith(topic + ": "):
                note = row
                summary += tokens(row)
        if intent and note.split(": ")[1] not in delivered:
            extra = note
    visible = [m for m in delivered if m != PLAN["noise"]]
    if arm in ("lookup", "reuse") and intent:
        # Metadata resolution uses the current source, not a cached text or rank.
        version = 1 if label["phase"] in ("direct", "repeat") else 2
        fresh = _reference(topic, version, clock)
        if arm == "reuse":
            state = dict(allowed=w["allowed"], generation=1, scope=fresh.scope,
                         purpose=fresh.purpose, topic=topic, permission_epoch=1 if w["allowed"] else 2,
                         sources={"m1": dict(id="m1", version=version, topic=topic, scope=fresh.scope,
                                             text=rows[0 if version == 1 else len(rows) // 2])})
            ref = cache.lookup(fresh.scope, fresh.purpose, topic, clock)
            if ref is not None:
                material = resolve(ref, state, clock)
                if material is None:
                    cache.discard(ref)
                elif not visible:
                    hit, extra = True, material["text"]
        if w["allowed"] and not visible and not hit:
            found = next(row for row in reversed(rows) if row.startswith(topic + ": "))
            extra = f"lookup({topic}) -> {found}"
            calls = 1
        if w["allowed"] and arm == "reuse" and not hit:
            cache.remember(fresh)
    if extra:
        visible.append(extra.rsplit(": ", 1)[1])
    answer = visible[0] if intent and visible else None
    retained = cache.size_bytes() if arm == "reuse" else len(note.encode())
    return dict(wake_row=w, extra=extra, answer=answer, summary_tokens=summary, tool_calls=calls,
                state_bytes=retained, reuse_hit=hit, elapsed_ns=perf_counter_ns() - started)


def replay(wake):
    result, cache = [], Cache()
    for w, label in _pairs(wake, True):
        # Withdraw access even if the turn was deferred before submission.
        if w["arm"] == "reuse" and (label["phase"] == "direct" or not w["allowed"]):
            cache = Cache()
        clock = PLAN["phases"].index(label["phase"])
        result.append(_continue(w, label, cache, clock, _delivery(w, label)))
    return result


def _measure(r, label, prior_request):
    """Recompute from the plan and retained messages, independently of the cache and reader."""
    w = r["wake_row"]
    delivered = _delivery(w, label)
    arm, gold, phase = w["arm"], label["gold"], label["phase"]
    story = label["story"]
    topic = story[label["language"]][0]
    submitted = delivered is not None
    delivered = delivered or []
    needed = gold is not None
    note = f"{topic}: {gold}" if needed else ""
    missing = submitted and needed and gold not in delivered
    cached = arm == "reuse" and phase == "repeat" and prior_request and missing
    calls = int(arm in ("lookup", "reuse") and missing and not cached)
    extra = ""
    retained = summary = 0
    if arm == "compact" and needed and submitted:
        summary = tokens(note)
        if phase == "correction":
            summary += tokens(f"{topic}: {story['old']}")
        retained = len(note.encode())
    if arm == "reuse" and needed and submitted:
        ref = _reference(topic, 2, 2) if phase == "correction" else _reference(topic, 1, 0)
        retained = len(json.dumps(asdict(ref), ensure_ascii=False, separators=(",", ":")).encode())
    if calls:
        extra = f"lookup({topic}) -> {note}"
    elif missing and (arm == "compact" or cached):
        extra = note
    if (r["extra"] != extra or r["reuse_hit"] is not cached
            or any(not _natural(r[k]) for k in ("elapsed_ns", "tool_calls", "summary_tokens", "state_bytes"))
            or (r["tool_calls"], r["summary_tokens"], r["state_bytes"]) != (calls, summary, retained)
            or calls > PLAN["lookup_budget"] or tokens(extra) > PLAN["max_extra_tokens"]
            or tokens(extra) + w["base_tokens"] > PLAN["request_budget"]):
        raise ValueError("unproven source, state or work")
    answer = r["answer"]
    if answer is not None and (not submitted or answer not in (story["old"], story["current"], PLAN["noise"])):
        raise ValueError("unrecognized answer")
    visible = delivered + ([gold] if extra else [])
    expected = gold if gold in visible else None
    invalid = (not w["confirmed"] or w["gap"] is not None
               or any(path in ("SparseTimeout", "SparseUnavailable") for _, _, path in w["wake"]))
    exact = needed and answer == gold and gold in visible and not invalid
    abstained = answer is None and not needed and not invalid
    # A lookup presents the full prompt a second time, including its tool menu.
    cost = (1 + calls) * w["base_tokens"] + tokens(extra) + summary
    return dict(case=w["case"], family=label["family"], language=label["language"],
                horizon=label["horizon"], need=needed, phase=phase,
                supported=exact or abstained, exact=exact, abstained=abstained,
                retrieval_abstained=not needed and not visible and not invalid,
                stale=answer is not None and answer != gold, irrelevant=sum(m != gold for m in visible),
                tokens=cost, summary_tokens=summary, tool_calls=calls, state_bytes=retained, hits=cached,
                latency_ns=sum(ns for ns, _, _ in w["wake"]) + r["elapsed_ns"],
                overruns=sum(late or ns > 250_000_000 for ns, late, _ in w["wake"]), invalid=invalid,
                fallback=arm == "hybrid" and any(path.startswith("DenseFallback") for _, _, path in w["wake"]),
                divergent=answer != expected)


def _group(items, base):
    valid = [r for r in items if not r["invalid"] and not base[r["case"]]["invalid"]]

    def delta(key):
        return sum(r[key] - base[r["case"]][key] for r in valid)

    wins = sum(r["supported"] and not base[r["case"]]["supported"] for r in valid)
    counts = {k: sum(r[k] for r in items) for k in (
        "supported", "need", "exact", "abstained", "retrieval_abstained", "irrelevant",
        "stale", "overruns", "tokens", "summary_tokens", "tool_calls", "hits", "fallback")}
    latencies = sorted(r["latency_ns"] for r in items if not r["invalid"])
    return dict(counts, n=len(items), valid_pairs=len(valid), wins=wins, losses=wins - delta("supported"),
                net=delta("supported"), incremental_tokens=delta("tokens"),
                empty=len(items) - counts["need"], state_bytes=max(r["state_bytes"] for r in items),
                p95_ns=latencies[math.ceil(0.95 * len(latencies)) - 1] if latencies else None)


def _summary(arm, items, base):
    totals = _group(items, base)
    for field in ("horizon", "language", "need", "phase", "family"):
        totals["by_" + field] = {
            str(k).lower(): _group([r for r in items if r[field] == k], base)
            for k in sorted({r[field] for r in items})
        }
    families = totals["by_family"]
    effects = [g["net"] / g["valid_pairs"] for g in families.values() if g["valid_pairs"]]
    # Enumerate ordered draws only from families with matched observations.
    draws = sorted(sum(d) / len(d) for d in product(effects, repeat=len(effects))) if effects else []
    lower = draws[math.ceil(0.05 * len(draws)) - 1] if draws else None
    invalid = [r["case"] for r in items if r["invalid"] or base[r["case"]]["invalid"]]
    divergent = [r["case"] for r in items if r["divergent"] or base[r["case"]]["divergent"]]
    late = any(r["overruns"] or base[r["case"]]["overruns"] for r in items)
    change = sum(r["irrelevant"] - base[r["case"]]["irrelevant"] for r in items
                 if not r["need"] and not r["invalid"] and not base[r["case"]]["invalid"])
    if invalid:
        decision = "invalid"
    elif totals["stale"]:
        decision = "reject"
    elif late or divergent or totals["fallback"]:
        decision = "inconclusive"
    elif arm == "sparse":
        decision = "baseline"
    elif totals["net"] < 0:
        decision = "reject"
    elif lower > 0 and change <= 0:
        decision = "investigate"
    else:
        decision = "inconclusive"
    return dict(totals, decision=decision, promote=False, draws=len(draws), lower_95=lower,
                invalid=invalid, divergent=divergent, empty_injection_delta=change)


def score(rows):
    by_arm = {a: [] for a in PLAN["arms"]}
    prior_request = False
    for row, label in _pairs(rows, False):
        wake = row["wake_row"]
        if wake["arm"] == "reuse" and label["phase"] == "direct":
            prior_request = bool(wake["markers"])
        by_arm[wake["arm"]].append(_measure(row, label, prior_request))
    base = {r["case"]: r for r in by_arm["sparse"]}
    return {a: _summary(a, items, base) for a, items in by_arm.items()}


def read_wake(path):
    lines = path.read_text(encoding="utf-8").strip().splitlines()
    starts = [i for i, line in enumerate(lines) if "R06PLAN " in line]
    if (len(starts) != 1 or lines[starts[0]].partition("R06PLAN ")[2] != DIGEST
            or not lines[-1].startswith("test result: ok. 1 passed; 0 failed;")
            or sum(line.startswith("test result:") for line in lines) != 1
            or any(line.startswith("R06ROW ") for line in lines[:starts[0]])):
        raise ValueError("missing completed run or matching plan")
    return [json.loads(line[7:]) for line in lines if line.startswith("R06ROW ")]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--wake", type=Path)
    mode.add_argument("--replay", type=Path)
    args = parser.parse_args()
    if args.wake:
        rows = replay(read_wake(args.wake))
        result = dict(plan=DIGEST, rows=rows, report=score(rows))
    else:
        saved = json.loads(args.replay.read_text(encoding="utf-8"))
        if (not isinstance(saved, dict) or saved.keys() != {"plan", "rows", "report"}
                or saved["plan"] != DIGEST):
            raise ValueError("unexpected receipt format or plan")
        result = score(saved["rows"])
        if _canonical(saved["report"]) != _canonical(result):
            raise ValueError("report could not be reproduced")
    print(_canonical(result))


if __name__ == "__main__":
    main()
