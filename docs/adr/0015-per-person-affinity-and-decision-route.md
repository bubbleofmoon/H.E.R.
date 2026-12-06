# Per-person affinity and cheap decision route

Status: accepted

## Context

`GLOSSARY.md` separates HER's own live mood (**Emotion state**) from narrative per-person memories (**Impression card**s in `her-memory`). Adding a numeric per-person warmth signal and lightweight reply-worthiness gating (`#41`) risks three failure modes if placed in the wrong boundary:

1. **Private-to-group and cross-group state leakage:** `MemoryStore::for_reader(key)` permits cross-group card visibility via ACL grants and broader owner-private visibility. Reusing that predicate (or storing scores in global `social-v2.json`) would let affinity from private chat or Group A influence or leak into Group B.
2. **Untrusted-input poisoning and race overwrites:** A single prompt-steered message, duplicate completion/replay, or delayed async delta arriving after an owner `set`/`pin`/`reset` could corrupt a durable relationship score.
3. **Latency and quota amplification:** Queueing extra model calls ahead of deterministic mentions/private messages or bypassing rate/quota gates adds latency and multiplies provider `429` pressure.

## Decision

1. **Exact-scope `Affinity` in `memory.db` (`person_affinity` + `person_affinity_updates`):**
   - Store affinity in `memory.db` keyed by `(person_id, canonical_scope)` using **exact canonical conversation equality** (`canonical_scope == reader_key`) for all runtime prompt injections, wake weighting, and automated updates—never inheriting cross-group ACL visibility from `for_reader`. When an impression card from another ACL-granted scope is visible in `reader_key`, pair it strictly with `reader_key`'s own affinity row (defaulting to neutral `50` when absent). Cross-scope inspection stays restricted to the admin console.
   - Use integer range `0..=100` (neutral `50`; bands `疏离` `0..=19`, `冷淡` `20..=39`, `普通` `40..=59`, `亲近` `60..=79`, `非常亲近` `80..=100`), a monotonic `version` column, `pinned` boolean, and passive decay (`1` point per `7` inactive days toward `50` unless `pinned`).
   - Protect durable writes atomically in SQLite transactions:
     - Bind every automated score update to `(person_id, canonical_scope, interaction_id)` inferred strictly from bridge metadata (not model output), admitting at most one update per eligible completed interaction (`person_affinity_updates` dedupe).
     - Clamp each interaction delta to `[-5, +5]` and enforce a rolling 24h cumulative automated movement cap (`±15` points per `(person_id, canonical_scope)`).
     - `pinned: true` blocks both passive decay and automated deltas; only admin console actions (`set`, `pin`, `reset` to `50` in People Cards, reusing admin preflight/audit contracts) modify pinned rows or bump `version` manually.
     - Discard late async updates whenever conversation access was revoked or the conversation's admission/access generation (captured before dispatch) or the row's optimistic `version` changed in the interim. Drop any model-supplied `reason` string from prompts and audit logs (storing only bounded source tags + timestamp + delta).

2. **Opt-in, bounded, fail-closed `Decision call` route (`harness::decision`):**
   - Configure via opt-in live setting `harness.decision.route` (default unset/blank, preserving baseline heuristic behavior with zero extra model traffic).
   - Restrict **Decision call**s strictly to:
     1. **Ambiguous group chatter gating** (after deterministic directed triggers—`private`, `atMention`, `question`, `poke`, `nameMention`, `keyword`, `speaker`, `admin`, `reminder`, `bootstrap`—evaluate false, and never inserted ahead of directed wakes), outputting strict `{"wake": bool}` (failing closed to `wake: false` on any error/timeout/backoff/overload).
     2. **Post-interaction affinity scoring** executed asynchronously after completed turns (including completed directed turns, never blocking reply delivery), outputting strict `{"delta": -5..=5}`.
   - Enforce single-attempt isolation: `max_retries = 0` (no route failover chain), `max_tokens <= 128`, short end-to-end deadline (`harness.decision.timeoutMs`, default `5000 ms`, `1000..=15000`), `4` concurrent permits with zero-wait/per-conversation coalescing (`try_acquire` + latest-only pending per conversation + pre-dispatch per-minute cap so repeated `wake: false` chatter cannot saturate permits or bypass wake budgets), zero tools or multi-turn history, full `model_view` blacklist and secret scrubbing, and pre-dispatch lock release before network I/O.
   - Re-check conversation admission (`canonical_scope`), captured pre-dispatch admission generation, `harness.decision.route`, and active **Quota backoff** (`#15`) both before dispatch and before applying any async result (late positive `wake: true` completions must also re-clear ordinary opportunistic admission and wake budgets before claiming a wake); record token usage (`job: "decision"`) and report `429`/quota errors directly into `#15`'s shared quota-backoff seam.

## Considered Options

- **Reuse `MemoryStore::for_reader` cross-group card visibility for affinity:** Rejected. `for_reader` grants cross-group visibility across ACL links; affinity is strictly per-conversation so interactions in one group cannot bias another.
- **Unbounded async queue or primary-route retries on decision calls:** Rejected. Queueing every chatter message or retrying across routes turns noise into latency and quota exhaustion.
- **Keep affinity in `social-v2.json` or prose impression cards:** Rejected. `social-v2.json` lacks relational dedupe/versioning/scope keys alongside memory evidence, while prose lacks deterministic numeric clamping, pinning, and audit semantics.

## Consequences

- Cross-scope privacy stays structurally enforced in `memory.db` via exact `canonical_scope == reader_key` matching rather than UI filtering.
- Decision-call execution explicitly depends on `#15`'s shared quota usage and backoff reporting seam, while per-person `Affinity` storage and admin UI have no runtime dependency on `harness::decision`.
