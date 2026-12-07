# Issue 576: Memory, Legacy Session Map, and Recall Trim Audit

This audit maps three legacy/transitional memory and session surfaces in `her/`, `her-memory/`, and `her-ui/` against current live `Harness` (`conversations.db`) and `memory.db` (v5/v6) runtime paths, console/UI couplings, backup/restore behavior, and test-only callers.

---

## Executive Summary

1. **Surface 1 (`social-v2.json` short-term memory & impressions):**
   - `qq_memory_append`, `qq_memory_query`, `qq_memory_remove`, and `qq_memory_clear` are **already excluded** from `Profile::Chat`, `Profile::OwnerPrivate`, and `Profile::ClosedAgent` in `her/src/harness/profile.rs`. They remain active only in `Mode::Reserved2` (`Profile::Reserved2` / `Profile::Reserved2Owner`), routing through `qq_tools::call` to console `/api/socialV2/memory*` handlers and `social_mem.rs`.
   - `pendingThoughts` is parsed into `session::Driver::pending_thoughts` (`her/src/session.rs`), but `wake::WakeScheduler::proactive_should_fire` (`her/src/wake.rs`) ignores `_pending_thoughts` completely.
   - `memberImpressions` is still updated on every non-self inbound message (`social_state.rs` -> `social_mem::note_member_seen`), read to seed nightly digest (`digest/evidence.rs::short_term_impressions`), pruned after `impression_cards` promotion (`digest/conversation.rs::consolidate_member_impressions`), rendered as uncovered fallback in `prompt::impression_groups_with_store`, and used as last-resort fallback in `wake_sm::select_reach_out_target_with_cards`.
   - `memory.db` (`memory_write`, `memory_search`, `memory_index`, `memory_forget`, v5 `impression_cards`, v6 `dated_events`) already covers long-term memories, person impression cards, and shared-history events across `Harness`, `digest`, `console`, and `her-ui` (`PeopleCardsTab.tsx`). `activeTopics` and `pendingThoughts` have no first-class `memory.db` replacement yet while `Mode::Reserved2` and `ConversationInspector.tsx` / `MemoryLibraryTab.tsx` remain supported.

2. **Surface 2 (`session_map.rs`, `data/sessions.json`, `locks/sessions.lock`, and DSH-compat paths):**
   - No `her/src/session_context.rs` file exists in the repository. DSH-route session-context state lives in `session_map::update_context` / `session_map::context_record` (`data/sessions.json` `briefings.<key>`) backed by `briefing_delivery.rs`.
   - `TurnEngine` (`her/src/turn_engine.rs`) now runs only `Engine::Harness` (`Adapter::Harness`), yet `TurnEngine::new` still loads and immediately discards `pipeline::SessionStore::load(context)`, and `TurnEngine::run_chat` still wraps prompts with `prompt::wrap_for_delivery_with_runtime`.
   - `briefing_delivery.rs` itself is **not** dead DSH code: `Harness` (`her/src/harness/store.rs`, `her/src/harness.rs`, `her/src/briefing.rs`) actively reuses `briefing_delivery` state-machine functions (`fresh`, `plan`, `hold`, `delivered`, `history_gap`, `next_generation`, `note_admit_ai_seq`, `note_crisis_seq`) persisted inside `conversations.db` (`wake_briefing` event rows).
   - `session_map.rs` (`data/sessions.json`) still has live startup/control-plane hooks (`live_bridge::verify_cutover`, `chat.rs` `/status`, `persona.rs` `assign`/`rebrief`, `social_state.rs` reset/revocation/mode-switch cleanup, `turn_recovery.rs`/`reserved2.rs` historical open-turn checks), read-only console/UI/ledger/report compatibility (`/api/sessions`, `ConversationInspector.tsx`, `ConversationsPage.tsx`, `ledger/storage.rs`, `report.rs`), and backup/restore coupling via `backup::runtime_inventory` archiving all `data/*.json`.
   - `prompt::build_with_runtime`, `build_with_runtime_refs`, `build_with_runtime_and_recent`, `initial_prompt_line_with_runtime`, `prepare_test_wake`, `deliver_test_wake`, and `briefing::assemble_test_wake` are already `#[cfg(test)]`.

3. **Surface 3 (Legacy `her-memory` recall baselines & `bge-small-zh-v1.5` dense resources):**
   - `her-memory/src/calibration.rs` is compiled only under `#[cfg(test)]` in `her-memory/src/dense.rs`, and `her_memory::legacy_search` is already `#[cfg(test)]`.
   - `her_memory::legacy_fts_search` is `pub fn`, but has **zero live runtime callers** — used only by `calibration.rs` (`#[cfg(test)]`) and `her/src/eval/shadow.rs` (`her-cli eval shadow`).
   - `her-memory/src/dense.rs` hardcodes `recall/bge-small-zh-v1.5` (`MODEL_DIR`, `MODEL_FILES`, `DIMENSIONS = 512`, `MAX_DISTANCE = 0.22`, `"bge-small-zh-v1.5-cls-v1"`, Chinese BGE query prefix) and remains wired into live `her::memory::recall` -> `her_memory::recall` -> `recall_with_config` -> `dense::rank_with_ceiling` and `MemoryMigrator::step_embeddings` -> `DenseModel::encode_batch`. Per `docs/agents/mcp-memory.md` and `her-memory/spec/longmemeval-results.json`, `bge-small-zh-v1.5` failed LongMemEval calibration (`calibrationGate: "FAIL"`), so production runs sparse-only unless model files and `ORT_DYLIB_PATH` are staged.
   - `memory_index` (`her_memory::index_hint`) and `memory_search` (`Reader::search` -> `her_memory::search`) are both live tool endpoints; `memory::recall` (`her_memory::recall`) is the automatic prompt-injection path with relevance gating and delivery-time hit counting.

---

## Structured Audit Table

| Surface / Symbol | Live Runtime Callers | Persistence / Backup / Console / UI Coupling | Test-Only Callers | Recommended Action |
| :--- | :--- | :--- | :--- | :--- |
| **S1:** `qq_memory_append`, `qq_memory_query`, `qq_memory_remove`, `qq_memory_clear` (`qq_tools.rs`, `harness/profile.rs`, `spec/tools-snowluma-safe.json`) | `harness/profile.rs` (`Profile::Reserved2`, `Profile::Reserved2Owner` only); `harness/tools.rs` fallback -> `mcp::call_prepared_recorded` -> `qq_tools::call`. Absent from `Chat`, `OwnerPrivate`, `ClosedAgent`. | Console HTTP `/api/socialV2/memory`, `/memory-append`, `/memory-update`, `/memory-remove`, `/memory-clear` (`console.rs`, `console_front.rs`) | `mcp_core_e2e.rs`, `console_mcp_two_instance_acceptance.rs`, `social_runtime_http.rs`, `qq_tools.rs`, `harness/tools.rs` | **Migrate / Fold** (gate behind `Reserved2` deprecation; remove once `Reserved2` drops short-term scratchpad or fold into `memory.db` kinds `topic`/`thought`) |
| **S1:** `activeTopics` in `social-v2.json` (`social_mem.rs`, `prompt.rs`, `briefing.rs`) | `prompt::memory_groups` (called by `briefing::assemble_core`), `prompt::semantic_recall_query` (uses newest `activeTopics` text to enrich recall query) | `data/social-v2.json`; `backup.rs` (`state/social-v2.json` when `includeState`); Console `/api/socialV2/memory*`, `/api/socialV2/prompt`; UI `ConversationInspector.tsx`, `MemoryLibraryTab.tsx`, `api/run.ts` | `briefing_tests.rs`, `social_mem.rs`, `memory_ticket17_tests.rs`, `model_text_guard_tests.rs`, `faithfulness.rs`, `companion_faithfulness_e2e.rs`, `memory_digest_e2e.rs`, `ui/fixture.mjs` | **Keep Read-Only** for `Reserved2`/UI until `Reserved2` is retired or `activeTopics` moves to `conversations.db`/`memory.db` |
| **S1:** `pendingThoughts` in `social-v2.json` (`social_mem.rs`, `prompt.rs`, `session.rs`, `wake.rs`) | `prompt::memory_groups`; parsed by `session::Driver::refresh_observed_state` (`session.rs:143`) and passed to `wake::WakeScheduler::proactive_should_fire` (`wake.rs:620`, `_pending_thoughts` unused) | `data/social-v2.json`; `backup.rs` (`state/social-v2.json`); Console `/api/socialV2/memory*`; UI `ConversationInspector.tsx`, `MemoryLibraryTab.tsx`, `api/run.ts` | `wake.rs` (`pending_thoughts must not boost probability`), `social_mem.rs`, `briefing_tests.rs`, `memory_digest_e2e.rs`, `social_runtime_http.rs` | **Migrate / Fold** (`Driver::pending_thoughts` & `_pending_thoughts` arg can be deleted outright; keep `memory_groups` / UI while `Reserved2` exists) |
| **S1:** `memberImpressions` in `social-v2.json` (`conversation_state.rs`, `social_mem.rs`, `digest/`, `wake_sm.rs`) | `social_state.rs:1437` (`note_member_seen` on non-self inbound); `prompt::impression_groups_with_store` (`impression_group` fallback for uncovered members); `digest/evidence.rs::short_term_impressions`; `digest/conversation.rs::consolidate_member_impressions`; `wake_sm::select_reach_out_target_with_cards` | `data/social-v2.json`; `config.json` `socialV2.context.impression*` (`console.rs:4159`, `7566`); `backup.rs`; Console `/api/socialV2/memory*`; UI `ConversationInspector.tsx`, `MemoryLibraryTab.tsx` | `social_mem.rs`, `conversation_state.rs`, `digest/tests.rs`, `memory_digest_e2e.rs`, `wake_sm.rs`, `model_view.rs`, `model_text_guard_tests.rs`, `console.rs` | **Migrate / Fold** into `memory.db` v5 `impression_cards` (keep read-only `impression_group` fallback + `consolidate_member_impressions` pruner until all installs have digested) |
| **S1:** `prompt::short_term_block`, `short_term_block_at`, `memory_formatted_*` (`prompt.rs`, `console.rs`) | `console.rs` (`/api/socialV2/prompt`, `/api/socialV2/memory*` formatting) | Console HTTP response `formatted` / `memory` fields | `prompt.rs` (`build_inner_with_refs` is `#[cfg(test)]`) | **Keep Read-Only** for `/api/socialV2/memory*` while UI/tools exist, then **Delete Outright** |
| **S1 Replacements:** `memory_write`/`search`/`index`/`forget`, v5 `ImpressionCard`, v6 `dated_events` (`her-memory/src/store.rs`, `memory_actions.rs`, `prompt.rs`) | `Profile::Chat`, `OwnerPrivate`, `ClosedAgent`, `Reserved2*`; `prompt::impression_groups_with_store`; `prompt::shared_history_groups_with_store`; `digest/conversation.rs` | `data/memory.db`; `backup.rs` (`memory.db`-only & full); Console `/api/memory/*`, `/api/memory/people`, `/api/memory/person*`; UI `PeopleCardsTab.tsx`, `MemoryLibraryTab.tsx` | `memory_ticket17_tests.rs`, `memory_ticket24_tests.rs`, `harness_e2e.rs`, `mcp_core_e2e.rs`, `mcp_runtime.rs`, `digest/tests.rs`, `memory_digest_e2e.rs` | **Keep (Canonical Live Surface)** |
| **S2:** `her/src/session_context.rs` | Does not exist in repository (`update_context` / `context_record` live in `session_map.rs`) | N/A | N/A | **N/A (Already Removed / Folded)** |
| **S2:** `session_map::update_context`, `context_record`, `unrevoked_rotation` (`session_map.rs`, `briefing.rs`, `persona.rs`, `social_state.rs`) | `persona::rebrief` (`session_map::lookup` -> `update_context` before `harness::has_briefing`); `briefing::preview_wake` (fallback when `Harness::wake_briefing_if_present` is `None`); `social_state::reset_selected_session_record` (`unrevoked_rotation`) | `data/sessions.json` (`briefings.<key>`), `locks/sessions.lock` | `briefing::assemble_test_wake`, `prompt::prepare_test_wake`, `prompt::deliver_test_wake`, `session_map.rs`, `briefing_tests.rs`, `memory_ticket17_tests.rs`, `persona.rs` | **Delete Outright** (after moving tests off `session_map` onto `Harness` `conversations.db`, and fixing `persona::rebrief` to check `harness::has_briefing` unconditionally) |
| **S2:** `session_map::lookup`, `all`, `workspace_id`, `retire_if`, `reset_all`, `verify_cutover`, `bind` (`session_map.rs`) | `live_bridge::run` (`verify_cutover`); `chat.rs` (`lookup` for `/status`); `reserved2.rs` & `turn_recovery.rs` (`lookup` for historical DSH turns); `persona.rs` (`all`, `lookup`); `social_state.rs` (`all`, `lookup`, `retire_if`); `pipeline::SessionStore::load` (called & discarded by `TurnEngine::new`); `lifecycle_cli.rs` (`reset_all`) | `data/sessions.json`, `locks/sessions.lock`; `backup.rs` (`state/sessions.json` via `data/*.json` glob); Console `GET /api/sessions`, `POST /api/session/reset`; UI `ConversationInspector.tsx`, `ConversationsPage.tsx` | `access_pending_tests.rs`, `access_ticket24_tests.rs`, `conversation_scope_tests.rs`, `reserved2_ticket24_tests.rs`, `rules_ticket22_tests.rs`, `model_text_guard_tests.rs`, `pipeline.rs`, `social_state.rs`, `isolated_live_e2e.rs`, `tests/ui/fixture.mjs` | **Keep Read-Only** for `ledger`/`report`/`/api/sessions` historical attribution (or fold `/api/sessions` to `conversations.db`); **Delete Outright** `SessionStore::load` in `TurnEngine::new`, `bind`, `verify_cutover` (post-cutover) |
| **S2:** `pipeline::SessionStore` / `SessionRef` (`pipeline.rs`, `turn_engine.rs`) | `TurnEngine::new` (`turn_engine.rs:534`: `let _ = SessionStore::load(context)?;` — result discarded) | Reads `data/sessions.json` via `session_map` | `pipeline.rs` unit tests | **Delete Outright** (`TurnEngine::new` call and `SessionStore` struct) |
| **S2:** `ledger` & `report` `sessions.json` readers (`ledger.rs`, `ledger/storage.rs`, `report.rs`) | `LedgerStorage::load_all_for_runtime`, `LedgerStorage::compact_for_runtime` (`spend` / `models` attribution); `report.rs` CLI | Read-only reads of `data/sessions.json` (`sessions` map) for historical `sid -> key` attribution | `ledger.rs`, `ledger/oracle_tests.rs`, `report_cli.rs`, `token_ledger_oracle_http.rs` | **Keep Read-Only** while historical `token-usage.jsonl` / `token-usage-rust.jsonl` records exist |
| **S2:** `briefing_delivery.rs` (`fresh`, `begin`, `plan`, `hold`, `delivered`, `history_gap`, `next_generation`, `note_*_seq`) | **Live Harness** via `harness/store.rs` (`wake_briefing`, `admit_with_briefing`, `commit_reassembled_wake_briefing`), `harness.rs` (`audit_request_identity` compaction miss), `briefing.rs` (`assemble_wake`, `reassemble_full_for_audit`, `preview_wake`) | Persisted in `conversations.db` (`events` kind `wake_briefing`); legacy `sessions.json` `briefings.<key>` via `session_map` | `briefing_delivery.rs`, `briefing_tests.rs`, `session_map.rs`, `prompt.rs` | **Keep** (`briefing_delivery.rs` is live `Harness` logic; decouple only its doc comments and `session_map` callers) |
| **S2:** `prompt::wrap_for_delivery_with_runtime` (`prompt.rs`, `turn_engine.rs`) | `TurnEngine::run_chat` (`turn_engine.rs:1195,1199`); `TurnEngine::run_reserved2` only on non-`Harness` (`#[cfg(test)] Adapter::Scripted`) | None (`clock_line` + `slang_for_model`) | `settings/tests/batch_zone.rs` | **Migrate / Fold** into `TurnEngine::run_chat` or rename off DSH wording |
| **S2:** `prompt::build_with_runtime*`, `initial_prompt_line_with_runtime`, `prepare_test_wake`, `deliver_test_wake`, `briefing::assemble_test_wake` | **None** (all are `#[cfg(test)]`) | None | `turn_engine.rs` (`Scripted`), `hand_skills.rs`, `memory_ticket17_tests.rs`, `model_text_guard_tests.rs`, `rules_ticket22_tests.rs`, `settings/tests/prompt_text.rs`, `briefing_tests.rs`, `prompt.rs` | **Delete Outright** or keep strictly under `#[cfg(test)]` until remaining DSH-shape prompt tests migrate to `briefing::assemble_wake` |
| **S2:** `prompt::build_reminder_with_runtime`, `prompt::identity_hint_v1` | `TurnEngine::run_reserved2` (`wakeReminder` path, `turn_engine.rs:998`); `chat.rs:1331` (`identity_hint_v1`) | None | `prompt.rs`, `turn_engine.rs` | **Keep** (`identity_hint_v1` is live in `Mode::Chat`; `build_reminder_with_runtime` is live in `Harness` `wakeReminder`) |
| **S3:** `her_memory::legacy_search` (`her-memory/src/lib.rs:585`) | **None** (`#[cfg(test)]`) | None | `her-memory/src/calibration.rs:184` | **Delete Outright** (if `calibration.rs` is trimmed) |
| **S3:** `her_memory::legacy_fts_search` (`her-memory/src/lib.rs:602`) | **None** in live daemon; called by offline CLI `her-cli eval shadow` (`her/src/eval/shadow.rs:1105`) | None | `her-memory/src/calibration.rs:189` | **Delete Outright** (or move behind `#[cfg(feature = "eval")]` / inline in `shadow.rs` if `eval shadow` still benchmarks against pre-Recall baseline) |
| **S3:** `her-memory/src/calibration.rs` & `spec/longmemeval-results.json` | **None** (`#[cfg(test)] #[path = "calibration.rs"]` in `dense.rs`) | None (offline `HER_LONGMEMEVAL_DIR` benchmark only) | `longmemeval_recall_calibration` (`#[ignore]`), `longmemeval_retrieval_comparison` (`#[ignore]`), 3 unit tests in `calibration.rs` | **Delete Outright** or move to `tests/`/`xtask` if benchmark harness is retained |
| **S3:** `dense.rs` (`MODEL_DIR = "recall/bge-small-zh-v1.5"`, `DenseModel`, `LocalModel`, `SemanticQuery`, `rank_with_ceiling`, `rank_cached_probe`, `CACHE_SCHEMA_V4`) | `her::memory::recall` -> `her_memory::recall` -> `recall_with_config` -> `dense::rank_with_ceiling`; `her::memory::run_migration_locked` -> `MemoryMigrator::step_embeddings` -> `DenseModel::encode_batch`; `eval::dream_rsi` (`recall_with_config` + `rank_cached_probe`) | `memory.db` `memory_embedding_cache` table + triggers (`CACHE_SCHEMA_V4`); `<resources>/recall/bge-small-zh-v1.5/` + `ORT_DYLIB_PATH`; `backup.rs` (`memory.db`) | `her-memory/src/lib.rs`, `her-memory/src/migrate.rs`, `her/src/memory.rs`, `her/src/memory_ticket17_tests.rs`, `her/src/eval/dream_rsi.rs` | **Migrate / Fold** (hardcoded `bge-small-zh-v1.5` failed calibration; either parameterize model spec for multilingual replacement or gate/remove `dense.rs` + `fastembed`/`ort`/`sqlite-vec` runtime dependencies) |
| **S3:** `memory_index` (`index_hint`), `memory_search` (`Reader::search`), `memory::recall` (`her_memory::recall`) | All three are **Live**: `memory_index` & `memory_search` as MCP/Harness tools (`memory_actions.rs`, `mcp.rs`, `harness/tools.rs`); `index_hint` & `memory::recall` in `prompt::recall_block_with_conversation_and_store` (`prompt.rs:699,707`) | `data/memory.db`; Console `/api/memory/search`, `/api/memory/index`, `/api/memory/preview` | `memory_ticket17_tests.rs`, `memory_ticket24_tests.rs`, `harness_e2e.rs`, `mcp_core_e2e.rs`, `mcp_runtime.rs`, `briefing_tests.rs`, `memory.rs` | **Keep (Canonical Live Surface)** (note: `Reader::search` still uses `search_with_options(allow_fallback: true, count_hits: true)`) |

---

## Surface 1: JS-Era `social-v2.json` Short-Term Memory & Impressions vs. `memory.db`

### 1.1 Agent Tools (`qq_memory_append`, `qq_memory_query`, `qq_memory_remove`, `qq_memory_clear`)

- **Tool schemas:** Defined in `her/spec/tools-snowluma-safe.json` (lines 845 and 914+), loaded via `qq_tools::registered_tools` (`her/src/mcp.rs:175`).
- **Harness profile gating (`her/src/harness/profile.rs`):**
  - `CHAT` (lines 39-49), `OWNER_PRIVATE` (lines 52-65), and `CLOSED_AGENT` (lines 70-89) **do not include** any `qq_memory_*` tool; they expose `memory_write`, `memory_search`, `memory_index`, and `memory_forget` (plus `memory_acl` on `OWNER_PRIVATE` and `CLOSED_AGENT`).
  - Only `RESERVED2` (lines 112-115) and `RESERVED2_OWNER` (lines 164-167) include `qq_memory_append`, `qq_memory_query`, `qq_memory_remove`, and `qq_memory_clear` alongside `memory_write`/`search`/`index`/`forget`.
- **Tool dispatch (`her/src/harness/tools.rs`, `her/src/qq_tools.rs`):**
  - `memory_write`/`search`/`index`/`forget`/`acl` execute directly against `TurnMemoryStore` via `mcp::call_prepared_recorded_with_store` (`her/src/harness/tools.rs:407-415`) and `memory_actions.rs`.
  - `qq_memory_*` tools fall through to `mcp::call_prepared_recorded` (`her/src/harness/tools.rs:416`), which invokes `qq_tools::call` (`her/src/qq_tools.rs:933-960`) to send loopback HTTP requests to the console routes `/api/socialV2/memory-append`, `/api/socialV2/memory`, `/api/socialV2/memory-remove`, and `/api/socialV2/memory-clear`.
  - `qq_tools::tool_switch_name` (`her/src/qq_tools.rs:51`) gates all four behind the `"memory"` tool switch, and `qq_tools.rs:1383` lists them among token-bound tools.

### 1.2 Storage, Mutation, and Console/UI Coupling (`social-v2.json`)

- **Console handlers (`her/src/console.rs`, `her/src/console_front.rs`):**
  - Routes registered in `console.rs:8287-8338`, `9126`, and `console_front.rs:408-428`: `GET /api/socialV2/memory` (`handle_memory`, `console.rs:2166`), `POST /api/socialV2/memory-append` (`handle_memory_append`, `2359`), `POST /api/socialV2/memory-update` (`handle_memory_update`, `2405`), `POST /api/socialV2/memory-remove` (`handle_memory_remove`, `2459`), and `POST /api/socialV2/memory-clear` (`handle_memory_clear`, `2498`).
  - Note that `handle_memory_append`/`remove`/`clear` enforce `Mode::Reserved2` and `social_v2_enabled` when called with an `agent_token` (`with_conversation`, `console.rs:2326-2344`), whereas browser/admin calls (`agent_token == None`) can still read and edit `activeTopics`, `pendingThoughts`, and `memberImpressions` in any mode.
  - `handle_prompt` (`console.rs:1196-1200`) also formats short-term memory into `/api/socialV2/prompt` via `prompt::memory_formatted_with_view` / `memory_formatted_conversation`.
  - Config validation in `console.rs:4159-4161` and defaults in `console.rs:7566-7568` maintain `socialV2.context.impressionPromptLimit`, `impressionMaxTraits`, and `impressionMaxMembers`.
- **State model (`her/src/conversation_state.rs`, `her/src/social_mem.rs`):**
  - `Conversation` (`conversation_state.rs:1018`) holds typed `impressions: IndexMap<String, MemberImpression>` (`memberImpressions` key) plus arbitrary JSON fields `activeTopics` and `pendingThoughts`.
  - `social_mem.rs` implements `ImpressionPolicy::from_cfg`, `select_impressions`, `note_member_seen`, `append_memory` (caps `activeTopics` at 20 / 24h TTL, `pendingThoughts` at 20 / default 2h TTL, `memberImpressions` at `max_traits` and `max_members`), `remove_memory`, `clear_memory`, and `update_memory`.
- **UI (`her-ui/`):**
  - `her-ui/src/api/run.ts` (`495-545`) wraps all five `/api/socialV2/memory*` endpoints (`fetchLightMemory`, `appendLightMemory`, `updateLightMemory`, `removeLightMemory`, `clearLightMemory`).
  - `her-ui/src/components/ConversationInspector.tsx` (`959-962`, `1198-1270+`) provides full CRUD editing for `activeTopics`, `pendingThoughts`, and `memberImpressions`.
  - `her-ui/src/pages/memory/MemoryLibraryTab.tsx` (`801-865`) renders a read-only summary card of `lightMemory.raw.{activeTopics,pendingThoughts,memberImpressions}` next to `MemoryMigrationCard`.
  - Separate UI (`her-ui/src/api/memoryCards.ts`, `her-ui/src/pages/memory/PeopleCardsTab.tsx`) manages v5 `memory.db` `ImpressionCard`s via `/api/memory/people`, `/api/memory/person`, `/api/memory/person/approve`, and `/api/memory/person/correct`.
- **Backup & Restore (`her/src/backup.rs`, `her/src/restore.rs`):**
  - `backup::runtime_inventory` (`her/src/backup.rs:1571-1591`) archives every `*.json` file in `RuntimeArea::Data` under `state/<name>` whenever `includeState` is enabled (which captures `data/social-v2.json`). `backup::archive_location` (`1502-1508`) and `restore.rs` (`277, 292, 1166`) restore `state/*.json` back into `RuntimeArea::Data`. Memory-only backups (`ArchiveScope::MemoryOnly`) exclude `social-v2.json` and archive only `memory.db`.

### 1.3 Live Runtime Consumers vs. `memory.db` Replacement

- **Prompt & Briefing (`her/src/prompt.rs`, `her/src/briefing.rs`):**
  - `briefing::assemble_core` (`her/src/briefing.rs:608-660`) places:
    - `impression_groups` into the `Relationship` layer (`impressions` section, `prompt::impression_groups_with_store` in `her/src/prompt.rs:906-1006`): queries `memory.db` `visible_card_for_person` / `visible_cards_for_people` (v5 `impression_cards` — owner's card in owner private chat, up to 3 active recent speakers in groups) and then appends **only uncovered** legacy `memberImpressions` entries from `prompt::impression_group` (`prompt.rs:984-1004`).
    - `shared_history_groups` into the `Relationship` layer (`shared_history` section, `prompt::shared_history_groups_with_store` in `her/src/prompt.rs:1014`): reads v6 `dated_events` for owner private chat.
    - `memory_groups` (`her/src/prompt.rs:781-829`) into the `Conversation` layer (`memory` section): renders `activeTopics` and `pendingThoughts` from `social-v2.json`.
  - `prompt::semantic_recall_query` (`her/src/prompt.rs:613-634`) reads the most recent `activeTopics` entry to append `话题：{topic}` to the dense/semantic recall query string.
- **Inbound tracking (`her/src/social_state.rs`):**
  - `social_state.rs:1437` calls `social_mem::note_member_seen` on every non-self inbound message to increment `interactionCount` and refresh `lastSeenAt` in `social-v2.json`'s `memberImpressions`.
- **Proactive scheduler (`her/src/session.rs`, `her/src/wake.rs`, `her/src/wake_sm.rs`):**
  - `session::Driver::refresh_observed_state` (`her/src/session.rs:143`) counts unexpired `pendingThoughts` into `self.pending_thoughts`, and `Driver::pump` (`265-273`) passes it to `wake::WakeScheduler::proactive_should_fire` (`her/src/wake.rs:620`), where `_pending_thoughts` is **ignored**.
  - `wake_sm::select_reach_out_target_with_cards` (`her/src/wake_sm.rs:151`) prefers `recentMessages`/`unread` (with card display names from `visible_cards`) and falls back to `conv.impressions()` only when no non-bot recent/unread speaker exists.
- **Nightly Digest (`her/src/digest/evidence.rs`, `her/src/digest/conversation.rs`):**
  - `evidence::short_term_impressions` (`her/src/digest/evidence.rs:169-192`) reads `memberImpressions` from `social-v2.json` to pass existing traits into the digest run.
  - `consolidate_member_impressions` (`her/src/digest/conversation.rs:676-758`) deletes promoted members (by `person_id` or speaker alias) from `social-v2.json` `memberImpressions` once an active `impression_card` exists in `memory.db`, explicitly leaving `activeTopics` and `pendingThoughts` intact.

---

## Surface 2: `session_map.rs`, `session_context.rs`, and DSH-Compat Prompt/Briefing Paths

### 2.1 File & Engine Reality

- **`session_context.rs` absence:** There is no `her/src/session_context.rs` file in the worktree. DSH-route session briefing-context persistence is implemented by `session_map::update_context` and `session_map::context_record` (`her/src/session_map.rs:239-265`), storing records under `briefings.<key>` in `data/sessions.json` using helpers from `her/src/briefing_delivery.rs`.
- **Single live engine (`her/src/turn_engine.rs`):** `Engine` (`turn_engine.rs:114`) has only `Engine::Harness`, and `Adapter` (`turn_engine.rs:153`) has only `Adapter::Harness` (plus `#[cfg(test)] Adapter::Scripted`). There is no live DSH turn adapter.

### 2.2 `session_map.rs` (`data/sessions.json`, `locks/sessions.lock`) & `pipeline::SessionStore`

- **Dead / Discard Callers:**
  - `TurnEngine::new` (`her/src/turn_engine.rs:534`) calls `let _ = crate::pipeline::SessionStore::load(context)?;` and immediately drops the loaded `SessionStore`. `SessionStore` and `SessionRef` (`her/src/pipeline.rs:10-39`) have no other live callers.
  - `session_map::bind` (`her/src/session_map.rs:115`) is already `#[cfg(test)]`.
- **Live Startup / Control-Plane / Recovery Callers:**
  - `live_bridge::run` (`her/src/live_bridge.rs:1272`) calls `session_map::verify_cutover(runtime_context)?` on startup to enforce legacy deployment handover fences (`lifecycle/session-handover.json`, `import-manifest.json`).
  - `chat.rs` (`her/src/chat.rs:1274`) calls `session_map::lookup(&self.context, &key)?` solely to populate `Facts.session` (`chat.rs:530`), which is formatted only by the `/status` command (`chat.rs:565`, defaulting to `"未创建"` when `None`).
  - `reserved2.rs:1278` and `turn_recovery.rs:473` check `session_map::lookup` when validating historical open/reattaching turns that carry a non-empty `turn.session_id` (legacy DSH turns; Harness turns leave `session_id` empty or do not reattach via `session_map`).
  - `persona.rs` (`578`, `689`, `1281`) merges `session_map::all(context)` with `harness::conversations(context)` in `assign` and `rebrief_persona_conversations`. Notably, `persona::rebrief` (`persona.rs:689-704`) checks `session_map::lookup(context, key)?` first and returns early from `session_map::update_context(..., next_generation)` before checking `harness::has_briefing`.
  - `social_state.rs` touches `session_map` in mode transitions (`836`: `retire_if` on all mappings), `reset_selected_session_record` (`1963-1982`: `lookup`, `unrevoked_rotation`, `retire_if`), `reset_conversation_with` (`2014-2095`: reads `sessions.json` directly, `lookup`), `reset_all_v2_with` (`2166-2172`: `lookup`, `retire_if`), `candidate_keys` (`2377`: `all`), `revoke_key_with` (`2533-2548`: `lookup`, `retire_if`), and `reconcile_policies` (`2607`: `all`).
  - `lifecycle_cli.rs:277` runs `session_map::reset_all(&context)` for the `reset-sessions` CLI subcommand.
- **Read-Only Console, UI, Ledger, Report & Backup Coupling:**
  - `console.rs:1025` (`GET /api/sessions`) and `console.rs:7674` read `data/sessions.json`. `console.rs:4994` (`POST /api/session/reset`) delegates to `social_state::reset_conversation`.
  - `her-ui/src/api/run.ts` (`fetchSessions`, `resetSession`), `ConversationInspector.tsx` (`328, 371, 823, 1358`, displaying `'当前无历史会话映射（由 Harness 托管）'` when absent), and `ConversationsPage.tsx` (`116`) read/reset `/api/sessions` and `/api/session/reset`.
  - `ledger/storage.rs` (`102, 140`), `ledger.rs` (`89, 118`), and `report.rs` (`798`) read `data/sessions.json` read-only to attribute historical `token-usage.jsonl` / `token-usage-rust.jsonl` `sid` records to conversation keys.
  - `backup.rs:1571-1591` includes `sessions.json` under `state/sessions.json` when `includeState` is true (because it globs `data/*.json`).

### 2.3 `briefing_delivery.rs` vs. `session_map` Context Store & `prompt.rs` Compat Functions

- **`briefing_delivery.rs` is live in `Harness` (`conversations.db`):**
  - `her/src/harness/store.rs` persists `wake_briefing` JSON records in `conversations.db` (`events` table) using `briefing_delivery::fresh` (`454`), `history_gap` (`459`), and `delivered` (`522, 668`).
  - `her/src/harness.rs:1336` calls `briefing_delivery::next_generation` on compaction-audit miss and `briefing::reassemble_full_for_audit` (`harness.rs:1369`).
  - `her/src/briefing.rs` calls `briefing_delivery::plan`, `hold`, `note_admit_ai_seq`, `note_crisis_seq`, and `next_generation` in `assemble_wake` (`1123`) and `reassemble_full_for_audit` (`1161`), both used by `TurnEngine` (`turn_engine.rs:2259`) and `Harness`.
  - Only `briefing::preview_wake` (`briefing.rs:1306-1307`) retains a fallback to `session_map::lookup` + `session_map::context_record` when `Harness::wake_briefing_if_present` returns `None`, and `briefing::assemble_test_wake` (`1241`, `#[cfg(test)]`) writes through `session_map::update_context`.
- **`prompt.rs` DSH-compat functions:**
  - **Already `#[cfg(test)]`:** `build_with_runtime`, `build_with_runtime_refs`, `build_with_runtime_and_recent`, `build_inner_with_refs`, `initial_prompt_line_with_runtime`, `prepare_test_wake`, `deliver_test_wake` (calls `session_map::update_context` + `briefing_delivery::delivered`).
  - **Live in `TurnEngine` (`turn_engine.rs`):** `prompt::wrap_for_delivery_with_runtime` is still called by `TurnEngine::run_chat` (`turn_engine.rs:1195, 1199`) on every `Mode::Chat` / `Mode::ClosedAgent` turn (and only by `Adapter::Scripted` in `run_reserved2`, `1079-1088`), prepending `clock_line` and `slang_for_model`. `prompt::build_reminder_with_runtime` (`prompt.rs:1274`) is called by `TurnEngine::run_reserved2` (`998`) when `active.reason == "wakeReminder"`. `prompt::identity_hint_v1` (`prompt.rs:101`) is called by `chat.rs:1331`.

---

## Surface 3: Legacy `her-memory` Recall Baselines & `bge-small-zh-v1.5` Comparators

### 3.1 `legacy_search` & `legacy_fts_search` (`her-memory/src/lib.rs`)

- `search_with_options` (`her-memory/src/lib.rs:621`) implements the JS-ported all-terms FTS5 query (`segment(query)` joined by space) with optional `allow_fallback` (falling back to pinned/recent rows on FTS miss) and `count_hits`.
- `legacy_search` (`her-memory/src/lib.rs:585`): already `#[cfg(test)]`; calls `search_with_options(..., count_hits: false, allow_fallback: true)`. Only caller is `her-memory/src/calibration.rs:184`.
- `legacy_fts_search` (`her-memory/src/lib.rs:602`): `pub fn` calling `search_with_options(..., count_hits: false, allow_fallback: false)`. **Zero live runtime callers.** Called only by:
  1. `her-memory/src/calibration.rs:189` (`#[cfg(test)]`).
  2. `her/src/eval/shadow.rs:1105` (offline CLI `her-cli eval shadow`, which replays history turns and logs `legacy_fts_search` vs. `her_memory::recall` hit counts).

### 3.2 `her-memory/src/calibration.rs` & LongMemEval Artifacts

- `calibration.rs` is included in `her-memory/src/dense.rs:19-21` solely under `#[cfg(test)] #[path = "calibration.rs"] mod calibration;`.
- It contains two `#[ignore]` offline benchmark tests (`longmemeval_recall_calibration`, `longmemeval_retrieval_comparison`) requiring `HER_LONGMEMEVAL_DIR` and pinned `Xenova/bge-small-zh-v1.5` SHA-256 checksums, plus three unit tests (`recall_calibration_compares_sparse_with_the_cosine_sweep`, `recall_calibration_requires_recall_gain_and_limits_abstention_noise`, `comparison_distinguishes_legacy_fallback_from_legacy_fts_and_slice_1`).
- `her-memory/spec/longmemeval-results.json` records `"calibrationGate": "FAIL"` (`slice-1` `0.8804` overall `recall@5` vs `legacy` `0.1424` and `legacyFts` `0.0700`, with `bge-small-zh-v1.5` failing to add `>= +0.02` recall gain across ceilings `0.16..=0.32`).

### 3.3 `dense.rs` Hardcoded `recall/bge-small-zh-v1.5` Constants & Live Coupling

- **Hardcoded model specifics (`her-memory/src/dense.rs`):**
  - `MODEL_DIR = "recall/bge-small-zh-v1.5"` (`line 23`)
  - `MODEL_FILES` (`lines 24-30`: `onnx/model.onnx`, `tokenizer.json`, `config.json`, `special_tokens_map.json`, `tokenizer_config.json`)
  - `DIMENSIONS = 512`, `VECTOR_BYTES = 2048`, provisional `MAX_DISTANCE = 0.22` (`lines 31-36`)
  - `LocalModel::load` (`lines 156-194`): requires `ORT_DYLIB_PATH` (absolute path on Windows), hashes `b"bge-small-zh-v1.5-cls-v1"` into model fingerprint, uses `Pooling::Cls` via `fastembed::TextEmbedding`.
  - `encode_query` (`lines 420-426`): prepends Chinese BGE instruction `"为这个句子生成表示以用于检索相关文章：{query}"`.
  - `CACHE_SCHEMA_V4` (`lines 38-50`): `memory_embedding_cache` table + delete/update triggers in `memory.db`.
- **Live callers:**
  - `her::memory::recall` (`her/src/memory.rs:43`) -> `her_memory::recall` (`her-memory/src/lib.rs:893`) -> `her_memory::recall_with_config` (`lib.rs:912`) -> `dense::rank_with_ceiling` (`dense.rs:385`), invoked on every wake prompt via `prompt::recall_block_with_conversation_and_store` (`her/src/prompt.rs:699`).
  - `her::memory::run_migration_locked` (`her/src/memory.rs:386`) -> `MemoryMigrator::step` -> `step_embeddings` (`her-memory/src/migrate.rs:385`) -> `DenseModel::encode_batch` (`dense.rs:107`).
  - `her/src/eval/dream_rsi.rs:717` calls `recall_with_config` with `probe_vector` (`dense::rank_cached_probe`, `dense.rs:336`) over existing `memory_embedding_cache` rows.
- **Runtime reality:** As documented in `docs/agents/mcp-memory.md:52`, when `recall/bge-small-zh-v1.5/` or `ORT_DYLIB_PATH` is absent, `LocalModel::load` returns `None`, caches the missing file stamps in `ModelState::failed`, and `recall_with_config` falls back to sparse FTS (`sparse_recall_with_config`). Thus `fastembed`, `ort`, `sqlite-vec`, `DenseModel`, and `memory_embedding_cache` backfill remain compiled and executed in live startup/migration paths despite uncalibrated `bge-small-zh-v1.5`.

### 3.4 `memory_index` vs. `memory_search` vs. `memory::recall`

- **`memory_index` (`her_memory::index_hint`, `her-memory/src/lib.rs:1405`):**
  - Live in two places: (1) explicit MCP/Harness tool `memory_index` (`her/src/mcp.rs:108`, `her/src/memory_actions.rs:848` via `Reader::index(12)`), and (2) live wake prompt rendering `prompt::recall_block_with_conversation_and_store` (`her/src/prompt.rs:707` via `crate::memory::index_hint(&reader, &[], 8)`). Groups active rows by `COALESCE(subject, kind)` and returns `(total, terms)`.
- **`memory_search` (`Reader::search`, `her-memory/src/store.rs:535` -> `her_memory::search`, `lib.rs:542`):**
  - Live as the explicit MCP/Harness tool and console HTTP `/api/memory/search` (`her/src/memory_actions.rs:825`). Calls `search_with_options(..., count_hits: true, allow_fallback: true)`: uses all-terms FTS5 matching, falls back to pinned/recent rows when FTS returns empty, and increments `hits`/`last_used_at` immediately.
- **`memory::recall` (`her/src/memory.rs:43` -> `her_memory::recall`, `her-memory/src/lib.rs:893`):**
  - Live automatic wake-time recall (`prompt::recall_block_with_conversation_and_store`, `her/src/prompt.rs:699`). Uses `sparse_recall_with_config` (OR-expression FTS5 across segmented terms with `recall_qualifies` relevance bar: `>= 4` covered Han/alphanumeric chars across multiple terms, or a single identifier / `>= 6`-char term, abstaining cleanly on misses) fused via RRF (`fuse_recall_with_offset`) with optional `dense::rank_with_ceiling`, excluding `held` IDs and deferring `hits` counting to `briefing::record_recall_hits_with_store` after prompt delivery.
