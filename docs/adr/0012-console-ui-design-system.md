# Internal GitHub Primer and Microsoft Fluent 2 console design system

Status: accepted

HER formalizes an internal console design language in `her-ui/` combining **GitHub Primer** (cool neutrals, flat 1px borders, compact 13px CJK desktop density, blue brand accent) with **Microsoft Fluent 2** desktop control ergonomics (28px and 32px control heights, theme-aware elevation shadows, crisp keyboard `:focus-visible` rings, and Windows High Contrast support without Mica or Acrylic translucency). The system is built entirely on static CSS custom properties (`--ds-*`) and Tailwind CSS v4 `@theme inline` utility mappings, preserving the minimal 3-dependency runtime (`react`, `react-dom`, `lucide-react`) with zero new runtime or dev dependencies.

## Context

Under [ADR 0008](0008-embedded-vite-console-ui.md), `console_front` serves the compiled SPA under a strict `script-src 'self'`, `style-src 'self'` Content-Security-Policy and embeds `her-ui/dist/` into the Rust binary. Under [ADR 0011](0011-gpl-3-0-license.md), the repository is licensed under `GPL-3.0-only` and keeps third-party dependencies minimal. The console also runs inside both standard browsers and the Windows WebView2 desktop window, primarily in Simplified Chinese (`13px` base copy), and includes domain-specific views such as the conversation session inspector, settings registry editors, and Chinese/pinyin command palette.

## Considered Options

- **External corporate React UI kit (Fluent UI, Material UI, Carbon, Primer React, Atlassian Design System):** Rejected. Most external kits rely on runtime CSS-in-JS or dynamically computed inline `style` attributes that violate `style-src 'self'`, inflate the embedded binary footprint, pull deep transitive dependency trees into `her/THIRD_PARTY_NOTICES.md`, and fight compact CJK desktop density and existing domain widgets.
- **Runtime floating-positioning libraries (Floating UI, Popper):** Rejected. Dynamic JavaScript positioning injects inline `style` transforms and coordinates, violating the zero-inline-style CSP boundary; static CSS anchoring and bounded overlays cover all console drawers, modals, palettes, and toasts without runtime style mutation.
- **Windows Mica/Acrylic backdrop translucency:** Rejected. Translucent desktop materials depend on platform-specific compositor behavior and degrade cross-platform browser parity and WCAG contrast predictability.
- **Internal Primer + Fluent 2 design system on static CSS tokens + Tailwind v4 `@theme inline`:** Selected. Compiles down to static CSS utilities in `her-ui/dist/`, adds zero dependencies, enforces strict CSP compliance, supports light/dark WCAG 2.1 AA contrast and `@media (forced-colors: active)`, and fits an incremental expand–contract rollout.

## Consequences

- **Zero inline styles and static CSS only:** All colors, typography steps, radii, elevation shadows, scrim backdrops, and z-index tiers resolve from static CSS variables mapped through Tailwind v4 `@theme inline` in `her-ui/src/index.css`.
- **Operational contract and domain glossary separation:** Contributors and agents follow [docs/agents/console-design-system.md](../agents/console-design-system.md) for tokens, focus/High Contrast rules, primitives, and lightweight HTML tables. `GLOSSARY.md` remains strictly domain-only and never records CSS tokens or UI implementation details.
- **Expand–contract migration:** Semantic `--ds-*` tokens, `@theme inline` utilities, and new form/callout primitives (`Callout`, `IconButton`, `TextInput`, `Select`, `Textarea`) ship alongside legacy CSS variable aliases and `@layer components` helpers first so unmigrated pages remain intact; subsequent changes migrate call sites onto the semantic tokens and primitives, then remove legacy classes/aliases and enable a zero-dependency static token lint guardrail.
