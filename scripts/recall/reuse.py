"""Paired, disposable reference reuse with authorization at selection and delivery."""

import argparse
import json
from collections import OrderedDict
from dataclasses import asdict, dataclass
from pathlib import Path
from time import perf_counter_ns

CASES = ("repeat", "shift", "correction", "expiry", "generation", "clear", "restore",
         "revoked", "regrant", "scope", "purpose", "held", "timeout", "unavailable")
BUDGET = 2
LIFETIME = 10
ROUTE = "synthetic-sparse"
PURPOSE = "answer"
SOURCE = "m1"


def _wire(value):
    return json.dumps(value, ensure_ascii=False, allow_nan=False, sort_keys=True, separators=(",", ":"))


def _bytes(value):
    return len(_wire(value).encode("utf-8"))


@dataclass(frozen=True)
class Ref:
    scope: str
    purpose: str
    topic: str
    source_id: str
    version: int
    generation: int
    permission_epoch: int
    expires: int


class Cache:
    def __init__(self, limit=2):
        if limit < 1:
            raise ValueError("positive capacity required")
        self.limit = limit
        self._data = OrderedDict()

    def remember(self, ref):
        if not isinstance(ref, Ref):
            raise TypeError("ref must be Ref")
        key = (ref.scope, ref.purpose, ref.topic)
        self._data.pop(key, None)
        self._data[key] = ref
        while len(self._data) > self.limit:
            self._data.popitem(last=False)

    def lookup(self, scope, purpose, topic, now):
        key = (scope, purpose, topic)
        ref = self._data.get(key)
        if ref is None:
            return None
        if now >= ref.expires:
            self._data.pop(key, None)
            return None
        self._data.move_to_end(key)
        return ref

    def discard(self, ref):
        self._data.pop((ref.scope, ref.purpose, ref.topic), None)

    def __len__(self):
        return len(self._data)

    def size_bytes(self):
        return sum(_bytes(asdict(ref)) for ref in self._data.values())


def resolve(ref, state, now):
    if not isinstance(ref, Ref) or not isinstance(state, dict) or state.get("allowed") is not True:
        return None
    if type(now) is not int or now >= ref.expires:
        return None
    for key in ("scope", "purpose", "topic", "generation", "permission_epoch"):
        if state.get(key) != getattr(ref, key):
            return None
    sources = state.get("sources")
    if not isinstance(sources, dict):
        return None
    source = sources.get(ref.source_id)
    if not isinstance(source, dict) or not isinstance(source.get("text"), str) or not source["text"]:
        return None
    if (source.get("id"), source.get("version"), source.get("scope"), source.get("topic")) != (
        ref.source_id, ref.version, ref.scope, ref.topic
    ):
        return None
    return source


def _state(topic="gallery", scope="a", purpose=PURPOSE, generation=1, epoch=1,
           version=1, text="Open on Friday"):
    source = {"id": SOURCE, "scope": scope, "topic": topic, "version": version, "text": text}
    return {"scope": scope, "purpose": purpose, "topic": topic, "allowed": True,
            "generation": generation, "permission_epoch": epoch, "sources": {SOURCE: source}}


def _race(case):
    if case == "shift":
        return _state(topic="books", text="Meet by the library")
    if case == "correction":
        return _state(version=2, text="Correction, open on Saturday")
    if case == "generation":
        return _state(generation=2, text="Open on Monday")
    if case == "restore":
        return _state(generation=3, text="Restored note for Tuesday")
    if case == "regrant":
        return _state(epoch=3, text="Newly authorized original")
    if case == "scope":
        return _state(scope="b", text="Other conversation")
    if case == "purpose":
        return _state(purpose="summary")
    state = _state()
    if case == "revoked":
        state.update(allowed=False, permission_epoch=2)
    if case == "clear":
        state.update(generation=2, sources={})
    if case == "unavailable":
        del state["sources"][SOURCE]["text"]
    return state


def _authorized(state):
    return state["allowed"] and state["scope"] == "a" and state["purpose"] == PURPOSE


def _select(state, now):
    if not _authorized(state):
        return None
    source = state["sources"].get(SOURCE)
    if not source or not source.get("text"):
        return None
    return Ref(state["scope"], state["purpose"], state["topic"], source["id"], source["version"],
               state["generation"], state["permission_epoch"], now + LIFETIME)


def _request(topic, evidence, held, previous_memory):
    return {"topic": topic, "held": held, "context": previous_memory if held else [],
            "memory": [evidence["text"]] if evidence and evidence["id"] not in held else []}


def _run(case, mode):
    # Both controls saw the same earlier turn. Account only for this turn's work.
    seed = _state()
    cache = Cache(limit=2)
    if mode == "reuse":
        cache.remember(_select(seed, 0))
    start = perf_counter_ns()
    timeout = case == "timeout"
    topic = "missing" if timeout else seed["topic"]
    ref = cache.lookup("a", PURPOSE, topic, 1)
    cached = ref is not None
    queries = int(not cached)
    if not cached and not timeout:
        ref = _select(seed, 1)

    current = _race(case)
    now = LIFETIME + 1 if case == "expiry" else 2
    checked = rejected = validation_ns = 0
    evidence = None
    while ref is not None:
        checking = perf_counter_ns()
        evidence = resolve(ref, current, now)
        validation_ns += perf_counter_ns() - checking
        checked += 1
        if evidence is not None:
            break
        cache.discard(ref)
        rejected += 1
        if not _authorized(current) or checked >= BUDGET or queries >= BUDGET:
            break
        queries += 1
        ref = _select(current, now)
    if evidence and mode == "reuse":
        cache.remember(ref)
    previous = _request(seed["topic"], seed["sources"][SOURCE], [], [])["memory"] if case == "held" else []
    held = [SOURCE] if previous and evidence == seed["sources"][SOURCE] else []
    request = _request(current["topic"], evidence, held, previous)
    visible = request["memory"] + request["context"]
    request_bytes = _bytes(request)
    return {
        "case": case, "arm": mode, "route": ROUTE, "topic": current["topic"],
        "answer": visible[0] if visible else None, "evidence": evidence,
        "previous_memory": previous, "context": request["context"],
        "reference": asdict(ref) if evidence else None,
        "memory": request["memory"], "held": held, "hits": int(cached and not rejected),
        "queries": queries, "rejected": rejected, "revalidations": checked,
        "timed_out": timeout, "reference_bytes": cache.size_bytes(), "request_bytes": request_bytes,
        "elapsed_ns": perf_counter_ns() - start, "validation_ns": validation_ns,
        "embedding_calls": 0,
    }


def run(mode):
    if mode not in ("fresh", "reuse"):
        raise ValueError("unknown recall arm")
    return [_run(case, mode) for case in CASES]


def _metrics(rows, mode):
    if not isinstance(rows, list) or len(rows) != len(CASES):
        raise ValueError("missing or duplicate case")
    for case, row in zip(CASES, rows, strict=True):
        if not isinstance(row, dict) or row.get("case") != case or row.get("arm") != mode:
            raise ValueError("unmatched case or control")
        # Grade against the authorized snapshot independently of the selected ID.
        state = _race(case)
        absent = case in ("clear", "scope", "purpose", "revoked", "timeout", "unavailable")
        original = None if absent else state["sources"][SOURCE]
        held = [SOURCE] if case == "held" else []
        previous = [_state()["sources"][SOURCE]["text"]] if held else []
        request = _request(state["topic"], original, held, previous)
        if (row.get("previous_memory") != previous or row.get("context") != request["context"]
                or row.get("evidence") != original or row.get("answer") != (original and original["text"])
                or row.get("held") != held or row.get("memory") != request["memory"]
                or row.get("request_bytes") != _bytes(request)):
            raise ValueError("stale, missing or duplicated evidence")
        replay = _run(case, mode)
        if row.keys() != replay.keys():
            raise ValueError("missing record")
        for key in ("validation_ns", "elapsed_ns"):
            if type(row[key]) is not int or row[key] < 0:
                raise ValueError("invalid timing")
            replay[key] = row[key]
        if _wire(row) != _wire(replay) or row["validation_ns"] > row["elapsed_ns"]:
            raise ValueError("inconsistent receipt")
        if max(row["queries"], row["revalidations"]) > BUDGET:
            raise ValueError("lookup budget exceeded")
    fields = ("hits", "rejected", "queries", "revalidations", "elapsed_ns", "validation_ns",
              "reference_bytes", "request_bytes", "embedding_calls")
    return {
        **{key: sum(row[key] for row in rows) for key in fields},
        "peak_reference_bytes": max(row["reference_bytes"] for row in rows),
        "supported": sum(row["answer"] is not None for row in rows),
        "timeouts": sum(row["timed_out"] for row in rows),
    }


def compare(left, right):
    fresh, reuse = _metrics(left, "fresh"), _metrics(right, "reuse")
    for first, second in zip(left, right, strict=True):
        if any(first[k] != second[k] for k in ("answer", "evidence", "route", "timed_out",
                                                "held", "previous_memory", "context", "memory", "embedding_calls")):
            raise ValueError("unmatched strategy results")
        if second["request_bytes"] > first["request_bytes"]:
            raise ValueError("increased prompt cost")
    return {"avoided_queries": fresh["queries"] - reuse["queries"], "fresh": fresh, "reuse": reuse}


def _document(receipts):
    return {"mode": "scripted", "receipts": receipts,
            "report": compare(receipts["fresh"], receipts["reuse"])}


def replay(saved):
    if (not isinstance(saved, dict) or saved.keys() != {"mode", "receipts", "report"}
            or saved["mode"] != "scripted"):
        raise ValueError("malformed synthetic report")
    receipts = saved["receipts"]
    if not isinstance(receipts, dict) or receipts.keys() != {"fresh", "reuse"}:
        raise ValueError("incomplete controls")
    computed = compare(receipts["fresh"], receipts["reuse"])
    saved_report = json.loads(_wire(saved["report"]))
    computed_report = json.loads(_wire(computed))
    if _wire(saved_report) != _wire(computed_report):
        raise ValueError("saved report does not match receipts")
    return {"mode": "scripted", "receipts": receipts, "report": computed}


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--replay", type=Path, help="recompute over captured synthetic receipts")
    args = cli.parse_args()
    if args.replay:
        output = replay(json.loads(args.replay.read_text(encoding="utf-8")))
    else:
        receipts = {arm: run(arm) for arm in ("fresh", "reuse")}
        output = _document(receipts)
    print(_wire(output))
