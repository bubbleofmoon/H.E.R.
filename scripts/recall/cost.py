"""Compare request bytes and provider usage on a synthetic prefix-matched history."""

import argparse
import json
import math
import statistics
from pathlib import Path
from time import perf_counter_ns

_TOPICS = (
    ("deploy", "canary window moved by {n} minutes"),
    ("billing", "invoice threshold set to {n} credits"),
    ("auth", "session timeout set to {n} minutes"),
    ("search", "index refresh every {n} minutes"),
    ("backup", "snapshot retained for {n} days"),
    ("cache", "eviction policy allows {n} hits"),
    ("alerts", "routing delay set to {n} minutes"),
    ("exports", "batch capped at {n} rows"),
)
_SPEAKERS = ("Maya", "Jonas", "Priya", "Tomas", "Lena")
_RETRIES = (80, 450)
_FAILURE = 97


def plan():
    state = dict.fromkeys((topic for topic, _ in _TOPICS), 1)
    turns = []
    for t in range(1, 1001):
        topic, template = _TOPICS[(t - 1) % len(_TOPICS)]
        speaker = _SPEAKERS[(t - 1) % len(_SPEAKERS)]
        correction = t % 37 == 0
        state[topic] += 12 if correction else 1
        answer = ("correction: " if correction else "") + template.format(n=state[topic])
        source = f"{speaker} (turn {t}): {answer}"
        # Periodically probe earlier statements rather than only the latest fact.
        anchor = turns[t - 25] if t > 24 and t % 9 == 0 else {
            "source": source, "turn": t, "speaker": speaker, "answer": answer,
        }
        turns.append({
            "id": t, "turn": t, "speaker": speaker, "topic": topic, "utterance": source,
            "correction": correction, "checkpoint": t % 100 == 0,
            "question": f"In turn {anchor['turn']}, what did {anchor['speaker']} note about {topic}?",
            "source": anchor["source"], "answer": anchor["answer"],
        })
    return turns


def _wire(value):
    return json.dumps(value, ensure_ascii=False, allow_nan=False, separators=(",", ":"), sort_keys=True)


def _request(p, turns, mode):
    t, cp = p["id"], p["checkpoint"]
    recent = turns[max(0, t - (12 if cp else 3)):t]
    briefing = ["Use original anchors and cite speaker and turn."]
    if cp:
        briefing.append("Checkpoint burst: reconcile recent anchors.")
    if mode == "repeated":
        briefing = [chunk for chunk in briefing for _ in range(2)]
    tools = ["anchor_lookup"] + (["checkpoint_reconcile"] if cp else [])
    summaries = [f"Summary {q['id']}: {q['speaker']} on {q['topic']}." for q in recent[-(4 if cp else 1):]]
    digest = [f"t{q['id']}" for q in (recent if cp else recent[-1:])]
    context = [q["utterance"] for q in recent]
    if p["source"] not in context:
        context.insert(0, p["source"])
    return {
        "briefing": briefing, "context": context, "tools": tools,
        "summaries": summaries, "digest": digest, "question": p["question"],
    }


def _reply(wire):
    request = json.loads(wire)
    turn = int(request["question"].split()[2].rstrip(","))
    marker = f"(turn {turn})"
    for source in request["context"]:
        if marker in source:
            return {"answer": source.split("): ", 1)[1], "source": source}
    raise ValueError(f"anchor for turn {turn} missing from sent request")


def run(mode, clock=perf_counter_ns):
    """Measure local serialization and response only. Timeouts are scripted omissions."""
    if mode not in ("baseline", "repeated"):
        raise ValueError("unknown control")
    turns, receipts = plan(), []
    for p in turns:
        t = p["id"]
        request = _request(p, turns, mode)
        for attempt in range(1, 3 if t in _RETRIES else 2):
            start = clock()
            wire = _wire(request)
            timeout = attempt == 1 and (t in _RETRIES or t == _FAILURE)
            reply = None if timeout else _reply(wire)
            elapsed = (clock() - start) / 1_000_000
            receipts.append({
                "turn": t, "attempt_id": f"{t}:{attempt}",
                "request": json.loads(wire), "reply": reply, "timed_out": timeout,
                "elapsed_ms": elapsed,
                "usage": None, "embedding_tokens": None,
            })
    return receipts


def _size(value):
    return len(_wire(value).encode("utf-8"))


def _count(value):
    if value is not None and (type(value) is not int or value < 0):
        raise ValueError("invalid token count")
    return value


def price(usage, prices):
    """Input includes cached tokens. Embedding use is accounted for separately."""
    if usage is None:
        return None
    if not isinstance(usage, dict):
        raise ValueError("malformed usage")
    if not usage.keys() <= {"input", "cached_input", "output"}:
        raise ValueError("unknown usage field")
    inp, cached, out = (_count(usage.get(k)) for k in ("input", "cached_input", "output"))
    if inp is not None and cached is not None and cached > inp:
        raise ValueError("cached input exceeds total input")
    if None in (inp, cached, out) or prices is None:
        return None
    if len(prices) != 3 or any(type(p) not in (int, float) or p < 0 or not math.isfinite(p)
                              for p in prices):
        raise ValueError("invalid prices")
    uncached_rate, cached_rate, output_rate = prices
    return (inp - cached) * uncached_rate + cached * cached_rate + out * output_rate


def _attempts(rows, mode):
    """Reconcile physical attempts, including the two retries and the terminal timeout."""
    required = {"turn", "attempt_id", "request", "reply", "timed_out", "elapsed_ms",
                "usage", "embedding_tokens"}
    if not isinstance(rows, list) or mode not in (None, "baseline", "repeated"):
        raise ValueError("unknown control or missing attempts")
    unique = {}
    for row in rows:
        if not isinstance(row, dict) or row.keys() != required:
            raise ValueError("malformed receipt")
        key = row["attempt_id"]
        if not isinstance(key, str) or type(row["turn"]) is not int:
            raise ValueError("malformed identity")
        if key in unique and _wire(row) != _wire(unique[key]):
            raise ValueError("conflicting duplicate attempt")
        unique[key] = row

    turns = plan()
    for p in turns:
        turn = p["id"]
        if mode is None:
            first = unique.get("1:1")
            if not first:
                raise ValueError("missing first attempt")
            mode = "baseline" if first["request"] == _request(p, turns, "baseline") else "repeated"
        request = _request(p, turns, mode)
        for attempt in range(1, 3 if turn in _RETRIES else 2):
            row = unique.pop(f"{turn}:{attempt}", None)
            if not row or row["turn"] != turn or row["request"] != request:
                raise ValueError("missing attempt or changed request")
            timeout = attempt == 1 and (turn in _RETRIES or turn == _FAILURE)
            expected = None if timeout else {"answer": p["answer"], "source": p["source"]}
            if expected and expected["source"] not in request["context"]:
                raise ValueError("evidence not delivered")
            if row["timed_out"] is not timeout or row["reply"] != expected:
                raise ValueError("changed outcome or unsupported answer")
            elapsed = row["elapsed_ms"]
            if type(elapsed) not in (int, float) or not math.isfinite(elapsed) or elapsed < 0:
                raise ValueError("invalid local elapsed time")
            yield row
    if unique:
        raise ValueError("unplanned attempts")


def _measure(rows, prices):
    seen = set()
    for row in rows:
        request = row["request"]
        repeated = 0
        # Count serialized content including retried questions, excluding JSON framing.
        for value in request.values():
            for chunk in value if isinstance(value, list) else (value,):
                if chunk in seen:
                    repeated += _size(chunk)
                seen.add(chunk)
        charge = price(row["usage"], prices)
        yield {
            "turn": row["turn"], "timeout": row["timed_out"], "elapsed_ms": row["elapsed_ms"],
            "bytes": _size(request), "output_bytes": _size(row["reply"]) if row["reply"] else 0,
            "repeated_bytes": repeated, "cost": charge,
            "embedding_tokens": _count(row["embedding_tokens"]),
            **{k: _size(request[k]) for k in ("tools", "summaries", "digest")},
            **{k: (row["usage"] or {}).get(k) for k in ("input", "output", "cached_input")},
        }


def _summary(rows):
    def total(field):
        values = [row[field] for row in rows]
        return None if None in values else sum(values)

    sizes = sorted(row["bytes"] for row in rows)
    n = len(rows)
    completed = n - total("timeout")
    return {
        "turns": len({r["turn"] for r in rows}), "attempts": n,
        "completed": completed, "timeouts": total("timeout"), "supported": completed,
        "bytes": total("bytes"), "output_bytes": total("output_bytes"),
        "median": statistics.median(sizes), "p95": sizes[math.ceil(0.95 * n) - 1],
        "maximum": sizes[-1], "repeated_bytes": total("repeated_bytes"),
        "repeated_share": total("repeated_bytes") / total("bytes"),
        "overhead": {k: total(k) for k in ("tools", "summaries", "digest")},
        "elapsed_ms": total("elapsed_ms"),
        "usage_known": sum(r["input"] is not None and r["output"] is not None for r in rows),
        "input_tokens": total("input"), "output_tokens": total("output"),
        "cached_input": total("cached_input"), "embedding_tokens": total("embedding_tokens"),
        "cost": total("cost"),
    }


def report(rows, prices=None, *, mode=None):
    data = list(_measure(_attempts(rows, mode), prices))
    return {
        high: {
            "cumulative": _summary([r for r in data if r["turn"] <= high]),
            "incremental": _summary([r for r in data if low < r["turn"] <= high]),
        } for low, high in ((0, 100), (100, 500), (500, 1000))
    }


def compare(left, right):
    return {"baseline": report(left, mode="baseline"), "repeated": report(right, mode="repeated")}


def _document(receipts):
    return {"mode": "scripted", "receipts": receipts,
            "report": compare(receipts["baseline"], receipts["repeated"])}


def replay(saved):
    if (not isinstance(saved, dict) or saved.keys() != {"mode", "receipts", "report"}
            or saved["mode"] != "scripted"):
        raise ValueError("malformed synthetic report")
    receipts = saved["receipts"]
    if not isinstance(receipts, dict) or receipts.keys() != {"baseline", "repeated"}:
        raise ValueError("incomplete controls")
    computed = compare(receipts["baseline"], receipts["repeated"])
    saved_report = json.loads(_wire(saved["report"]))
    computed_report = json.loads(_wire(computed))
    if _wire(saved_report) != _wire(computed_report):
        raise ValueError("saved report does not match receipts")
    return {"mode": "scripted", "receipts": receipts, "report": computed}


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--replay", type=Path, help="recompute from a previous synthetic report")
    args = cli.parse_args()
    if args.replay:
        output = replay(json.loads(args.replay.read_text(encoding="utf-8")))
    else:
        receipts = {mode: run(mode) for mode in ("baseline", "repeated")}
        output = _document(receipts)
    print(_wire(output))
