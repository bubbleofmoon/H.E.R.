# HER verification map

Use the launch and doctor steps in [SKILL.md](../SKILL.md). Replace STATE with the state file, R with its runtimeRoot, I with its installRoot, P with its port and K with an admitted synthetic key. Run one drive at a time. Scripted means the named journey runs automatically. Related routes and additional cases in each guide are manual. Mapping a surface does not certify a successful run.

| Feature | Status | Proof type | Drive command or first manual request |
| --- | --- | --- | --- |
| [Console status and mode](./console-status-and-mode.md) | scripted | positive | `node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature console-status-and-mode` |
| [Console credentials and sessions](./auth-and-security-tokens.md) | scripted | positive, negative/refusal | `node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature auth-and-security-tokens` |
| [Conversation admission and access](./conversation-admission-and-access.md) | scripted | positive, negative/refusal | `node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature conversation-admission-and-access` |
| [Settings history and undo](./settings-and-audit-undo.md) | scripted | positive | `node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature settings-and-audit-undo` |
| [Backup and confirmed restore](./backup-and-restore.md) | scripted | positive, negative/refusal | `node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature backup-and-restore` |
| [Paused turn decisions](./turn-recovery-and-pause.md) | scripted | positive, negative/refusal | `node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature turn-recovery-and-pause` |
| [Two simultaneous consoles](./multi-instance-isolation.md) | scripted | positive, negative/refusal | `node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature multi-instance-isolation` |
| [Lifecycle and task diagnostics](./cli-lifecycle-and-diagnostics.md) | scripted | positive | `node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature cli-lifecycle-and-diagnostics` |
| [Unsupported operations and malformed input](./unavailable-endpoints-and-refusals.md) | scripted | unavailable, negative/refusal | `node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature unavailable-endpoints-and-refusals` |
| [Runtime selection and startup](./runtime-selection-and-startup.md) | manual-recipe | positive, negative/refusal | `her-cli install-root layout` |
| [Reminders, timers and system jobs](./schedule-and-system-jobs.md) | manual-recipe | positive, negative/refusal | `GET /api/schedule` |
| [Maintenance and session reset](./lifecycle-transitions.md) | manual-recipe | positive, negative/refusal | `her-cli lifecycle status --runtime-root R` |
| [Session history and inbound gaps](./sessions-inbound-and-inspection.md) | manual-recipe | positive, negative/refusal | `GET /api/sessions` |
| [Social state and message delivery](./social-state-and-delivery.md) | manual-recipe | positive, negative/refusal | `GET /api/socialV2/states` |
| [Media, stickers and voice](./media-stickers-and-voice.md) | manual-recipe | positive, negative/refusal | `GET /api/voice/list?probe=0` |
| [Memory, people and slang](./memory-people-and-slang.md) | manual-recipe | positive, negative/refusal | `GET /api/slang?status=candidate` |
| [Personas, playbooks and skills](./personas-playbooks-and-skills.md) | manual-recipe | positive, negative/refusal | `GET /api/personas` |
| [Offline evaluation and blind votes](./offline-evaluation.md) | manual-recipe | positive, negative/refusal | `her-cli eval ab list --runtime-root R --json` |
| [Usage reports and capture](./usage-and-capture.md) | manual-recipe | positive, negative/refusal | `GET /api/tokens/summary?limit=10` |
| [Release and dependency policy](./release-and-dependency-policy.md) | manual-recipe | positive, negative/refusal | `GET /api/releases/settings` |

For manual HTTP checks use the helper client with the selected state and explicit request method shown in the guide. Supply synthetic fixtures before claiming positive results. Record the method, path, expected result, status and independently observed effect. Never copy authentication headers, bodies containing credentials or raw session data into evidence.

## CLI coverage

The 19 operator journeys group several commands and startup flags from the shared dispatcher.

| Guide | Journeys |
| --- | --- |
| Runtime selection and startup | Runtime selection, install-root inspection, console server lifecycle |
| Console credentials and sessions | Console password setup and reset |
| Lifecycle and task diagnostics | Lifecycle status, task inventory, process identity |
| Maintenance and session reset | Desired state, stop, guard, session reset |
| Conversation admission and access | Conversation admission and removal |
| Usage reports and capture | Runtime report, upstream capture |
| Backup and confirmed restore | Backup restore CLI |
| Offline evaluation and blind votes | Gauntlet, sweep, blind A/B, shadow evaluation |

The inventory counts literal top-level command names and flags. Its scope also includes desktop, supervisor, install, release, dependency, live and MCP dispatch. The five service modes all require a nonzero console port.
