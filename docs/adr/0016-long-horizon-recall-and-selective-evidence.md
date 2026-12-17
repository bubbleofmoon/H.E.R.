# Long-horizon recall and selective evidence

Status: accepted

- **Consolidates:** `#578`, `#579`, `#580`, `#584`
- **Track:** Track 15B (`#600`, `#601`, `#602`), coordinated with `#564` and `#587`
- **Updates:** Partially supersedes [ADR 0007](0007-briefing-once-per-session-generation.md)
- **Related:** [ADR 0006](0006-own-harness-dsh-upstream.md), [ADR 0009](0009-language-stack-rust-ts-python.md), [ADR 0010](0010-operational-state-and-module-seams.md), [ADR 0013](0013-non-parametric-playbook-evolution.md)

## Context

A Wake needs the most relevant permitted information from a long-running conversation. Loading an entire transcript consumes the prompt budget and can repeat obsolete instructions. Sparse search can miss paraphrases. A weak dense match can introduce unrelated material. Compaction can also remove the only visible copy of a date or quotation.

## Decision

### Give each kind of evidence one owner

Use `memory.db` for durable memories and impression cards. Retire the parallel `qq_memory_*` tools, social memory editing routes and lightweight memory panels. Fold the subject directory into `memory_search`. Import only attributable legacy impressions. Keep speaker recency in social state and leave ongoing topics and commitments to Conversation. Use the Harness and social authority for live session identity and reset. Only historical attribution may read `sessions.json`.

Schema v4 of `conversations.db` owns the Verbatim log. Admitted inbound messages and confirmed replies share a permanent sequence within each conversation. Commit the source receipt, text, search terms and retention changes together. Keep the latest 100,000 messages per conversation. A session reset or Checkpoint preserves the log. A confirmed Clear fences older work and removes that conversation's text and index entries. Keep the sequence floor and receipt digests to prevent reuse. Full restore can bring back archived text and carries forward the higher live sequence floor.

A History anchor binds a Checkpoint to an original receipt and timestamp. Offer only valid anchors in the bounded directory. Recheck the conversation, grant, source and visible text at `history_lookup` delivery. A missing or cleared original leaves a gap. An earlier summary or a matching phrase cannot establish its identity.

### Keep semantic retrieval local and optional

The opt-in `DenseModelSpec` pins the revision and file hashes of `Xenova/multilingual-e5-small` INT8 for Chinese and English retrieval. Verify the local model and tokenizer before CPU inference. Prefix queries and passages separately, mean-pool and normalize each input independently. Accept only current 384-component vectors with a matching model fingerprint. Invalidate cached embeddings on edits and deletes. Backfill outside Wake processing. Compare against the deployed sparse BM25 path in offline evaluation. Keep explicit search lexical.

### Keep four independently budgeted layers

The Identity and Relationship layers protect persona instructions, eligible impression cards and shared experiences. Their default allowances are 1,500 tokens each. Conversation carries the Checkpoint, recent rounds, confirmed slang, participation guidance and a directory of at most five visible History anchors. Material carries selected distilled records and an optional subject hint.

Automatic Material considers visible, active, unexpired facts, preferences and events. Apply reader permissions, exclusions and eligibility before ranking. Respect the stricter of the configured caps and five items or 1,000 estimated tokens. Count the heading, separators, hint and footer in the final filtered text. Keep the leading items that fit. Never pad with unrelated rows. Use `memory_search` for deliberate searches and the full permitted directory. Use `history_lookup` for original wording and `qq_get_message_detail` for an authorized individual detail.

The admitted mode governs each decision. Normal chat (`chatonly`) may read eligible Material without installing a simulation Briefing. The Admin agent (`closed-agent`) receives no automatic companion Material. A display preset cannot confer access.

### Use one Wake query and one deadline

1. Use the incoming message or the last three eligible unread participant messages in chronological order. With no unread input, prefer the newest visible non-self recent message, then the newest visible recent message. Retain the trailing 300 visible characters.
2. Include at most two distinct visible non-self display names, newest first, only in dense metadata.
3. Add at most the last 120 visible characters of the latest eligible Checkpoint when the primary cue has fewer than 20 non-whitespace characters or no qualifying sparse term. Strip bridge-owned History headers. Apply the current visibility rules to every slot.

Start one monotonic 250 ms allowance before cue collection. Measure through assembly, filtering, fitting and handoff. Capture the independent sparse order before optional dense work. Reserve time for fallback. On a busy, omitted or late dense path, reuse only a still-valid sparse snapshot. Discard obsolete results and distinguish unavailable, timed-out and verified-empty results. Record late work through retirement. The clock includes queue and handoff delays through receipt of fitted Material. Mimic then fetches the mandatory message snapshot and appends its instructions to each projection. One overrun fails the gate.

Sparse recall remains the production default. Dense contributions require either corroboration by eligible sparse hits or an isolated leader in a disjoint pool. In the latter case the leader must pass both distance limits and the required gap from any eligible runner-up inside the search ceiling. Check the runner-up before truncating output.

### Preserve the meaning of a delivery

A stored description identifies generated Material, protected instructions and the relationship sections a prompt actually included. Use that description for ordinary, full and replay projections. Preserve a known-empty projection and ordinary quoted text. If a legacy source cannot be verified, withhold the affected projection and represent the gap. Recheck the permitted audience, source and store identity before display or submission. An ordinary preview cannot create a store, migrate it, install a Briefing or spend a first delivery.

Idle rotation uses the route’s cache-life trigger. A separate budget Checkpoint responds to input pressure. Both operate in place and preserve confirmed IDs. Rebuild the full Briefing if replay loses its base. A real generation change allows fresh selection. Track the ordered IDs actually submitted separately from prior confirmed IDs. Only an accepted first usable response permits idempotent hit accounting. A missing or replaced store cannot receive the old receipt. A migration pins its admitted store through preflight, backup and batch publication. Stop an obsolete job before it adopts a replacement.

### Verify original evidence and measure both arms

- **Gate 1** requires complete recovery from the delivered directory through `history_lookup` across at least two real rotations. Match original identity, time and wording, test all five gap controls and require zero hidden-term oracle leaks. Revalidate the conversation, token and current model view.
- **Gate 2** freezes model identity, scoring code, parameters and data splits before the single disjoint regression measurement. Its result applies only to that frozen scorer. Later synthetic compatibility tests do not transfer the measured score.
- **Gate 3** compares the sparse baseline and frozen hybrid candidate on the same immutable source and ordered turns. Require a checksum for the ordered gold labels and both cohorts. Count distinct relevant IDs in the first five deliveries, divide by the full gold set size and compare the means exactly. Hybrid must improve this mean without increasing the empty-gold false-positive rate. Require complete safety and latency measurements, p95 at most 250 ms and zero overruns. Report repeated and cached tokens without double counting. Keep unobserved usage unknown.
- Ordinary reports contain aggregates and evidence identifiers. A paired report also retains every timing sample in order with its turn ordinal, elapsed nanoseconds, recall path and deadline outcome. Failed sparse reads remain failed samples even if the rest of the arm completes. Record gaps by turn ordinal when a timing or delivery receipt is missing. A gap fails the paired evaluation. Optional samples carry private material and require a verified local destination outside the public checkout. Recheck the destination at publication. A provenance label alone cannot certify unseen data. The scorer reports measurement results separately from private acceptance under #59.

## Consequences

A missing source or expired deadline can leave the model with less context. The owner can distinguish a gap from a successful empty result. Explicit retrieval retains its separate permissions. Default-on dense recall requires the three gates, independent evaluation on Windows under #59 and a separate owner decision under #564.
