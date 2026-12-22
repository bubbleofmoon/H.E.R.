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

The intent control scores the initial choice independently from the final answer and requires the declared supporting passage. Repeated-content bytes include recurring serialized question and context values, excluding outer JSON framing. A held reference supports an answer only if its previously delivered text is still visible.

The checkpoint fixture follows ADR 0016's five-entry limit. Its book-club window covers two adjacent originals. Removing one original leaves the other visible. Removing an entire window frees a slot for an older one. The paired control discards a reuse reference on withdrawal even if no request was submitted.

## Matched Wake comparison

Run the dedicated Rust test with one thread and keep its complete standard output. Stop if the test fails. The Python reader requires the matching plan digest and a successful test footer.

```bash
cargo test --locked --manifest-path her/Cargo.toml --features parity-clock --bin her matched_wake_receipts -- --ignored --test-threads=1 --nocapture > "$OUT/wake.log"
python -I -X utf8 scripts/recall/paired.py --wake "$OUT/wake.log" > "$OUT/result.json"
python -I -X utf8 scripts/recall/paired.py --replay "$OUT/result.json"
```

`strategies.json` fixes four scenario families in English and Chinese. For each family and language the experiment resumes at 100, 500 and 1000 turns with the last four messages and a synthetic memory snapshot. It probes a direct request, a paraphrase, a correction, a withdrawal of access and an unrelated question. Each of the five arms gets a fresh store at each probe. A test-only observer compares source markers in the fitted request handed to the in-process transport with the confirmed memory IDs. It never exports the full prompt.

Sparse and hybrid use Wake directly. Hybrid has a deterministic synonym encoder. Compact, lookup and reuse add scripted continuations to the sparse submission. Reuse retains a reference within a scenario and resolves its current version and permission again. A scripted reader can answer only from visible codes. Summary tokens count extracted notes. Tool costs count a repeated prompt and the extra material. Latency adds measured Wake and continuation work. It excludes fixture construction, provider generation and network time.

The scorer requires every planned row. It checks submitted markers separately from confirmed IDs. A missing submission, missing confirmation, unavailable read or timeout stays in the denominator and earns no support credit. Answer abstention and retrieval abstention have separate counts. A Wake observation overruns if flagged or longer than 250 ms. Each comparison reports its number of valid pairs. Wins, losses, token differences and uncertainty exclude invalid pairs. A missing pair prevents a positive decision.

One-sided uncertainty uses all ordered resamples of families with matched evidence. Each family's translations and probes stay together. A complete run has four independent families and 256 draws. With no valid pairs the lower bound is undefined.

This measures synthetic checkpoint recovery. It cannot establish long-running model quality, provider billing or real embedding performance. An `investigate` decision warrants more evidence. Every outcome leaves product defaults unchanged.
