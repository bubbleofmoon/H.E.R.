# HER console verification index

The 13 catalogue areas cover 14 pages, including separate setup and login pages. The guides name all 20 main tabs and the conversation, persona, setting and audit inspectors. Select actual tabs by role and name. The store owns the active tab, so a query parameter alone cannot prove tab selection.

## Choose a proof

Run [Launch and Doctor](../SKILL.md) first. Each scripted command below uses the same PowerShell variables. The linked tables classify the full Chromium walk. A short drive checks only the stated subset.

| Scripted command | Scope |
| --- | --- |
| node $ui drive --state $state --feature overview-and-auth | Guest gate, real sign-in, cookie, refresh and mode |
| node $ui drive --state $state --feature conversations-and-settings | Filter admitted group and inspect saved local password policy |
| node $ui drive --state $state --feature persona-and-rules | Library, tab labels and live rule switches |
| node $ui drive --state $state --feature models-schedule-and-system | First route, schedule and runtime panels, tab labels and legacy redirects |
| node $ui drive --state $state --feature faults-and-unavailable | Unauthorized read, unknown page and API, optional system action warnings |

| Guide | Entry | Positive | Refusal | Unavailable |
| --- | --- | ---: | ---: | ---: |
| [Overview](overview.md) | scripted | 5 | 0 | 0 |
| [Authentication](authentication.md) | scripted | 2 | 0 | 0 |
| [Conversations](conversations.md) | scripted | 13 | 0 | 0 |
| [Persona](persona.md) | scripted | 20 | 0 | 0 |
| [Memory](memory.md) | full-suite-recipe | 25 | 7 | 4 |
| [Rules](rules.md) | scripted | 3 | 0 | 0 |
| [Behavior](behavior.md) | full-suite-recipe | 11 | 0 | 0 |
| [Models](models.md) | scripted | 12 | 0 | 0 |
| [Settings](settings.md) | scripted | 5 | 0 | 0 |
| [Schedule](schedule.md) | scripted | 12 | 0 | 0 |
| [System](system.md) | scripted | 10 | 1 | 5 |
| [Security](security.md) | full-suite-recipe | 11 | 0 | 0 |
| [Audit](audit.md) | full-suite-recipe | 8 | 0 | 0 |
| [WebView2 desktop shell](webview2-desktop-shell.md) | full-suite-recipe | outside catalogue | | |
| [Faults and concurrency](faults-and-concurrency.md) | scripted and full-suite-recipe | outside catalogue | | |
| **154 functions** | | **137** | **8** | **9** |

Positive includes explicitly read-only observations. Refusal requires a specific rejection. Unavailable covers absent capabilities or prerequisites, including policy-only sticker sending and conditional voice checks. These counts describe expected proof types, never executed results. Treat table observations as review targets. Verify any extra readback separately if the upstream walk only checks the request.

## Full-suite recipe

Use an externally loopback-only Windows or Linux builder. The shared `fixture.mjs:414-421` omits `HER_TEST_BLOCK_PUBLIC_HOSTS` when constructing the console environment. It does not inherit this helper's protection. Keep suite temp storage and output in separate authorized ticket directories. Use Node with `node:sqlite`, the same-source candidate and harness dependencies per [Console UI evidence](../../../../docs/agents/rust-validation.md). The aggregate Chromium runner needs its own Playwright browser installation. It does not use this skill's system fallback.

In PowerShell set `$cli` to the absolute candidate path, `$sha` to the full lowercase 40-character revision and `$output` to an absolute persistent parent with a fresh report destination.

```powershell
$env:HER_TEST_CLI = $cli
$env:HER_UI_COMMIT = $sha
$env:HER_UI_OUTPUT = $output
$env:HER_UI_BROWSER = 'chromium'
node her/tests/ui/run.mjs
```

On Linux use `HER_TEST_CLI="$CLI" HER_UI_COMMIT="$SHA" HER_UI_OUTPUT="$OUTPUT" HER_UI_BROWSER=chromium node her/tests/ui/run.mjs`. The repository gate `npm --prefix her/tests/ui test` also runs HTTP allowance tests. For Windows desktop profiles keep the first three variables and follow [WebView2](webview2-desktop-shell.md).

Keep `report.json`, `index.html` and screenshots under the generated report directory. Check each ID and source in both viewports, read-only flags, fault results, accessibility, errors and overflow. Record skipped, blocked or missing observations explicitly. For example, `node $ui drive --state $state --feature memory` only records `not-run` and returns 2. Collect the full-suite result separately.
