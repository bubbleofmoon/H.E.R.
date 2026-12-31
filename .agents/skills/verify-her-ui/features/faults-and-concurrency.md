# Faults, navigation and concurrent editors

## Sub-features

Guest refusal, unknown paths, optional operations, redirects, malformed reads, stale responses, conflicting saves, retained timelines, keyboard access, responsive layout and accessibility.

## How to get to it (user POV)

Open a clean session, sign in, and follow a stale shortcut. On `/system` under `运行控制`, choose a group, enter a synthetic target and message, then try `发送测试`. Open `重置 QQ 聊天工作区` and confirm only on the isolated fixture. In a populated suite open two editors on the same setting and save one while the other remains dirty.

## Driving it with Playwright and WebView2 CDP

- Run `--feature faults-and-unavailable`. Require guest status 401 and a real form. An unknown extensionless page keeps its path and renders `总览` with 200. An unsupported API probe returns 503. For each optional POST require 503, a false success flag and its own visible warning. Only that method, path and response may be exempted from the watcher during the click.
- Run `--feature models-schedule-and-system`. Check the actual canonical 302 and destination heading for `/personas` to `/persona`, `/tasks` to `/schedule`, `/settings/conversations` to `/conversations` and `/settings/models` to `/models`. The full suite checks the loopback aliases too.
- Use the [Chromium recipe](README.md) for the rest. Compare light 1100x760 and dark 900x800. Inspect axe WCAG 2.1 AA results, serious and critical failures, CSP, overflow and drawer focus. In `faults.mjs` follow delayed status, partial 500, malformed JSON, disconnect recovery, expiry mid-edit and the two-browser mode conflict.
- Use `palette.mjs` for Ctrl+K, `全局命令搜索`, arrow scrolling, Enter, Escape and IME suppression. Verify Ctrl+S prioritizes the dirty drawer. Inspect confirmation focus and single submission. Check that `inspection.mjs` returns focus without settlement and that timing conflicts preserve drafts across remounts. WebView2 status recovery has a [separate recipe](webview2-desktop-shell.md).

## Gotchas

A missing asset under `/assets/` is a 404. The optional client can describe 404 or 503, while this isolated router specifically returns 503. Neither warning proves a sent message or reset. Check the post-conflict read, history and write count. Never replay an uncertain mutation just to dismiss an error.
