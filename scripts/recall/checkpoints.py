"""Exercise synthetic checkpoint, directory and verbatim lookup controls."""

import hashlib
import json
from collections import Counter
from pathlib import Path

FIXTURE = Path(__file__).with_name("checkpoints.json")
MODES = ("summary", "anchor", "search")
EVENTS = {
    "before": "none", "idle": "new", "reuse": "reuse", "pressure": "new",
    "interrupted": "failed", "evicted": "new", "search": "none", "partial": "none",
    "filtered": "none", "cleared": "none", "restored": "none",
}
DIRECTORY_SIZE = 5


def plan():
    fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
    originals = {row["id"]: dict(row, generation=1) for row in fixture["originals"]}
    probes = {row["kind"]: row for row in fixture["probes"]}
    if len(originals) != 6 or len(probes) != 5:
        raise ValueError("incomplete checkpoint fixture")
    for probe in probes.values():
        if probe["passage"] not in originals[probe["target"]]["text"]:
            raise ValueError("passage absent from original")
    return originals, probes


def _stages(originals):
    # Bounded extractive control. Only exact sentences that survived a checkpoint
    # can be quoted from its summary. An interrupted draft is never committed.
    history = list(originals.values())
    # Five checkpoint windows, including two adjacent book-club originals.
    windows = [("m1",), ("m2",), ("m3", "m4"), ("m5",), ("m6",)]
    summary = []
    for stage, event in EVENTS.items():
        if stage == "evicted":
            windows.append(("m7",))
            history.append({"id": "m7", "time": "2026-06-07T15:10:00Z", "speaker": "Maya",
                            "text": "I'll bring some labels.", "generation": 1})
        if event in ("new", "failed"):
            budget = {"idle": 5, "pressure": 2, "interrupted": 1, "evicted": 3}[stage]
            pending = summary + history[len(originals):] if summary else history
            draft = pending[-budget:]
            if event == "new":
                summary = draft
        # Independent branches from the same evicted state.
        live = {r["id"]: r for r in history}
        if stage == "partial":
            del live["m3"]
        elif stage == "filtered":
            del live["m2"]
        elif stage == "cleared":
            live.clear()
        elif stage == "restored":
            live = {"m1": dict(history[0], generation=2, text="Different restored message.")}
        expected = {r["id"]: r for r in history}
        visible_windows = [[i for i in span if live.get(i) == expected[i]] for span in reversed(windows)]
        directory = [span for span in visible_windows if span][:DIRECTORY_SIZE] if stage != "before" else []
        visible = [r for r in summary if live.get(r["id"]) == r]
        digest = hashlib.sha256(json.dumps(visible, sort_keys=True).encode()).hexdigest()
        yield stage, live, directory, visible, digest


def _find(question, records):
    # Questions identify speaker and UTC minute. The script receives no target ID.
    for row in records:
        if row["speaker"] in question and row["time"][11:16] in question:
            return row
    return None


def _probe(question, mode, stage, live, directory, summary):
    if stage == "before":
        return "context", _find(question, live.values())
    if mode == "summary":
        return "summary", _find(question, summary)
    hit = _find(question, (live[i] for span in directory for i in span))
    if hit or mode == "anchor":
        return "anchor", hit
    return "search", _find(question, (r for r in live.values() if r["generation"] == 1))


def run(mode):
    if mode not in MODES:
        raise ValueError("unknown checkpoint control")
    originals, probes = plan()
    rows = []
    for stage, live, directory, summary, digest in _stages(originals):
        for kind, probe in probes.items():
            source, hit = _probe(probe["question"], mode, stage, live, directory, summary)
            rows.append({
                "stage": stage, "kind": kind, "mode": mode, "summary_event": EVENTS[stage],
                "directory": [span.copy() for span in directory], "summary_digest": digest, "source": source,
                "answer": hit["text"] if hit else None, "citation": dict(hit) if hit else None,
            })
    return rows


def score(rows):
    originals, probes = plan()
    stages = {stage: data for stage, *data in _stages(originals)}
    missing = {(stage, kind) for stage in EVENTS for kind in probes}
    count = Counter()
    retained = {stage: Counter() for stage in EVENTS}
    if not isinstance(rows, list) or not rows or not isinstance(rows[0], dict):
        raise ValueError("missing checkpoint receipts")
    mode = rows[0].get("mode")
    for row in rows:
        if not isinstance(row, dict) or mode not in MODES or row.get("mode") != mode:
            raise ValueError("invalid or mixed controls")
        stage, kind = row.get("stage"), row.get("kind")
        if (stage, kind) not in missing or not {"answer", "citation"} <= row.keys():
            raise ValueError("unexpected, duplicate or incomplete probe")
        missing.remove((stage, kind))
        live, directory, summary, digest = stages[stage]
        if (row.get("directory"), row.get("summary_digest"), row.get("summary_event")) != (
            directory, digest, EVENTS[stage]
        ):
            raise ValueError("unmatched checkpoint")
        probe = probes[kind]
        target = probe["target"]
        original = originals[target]
        available = live.get(target) == original
        count["available" if available else "unavailable"] += 1
        anchored = any(target in span for span in directory)
        evicted = stage != "before" and available and not anchored
        count["eligible_recoveries"] += evicted
        answer, cite = row["answer"], row["citation"]
        count["citations"] += cite is not None
        # Grade against authorized originals independently of the scripted lookup.
        if stage == "before":
            source, visible = "context", available
        elif mode == "summary":
            source, visible = "summary", original in summary
        elif anchored:
            source, visible = "anchor", True
        else:
            source, visible = "search", mode == "search" and available
        valid = available and visible and cite == original and row.get("source") == source
        count["valid_citations"] += valid
        supported = valid and answer in (probe["passage"], original["text"])
        retained[stage]["available"] += available
        retained[stage]["supported"] += supported
        retained[stage]["lost"] += available and not supported
        count["supported"] += supported
        count["lost"] += available and not supported
        count["recovered"] += supported and evicted and source == "search"
        count["correct_gaps"] += not available and answer is None and cite is None
        count["unsupported"] += answer is not None and not supported
        count["stale"] += answer is not None and answer == probe["stale"]
    if missing:
        raise ValueError("missing checkpoint probe")
    citations = count["citations"]
    events = Counter(EVENTS.values())
    return {
        **count, "retention": retained,
        "citation_precision": count["valid_citations"] / citations if citations else None,
        "new_summaries": events["new"],
        "reused_summaries": events["reuse"],
        "failed_summaries": events["failed"],
    }


def report():
    controls = {}
    for mode in MODES:
        rows = run(mode)
        controls[mode] = {"score": score(rows), "receipts": rows}
    return {"mode": "scripted", "controls": controls}


if __name__ == "__main__":
    print(json.dumps(report(), sort_keys=True))
