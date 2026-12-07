# Research Report: Lumine 2 (SASH), Real-Time Game `Hand` Feasibility, and `Qwen4-35B-A3B` vs. ADR 0013

Issue: #581 (`wayfinder:research`)

## Executive Summary

This report evaluates three architectural questions for HER against primary-source technical documentation:

1. **SASH (*Sliding-And-Sawtooth Hybrid*) context engine vs. HER recall and checkpoints:** SASH's KV-cache and recurrent-state surgery depends on direct inference-engine memory control over a local hybrid model (`Qwen3.5-9B`, 24 Gated DeltaNet + 8 full-attention layers) and therefore does **not** transfer to HER's stateless OpenAI-compatible cloud `Model route`s (`genai 0.7.3`) or social-memory-backed QQ chat (`LiveQqTurn`). However, SASH's **two-timescale prompt structure**—a high-frequency sawtooth recent observation buffer paired with a bounded sliding ring of promoted reasoning episodes—transfers cleanly at the application layer to long-running `AsyncWorkerHand` loops, and its KV/state snapshot pattern is viable if HER hosts a local hybrid-attention engine on the `Rig`.
2. **Real-time gameplay & Minecraft feasibility (`Hand` isolation, latency, VRAM):** Lumine 2 (`9B`, FP8 peaking at `14.1 GB` VRAM, `5 Hz` 720p capture, `30 Hz` chunked keyboard/mouse actions, `136 ms` mean latency within a `200 ms` budget) targets unmodified AAA Windows PC games via global OS input and screen capture. Co-hosting FP8 Lumine 2 alongside a 3D game and local `Rig` voice TTS (`GPT-SoVITS`) is **infeasible on a 16 GB consumer GPU** and tight on a **32 GB consumer GPU** (requiring `Game mode` policy reconciliation). Crucially, global OS input injection violates HER's `Hand` isolation boundary unless confined inside a dedicated VM or virtual-desktop sandbox. For **Minecraft specifically**, a **hierarchical structured 20 TPS client (Mineflayer or Fabric mod) + slower VLM/LLM planner** outperforms end-to-end pixel control in tick fidelity (`50 ms` vs. `200 ms`), VRAM (`~0 GB` for the reflex layer), and sandbox safety.
3. **`Qwen4-35B-A3B` post-training vs. ADR 0013:** Post-training `Qwen4-35B-A3B` (~35B main MoE / ~56B–57B total checkpoint parameters with 20.5B Per-Layer N-gram Embedding and ~2B MTP, ~3.8B active, `3:1` Gated DeltaNet + Qwen Sparse Attention, `1M` context) into a Lumine-style pixel-action agent is **compute-infeasible** on consumer `Rig` hardware (Lumine 2 required `256 x H100` GPUs for `271 hours` over `~431.5B` tokens) and **violates ADR 0013** (which retires weight fine-tuning in favor of frozen-model `Playbook` and `Hand` `Skill` evolution). Running **frozen `Qwen4-35B-A3B`** as an offline/async high-level planner and `Skill` synthesizer paired with either a structured Minecraft client or frozen off-the-shelf `Lumine2` (inside a sandboxed `GameHand`) aligns directly with ADR 0013.

---

## Primary Sources

| Source | Artifact / Identifier | Verified Scope |
| --- | --- | --- |
| Lumine 2 Paper | [arXiv:2612.02332](https://arxiv.org/abs/2612.02332) | SASH design, 5 Hz / 30 Hz loop, `136–200 ms` latency, `256 x H100` training (`250 h` / `399.2B` tokens + `21 h` / `32.3B` tokens), AAA completions |
| Lumine 2 Repository | [github.com/LumineResearch/Lumine2](https://github.com/LumineResearch/Lumine2) | Apache-2.0, `client/` (Windows capture + OS input) vs. `server/` (Linux/WSL2 FP8 SASH engine, `pyproject.toml`), `14.1 GB` peak VRAM, `136 ms` mean step |
| Lumine 2 Model Card | [huggingface.co/LumineResearch/Lumine2](https://huggingface.co/LumineResearch/Lumine2) | `Qwen3.5-9B` base (24 Gated DeltaNet + 8 full-attention layers), Apache-2.0 weights, `14.1 GB` VRAM benchmark |
| Lumine 2 Dataset Card | [huggingface.co/LumineResearch/Lumine2-data](https://huggingface.co/LumineResearch/Lumine2-data) | `8,788.6 hours` released gameplay across `134` commercial PC games in `13` genres (CC BY 4.0) |
| Qwen4-35B-A3B Model Card | [huggingface.co/Qwen/Qwen4-35B-A3B](https://huggingface.co/Qwen/Qwen4-35B-A3B) | Apache-2.0, `~35B` MoE backbone (`~3B–3.8B` active, 8/256 routed + 1 shared), `~20.5B` PLE / Engram table, `~2B` MTP, `3:1` Gated DeltaNet + Qwen Sparse Attention (40 layers), `1,048,576` (`1M`) context |
| HER Repo Contracts | [GLOSSARY.md](../../GLOSSARY.md), [ADR 0007](../adr/0007-briefing-once-per-session-generation.md), [ADR 0013](../adr/0013-non-parametric-playbook-evolution.md), [handover.rs](../../her/src/harness/handover.rs), [hand_skills.rs](../../her/src/hand_skills.rs) | `Briefing`, `Wake delta`, `Checkpoint`, `Session rotation`, `Game mode`, `Rig`, `Hand`, `ExecutionContext` |

---

## Part 1 — SASH Context Engine for HER Recall & Checkpoints

### 1.1 Exact SASH Mechanics (Primary Sources)

SASH (*Sliding-And-Sawtooth Hybrid*) is Lumine 2's custom serving and KV-cache engine built for continuous, multi-hour real-time gameplay inside a `128K` context window over the `Qwen3.5-9B` hybrid backbone (`24` Gated DeltaNet recurrent linear-attention layers + `8` full-attention layers) ([arXiv:2612.02332](https://arxiv.org/abs/2612.02332), [Lumine2](https://github.com/LumineResearch/Lumine2)):

- **Lower Sash — High-Frequency Sawtooth Buffer:** Tracks consecutive `5 Hz` (`200 ms`) observation–action turns up to `120` turns (`24 seconds` of recent gameplay). When the model emits an adaptive thinking ("thought") step, that step is promoted to the Upper Sash and the Lower Sash resets immediately in a sawtooth drop. To prevent buffer overflow, if `119` steps elapse without a thought, the serving engine forces one.
- **Zero-Recompute Sawtooth Reset:** Rather than re-prefilling remaining tokens after clearing the Lower Sash, SASH snapshots the Gated DeltaNet recurrent states at episode boundaries and restores the boundary snapshot via a single memory copy, resuming immediately from the promoted Upper Sash state.
- **Upper Sash — Sliding Episodic Window:** Retains up to `15` promoted reasoning episodes (each carrying a key observation, thought, and action). Once the Upper Sash exceeds `15` episodes, the oldest episode slides out and its full-attention KV cache is compacted in place asynchronously with rotary position (RoPE) shifts in `~5 ms`, avoiding re-encoding of remaining visual frames.

### 1.2 Comparison Against HER's Current Memory & Checkpoint Stack

HER already solves a structurally different problem across [ADR 0007](../adr/0007-briefing-once-per-session-generation.md), [handover.rs](../../her/src/harness/handover.rs), [rotation.rs](../../her/src/harness/rotation.rs), [budget.rs](../../her/src/harness/budget.rs), and `her-memory`:

- **Session Generation & Prefix Stability (`ADR 0007`):** A HER `Session generation` delivers the immutable `Briefing` once at generation start and sends compact `Wake delta`s on subsequent wakes, preserving exact-prefix prompt caching on external model providers (`5-minute` measured `Cache life` on default relay routes).
- **Idle `Session rotation` (`rotation.rs`, `handover.rs`):** When a sleeping session's last request reached `DEFAULT_CAP` (`500,000` input tokens) and `idle_from` approaches `Cache life - 1 minute`, HER triggers an in-place rotation checkpoint while the provider cache is still warm: it retains up to `HANDOVER_TOKENS` (`4,000`) newest whole rounds verbatim and summarizes up to `SUMMARY_INPUT_TOKENS` (`24,000`) older tokens via `harness::one_shot::digest_summarise_async` (writing `EVENTS_JSON` `dated_events` into `her-memory`).
- **Budget `Checkpoint` (`budget.rs`, `handover.rs`):** When a turn approaches `turn_window * harness.historyShare` (`0.82` default), a budget checkpoint retains `RECENT_PERMILLE` (`150` permille / `15%`) of the window verbatim and folds older rounds into `【之前聊天的摘要】`.
- **Durable Long-Term Recall (`her-memory`):** Unlike SASH—which permanently discards evicted episodes past the `15`-episode horizon—HER writes verified `Fact`s, `Inference`s, `Impression card`s, and `dated_events` to SQLite (`data/memory.db`) and retrieves them across generations via `memory::recall` and `MemoryStore::for_reader`.

### 1.3 What Transfers Cleanly vs. What Does Not

| SASH Mechanism | Transfers to HER? | Engineering Rationale |
| --- | --- | --- |
| **In-place KV compaction + RoPE shift (`~5 ms`) & DeltaNet state-snapshot copy** | **No (cloud routes)** / **Partial (local `Rig` engine only)** | HER's `Harness` calls external OpenAI-compatible Chat Completions endpoints (`genai 0.7.3`) over stateless HTTP without tensor/KV-cache access. Moreover, mutating or shifting early tokens breaks provider prefix-cache hits. Only a custom local server on the `Rig` (e.g., SGLang/vLLM/llama.cpp forked for hybrid DeltaNet models) could exploit state snapshots. |
| **Dropping history past a fixed `15`-episode cap** | **No (QQ chat)** | Social companion memory requires multi-day/multi-month continuity (`Fact`s, `Impression card`s, `dated_events`), which HER's `Checkpoint` + `her-memory` pipeline already preserves. |
| **Two-timescale sawtooth + sliding prompt structure** | **Yes (async `Hand` loops)** | For high-frequency `AsyncWorkerHand` loops (e.g., browser/phone/game observation loops producing noisy step-by-step observations), maintaining a bounded volatile "lower sash" of raw action–observation frames that resets on milestone promotion into a `<=15`-entry episodic "upper sash" avoids triggering slow one-shot summarizer calls on every budget bump while bounding token growth. |
| **Forced milestone promotion (`119`-step cap)** | **Yes (async `Hand` loops)** | Enforcing a step-count ceiling on unpromoted low-level `Hand` actions guarantees periodic plan reflection and clean checkpoint boundaries without infinite drift. |

---

## Part 2 — Real-Time Gameplay & Minecraft Feasibility (`Hand` Isolation, Latency, VRAM)

### 2.1 Primary-Source Specs for Lumine 2

From [arXiv:2612.02332](https://arxiv.org/abs/2612.02332), [LumineResearch/Lumine2](https://github.com/LumineResearch/Lumine2), and [HuggingFace Lumine2](https://huggingface.co/LumineResearch/Lumine2):

- **Model & License:** `Qwen3.5-9B` (~9B parameters; 24 Gated DeltaNet + 8 full-attention layers), Apache-2.0 weights and server/client code.
- **Observation / Action Loop:** Split architecture with a Windows Python `client/` capturing `720p` frames at `5 Hz` (`200 ms` intervals) and a Linux/WSL2 FP8 SASH `server/` (`torch==2.12.0`, `triton==3.7.0`, `flash-linear-attention==0.5.0`, `flash-attn==2.8.3`, `fastapi`, `uvicorn`) emitting `30 Hz` keyboard and mouse actions grouped into `200 ms` chunks (`6` × `33 ms` slices per frame).
- **Latency & VRAM:** Averages `136 ms` per step within a `200 ms` real-time budget; FP8 inference peaks at `14.1 GB` VRAM while sharing a single consumer GPU with a live 3D game (*Genshin Impact*). Community `W4A16` / 4-bit quantizations lower weight memory (~5–7 GB weights plus SASH context state) at the cost of either disabling or adapting the Linux/WSL2 FP8 SASH server kernels.

### 2.2 `16 GB` vs. `32 GB` Consumer GPUs Alongside `Game mode` and Voice Models

HER's runtime environment on the `Rig` has strict resource-sharing contracts ([GLOSSARY.md](../../GLOSSARY.md), [ADR 0009](../adr/0009-language-stack-rust-ts-python.md), [media-transport.md](../agents/media-transport.md), [sherpa.rs](../../her-voice/src/sherpa.rs)):

- **Inbound STT (`her-voice`) runs on CPU:** `SherpaEngine` configures `SenseVoice-Small int8` + optional `Silero VAD` with `provider = "cpu"`, so inbound voice transcription consumes `0 GB` GPU VRAM.
- **Outbound TTS (`GPT-SoVITS`) & local `llama.cpp` consume GPU VRAM:** `GptSoVitsClient` posts to a local Python worker on the `Rig`, and local chat/embedding workers run on the GPU unless switched off.
- **`Game mode` conflict:** By definition in [GLOSSARY.md](../../GLOSSARY.md), `Game mode` yields the `Rig` GPUs to the owner and falls back to cloud compute so the owner's gaming comes first. A HER-operated *Game Hand* reverses that assumption when running locally on the `Rig`, so it requires either a dedicated `GameHand` lease mode (when the owner is spectating or away) or off-Rig / secondary-GPU hosting.

| GPU VRAM Tier | FP8 Lumine 2 (`14.1 GB` peak) + 3D Game + Voice TTS | 4-bit Quantized Lumine 2 (~6–8 GB w/ SASH) + 3D Game + Voice TTS | Structured 20 TPS Client + Cloud/Local Planner |
| --- | --- | --- | --- |
| **16 GB Consumer GPU** | **Infeasible.** `14.1 GB` leaves `<1.9 GB` for Windows DWM, WSL2 virtualization overhead, game textures/buffers (Minecraft + mods/shaders typically needs `2–6+ GB`), and GPT-SoVITS (`~2–4 GB`), causing OOM or severe WDDM paging stalls. | **Marginal / Fragile.** Barely fits vanilla Minecraft (`~2 GB`) only if GPT-SoVITS and local chat LLM are unloaded (forcing `Game mode` cloud fallback for chat and disabling local TTS). | **Feasible.** Reflex client uses `~0 GB` VRAM; owner or HER can play Minecraft smoothly while retaining GPT-SoVITS and/or a local planner. |
| **32 GB Consumer GPU** | **Feasible with `Game mode` lease.** `14.1 GB` Lumine 2 + `2–6 GB` Minecraft + `~2–4 GB` GPT-SoVITS + desktop overhead (`~20–25 GB` total) fits with `~7–12 GB` margin, provided local chat LLMs yield to cloud during gameplay. | **Comfortable.** `~12–16 GB` combined footprint leaves ample headroom for modded Minecraft and concurrent voice TTS. | **Optimal.** Zero contention between gameplay, voice TTS, and local `Qwen4-35B-A3B` 4-bit planning (`~21–25 GB` weights w/ PLE offloaded when not co-running heavy shaders). |

### 2.3 OS-Level Keyboard/Mouse Sandboxing Under HER's `Hand` Isolation Rules

Lumine 2's Windows `client/` relies on full-screen/window pixel capture and global OS-level input injection (`SendInput`-style global hooks, aborted via global `Ctrl+F12` / `Ctrl+C` hotkeys). Under HER's architecture ([GLOSSARY.md](../../GLOSSARY.md), [hand_skills.rs](../../her/src/hand_skills.rs), [prompts-modes.md](../agents/prompts-modes.md), [runtime-paths.md](../agents/runtime-paths.md)):

- **Strict `ExecutionContext` Gating:** `hand_skills.rs` isolates external action capabilities under `ExecutionContext::AsyncWorkerHand { task_id, sandbox_kind }` (`SandboxKind::LinuxWorkerVm` | `PhoneWorkflow`), completely separated from `LiveQqTurn`. `Hand`s are console-switched and bounded; `Harness` chat profiles expose zero shell, filesystem, or desktop-control tools.
- **Why Unsandboxed Windows `SendInput` Fails HER Isolation:**
  1. *Focus hijacking / cross-contamination:* Any OS notification, Alt-Tab, UAC prompt, or accidental focus shift redirects global `30 Hz` mouse/key streams into the owner's QQ client, console browser, terminal, or filesystem.
  2. *Screen-capture leakage:* `5 Hz` desktop capture risks sending private desktop frames (credentials, QQ chats, console tokens) into model context and logs if the game minimizes or loses foreground focus.
  3. *WDDM + WSL2 split complexity:* Lumine 2's `server/` targets Linux/WSL2 while `client/` runs on Windows, creating a cross-OS boundary where `local_egress` loopback enforcement (`127.0.0.1` / `[::1]`) and process lifecycle ownership (`supervisor_dependencies`) must be explicitly bridged.
- **Required Isolation for Any Pixel-Action `GameHand`:** If HER ever hosts a pixel-level `GameHand`, it **must** run inside a dedicated sandboxed execution boundary—either (a) a GPU-partitioned / GPU-passthrough VM (`SandboxKind::LinuxWorkerVm` or Windows VM) with virtual display capture, or (b) a separate Windows desktop/session (`CreateDesktop`) with scoped capture + bridge-owned kill switch—never on the owner's interactive desktop session.

### 2.4 End-to-End Pixel VLA (Lumine 2) vs. Hierarchical 20 TPS Minecraft Client + Planner

Although Lumine 2 demonstrates strong zero-shot generalization across 134 PC games and full AAA playthroughs (*Cyberpunk 2077* in `23.7 h`, *Marvel's Spider-Man 2* in `23 h`, *Genshin Impact* Mondstadt in `14.3 h`), **Minecraft** has unique simulation and API properties that strongly favor a hierarchical design:

| Dimension | End-to-End Pixel VLA (`Lumine2` 9B) | Hierarchical Structured Client (`20 TPS` Mineflayer / Fabric Mod) + VLM/LLM Planner |
| --- | --- | --- |
| **Control Frequency vs. Minecraft Tick** | `5 Hz` (`200 ms`) visual loop with `136 ms` mean latency (`~2.7–4` Minecraft ticks blind per step, relying on `30 Hz` open-loop chunks). Vulnerable to missed jumps, rapid creeper/lava reactions, and UI slot misclicks. | Deterministic `20 TPS` (`50 ms`) reflex loop reading exact block/entity coordinates, inventory slots, health, and pathfinding meshes with `<5 ms` local execution; planner wakes at `0.5–2 s` or on world events. |
| **`Hand` Isolation & Safety** | Requires global OS input (`SendInput`) + desktop frame capture; demands VM/virtual-desktop isolation. | Communicates strictly over Minecraft protocol or a loopback local socket (`local_egress`-safe) inside `LinuxWorkerVm` or a headless worker process—**zero** OS mouse/keyboard injection. |
| **VRAM & `Game mode` Impact** | `14.1 GB` VRAM (FP8) dedicated continuously to `5 Hz` VLM inference. | `~0 GB` VRAM for the `20 TPS` client; planner can use cloud APIs during `Game mode` or a shared local model (`Qwen4-35B-A3B`) on `1–5 s` intervals. |
| **Compatibility with HER `Skill`s (`hand_skills.rs`)** | Monolithic neural policy; new recipes/strategies cannot be stored as inspectable `SKILL.md` + `scripts/`. | Directly leverages `hand_skills.rs` (`SKILL.md`, `EXPERIENCE.md`, `scripts/<name>`) and `Propose–Probe–Compose` to accumulate verified Minecraft skills (mining, crafting, farming) with owner approval and rollback. |
| **Generalization Beyond Minecraft** | High: plays arbitrary unmodified closed-source Windows games without mods/APIs. | Minecraft-specific (though the same hierarchical pattern extends to other games with mod/API hooks). |

---

## Part 3 — `Qwen4-35B-A3B` Post-Training Feasibility vs. ADR 0013

### 3.1 Compute & Architecture Comparison

**Lumine 2 Post-Training Scale ([arXiv:2612.02332](https://arxiv.org/abs/2612.02332)):**
- **Base model:** `Qwen3.5-9B`
- **Cluster:** `256 x NVIDIA H100` GPUs
- **Stage 1 (Continual Pre-training):** `250 hours`, `~399.2B tokens` (`10,000+ hours` of gameplay across `134 games`, instruction data, and multimodal LLaVA-OneVision mixtures; `8,788.6 hours` released in `LumineResearch/Lumine2-data`).
- **Stage 2 (Reasoning Training):** `21 hours`, `~32.3B tokens` (`288 hours` of human-thought-annotated gameplay across flagship titles).
- **Total:** `271 hours` on `256 x H100` (`~69,376` H100-hours) across `~431.5B tokens`.

**`Qwen4-35B-A3B` Architecture ([huggingface.co/Qwen/Qwen4-35B-A3B](https://huggingface.co/Qwen/Qwen4-35B-A3B)):**
- **License & Modality:** Apache-2.0; native text, image, and video multimodal understanding.
- **Decoder Backbone:** `~35B` parameters across `40` layers in a `3:1` hybrid pattern (`3` Gated DeltaNet linear-attention layers + `1` Qwen Sparse Attention [QSA] layer), MoE routing `8` of `256` routed experts + `1` shared expert (`~3B–3.8B` active parameters per token).
- **Auxiliary Parameters & Total Checkpoint:** `~20.5B` Per-Layer N-gram Embedding (PLE / Engram table at layer 2) + `~2B` Multi-Token Prediction (MTP) head, yielding `~56B–57B` total parameters.
- **Context & Local Inference:** Native `1,048,576` (`1M`) token context window. Runtimes (`llama.cpp`, Unsloth GGUF, `vLLM`) memory-map (`mmap`) the `20.5B` PLE table in host RAM / NVMe SSD; `4-bit` quantizations (`UD-Q4_K_M` / `IQ4_XS`) occupy `~21–25 GB` for backbone weights, fitting comfortably on `24–32 GB` GPUs (or split RAM+VRAM on smaller cards), whereas full-precision/FP8 weights plus gradients and optimizer states for post-training exceed single-GPU consumer `Rig` capacity by orders of magnitude.

### 3.2 Alignment With ADR 0013 (`Non-Parametric Playbook Evolution`)

[ADR 0013](../adr/0013-non-parametric-playbook-evolution.md) establishes four binding constraints for HER:

1. **Local LoRA / weight fine-tuning is explicitly rejected and retired:** Weight training incurs high compute overhead, risks catastrophic forgetting, cannot transfer to cloud `Model route`s, and lacks clean per-rule rollback.
2. **Frozen-model single-pass runtime `Playbook`:** Live chat (`LiveQqTurn`) uses a single frozen `Playbook` pass; multi-rollout probing is strictly quarantined to `AsyncWorkerHand` (`hand_skills.rs`, `MAX_PROBES_PER_ROUND = 4`).
3. **One unified multi-route `Playbook`:** Maintaining custom weight forks breaks parity across `harness.routes` failovers and model upgrades.
4. **Tiered authority & `Regression gate`:** `Tier 2` `Skill`s (`SKILL.md`, `EXPERIENCE.md`, `scripts/`) require `Propose–Probe–Compose` validation and explicit owner approval before activation, with one-step rollback.

Evaluating the three candidate paths against ADR 0013:

- **Path A — Post-train `Qwen4-35B-A3B` into a Lumine-style pixel-action VLA:** **Rejected.** Beyond being `~10,000x` beyond consumer `Rig` compute capacity (requiring multi-node `H100`-class clusters for continual pretraining and trajectory RL/SFT across `56B+` total parameters), parametric fine-tuning directly violates ADR 0013's retirement of weight training, creates an unportable model fork, and cannot be rolled back per rule.
- **Path B — Run frozen off-the-shelf `Lumine2` (`9B`, Apache-2.0) as an encapsulated low-level driver:** **Conditionally viable only for unmodified non-Minecraft PC games**, inside an isolated VM/virtual-desktop `GameHand` on a `32 GB+` GPU when the owner grants a GPU lease outside normal `Game mode`. Even then, `Lumine2` acts strictly as a frozen black-box motor backend, while high-level goals and memory stay in HER.
- **Path C — Run frozen `Qwen4-35B-A3B` as high-level planner + `hand_skills.rs` `Skill` synthesizer over a structured 20 TPS client (Minecraft):** **Fully aligned with ADR 0013.** Frozen `Qwen4-35B-A3B` (hosted on the `Rig` via `llama.cpp`/`vLLM` with PLE offloaded, or accessed via cloud API during `Game mode`) brings native `1M` context, strong vision-language and tool-calling accuracy, and `~3.8B` active speed without touching model weights. All Minecraft procedural learning is captured as inspectable, owner-approved, one-step-rollbackable `Skill` bundles in `data/evolution.db` and `data/skills/<skill-id>/`.

---

## Recommendations Summary

| Domain | Recommendation | Priority / Gate | Target Scope in HER |
| --- | --- | --- | --- |
| **Part 1: SASH & Context** | **Do not replace `handover.rs` / `rotation.rs` / `ADR 0007`** for QQ chat; cloud prefix caching and `her-memory` persistence already solve sparse multi-day chat better than a `15`-episode sliding drop. | Keep current design | `LiveQqTurn` (`handover.rs`, `rotation.rs`) |
| **Part 1: `Hand` Context** | **Adopt SASH's two-timescale prompt pattern** (bounded volatile step buffer resetting into a `<=15`-episode promoted summary ring, with forced milestone reflection cap) inside future `AsyncWorkerHand` loops; defer KV-state snapshot surgery unless HER runs a dedicated local DeltaNet inference engine on the `Rig`. | Adopt for `AsyncWorkerHand` | Future `Hand` runtime loop (`hand_skills.rs` callers) |
| **Part 2: Minecraft `Hand`** | **Build a hierarchical `20 TPS` structured client (Mineflayer or Fabric mod) + slower VLM/LLM planner**, rather than Lumine 2 pixel control. Runs with `~0 GB` reflex VRAM, `50 ms` tick precision, zero OS `SendInput` risk, and native `hand_skills.rs` `Skill` integration. | **Primary recommendation** | `SandboxKind::LinuxWorkerVm` or new `GameHand` sandbox + `hand_skills.rs` |
| **Part 2: General AAA Games** | **Use frozen `Lumine2` (`9B` FP8, `14.1 GB` VRAM) only inside a VM / virtual-desktop `GameHand`** on `32 GB+` GPUs with explicit `Game mode` lease rules; reject `16 GB` co-hosting and reject unsandboxed desktop `SendInput`. | Optional future `GameHand` | Isolated `GameHand` VM only |
| **Part 3: `Qwen4-35B-A3B` & ADR 0013** | **Reject `Qwen4-35B-A3B` weight post-training.** Use **frozen `Qwen4-35B-A3B`** (4-bit with SSD/RAM-offloaded `20.5B` PLE on `Rig`, or cloud API in `Game mode`) as a high-level planner and `Tier 2` `Hand` `Skill` proposer under ADR 0013's `Propose–Probe–Compose` + `Regression gate`. | **Primary recommendation** | `harness.routes` (`Rig` `llama.cpp`/`vLLM` or cloud) + `hand_skills.rs` |
