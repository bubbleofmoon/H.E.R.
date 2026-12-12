# Console UI (`her-ui`)

Vite, React, TypeScript and Tailwind CSS v4 SPA embedded into `her` via `her/build.rs` (`her-ui/dist/`).

## Contracts

- **Design system (`docs/agents/console-design-system.md`, `docs/adr/0012-console-ui-design-system.md`):** Internal Primer + Fluent 2 design language using static `--ds-*` tokens exposed via `@theme inline` (`src/index.css`), 6-step CJK typography scale, 4-step radius ladder, 28px/32px control heights, 6-tier z-index stack, visible `:focus-visible` rings, Windows High Contrast `forced-colors` rules, core primitives (`DesignPrimitives.tsx`), and lightweight HTML table conventions.
- **Strict CSP (`console_front.rs`):** Zero inline `style=` or `style={{...}}` attributes in components or `index.html`. Use CSS classes and tokens in `src/index.css`.
- **Desktop WebView safety (`her/src/desktop.rs`):** New-window requests (`target="_blank"`) are denied and navigation is restricted to the desktop loopback host. Show copyable canonical browser URLs (`canonicalOrigin`) rather than opening canonical setup links inside the WebView.
- **Terminology (`GLOSSARY.md`):** Use `管理员密码`, `控制台令牌` and `浏览器会话`; avoid non-glossary variants and never add raw token-paste login forms.
- **Browser sessions:** The console store enters the workbench once after confirming the current session. Login and setup pass the return path to the store. Delayed status or dashboard responses cannot reverse a later logout or navigation. An earlier session's unauthorized response still fails its own request without redirecting the new session.
- **Cross-mount state:** Shared settings baselines, write fences and in-flight save locks across pages/tabs or remounts live in `src/api/` or `src/stores/`, not component-local refs.
- **Local checks:** Before pushing UI changes, run:
  - In fresh worktrees lacking `her-ui/node_modules`, run `npm --prefix her-ui ci --offline` first.
  - `npm --prefix her-ui run typecheck`
  - `npm --prefix her-ui run lint`
  - `npm --prefix her-ui run test`
  - `npm --prefix her-ui run build`
  - `npm --prefix her/tests/ui test -- --validate-catalogue`
  - `python scripts/check-repo.py`
  - `python scripts/scan-public.py --root .`
- **Playwright E2E gate (`her/tests/ui`):** `quick.yml` `target=console_ui` runs the Playwright walk, WCAG 2.1 AA `@axe-core/playwright` scans, `faults.mjs` fault-injection/ergonomics checks, and Windows WebView2 CDP verification; see `docs/agents/rust-validation.md` ("Console UI evidence").

## Layout

- `src/api/`: Fetch wrappers, `ApiRequestError`, auth helpers and shared write coordination.
- `src/stores/`: React Context store (`consoleStore.tsx`) for shell auth, live polling, navigation, drawer and modal/toast state.
- `src/layouts/` and `src/components/`: Navigation shell, primitives, inspectors and shared widgets.
- `src/pages/`: Route views and tab components.
- `src/utils/`: Formatting helpers.
