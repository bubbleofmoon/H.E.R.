# Non-parametric playbook evolution

Status: accepted

## Context

H.E.R. runs an owned Rust `Harness` ([ADR 0006](0006-own-harness-dsh-upstream.md)) over swappable cloud and local `Model route`s. Continual improvement of companion behaviour must keep live replies fast, keep real `Eval set` logs on the owner's machines, preserve owner authority and rollback, and avoid breaking mastered behaviours when models or conversation contexts shift.

## Decision

1. **Three-tier editable authority boundary.**
   - **Tier 1 (`Persona` editable parts):** Eligible for `auto` or `manual` updates within owner-configured `autoRules` and a passing `Regression gate`.
   - **Tier 2 (`Mode prompt`, `prompt.*`, `Skill`s, and `Checking digest` prompts):** Offline proposals with `Regression gate` evidence and explicit owner approval only; never auto-applied.
   - **Tier 3 (Rust `Harness` code and bridge-enforced `Rule set` red lines):** Strictly off-limits to runtime self-editing; changes happen only through normal CI-gated code PRs.
2. **Frozen-model, single-pass runtime `Playbook` evolution.** Adapt the non-parametric `Playbook` offline using atomic checklist `Regression gate`s and deploy one frozen `Playbook` in a single pass at runtime. Per-turn multi-rollout probing is excluded from live chat turns and reserved for asynchronous worker `Hand` tasks.
3. **Local-only privacy split.** Cloud models may evaluate or propose `Playbook` edits only against synthetic fixtures. Any evolution or evaluation pass touching real `Eval set` logs runs strictly locally on the owner's machines (`Rig`).
4. **One unified multi-route `Playbook`.** Maintain one shared `Playbook` across `Model route`s rather than per-model prompt forks, backed by an `Evolution ledger` recording edit rationales, predicted versus observed outcomes, and `Model route` provenance across model upgrades and failovers.

## Considered Options

- **Local LoRA weight fine-tuning:** Rejected and retired. Weight training adds high compute overhead and catastrophic-forgetting risk, cannot apply to cloud routes, and cannot be rolled back cleanly per rule.
- **Per-turn test-time search in live chat:** Rejected for live QQ turns because multi-rollout probing breaks `<1 s` responsiveness and multiplies token cost.
- **Per-model prompt forks:** Rejected because maintaining divergent `Playbook`s per route causes behaviour drift across failovers.
- **Auto-promoting `Skill` or `Mode prompt` edits:** Rejected to preserve explicit owner approval outside `Persona` `autoRules`.

## Consequences

- Track 04 (`#26`, `#30`, `#31`) and subsequent companion self-evolution tracks share one `Playbook` / `Evolution ledger` / `Regression gate` contract.
- The public `Eval site` and local LoRA fine-tuning tracks are retired; blind A/B review runs locally in the console on the owner's machines.
