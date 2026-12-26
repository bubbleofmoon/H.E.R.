# QQBot

Messages, sessions, participation modes and user operations between the QQ bot and the conversation agent.

## Language

**Bridge layer (桥接层)**:
The layer between QQ messaging and the conversation agent that connects messages, sessions, tool operations and the bot's participation behaviour.

**Group session (群会话)**:
A session whose counterpart is one QQ group; it can contain messages from many group members.

**Private session (私聊会话)**:
A one-to-one session with a single QQ user.

**Normal chat (普通聊天, `chatonly`)**:
The participation mode that handles one incoming message at a time with a direct reply in allowed groups and private sessions. It does not schedule wakes.

**Admin agent (管理员代理, `closed-agent`)**:
The participation mode for the administrator's private session. The Admin agent can pause a tool call to ask the owner a question or request approval of a specific group send.

**Second-generation simulation (二代仿真, `mimic`)**:
The second-generation participation mode in which the agent itself reads messages, speaks, waits, and sets wake-ups or lurks. The turn engine runs the model and tools within the same wake and reply timing rules.

**Wake (唤醒)**:
One occasion on which the bridge hands a conversation to the agent: a message, a timer or a check that calls for its attention.
_Avoid_: trigger, tick

**Briefing (简报)**:
The stable part of what the agent is told about a conversation: its role, behaviour and sending rules, stickers, memory items and participation context. Given in full once per session generation and again when replay loses its base. A later wake with the base carries only changed or removed sections.
_Avoid_: notes, full prompt, initial prompt

**Wake delta (唤醒增量)**:
What one wake tells the agent beyond the briefing: why it woke, the new messages, the current state, and any changed parts of the briefing.
_Avoid_: wake prompt, diff

**Automatic visual input (自动附带图片和视频)**:
Pictures and videos from a conversation's newly read messages, supplied to a **Model route** alongside the text of the current turn. An image requested through a tool and a **Voice transcript** are separate from automatic visual input.

**Voice transcript (语音转文字)**:
The text a member's QQ voice message becomes on HER's own machine, shown to the agent in place of the voice label in conversations the owner opted in; it may carry a short hint of the speaker's detected vocal emotion or audio event.
_Avoid_: speech recognition result, voice-to-text (the feature)

**Forward reply (合并转发回复)**:
A single bundled QQ forward message carrying a long reply instead of multiple separate chat bubbles, used only in permitted conversations.
_Avoid_: long-msg image, text-to-image, bubble burst

**Session generation (会话代次)**:
The span of a Session that shares a Briefing and confirmed recall IDs. A new token epoch or an active persona change starts a new generation with a full Briefing. In-place Checkpoints retain the generation and confirmed recall IDs, even when replay requires a fresh full Briefing.

**Replay base (回放基础)**:
The full Briefing and visible earlier context needed to interpret a Wake delta.

**Session rotation (会话轮换)**:
An in-place handover triggered by the route’s idle and input limits. A Checkpoint carries the summary and preserves the newest rounds. Budget pressure can trigger a separate Checkpoint. It preserves the session identity and the original conversation evidence.
_Avoid_: reset, Clear, idle compaction, autocompact

**Cache life (缓存寿命)**:
How long a model provider keeps a session's prompt cached between calls; a call after a longer gap pays full price for the whole context.

## Operations

**Supervisor (监督进程)**:
The single long-lived Rust process, started by the one scheduled task, that owns the bridge's processes: it starts, adopts, restarts and updates them.
_Avoid_: watchdog (a task the supervisor runs), overwatch

**Dependency (依赖进程)**:
An external process the bridge needs, namely SnowLuma (the OneBot gateway) and the optional model relay (CLIProxyAPI), that the supervisor starts, adopts and restarts and that outlives the supervisor.
_Avoid_: resident, service

**Release (发布版本)**:
One versioned build of the bridge, installed side by side with others in its own folder; the supervisor runs exactly one release at a time.
_Avoid_: install, package, candidate

**Current release (当前版本)**:
The release the scheduled task starts and the supervisor runs; exactly one at a time.

**Last-good release (上一可用版本)**:
The most recent release that passed the health check after becoming current; the rollback target.

**Trial (试运行)**:
A new release running beside the current one, before it is made current, so its health can be judged.

**Release manifest (发布清单)**:
The signed `SHA256SUMS` file and its detached `SHA256SUMS.minisig` signature that bind a release tag, trust generation, active signing public keys, and the three bridge images.
_Avoid_: signed release list, checksum bundle, four assets

**Trust generation (信任代次)**:
The monotonic integer inside a release manifest identifying the active pair of offline signing public keys; it stays unchanged while the key pair stays the same and increases only when a key is rotated.
_Avoid_: key version, epoch, sequence number

**Release go-ahead (发布批准)**:
The owner's recorded approval in the vault for a specific draft ID, tag, commit, notes digest, manifest hash and smoke-check record. Publishing requires a matching committed record.
_Avoid_: sign-off, release ticket

**Update policy (更新策略)**:
The administrator's setting for bridge releases: off, notify (ask before installing) or auto. Dependencies always need approval.

**Live setting (实时设置)**:
An owner-tunable value kept in the settings store (`settings.db`), checked against its one registry definition and recorded with every change; the next use reads it without a restart.
_Avoid_: config key (a member of `config.json`), preference

**Secret setting (机密设置)**:
An administrator-only live setting that holds an API key for a specific endpoint. The console shows whether the key is set and records when it changes.

**Setting kind (设置类型)**:
The value type and bounds of a live setting (an integer or number range, a probability, a switch, a model id, model-visible text, an ordered list or a choice of fixed options): how a value of it is checked, read from `config.json`, refused, shown on the settings page and named in the owner's chat. Each kind is one struct implementing one interface (`settings::kinds`), and each registry definition names its kind.
_Avoid_: setting type, value kind

**Setting scope (设置范围)**:
Whether a live setting has one value for the whole bridge (global) or one value per conversation, keyed by the conversation's canonical key and kept in the settings store only; a conversation without its own value uses the global setting. The turn engine has both: a global default and a per-conversation choice.
_Avoid_: override, per-chat config

**Administrator password (管理员密码)**:
The one password that lets the administrator open the console in a browser; there are no usernames or other accounts.
_Avoid_: login, user password, account

**Console token (控制台令牌)**:
The machine credential that `her-cli`, scripts and the desktop app's sign-in proof present to the console; a browser never uses it, except once to set the first administrator password.
_Avoid_: admin token, API key

**Browser session (浏览器会话)**:
The administrator's signed-in state in one browser, started by the administrator password or verified local loopback auto sign-in and ended by logout, expiry, a password change, a password reset or a console token rotation.
_Avoid_: login session, cookie

**Health check (健康检查)**:
The single definition of "running": desired state running, supervisor alive, and console, SnowLuma, and any configured model relay all healthy. People, scripts and the updater share it. The health of each model route is reported beside it and never fails it.

**Pinned version (锁定版本)**:
The exact version of a dependency the supervisor runs; it changes only when the administrator approves an upgrade.

**Install root (安装根目录)**:
The single folder holding everything production runs (`C:/qqbot`): releases, dependencies, the runtime with its logs, and backups (plus archived pre-move DSH folders until #127). Development never uses it.
_Avoid_: production folder, deploy dir

**Harness (运行框架, `harness`)**:
HER's own part that runs a conversation turn: it sends the prompt to a model, runs the tool calls the model asks for, and keeps the conversation's history and summaries.
_Avoid_: DSH, conversation engine, agent host, backend

**Turn engine (回合引擎, `turn_engine`)**:
What runs the model work of one admitted turn for a conversation (the harness, or a scripted test adapter). HER keeps the turn's admission, its prompt and the delivery of its reply; the engine sends the prompt, follows the turn, stops it when it is cancelled and reports what happened.
_Avoid_: backend (a CLI route), conversation engine

**Mode profile (模式档案, `harness::profile`)**:
What one participation mode, or one harness job such as the digest, may do: the exact tool menu the harness offers it, who may use it and the mode prompt its turns start with. HER checks it when a turn is admitted and again before every tool call.
_Avoid_: preset, tool whitelist, tool guard

**Model route (模型路由, `harness::routes`)**:
Each route names a model and selects its protocol, search mode, reasoning effort, output limit and rate-limit retry policy. A conversation can fail over to the next route in its approved order.
_Avoid_: provider, backend (a CLI route)

**Native search (原生搜索)**:
The model provider can choose and run a search within an authorized request. HER records the operations and sources the provider reports.

**Managed search (受控搜索)**:
The model proposes a query through a HER function. HER checks the query and grants before sending it to an approved search provider.

**Usage fact (用量记录, `harness::usage`)**:
One token-ledger sample for one model request the harness route module sent: the conversation, the route and model, the request's place in its turn and the tokens its response reported. Historic pre-retirement DSH attribution reads legacy `token-usage.jsonl` samples alongside it.
_Avoid_: billing record, usage event

**Route health (路由健康, `harness::route_health`)**:
What each route of the harness's candidate chain did on its last request: answered, failed (with the failure class) or not seen yet. The health check reports it beside its parts, and the owner is told once when every route has failed.
_Avoid_: model health, provider status

**Quota backoff (配额退避)**:
A bounded pause on opportunistic and proactive wakes—with stretched sleep intervals—triggered by observed provider rate-limit or quota signals or an optional local usage soft cap, while directed wakes and owner private chat stay active.
_Avoid_: global pause, rate freeze

**History budget (历史预算, `harness::budget`)**:
The estimated request threshold for retaining history. It uses the configured share of the current model route's context window. Older complete rounds may be omitted or summarized. The current turn stays intact.
_Avoid_: context limit, compaction

**Checkpoint (检查点, `harness::handover`)**:
A summary accepted for a continuous prefix of completed rounds. The Harness replays that summary and later rounds without rewriting the stored messages.

**Checkpoint candidate (检查点候选)**:
A prepared continuation awaiting validation at admission. Preparation alone leaves replay unchanged.

**Verbatim log (原文记录)**:
The local record of messages admitted from one QQ conversation and HER’s confirmed replies there. The bridge assigns a permanent sequence number within that conversation. A session reset or rotation keeps the log. Retention and an administrator’s explicit clear determine which messages can still be read.

**History anchor (历史锚点)**:
A reference from a Checkpoint to the messages the bridge actually supplied for its summary. The bridge shows local sequence numbers and dates and verifies the original conversation and message identities before reuse. Missing material leaves a gap.

**One-shot job (单次模型作业, `harness::one_shot`)**:
A harness job that asks for one answer, with no tools and no history: the digest (walking the model routes as a turn does) and slang learning (the first route only).
_Avoid_: turn, agent run, session

**Decision call (决策调用)**:
An auxiliary structured model check used either to decide whether ambiguous group chatter calls for a wake or to score a completed interaction's effect on affinity.
_Avoid_: side prompt, mini-turn, classifier agent

**Upstream (上游)**:
An outside project HER takes code or ideas from (such as DSH, SnowLuma, AstrBot or llama.cpp); HER keeps only what it needs and watches the project's releases for improvements to adopt.
_Avoid_: dependency (a process the supervisor runs), fork, vendor

## Companion

**Rig (算力主机)**:
The owner's GPU gaming PC, lent to HER for local compute; the owner's own use always comes first.
_Avoid_: node, server, worker

**Local compute (本地算力)**:
Model work done on the owner's own machines instead of a cloud API.
_Avoid_: on-prem, self-hosted

**Game mode (游戏模式)**:
The Rig state in which HER gives the GPUs back to the owner and falls back to cloud compute.

**Emotion state (情绪状态)**:
HER's live, scored mood, moved by everything she says, sees, hears and remembers, and shown in her text, voice and avatar.
_Avoid_: mood label, sentiment

**Affinity (亲密度)**:
HER's conversation-scoped relationship warmth toward a specific person, updated from completed interactions and adjustable by the owner; distinct from HER's own `Emotion state` and narrative `Impression card`s.
_Avoid_: per-person emotion, mood, trust score

**Hand (手)**:
A capability through which HER acts outside chat, such as a phone or a code workspace; each one is switched and limited from the console.
_Avoid_: tool, plugin, skill

**Eval set (评测集)**:
Real QQ conversations, de-identified and kept only on the owner's machines, used to judge whether a change makes HER more human-like.
_Avoid_: dataset, benchmark

**Shadow run (影子回放)**:
A local, send-free replay of past real QQ turns against a read-only copy of production state on the Windows host, used to verify memory migration, scope isolation and recall (including paired `sparse-only` vs. `hybrid` comparison within the 250 ms wake budget) before rollout; unlike an `Eval set`, it uses raw local history and never leaves the machine.
_Avoid_: dry run, replay eval, staging run

**Playbook (策略手册)**:
The non-code text surface that shapes HER's behaviour around a frozen model (`Persona`, `Mode prompt`, `Skill`s and `Checking digest` prompts), never Rust code or bridge-enforced `Rule set` red lines.
_Avoid_: text harness, agent harness, prompt bundle

**Evolution ledger (进化账本)**:
The structured history of past `Playbook` edits grouped by recurring problem, recording each edit's rationale, predicted versus observed `Eval set` outcome, `Model route` and rejected attempts so later updates survive model switches without repeating failures.
_Avoid_: SIM, change log, optimization memory

**Regression gate (回归门禁)**:
The promotion check that scores a candidate `Playbook` edit on atomic checklists and admits it only when verified gains outweigh regressions within token budgets, pinning mastered rules and narrowing over-broad fixes with conditions.
_Avoid_: checker, judge, threshold

**Skill (技能)**:
A saved how-to note that HER loads only when a task needs it, such as where to look up the weather; HER may draft or improve one, and it takes effect only after the owner approves it.
_Avoid_: hand, plugin, tool, memory

**Plugin (插件)**:
An add-on from outside HER, such as a community package, that brings new abilities and may bring skills; only the owner installs one.
_Avoid_: hand, skill, extension

**Memory layers (记忆分层)**:
Each layer has its own budget. The bridge always includes **Identity** (HER’s persona and red lines) and **Relationship** (impression cards and shared history with the people in the conversation). **Conversation** holds the current Checkpoint summary, recent verbatim rounds, History anchors and confirmed slang. **Material** supplies selective long-term recall (distilled records and a bounded topic index) only when relevant, never auto-injected unretrieved transcripts.
_Avoid_: memory tiers, context blocks

**Persona (人设)**:
An owner-editable, versioned description of who HER is and how she talks: a **persona core** (人设核心) present in every request (the Identity layer), **persona notes** (人设资料) recalled only when relevant, and an owner-approved **compact persona** (精简人设) used when the core cannot fit. Its **names** (名字) are her default wake words while it is assigned. Edits arrive automatically within the owner's rules (auto) or only on approval (manual).
_Avoid_: character bible, role card, preset, system prompt

**Trait (性格参数)**:
A fixed per-persona setting that shapes behaviour without changing moment to moment, such as **neediness** (粘人度, 0-3: how readily she reaches out first and says she misses someone); unlike the Emotion state, a trait changes only when the persona is edited.
_Avoid_: mood, emotion, score

**Mode prompt (仿真提示词)**:
The behaviour and tool rules of one participation mode (how to read, wait, reply and stay silent), separate from any persona.
_Avoid_: persona, preset, system prompt

**Rule set (规则集)**:
HER's global rules, kept outside every persona and each with its own on/off switch: **red lines** (红线), which the bridge enforces itself without telling the model, and **triggered rules** (触发规则), which add a one-turn instruction only when their signal appears (a sincere "are you an AI?", a crisis).
_Avoid_: guardrails, safety prompt, policy

**Boundary switch (边界开关)**:
One of four rule-set entries about how close and honest she is: admit being an AI and the distress protocol (both triggered rules), push back and encourage other relationships (each one short line in the persona core while on).
_Avoid_: safety setting, guardrail

**Schedule (日程)**:
The console's single list of everything that will happen at a set time, whoever set it up: system jobs, the owner's jobs and reminders, and HER's own wake timers, planned reach-outs and reminders.
_Avoid_: tasks page, cron, timers

**Impression card (印象卡)**:
HER's current, versioned picture of one person in one scope, rebuilt from linked evidence and visible only where all of that evidence is visible.
_Avoid_: profile, persona, user summary

**Fact (事实) / Inference (推断)**:
A memory's provenance: a fact is something a person actually said or did, linked to its message; an inference is anything a model wrote, including impression cards and digests, and never becomes a fact.
_Avoid_: truth, belief, derived memory

**Digest (记忆整理)**:
A review of eligible conversation evidence that can propose inferences, dated events and Impression card updates. Digest can share a request with a Checkpoint while committing its own results.

**Digest coverage (整理覆盖范围)**:
Original messages examined by Digest with a confirmed outcome. An explicit decision to keep nothing counts. A skipped or unavailable message has a separate reason.

**Checking digest (核对整理)**:
The digest pass that first re-checks card lines and inferences against the messages they cite and supersedes those no longer supported, then rebuilds cards within their size cap; it runs where conversations changed.
_Avoid_: dreaming, consolidation job, memory cleanup

**Session inspector (会话检视)**:
The console view that shows what happens inside each conversation as it happens: every turn, the model's reasoning, tool calls and their results, tokens and cost.
_Avoid_: log viewer, debug page
