# Bilingual (ZH + EN) CPU Embedding Candidates for `her-memory`

Research report for issue `#577`, evaluating drop-in ONNX CPU embedding models to replace `Xenova/bge-small-zh-v1.5` in `her-memory` prior to Windows calibration (`#579` / `#564`).

---

## 1. Executive Summary & Top Ranked Candidates

The current model (`Xenova/bge-small-zh-v1.5`, 512 dimensions, Chinese-only BGE prompt) failed the LongMemEval public recall calibration (`her-memory/spec/longmemeval-results.json`): sparse-only `slice-1` reached `0.8804` overall `recallAt5`, while adding `bge-small-zh-v1.5` yielded `+0.00 pp` on calibration and `+0.26 pp` on holdout across `0.16..=0.32`, leaving `MAX_DISTANCE = 0.22` uncalibrated-provisional and Slice 1a in `sparse-only` mode.

Evaluating bilingual (Chinese + English) candidates against `her-memory`'s `fastembed` `7.7.1` + `ort` `2.0.0-rc.15` (`api-24`) runtime, `250 ms` wake inference budget, `10,000`-row cache footprint, and `GPL-3.0-only` offline distribution requirements yields three viable candidates for Windows calibration (`#579` / `#564`):

| Rank | Candidate & Primary Artifact | License | Total / Non-Emb Params | Dims | Context | `10,000`-Row Raw Vector Footprint | Pooling & Prefix | CPU `250 ms` Budget Fit |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **1** | **`intfloat/multilingual-e5-small`** (`onnx/model.onnx` FP32 `470 MB`; optional INT8 `Xenova/multilingual-e5-small` `onnx/model_quantized.onnx` `118 MB`) | **MIT** | `118M` / ~`22M` | `384` | `512` | `15.36 MB` (`14.65 MiB`) | `Pooling::Mean`, L2 norm, `query: ` + `passage: ` | **Best fit**: ~`15–35 ms` FP32 / ~`10–20 ms` INT8 per text leaves headroom for query + backfill inside `250 ms` |
| **2** | **`Snowflake/snowflake-arctic-embed-m-v2.0`** (ONNX via `Teradata/snowflake-arctic-embed-m-v2.0`: `onnx/model_int8.onnx` ~`296.51 MB`, `onnx/model.onnx` ~`1,169.3 MB`; or `optimum-cli` export from upstream) | **Apache-2.0** | `305M` (`305.37M`) / `113M` | `768` (MRL `256`) | `8,192` | `30.72 MB` (`29.30 MiB`) at `768` dims (`10.24 MB` if MRL `256`) | `Pooling::Cls`, L2 norm, `query: ` only (no passage prefix) | **Tighter / needs `#579` timing**: ~`5x` transformer FLOPs vs #1; INT8 recommended |
| **3** | **`Alibaba-NLP/gte-multilingual-base`** (ONNX via `onnx-community/gte-multilingual-base`: `onnx/model_quantized.onnx` / `model_int8.onnx` `340 MB`, `onnx/model.onnx`) | **Apache-2.0** | `305M` / `113M` | `768` | `8,192` | `30.72 MB` (`29.30 MiB`) | `Pooling::Cls`, L2 norm, **no prefix required** | **Tighter / needs `#579` timing**: same `113M` backbone cost as #2; simplest zero-prefix drop-in |

**Calibration priority:** Start `#579` with **`intfloat/multilingual-e5-small`** (benchmarking both upstream FP32 `onnx/model.onnx` and Xenova INT8 `onnx/model_quantized.onnx`), and run **`Snowflake/snowflake-arctic-embed-m-v2.0`** (`model_int8.onnx`) as the quality-ceiling contender if `#579` CPU latency measurements fit the `250 ms` budget. Keep **`Alibaba-NLP/gte-multilingual-base`** (`onnx-community/gte-multilingual-base`) as the zero-prefix base fallback (and `intfloat/multilingual-e5-base` as an `86M` non-embedding MIT alternative if `512` tokens suffice).

---

## 2. Exact `her-memory` Runtime & Calibration Constraints

Inspected from `her-memory/Cargo.toml`, `her-memory/Cargo.lock`, `her/Cargo.lock`, `her-memory/src/dense.rs`, `her-memory/src/calibration.rs`, and `fastembed =7.7.1` / `ort =2.0.0-rc.15` crate sources:

### 2.1 Dependency Versions & ONNX Runtime ABI

- **`her-memory/Cargo.toml`:**
  - `license = "GPL-3.0-only"`
  - `fastembed = { version = "=7.7.1", default-features = false, features = ["ort-load-dynamic"] }`
  - `rusqlite = { version = "0.43", default-features = false, features = ["cache", "bundled"] }`
  - `sqlite-vec = "=0.1.9"`
- **Resolved lockfile versions (`her-memory/Cargo.lock` & `her/Cargo.lock`):**
  - `fastembed` `7.7.1` (enables `ort` features `["ndarray", "std", "api-24", "load-dynamic"]`, without `hf-hub` or `candle` text features)
  - `ort` `2.0.0-rc.15`, `ort-sys` `2.0.0-rc.15` (`ORT_API_VERSION = 24` via feature `api-24`)
  - `tokenizers` `0.23.2`, `ndarray` `0.17.2`, `rusqlite` `0.43.0`, `sqlite-vec` `0.1.9`
- **Windows DLL & API 24 enforcement (`her-memory/src/dense.rs`):**
  - On Windows (`#[cfg(windows)]`), `LocalModel::load` requires `ORT_DYLIB_PATH` to be an absolute path before calling `fastembed`; otherwise it returns `None`.
  - `ort` `2.0.0-rc.15` dynamically loads `ORT_DYLIB_PATH` via `ort::init_from` and rejects any ONNX Runtime binary older than minor version `24` (`1.24.x`). The pinned calibration environment in `her-memory/spec/longmemeval-results.json` uses `Microsoft.ML.OnnxRuntime 1.24.4 (CPU win-x64)`.

### 2.2 `fastembed` `7.7.1` `UserDefinedEmbeddingModel` Contract

- **Required tokenizer & config files (`TokenizerFiles` in `fastembed` `src/common.rs`):**
  - `LocalModel::load` reads all five files from `<resources>/recall/<model>/`: `onnx/model.onnx`, `tokenizer.json`, `config.json`, `special_tokens_map.json`, and `tokenizer_config.json`, hashing all five into the 32-byte `memory_embedding_cache.model` fingerprint.
  - `fastembed::load_tokenizer` **requires**:
    - Valid JSON in `config.json`, `special_tokens_map.json`, `tokenizer_config.json`, and `tokenizer.json`.
    - Numeric `tokenizer_config["model_max_length"]` (clamped by `InitOptionsUserDefined.max_length`, which defaults to `DEFAULT_MAX_LENGTH = 512`).
    - String (or object with `"content"`) `tokenizer_config["pad_token"]`.
- **External weight files:** `UserDefinedEmbeddingModel::with_external_initializer(file_name, buffer)` supports split ONNX weights (`.onnx` + `.onnx_data`), though single-file ONNX models avoid changing `MODEL_FILES` and `model_files` metadata stamps in `dense.rs`.
- **ONNX input tensors (`EncodedBatch::session_inputs` in `fastembed` `src/common.rs`):**
  - `fastembed` **only** passes `"input_ids"` (`[batch, seq]` `i64`), `"attention_mask"` (`[batch, seq]` `i64`), and conditionally `"token_type_ids"` (`[batch, seq]` `i64` iff `session.inputs()` contains `"token_type_ids"`).
  - Any ONNX export requiring extra inputs (e.g., `position_ids`, `past_key_values.*`, `task_id`, or `adapter_mask`) will fail `session.run(...)` in `fastembed` `7.7.1`.
- **ONNX output selection, pooling & normalization (`fastembed` `src/text_embedding/output.rs`, `src/pooling.rs`, `src/output/embedding_output.rs`):**
  - `OUTPUT_TYPE_PRECEDENCE` selects in order: `OutputKey::OnlyOne`, `ByName("text_embeds")`, `ByName("last_hidden_state")`, `ByName("sentence_embedding")` (overridable via `model.output_key = Some(...)`).
  - `Pooling::Cls` passes 2D `[batch, dim]` through or slices `[.., 0, ..]` on 3D `[batch, seq, dim]`.
  - `Pooling::Mean` passes 2D `[batch, dim]` through or computes attention-mask-weighted mean over axis `1` on 3D `[batch, seq, dim]`.
  - `transformer_with_precedence` **always** L2-normalizes every output vector (`v / (||v||_2 + 1e-12)`).
- **Dynamic quantization batching caveat (`fastembed` `src/text_embedding/impl.rs`):**
  - `dense.rs` currently leaves `QuantizationMode::None` and calls `encoder.embed(texts, Some(4))`.
  - At runtime, `ModelRunner::start` and `DenseModel::encode_batch` call `encode_one` (1 text per `embed` call). However, `her-memory/src/calibration.rs` calls `embed(&texts)` on up to `BACKFILL_BATCH = 16` texts in a single call.
  - If `UserDefinedEmbeddingModel::with_quantization(QuantizationMode::Dynamic)` is set while `dense.rs` keeps `Some(4)`, `calibration.rs` will fail with `Error::InvalidArgument("Dynamic quantization cannot be used with batching...")` whenever `texts.len() > 4`. Either keep `QuantizationMode::None` (with batch size verified across `Some(4)` vs `None`), pass `None` when `QuantizationMode::Dynamic` is enabled, or use unquantized/static weights.

### 2.3 Budget, Batching, Storage & Prefix Constraints

- **Inference budget & concurrency (`her-memory/src/dense.rs`):**
  - `INFERENCE_BUDGET = 250 ms` total per wake covering: cold `LocalModel::load` (if not yet loaded), `encode_query`, and sequential `encode_one` calls for up to `BACKFILL_BATCH = 16` pending rows (`PendingRow::text()` -> `format_embedding_text`, capped at `2,000` chars).
  - `InitOptionsUserDefined::new().with_intra_threads(2)` caps CPU threads to `2`.
  - A single `ModelRunner` lease prevents concurrent wakes from blocking; if busy or past `250 ms`, wakes degrade cleanly to sparse recall.
- **`memory_embedding_cache` storage math (`10,000` rows):**
  - Schema (`CACHE_SCHEMA_V4`): `(memory_id INTEGER PRIMARY KEY, model BLOB NOT NULL, embedding BLOB NOT NULL)`.
  - Per-row payload: `8 B` `memory_id` + `32 B` SHA-256 `model` fingerprint + `DIMENSIONS * 4 B` (`f32::to_ne_bytes`) vector.
  - Linear scan in `rank_cached` runs `sqlite_vec::vec_distance_cosine` across all eligible post-ACL/scope rows, so scan memory bandwidth scales directly with `DIMENSIONS`:
    - `256` dims (`1,024 B`/vec): `10.24 MB` (`9.77 MiB`) raw vectors, `10.56 MB` vectors+fingerprint (~`12–14 MiB` SQLite) — `0.50x` current scan width.
    - `384` dims (`1,536 B`/vec): `15.36 MB` (`14.65 MiB`) raw vectors, `15.68 MB` vectors+fingerprint (~`17–19 MiB` SQLite) — `0.75x` current scan width.
    - `512` dims (`2,048 B`/vec, current): `20.48 MB` (`19.53 MiB`) raw vectors, `20.80 MB` vectors+fingerprint (~`20 MiB` per `docs/agents/mcp-memory.md`) — `1.00x` baseline.
    - `768` dims (`3,072 B`/vec): `30.72 MB` (`29.30 MiB`) raw vectors, `31.04 MB` vectors+fingerprint (~`33–36 MiB` SQLite) — `1.50x` current scan width.
    - `1,024` dims (`4,096 B`/vec): `40.96 MB` (`39.06 MiB`) raw vectors, `41.28 MB` vectors+fingerprint (~`44–48 MiB` SQLite) — `2.00x` current scan width.
- **Prefix handling in `dense.rs` & `calibration.rs`:**
  - `encode_query` currently hardcodes BGE-v1.5's Chinese prompt: `format!("为这个句子生成表示以用于检索相关文章：{query}")`.
  - Passages (`PendingRow::text()` / `encode_one` / `encode_batch`) receive raw `subject + "\n" + content` with **no** passage prefix. Any candidate requiring a query or passage prefix (such as E5's `"query: "` and `"passage: "`) requires updating `dense.rs` (and `calibration.rs` passes `PendingRow::text()` into `embed`, so passage prefixes for E5 should either live in `encode_passage` / `PendingRow::text()` or a helper shared between `dense.rs` and `calibration.rs`).

---

## 3. Full Candidate Matrix & Disqualified / Reference Models

| Model | License | GPL-3.0 Bundling | Params (Total / Non-Emb) | Dims | Context | `fastembed` `7.7.1` ONNX Drop-In? | Disposition |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`intfloat/multilingual-e5-small`** | MIT | Yes | `118M` / ~`22M` | `384` | `512` | **Yes** (single-file `onnx/model.onnx`; native `fastembed` variant) | **Rank 1 (Primary Calibration Target)** |
| **`Snowflake/snowflake-arctic-embed-m-v2.0`** | Apache-2.0 | Yes | `305M` / `113M` | `768` (`256` MRL) | `8,192` | **Yes** via `Teradata/snowflake-arctic-embed-m-v2.0` (`onnx/model_int8.onnx` / `model.onnx`) or `optimum-cli` export | **Rank 2 (Quality-Ceiling Contender)** |
| **`Alibaba-NLP/gte-multilingual-base`** | Apache-2.0 | Yes | `305M` / `113M` | `768` | `8,192` | **Yes** via `onnx-community/gte-multilingual-base` (`onnx/model_quantized.onnx` / `model.onnx`) | **Rank 3 (Zero-Prefix Base Fallback)** |
| **`intfloat/multilingual-e5-base`** | MIT | Yes | `278M` / ~`86M` | `768` | `512` | **Yes** (`onnx/model.onnx` `1.11 GB`; `Xenova/` INT8 ~`279 MB`; native `fastembed` variant) | **Alternative #3** (MIT, slightly lighter than `gte` backbone, capped at `512` tokens) |
| `ibm-granite/granite-embedding-107m-multilingual` | Apache-2.0 | Yes | `107M` | `384` | `512` | Community ONNX only (`Teradata/`); no official ONNX | Evaluated: trailing E5-small/BEIR (`45.3` EN MTEB, `40.8` ZH MTEB) and lacks official ONNX |
| `ibm-granite/granite-embedding-278m-multilingual` | Apache-2.0 | Yes | `278M` | `768` | `512` | Community ONNX only (`yuiseki/` ONNX) | Evaluated: trails Arctic-m-v2.0 (`48.2` EN MTEB, `45.2` ZH MTEB) |
| `sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2` | Apache-2.0 | Yes | `118M` | `384` | `128` (`512` pos) | **Yes** (`Xenova/` FP32; `Qdrant/` `model_optimized.onnx`) | **Legacy baseline only**: `128`-token `max_seq_length` & symmetric paraphrase training lags E5-small in retrieval |
| `BAAI/bge-m3` | MIT | Yes | `568M–569M` / `303M` | `1,024` | `8,192` | Requires 2 external data files (`onnx/model.onnx_data` `2.27 GB`, `Constant_7_attr__value`) | **Upper-bound reference only**: `2.27 GB` weights, `40.96 MB`/10k cache, far over `250 ms` CPU budget |
| `onnx-community/Qwen3-Embedding-0.6B-ONNX` | Apache-2.0 | Yes | `595.8M` | `1,024` (MRL) | `32,768` | **No** (`position_ids` + `past_key_values.*` required in ONNX graph) | **Disqualified**: incompatible with `fastembed` ONNX inputs; ~`2–3 s` cold start, `1.2 GB` FP32 |
| `onnx-community/embeddinggemma-300m-ONNX` (`google/embeddinggemma-300m`) | Gemma Terms of Use | **No** (use restrictions) | `308M` | `768` | `2,048` | Yes (`sentence_embedding` + `.onnx_data`) | **Disqualified on license**: Gemma Terms of Use (Prohibited Use Policy & derivative flow-down) conflicts with `GPL-3.0-only` redistribution |
| `jinaai/jina-embeddings-v3` | CC-BY-NC-4.0 | **No** (non-commercial) | `570M` | `1,024` (MRL) | `8,192` | **No** (ONNX requires `task_id` tensor input) | **Disqualified on license & ONNX inputs**: `CC-BY-NC-4.0` incompatible with `GPL-3.0-only`; `task_id` unsupported by `fastembed` |

---

## 4. Detailed Analysis of Top 3 Ranked Candidates

### Rank 1: `intfloat/multilingual-e5-small` (Primary Calibration Candidate)

- **HuggingFace Repository & Artifacts:**
  - **Upstream FP32 (recommended baseline for `#579`):** [`intfloat/multilingual-e5-small`](https://huggingface.co/intfloat/multilingual-e5-small) (`onnx/` directory: [`onnx/model.onnx`](https://huggingface.co/intfloat/multilingual-e5-small/blob/main/onnx/model.onnx) ~`470 MB` (`470,268,510` bytes), single self-contained ONNX file with no `.onnx_data`; accompanied by `onnx/tokenizer.json`, `onnx/config.json`, `onnx/special_tokens_map.json`, and `onnx/tokenizer_config.json`).
  - **Quantized INT8 / FP16 option (to benchmark alongside FP32 in `#579`):** [`Xenova/multilingual-e5-small`](https://huggingface.co/Xenova/multilingual-e5-small) (`onnx/model_quantized.onnx` at `118 MB` / `118,308,185` bytes; `onnx/model_fp16.onnx` at `235 MB`; `onnx/model.onnx` at `470 MB`; root `config.json`, `tokenizer.json`, `special_tokens_map.json` `167` bytes, `tokenizer_config.json` `443` bytes).
  - **Tokenizer config verification:** `onnx/tokenizer_config.json` specifies `"tokenizer_class": "XLMRobertaTokenizer"`, `"model_max_length": 512`, and `"pad_token": "<pad>"` — satisfying `fastembed::load_tokenizer`'s strict schema checks.
- **Model Parameters & Geometry:**
  - Architecture (`config.json`): BERT-derived XLM-R small (`num_hidden_layers: 12`, `hidden_size: 384`, `max_position_embeddings: 512`, `vocab_size: 250,037`).
  - Parameters: ~`118M` total, of which only ~`22M` are transformer backbone parameters (the rest are the `250k`-token embedding table, which is an O(1) lookup per token rather than compute FLOPs).
  - Vector dimensions: `384`.
- **`10,000`-Row `memory_embedding_cache` Footprint:**
  - `1,536` B per vector + `32` B fingerprint + `8` B rowid = `1,576` B payload/row.
  - Raw vectors: `15.36 MB` (`14.65 MiB`); vectors + fingerprint: `15.68 MB` (`14.95 MiB`); estimated SQLite table footprint ~`17–19 MiB` (**25% smaller** than current `512`-dim `bge-small-zh-v1.5`, and `0.75x` `sqlite-vec` linear-scan bandwidth).
- **Pooling, Normalization & Prefixes:**
  - Pooling: **`Pooling::Mean`** (attention-mask-weighted mean pooling over `last_hidden_state`), followed by L2 normalization (performed automatically by `fastembed`).
  - Prefixes (mandatory; omitting them degrades retrieval severely):
    - Queries: `"query: "` + query text.
    - Passages / memories: `"passage: "` + passage text (`format_embedding_text`).
  - **Calibration nuance (`MAX_DISTANCE`):** Because mE5 was trained with InfoNCE temperature `τ = 0.01`, cosine similarities typically fall in `~0.70–1.0` (cosine distance `~0.00–0.30`). This directly overlaps `calibration.rs`'s `CEILINGS` sweep (`0.16..=0.32`), though `#579` must verify that abstention queries remain separable inside that narrower distance band.
- **Required `her-memory/src/dense.rs` & `calibration.rs` Changes:**
  - Set `MODEL_DIR = "recall/multilingual-e5-small"`, `DIMENSIONS = 384`, `Pooling::Mean`, and update the fingerprint tag (e.g., `b"multilingual-e5-small-mean-v1"`).
  - Update `encode_query` to prepend `"query: "` instead of the Chinese BGE prompt.
  - Update passage encoding (`PendingRow::text()` / `encode_one` or a dedicated `format_passage_text` helper shared with `calibration.rs`) to prepend `"passage: "`.
  - If using `Xenova/multilingual-e5-small` `onnx/model_quantized.onnx` (dynamic INT8), benchmark accuracy/latency in `#579` and keep `calibration.rs` batching safe (either keep `QuantizationMode::None` after verifying per-batch parity or pass `None` instead of `Some(4)` when `QuantizationMode::Dynamic` is set).
- **License Compatibility:** **MIT** — fully compatible with offline bundling in `GPL-3.0-only` HER.
- **Bilingual (ZH + EN) Evidence & CPU Latency Fit:**
  - **Retrieval benchmarks:** Technical report ([arXiv:2402.05672](https://arxiv.org/abs/2402.05672)) and model card report MIRACL 16-language average MRR at 10 of `64.4` (including `en: 54.5`, `zh: 74.9`), BEIR average ~`46.6`, and C-MTEB retrieval scores of `59.63–60.77` on `T2Retrieval` and `72.12` on `MMarcoRetrieval`.
  - **CPU latency (`<= 250 ms` budget):** Typical single-sentence ONNX Runtime CPU latency is ~`15–35 ms` (FP32) and ~`10–20 ms` (INT8 on AVX2/VNNI CPUs), comfortably accommodating query encoding plus multiple `BACKFILL_BATCH` rows within the `250 ms` budget.

---

### Rank 2: `Snowflake/snowflake-arctic-embed-m-v2.0` (Quality-Ceiling Contender)

- **HuggingFace Repository & Artifacts:**
  - **Upstream source:** [`Snowflake/snowflake-arctic-embed-m-v2.0`](https://huggingface.co/Snowflake/snowflake-arctic-embed-m-v2.0) hosts PyTorch/Safetensors (`model.safetensors`, `modeling_hf_alibaba_nlp_gte.py`, `config.json`, `tokenizer.json`, `special_tokens_map.json`, `tokenizer_config.json`), **not** native `onnx/` weights in `main`.
  - **Pre-exported ONNX distribution:** [`Teradata/snowflake-arctic-embed-m-v2.0`](https://huggingface.co/Teradata/snowflake-arctic-embed-m-v2.0) hosts `onnx/model_int8.onnx` (~`296.51 MB`), `onnx/model.onnx` (~`1,169.3 MB` FP32), `tokenizer.json`, `config.json`, `special_tokens_map.json`, and `tokenizer_config.json` under **Apache-2.0**. (Alternatively, export directly from `Snowflake/snowflake-arctic-embed-m-v2.0` via `optimum-cli` and pin SHA-256 checksums.)
  - **Tokenizer & ONNX graph details:** `config.json` (`model_type: "gte"`, `pad_token_id: 0`, `vocab_size: 250,048`) and `tokenizer_config.json` (`model_max_length: 32,768`, `max_length: 512`). Note: verify during `#579` staging whether `Teradata/`'s `onnx/model_int8.onnx` outputs `last_hidden_state` or `sentence_embedding` (`fastembed`'s `OUTPUT_TYPE_PRECEDENCE` handles both automatically) and confirm `pad_token` format in `tokenizer_config.json`.
- **Model Parameters & Geometry:**
  - Built on `Alibaba-NLP/gte-multilingual-base` (`num_hidden_layers: 12`, `hidden_size: 768`, `num_attention_heads: 12`, `intermediate_size: 3,072`, RoPE `max_position_embeddings: 8,192`).
  - Parameters: `305.37M` total / `113M` non-embedding parameters.
  - Vector dimensions: `768` (supports Matryoshka truncation to `256` dims).
- **`10,000`-Row `memory_embedding_cache` Footprint:**
  - At `768` dims: `3,072` B/vector -> `30.72 MB` (`29.30 MiB`) raw vectors, `31.04 MB` (`29.60 MiB`) vectors+fingerprint, ~`33–36 MiB` SQLite (`1.5x` current scan width).
  - If MRL-truncated to `256` dims: `1,024` B/vector -> `10.24 MB` (`9.77 MiB`) raw vectors, `10.56 MB` vectors+fingerprint (~`12–14 MiB` SQLite; `0.50x` current scan width).
- **Pooling, Normalization & Prefixes:**
  - Pooling: **`Pooling::Cls`** (`[CLS]` token extraction) + L2 normalization.
  - Prefixes: Asymmetric — **queries require `"query: "`**; **passages take raw text (no prefix)**.
- **Required `her-memory/src/dense.rs` Changes:**
  - Set `MODEL_DIR`, `DIMENSIONS = 768` (or `256` with slice + re-normalize in `encode_vector`), keep `Pooling::Cls`, and update `encode_query` to `"query: {query}"` (passages remain unprefixed).
  - Optional: call `.with_max_length(1024)` or `2048` on `InitOptionsUserDefined` if longer than `512` tokens per `2,000`-char memory is desired (note latency scales superlinearly with token count).
- **License Compatibility:** **Apache-2.0** (both upstream Snowflake and Teradata ONNX packaging) — compatible with `GPL-3.0-only`.
- **Bilingual (ZH + EN) Evidence & CPU Latency Fit:**
  - **Retrieval benchmarks (model card):** On `768` dims, scores **BEIR(15) `55.4`**, **MIRACL(4) `55.2`** (still `54.0` at MRL `256` dims), **CLEF (Focused) `51.7`**, and **CLEF (Full) `53.9`** — beating both `gte-multilingual-base` (`51.1` BEIR, `52.3` MIRACL) and `BAAI/bge-m3` (`48.8` BEIR, `56.8` MIRACL, `40.8` CLEF-Focused) with `~2.7x` fewer non-embedding parameters than `bge-m3` (`113M` vs `303M`). Note that [arXiv:2412.04506](https://arxiv.org/abs/2412.04506) explicitly notes Chinese pretraining data improved both multilingual and English retrieval.
  - **CPU latency (`<= 250 ms` budget):** With `113M` non-embedding parameters (`12` layers x `768` hidden), CPU compute is roughly `5x` higher than `multilingual-e5-small` (`22M` non-embedding). Single-query INT8 inference should be benchmarked on Windows CPU during `#579` to confirm whether query + backfill fits comfortably inside `250 ms`.

---

### Rank 3: `Alibaba-NLP/gte-multilingual-base` (Zero-Prefix Base Fallback)

- **HuggingFace Repository & Artifacts:**
  - **Upstream source:** [`Alibaba-NLP/gte-multilingual-base`](https://huggingface.co/Alibaba-NLP/gte-multilingual-base) hosts PyTorch/Safetensors (`trust_remote_code=True`).
  - **ONNX distribution:** [`onnx-community/gte-multilingual-base`](https://huggingface.co/onnx-community/gte-multilingual-base) hosts [`onnx/model.onnx`](https://huggingface.co/onnx-community/gte-multilingual-base/resolve/main/onnx/model.onnx) (FP32) and quantized `onnx/model_quantized.onnx` / `onnx/model_int8.onnx` (`340 MB`), along with `tokenizer.json`, `tokenizer_config.json` (`1.15 kB`), `special_tokens_map.json` (`964` bytes), and `config.json`.
- **Model Parameters & Geometry:**
  - Same `mGTE` (`transformer++` with RoPE + GLU) backbone (`12` layers, `768` hidden, `305M` total / `113M` non-embedding parameters, `max_position_embeddings: 8,192`, `768` dims).
- **`10,000`-Row `memory_embedding_cache` Footprint:**
  - `3,072` B/vector -> `30.72 MB` (`29.30 MiB`) raw vectors, `31.04 MB` (`29.60 MiB`) vectors+fingerprint (~`33–36 MiB` SQLite).
- **Pooling, Normalization & Prefixes:**
  - **Critical pooling note:** Upstream [`1_Pooling/config.json`](https://huggingface.co/Alibaba-NLP/gte-multilingual-base) sets `"pooling_mode_cls_token": true` and `"pooling_mode_mean_tokens": false` (matching `Pooling::Cls`, NOT mean pooling despite some third-party `transformers.js` snippets showing `pooling: 'mean'`).
  - **Prefixes:** **None required** for queries or documents in the official `sentence-transformers` setup.
- **Required `her-memory/src/dense.rs` Changes:**
  - Set `MODEL_DIR`, `DIMENSIONS = 768`, keep `Pooling::Cls`, and **remove** the Chinese BGE prefix in `encode_query` (pass raw query and raw passage text).
- **License Compatibility:** **Apache-2.0** — compatible with `GPL-3.0-only`.
- **Bilingual (ZH + EN) Evidence & CPU Latency Fit:**
  - **Retrieval benchmarks ([arXiv:2407.19669](https://arxiv.org/abs/2407.19669) & Snowflake comparison table):** BEIR(15) `51.1`, MIRACL(4) `52.3`, CLEF (Focused) `47.7`, CLEF (Full) `53.1`; strong C-MTEB performance and `8,192`-token long-context retrieval (MLDR).
  - **Trade-off vs Rank 2 & Alternative #3 (`intfloat/multilingual-e5-base`):** Shares the same `113M` non-embedding CPU cost as `snowflake-arctic-embed-m-v2.0` while scoring `4.3` points lower on BEIR (`51.1` vs `55.4`) and `2.9` points lower on MIRACL (`52.3` vs `55.2`), so it ranks #3 as the simplest zero-prefix base fallback. If `512` tokens suffice and an `86M` non-embedding MIT model with native `fastembed` support is preferred, `intfloat/multilingual-e5-base` (`onnx/model.onnx` `1.11 GB`; `Xenova/multilingual-e5-base` `onnx/model_quantized.onnx` `279 MB`; MIRACL `65.9`, C-MTEB `MMarcoRetrieval` `74.51`, BEIR `~48.9`) is an equivalent-tier alternative requiring `"query: "` / `"passage: "` prefixes.

---

## 5. Next Steps for Windows Calibration (`#579` / `#564`)

1. **Stage & hash-pin candidate #1 (`intfloat/multilingual-e5-small`):** Download `onnx/model.onnx`, `tokenizer.json`, `config.json`, `special_tokens_map.json`, and `tokenizer_config.json` from `intfloat/multilingual-e5-small` (and `onnx/model_quantized.onnx` from `Xenova/multilingual-e5-small` for FP32 vs INT8 latency/recall comparison), verifying SHA-256 digests in `her-memory/src/calibration.rs`.
2. **Prototype `dense.rs` adapter changes in the calibration branch:** Parameterize `DIMENSIONS` (`384` vs `768`), `Pooling` (`Mean` vs `Cls`), and query/passage prefixes (`"query: "` / `"passage: "` for E5; `"query: "`-only for Arctic-m-v2.0; none for GTE).
3. **Measure both gates in `#579`:**
   - **Quality gate (`calibration.rs`):** Confirm `>= +2.0 pp` `recallAt5` gain over `slice-1` (`0.8804` overall) with `<= +5.0 pp` abstention noise across both calibration and holdout folds of `longmemeval_s_cleaned.json` plus Chinese recall smoke cases.
   - **Latency gate (`INFERENCE_BUDGET = 250 ms`):** Measure cold-load time, single-query p50/p95 latency, and per-row backfill throughput on Windows x64 `Microsoft.ML.OnnxRuntime 1.24.4` with `intra_threads(2)`.

---

## Primary Sources

- `her-memory/Cargo.toml`, `her-memory/Cargo.lock`, `her-memory/src/dense.rs`, `her-memory/src/calibration.rs`, `her-memory/spec/longmemeval-results.json`
- [`intfloat/multilingual-e5-small`](https://huggingface.co/intfloat/multilingual-e5-small), [`onnx/model.onnx`](https://huggingface.co/intfloat/multilingual-e5-small/blob/main/onnx/model.onnx), [`onnx/tokenizer_config.json`](https://huggingface.co/intfloat/multilingual-e5-small), and [`Xenova/multilingual-e5-small`](https://huggingface.co/Xenova/multilingual-e5-small)
- [`intfloat/multilingual-e5-base`](https://huggingface.co/intfloat/multilingual-e5-base) and [`Xenova/multilingual-e5-base`](https://huggingface.co/Xenova/multilingual-e5-base)
- Multilingual E5 Technical Report: [arXiv:2402.05672](https://arxiv.org/abs/2402.05672)
- [`Snowflake/snowflake-arctic-embed-m-v2.0`](https://huggingface.co/Snowflake/snowflake-arctic-embed-m-v2.0), [`Teradata/snowflake-arctic-embed-m-v2.0`](https://huggingface.co/Teradata/snowflake-arctic-embed-m-v2.0), and Arctic-Embed 2.0 Technical Report ([arXiv:2412.04506](https://arxiv.org/abs/2412.04506))
- [`Alibaba-NLP/gte-multilingual-base`](https://huggingface.co/Alibaba-NLP/gte-multilingual-base), [`onnx-community/gte-multilingual-base`](https://huggingface.co/onnx-community/gte-multilingual-base), and mGTE Paper ([arXiv:2407.19669](https://arxiv.org/abs/2407.19669))
- [`BAAI/bge-m3`](https://huggingface.co/BAAI/bge-m3)
- [`ibm-granite/granite-embedding-107m-multilingual`](https://huggingface.co/ibm-granite/granite-embedding-107m-multilingual) and [`ibm-granite/granite-embedding-278m-multilingual`](https://huggingface.co/ibm-granite/granite-embedding-278m-multilingual)
- [`sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2`](https://huggingface.co/sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2) and [`Xenova/paraphrase-multilingual-MiniLM-L12-v2`](https://huggingface.co/Xenova/paraphrase-multilingual-MiniLM-L12-v2)
- [`Qwen/Qwen3-Embedding-0.6B`](https://huggingface.co/Qwen/Qwen3-Embedding-0.6B) and [`onnx-community/Qwen3-Embedding-0.6B-ONNX`](https://huggingface.co/onnx-community/Qwen3-Embedding-0.6B-ONNX)
- [`google/embeddinggemma-300m`](https://huggingface.co/google/embeddinggemma-300m)
- [`jinaai/jina-embeddings-v3`](https://huggingface.co/jinaai/jina-embeddings-v3)
