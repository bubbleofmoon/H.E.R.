# Console design system (`her-ui`)

Operational design contract for `her-ui/`, implementing the internal **GitHub Primer + Microsoft Fluent 2** system decided in [ADR 0012](../adr/0012-console-ui-design-system.md) under the strict `style-src 'self'` CSP in [ADR 0008](../adr/0008-embedded-vite-console-ui.md).

## Semantic tokens (`@theme inline`)

Defined as light (`:root`) and dark (`.dark`) `--ds-*` custom properties in `her-ui/src/index.css` and exposed as Tailwind v4 utilities via `@theme inline`:

- **Surfaces:** `canvas` (`bg-canvas`), `surface` (`bg-surface`), `subtle` (`bg-subtle`), `hover` (`bg-hover`), `active` (`bg-active`), `overlay` (`bg-overlay`), `scrim` (`bg-scrim`).
- **Text:** `fg` (`text-fg`), `fg-secondary` (`text-fg-secondary`), `fg-muted` (`text-fg-muted`), `fg-on-accent` (`text-fg-on-accent`), `fg-on-danger` (`text-fg-on-danger`).
- **Borders:** `hairline` (`border-hairline`), `strong` (`border-strong`), `accent-border` (`border-accent-border`), `success-border` (`border-success-border`), `warn-border` (`border-warn-border`), `danger-border` (`border-danger-border`).
- **Status tones:**
  - `accent`: `accent-fg`, `accent-hover`, `accent-soft`, `accent-border`, `accent-solid`, `accent-solid-hover`
  - `success`: `success-fg`, `success-soft`, `success-border`
  - `warn`: `warn-fg`, `warn-soft`, `warn-border`
  - `danger`: `danger-fg`, `danger-soft`, `danger-border`, `danger-solid`, `danger-solid-hover`

## Contrast and luminance hierarchy

- Every foreground/background semantic pair across light and dark themes must maintain WCAG 2.1 AA contrast (`>= 4.5:1`), verified by `her-ui/src/themeContrast.test.ts`.
- Text luminance hierarchy is strict:
  - Light mode: `lum(--ds-fg) < lum(--ds-fg-secondary) < lum(--ds-fg-muted)`.
  - Dark mode: `lum(--ds-fg) > lum(--ds-fg-secondary) > lum(--ds-fg-muted)`.

## Typography, radii, controls, elevation, and z-index

- **6-step CJK typography scale:**
  - `text-micro` (`11px / 16px`): badges, keyboard shortcuts, SVG axis labels, monospace keys, metadata
  - `text-compact` (`12px / 18px`): sidebar nav, form labels, table cells, compact controls
  - `text-body` (`13px / 20px`): default copy, standard controls, tabs
  - `text-section` (`14px / 20px`): card and section headers
  - `text-heading` (`16px / 24px`): drawer and modal titles
  - `text-title` (`20px / 28px`): page titles
  - Never use arbitrary `text-[...px]` classes or sub-11px CJK text.
- **4-step radius ladder:** `rounded-sm` (`4px`, chips, keyboard badges, inner segmented options), `rounded-md` (`6px`, buttons, icon buttons, inputs, selects, textareas, badges, callouts), `rounded-lg` (`8px`, cards, toasts), `rounded-xl` (`12px`, modals, command palette), plus `rounded-full` for switches.
- **Control heights:** `28px` (`sm` / `h-7`) and `32px` (`md` / `h-8`).
- **3 elevation shadows:** `shadow-control` (inputs, secondary buttons), `shadow-floating` (cards/popovers/toasts), `shadow-overlay` (drawers, command palette, modals).
- **6-tier z-index stack and scrim:** `z-sticky` (`20`) < `z-drawer` (`30`) < `z-nav` (`40`) < `z-palette` (`50`) < `z-modal` (`60`) < `z-toast` (`70`), paired with the single `bg-scrim` backdrop token. Keep notifications above the sticky save bar and the open inspector footer so the next save stays clickable.

## Focus and Windows High Contrast

- Never use `focus:outline-none` on interactive controls.
- Controls render a visible `:focus-visible` border and 2px ring (`accent-fg` by default; `danger-fg` when `[aria-invalid="true"]` or `invalid`).
- Base styles include `@media (forced-colors: active)` rules: `Highlight` focus outlines and active navigation/tab/checked-switch borders, `ButtonText` borders on controls/cards/dialogs/alerts/switches, and `Mark` borders/outlines on invalid inputs. Do not use Mica or Acrylic translucency.

## Core primitives

Defined in `her-ui/src/components/DesignPrimitives.tsx` and re-exported from `her-ui/src/components/Primitives.tsx`:

- **`Callout`**: `tone` (`neutral | accent | success | warn | danger`), optional `title`, `icon` (pass `false` to hide or a node to override), `actions`, and `compact`. Defaults to `role="note"`; pass `role="alert"` or `role="status"` only for active errors or live status updates.
- **`IconButton`**: `size` (`sm | md`), `variant` (`ghost | secondary`), and a required `label` prop wired to `aria-label` and default `title`.
- **`TextInput`**: `controlSize` (`sm | md`), `invalid`, and `mono` (`font-mono`).
- **`Select`**: `controlSize` (`sm | md`), `invalid`, and `mono`. Always provide an accessible name (`id` linked to `<label htmlFor>`, `aria-label`, `aria-labelledby`, or `title`) to satisfy ESLint `local/select-accessible-name`.
- **`Textarea`**: `invalid` and `mono`, with matching border and `:focus-visible` ring behavior.

## Lightweight HTML table conventions

Do not introduce a heavy generic `DataTable` abstraction. Style native HTML tables directly:

- `<table>`: `w-full border-collapse text-compact`
- `<thead>`: `bg-subtle text-fg-muted border-b border-hairline`
- `<tbody>`: `divide-y divide-hairline`
- Rows: `hover:bg-hover/60`; add `tabIndex={0}` on keyboard-interactive rows
- Numeric cells: include `tabular-nums`

## Design-token hygiene

- Never use raw Tailwind color palette classes (`blue-*`, `emerald-*`, `amber-*`, `rose-*`, `slate-*`, `gray-*`, etc.) or `bg-black/*` / `bg-white/*`.
- Never use arbitrary pixel font sizes (`text-[...px]`), raw numeric `z-*` utilities, or bracketed `var(--...)` utility classes (`bg-[var(--...)]`, `text-[var(--...)]`, `border-[var(--...)]`).
- Never add inline `style=` or `style={{...}}` attributes.
