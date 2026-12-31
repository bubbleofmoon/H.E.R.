# Persona edits and slang learning

## Sub-features

Harness-only `persona_suggest_edit`, review gate, automatic rules, regression, failure, rollback and notifications. `qq_slang_query`, `qq_slang_submit` and automated learning.

## How to get to it (user POV)

Ask the assistant to suggest a persona correction and review its proposed patch. Submit a new group term and later use it in context.

## Driving it with fake-world and MCP stdio

Use `persona_suggestions.rs` with an active version and synthetic evaluation cases. Check pending versus approved versions, failed regression, automatic approval limits, rollback and owner notice. Verify the chosen version on a subsequent prompt.

In mimic query before and after submission. Enable the learner in a dedicated fixture, supply eligible messages around threshold and cooldown, and script research failure plus model fallback. Compare evidence quality, confirmed definition and prompt injection against unconfirmed and out-of-scope controls.

## Gotchas

Do not call persona edits through QQ stdio. Slang learning is disabled at baseline. Use an offline research double and keep model hypotheses separate from confirmed terms.
