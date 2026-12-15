# Long-horizon recall and selective evidence

Status: accepted

- **Consolidates:** `#578`, `#579`, `#580`, `#584`
- **Track:** Track 15B (`#600`, `#601`, `#602`), coordinated with `#564` and `#587`
- **Updates:** Partially supersedes [ADR 0007](0007-briefing-once-per-session-generation.md)
- **Related:** [ADR 0006](0006-own-harness-dsh-upstream.md), [ADR 0009](0009-language-stack-rust-ts-python.md), [ADR 0010](0010-operational-state-and-module-seams.md), [ADR 0013](0013-non-parametric-playbook-evolution.md)

## Context

Prompt replay across session generations and long-running companion conversations exposes four failure modes when context assembly relies either on repeated full-session text or on unbounded recall injection:

1. **Token growth and instruction noise:** Resending full notes or unretrieved transcripts on every wake inflates context cost, triggers repeated rule echoes, and squeezes out current conversation turns.
2. **Recall tunnel vision and false positives:** Pure lexical sparse recall misses Chinese paraphrases that share few surface terms, whereas uncalibrated dense vector recall introduces false positives on everyday chatter or out-of-scope memories.
3. **Tail-latency blocking on wake:** Local ONNX Runtime inference or busy model state must never stall live reply assembly past the interactive wake budget.
4. **Post-compaction loss of exact detail:** Summary checkpoints condense older turns, leaving exact phrasing, dates, and quoted exchanges unrecoverable unless backed by an authoritative verbatim store with scoped verification.

## Decision

HER separates long-horizon context into four disciplined mechanisms enforced by the Rust `Harness` and `her-memory`:

1. **Four-layer prompt memory separation and `Material` bounds (`#578`, `#584`)**
   - **Identity** and **Relationship** layers reserve protected budgets (`identityTokens: 1500`, `relationshipTokens: 1500`) for active persona core/compact text, boundary rules, visible impression cards, and bounded shared experiences (`dated_events`), remaining insulated from `Material` size pressure.
   - **Conversation** carries the latest Checkpoint summary, recent verbatim rounds, confirmed slang, participation guidance, and the bounded History directory (`<= 5` newest visible Checkpoint sequence spans and source dates).
   - **Material** injects selective long-term recall (`【记忆】`) capped at `<= 5` items and `<= 1000` estimated tokens (including up to `60` tokens for the compact topic directory `【记忆索引】`), ordered by relevance without padding or unretrieved transcript dumps. `ChatOnly` mode admits bounded read-only `Material` recall while preserving all `chatonly` write and tool restrictions.
   - Retrieval guidance names distinct tools for each layer: `memory_search` for distilled memories and the topic directory, `history_lookup` for original chat turns, and `qq_get_message_detail` for single message detail.

2. **Three-slot Wake query, independent 250 ms sparse-first fallback, and generation-scoped accounting (`#584`, `#602`)**
   - Wake recall constructs a structured three-slot query (`sparse_query`, `dense_query`, and trailing `120`-char checkpoint Slot 3 fallback when incoming messages lack sparse signal) from current incoming trigger messages and up to two newest non-self speaker names without echoing already-held recalled text.
   - Sparse recall runs first to prepare an immutable `SparseSnapshot` (`incarnation`, fallback candidates, optional fusion pool). Dense retrieval (`HER_DENSE_MODEL`) runs strictly within a bounded sub-deadline inside the `250 ms` total wake recall budget (reserving fallback margin), aborting back to the sparse snapshot on busy, disabled, timeout, or incarnation-mismatch states without stalling wake assembly or blocking other conversations.
   - `briefing_delivery` separates durable admission continuity (`recalled` and confirmed `confirmedRecalled` IDs across `chatOnly` / `wake_briefing` rows in the same session generation) from actual model submission and accepted-delivery hit counting (`record_hits` and generation advancement occur only on accepted first usable response), preventing both intra-generation duplicate recalls and premature hit inflation on interrupted or deferred turns.

3. **Two-tier dense corroboration and sparse-default promotion discipline (`#579`, `#601`)**
   - `RecallConfig::{dense_only_max_distance, dense_only_min_gap}` govern semantic admission. Sparse candidates and sparse-corroborated hybrid RRF matches retain full recall eligibility; uncorroborated rank-1 dense-only hits require both `d_1 <= dense_only_max_distance` and runner-up margin `(d_2 - d_1) >= dense_only_min_gap` across the two nearest in-scope candidates.
   - Production runtime defaults stay `sparse-only` (`0.18` ceiling / `0.18` gap); calibrated dense thresholds remain opt-in until independent Gate 2 and private Gate 3 criteria pass.

4. **Authoritative on-demand verbatim history (`#580`) and three-gate verification (`#601`, `#602`)**
   - `conversations.db` schema v4 stores durable per-conversation verbatim logs and queryable FTS5 indexes, read exclusively through `history_lookup` (`aroundSeq`, `fromSeq`/`toSeq`, keyword/speaker/date filters) under strict conversation/token binding, current `model_view` redaction, and explicit availability states (`partial` / `unavailable` gap notices for pruned, pre-upgrade uncaptured, cleared, or visibility-revoked ranges).
   - **Gate 1 (`faithfulness` / `companion_faithfulness_e2e`):** requires `1.0` verbatim recovery across `>= 2` real rotations, all five gap controls, and `0` hidden-term oracle leaks.
   - **Gate 2 (`her-memory` offline calibration):** freezes candidate `(d, g)` on the public calibration split and frozen synthetic Chinese replacement before one disjoint `80%` regression verification pass, never retuned post-regression.
   - **Gate 3 (`her-cli eval shadow --paired`):** compares paired `sparse-only` baseline against gated `hybrid` candidate across identical turns, non-empty and empty gold cohorts, exact integer nanosecond budgets (`p95 <= 250 ms`, `0` overruns), and non-double-counted token telemetry, marking `satisfiesPrivateGate: false` when `provenance == "synthetic"`.

## Consequences

- Wake prompts stay bounded and predictable in cost and tail latency even under dense model contention or slow CPU inference.
- `ChatOnly` conversations gain read-only `Material` continuity without opening any write or side-effect surfaces.
- Checkpoint summaries no longer discard exact historical details; operators and tests can distinguish genuine gap boundaries from bugs.
- Dense promotion (`#564`) remains explicitly decoupled from code delivery (`#601`, `#602`) behind reproducible Gate 1–3 evidence.
