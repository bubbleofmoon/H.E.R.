# Architecture Decision Records

Index of accepted and superseded Architecture Decision Records for H.E.R. Use glossary names from `GLOSSARY.md` and name the ADR plus reason to reopen when a proposal conflicts with one.

| ADR | Title | Status |
| --- | --- | --- |
| [0001](0001-cleanup-retention.md) | Keep only what the rewrite needs or production runs | Accepted |
| [0002](0002-public-repo-polyform-noncommercial.md) | Publish as a fresh public repo under PolyForm Noncommercial 1.0.0 | Accepted, amended (license superseded by [ADR 0011](0011-gpl-3-0-license.md)) |
| [0003](0003-self-update-by-trial-handover.md) | Self-update by trial handover, judged by a short-lived updater | Accepted |
| [0004](0004-js-bridge-retired.md) | The JS bridge is retired with no way back | Accepted |
| [0005](0005-local-dsh-contract-test.md) | One contract test may start a real, local DSH | Superseded by `#13` (DSH retired) |
| [0006](0006-own-harness-dsh-upstream.md) | HER runs its own harness; DSH becomes an upstream | Accepted (DSH retired `#13`) |
| [0007](0007-briefing-once-per-session-generation.md) | Briefing once per session generation; wakes carry deltas; big sessions rotate before their cache expires | Accepted; partially superseded by [ADR 0016](0016-long-horizon-recall-and-selective-evidence.md) |
| [0008](0008-embedded-vite-console-ui.md) | Embedded Vite, React and Tailwind web console | Accepted |
| [0009](0009-language-stack-rust-ts-python.md) | Rust core, TypeScript console UI, and Python for local AI and evals | Accepted |
| [0010](0010-operational-state-and-module-seams.md) | SQLite-first operational state and dedicated module seams | Accepted |
| [0011](0011-gpl-3-0-license.md) | Adopt GNU General Public License v3.0 (GPL-3.0-only) | Accepted |
| [0012](0012-console-ui-design-system.md) | Internal GitHub Primer and Microsoft Fluent 2 console design system | Accepted |
| [0013](0013-non-parametric-playbook-evolution.md) | Non-parametric playbook evolution | Accepted |
| [0014](0014-hybrid-release-pipeline-and-trust-boundary.md) | Hybrid release pipeline and trust boundary | Accepted |
| [0015](0015-per-person-affinity-and-decision-route.md) | Per-person affinity and cheap decision route | Accepted |
| [0016](0016-long-horizon-recall-and-selective-evidence.md) | Long-horizon recall and selective evidence | Accepted |
| [0017](0017-skydive-windows-reference-boundary.md) | Keep the Skydive Windows design as a reference boundary | Accepted |
| [0018](0018-turn-visual-input.md) | Keep automatic visual input within the authorized turn | Accepted |
