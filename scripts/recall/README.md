# Offline recall evaluation

Run the synthetic reports from the repository root with Python 3.11 or newer. Use a disposable directory outside the checkout for `OUT`. The shell examples assume UTF-8 redirection.

```bash
python -I -X utf8 scripts/recall/intent.py
python -I -X utf8 scripts/recall/abstention.py
python -I -X utf8 scripts/recall/cost.py > "$OUT/cost.json"
python -I -X utf8 scripts/recall/checkpoints.py
python -I -X utf8 scripts/recall/reuse.py > "$OUT/reuse.json"
```

Pass `--replay "$OUT/cost.json"` to the cost report or `--replay "$OUT/reuse.json"` to the reuse report to check saved receipts.

## Matched Wake comparison

Run the dedicated Rust test with one thread and keep its complete standard output. Stop if the test fails. The Python reader requires the matching plan digest and a successful test footer.

```bash
cargo test --locked --manifest-path her/Cargo.toml --features parity-clock --bin her matched_wake_receipts -- --ignored --test-threads=1 --nocapture > "$OUT/wake.log"
python -I -X utf8 scripts/recall/paired.py --wake "$OUT/wake.log" > "$OUT/result.json"
python -I -X utf8 scripts/recall/paired.py --replay "$OUT/result.json"
```

`strategies.json` fixes four scenario families in English and Chinese. For each family and language the experiment resumes at 100, 500 and 1000 turns with the last four messages and a synthetic memory snapshot. It probes a direct request, a paraphrase, a correction, a withdrawal of access and an unrelated question. Each of the five arms gets a fresh store at each probe. A test-only observer compares source markers in the fitted request handed to the in-process transport with the confirmed memory IDs. It never exports the full prompt.

Sparse and hybrid use Wake directly. Hybrid has a deterministic synonym encoder. Compact, lookup and reuse add scripted continuations to the sparse submission. Reuse retains a reference within a scenario and resolves its current version and permission again. A scripted reader can answer only from visible codes. Summary tokens count extracted notes. Tool costs count a repeated prompt and the extra material. Latency adds measured Wake and continuation work. It excludes fixture construction, provider generation and network time.

The scorer rejects incomplete pairs and mismatched evidence. It retains missing confirmations and deadline overruns, reports divergent answers separately and recomputes costs and decisions from receipts. One-sided uncertainty uses all ordered resamples of the four independent families. Each family's translations and probes stay together.

This measures synthetic checkpoint recovery. It cannot establish long-running model quality, provider billing or real embedding performance. An `investigate` decision warrants more evidence. Every outcome leaves product defaults unchanged.
