# Console UI (`her-ui`)

Vite, React, TypeScript and Tailwind CSS v4 SPA embedded into `her` via `her/build.rs` (`her-ui/dist/`).

## Contracts

- **Design system (`docs/agents/console-design-system.md`, `docs/adr/0012-console-ui-design-system.md`):** Internal Primer + Fluent 2 design language using static `--ds-*` tokens exposed via `@theme inline` (`src/index.css`), 6-step CJK typography scale, 4-step radius ladder, 28px/32px control heights, 6-tier z-index stack, visible `:focus-visible` rings, Windows High Contrast `forced-colors` rules, core primitives (`DesignPrimitives.tsx`), and lightweight HTML table conventions.
- **Strict CSP (`console_front.rs`):** Zero inline `style=` or `style={{...}}` attributes in components or `index.html`. Use CSS classes and tokens in `src/index.css`.
- **Desktop WebView safety (`her/src/desktop.rs`):** New-window requests (`target="_blank"`) are denied and navigation is restricted to the desktop loopback host. Show copyable canonical browser URLs (`canonicalOrigin`) rather than opening canonical setup links inside the WebView.
- **Terminology (`GLOSSARY.md`):** Use `管理员密码`, `控制台令牌` and `浏览器会话`; avoid non-glossary variants and never add raw token-paste login forms.
- **Browser sessions:** The console store enters the workbench once after confirming the current session. Login and setup pass the return path to the store. Delayed status or dashboard responses cannot reverse a later logout or navigation. An earlier session's unauthorized response still fails its own request without redirecting the new session.
- **Cross-mount state:** Shared settings baselines, write fences and in-flight save locks across pages/tabs or remounts live in `src/api/` or `src/stores/`, not component-local refs.
- **Linked schedule times.** Save changed daily digest, backup and digest check-minute settings as one group, including filtered drafts. Capture the three checked global values on first edit. Pass them as `expectedTiming` for the conditional write. Serialize timing saves, Reset and history Undo across mounts. Ctrl+S prioritizes a dirty drawer. Keep later edits and independent page drafts.
- **Timing conflicts and recovery.** On `scheduleTimingConflict`, read all three effective values and require explicit review of the original, current and proposed values before retrying. Keep drafts visible after an incomplete read. Reconcile uncertain writes by reading without replay. A backup policy-only retry must omit a committed time. Show the time and policy outcomes separately.
- **Keyboard input.** While an input method is composing text, leave candidate selection and confirmation to it. Suspend shell shortcuts and command palette navigation until composition ends.
- **Conversation policies.** The inspector reads `conversation.route`, `conversation.search` and `conversation.temporary` from the admitted conversation's checked settings row. A route edit needs its original checked revision. Keep an inherited route distinct from an explicit null override even when the displayed route is identical. Show the saved value and its source separately from the draft. Inheriting a global value resets the override. Following a route is an explicit search choice, still capped by global, route and task permissions. Temporary mode excludes new evidence from lasting learning while retaining working context. Recheck each draft before writing and send its original `editRevisions[conversation][setting]` as `expectedRevision` when available. Preserve edits across refresh and undo. Require review on a conflict and block unavailable settings, including unreadable stores.
- **Model settings and previews.** Use the checked settings catalogue and detailed route view. The preview describes the saved route and any valid draft, including the window, pressure threshold, recent-history target, and output reserve. Show the saved route’s cache lifetime and input cap for idle preparation separately from history pressure. A missing lifetime disables the idle trigger. Route search permissions are upper bounds. Use the checked search policy from settings to distinguish defaults from explicit provider, order and model settings. Preview mode, automation, provider and model drafts against file-only endpoint restrictions and usage caps. Explain unavailable combinations without exposing configured URLs or credentials. The active request may be further restricted by conversation, task, and grant. Save and reset drafts against the original edit revision on the model page, in the registry and in the inspector. Clearing a credential with a draft uses the revision captured when editing began. A credential write must still target the endpoint the owner saw, including when saving a pending endpoint draft first. Preserve nonsecret drafts on conflict. Keep retired limits out of editable settings and search while retaining historical entries. Use the checked model response for effective turn limits, sharing policy and verified Digest counts. Separate gaps and pending results from positive coverage. Suppress stale observations during a settings refresh.
- **Model setting writes.** Carry the checked setting edit revision into save, reset and route order controls. Keep the draft and show an accessible conflict when another editor changes the setting. The preview may check freshness before saving, and the settings transaction decides whether the edit revision still matches.
- **Model usage.** Report included reasoning within output and compute request reuse using only paired input and cached-input measurements. Keep legacy ledger totals, observed search, possible charges, and unadopted preparation distinct. Label the retained receipt scope. Contradictory reports are a subset of unknown usage. Missing measurements remain unknown.
- **Local checks:** Before pushing UI changes, run:
  - In fresh worktrees lacking `her-ui/node_modules`, run `npm --prefix her-ui ci --offline` first.
  - `npm --prefix her-ui run typecheck`
  - `npm --prefix her-ui run lint`
  - `npm --prefix her-ui run test`
  - `npm --prefix her-ui run build`
  - `npm --prefix her/tests/ui test -- --validate-catalogue`
  - `python scripts/check-repo.py`
  - `python scripts/scan-public.py --root .`
- **Local Playwright E2E gate (`her/tests/ui`):** after the `her-ui` build, set `HER_REQUIRE_UI_DIST=1` and build `her-cli` (plus `her` on Windows) through the host slot with `--locked --features release-test-keys`. In a fresh worktree install the browser fixture with `npm --prefix her/tests/ui ci --offline --ignore-scripts`; on Linux install Chromium from `her/tests/ui`. Set `HER_TEST_CLI`, `HER_UI_COMMIT` and `HER_UI_OUTPUT` exactly as described in `docs/agents/rust-validation.md` ("Console UI evidence") and run `npm --prefix her/tests/ui test`. Linux Chromium and Windows WebView2 cover different suites; report only the platform actually run. Hosted workflows may run later but do not gate the change.

## Layout

- `src/api/`: Fetch wrappers, `ApiRequestError`, auth helpers and shared write coordination.
- `src/stores/`: React Context store (`consoleStore.tsx`) for shell auth, live polling, navigation, drawer and modal/toast state.
- `src/layouts/` and `src/components/`: Navigation shell, primitives, inspectors and shared widgets.
- `src/pages/`: Route views and tab components.
- `src/utils/`: Formatting helpers.
