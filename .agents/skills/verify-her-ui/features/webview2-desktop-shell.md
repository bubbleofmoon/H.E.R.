# WebView2 desktop shell

## Sub-features

- Default Windows profile uses Playwright CDP for a hidden desktop, desktop sign-in, URL cleanup, QQ login banner, route captures and selected keyboard and visual-input checks.
- The focused status profile uses a restricted in-process WebView2 protocol channel for stale response ordering, unavailable status, keyboard refresh and scoped visual-input writes.

## How to get to it (user POV)

Launch the disposable Windows desktop through the suite. Expect automatic sign-in. Inspect the login banner and open Overview, Conversations, Persona, Models, Schedule and Settings. In the conversation inspector, reopen the saved visual input preference and reset it.

## Driving it with Playwright and WebView2 CDP

Use the [suite prerequisites](README.md) with a debug `her.exe` beside the candidate. Start each command in a clean PowerShell session with the indicated environment. Use a fresh output parent for reruns.

```powershell
Remove-Item Env:HER_UI_BROWSER -ErrorAction SilentlyContinue
node her/tests/ui/run.mjs
```

`webview.mjs` starts `her.exe app --runtime-root <fixture> --hidden`, reads the owned profile's `EBWebView/DevToolsActivePort` and calls `chromium.connectOverCDP`. Require a grant distinct from the machine credential, no URL credential, a mounted heading and the `window.herQqLogin` hook. Review `/#qq-login-banner` and six route captures. Keep CDP attached only to this fixture.

```powershell
$env:HER_UI_BROWSER = 'webview-status'
node her/tests/ui/run.mjs
```

`webviewStatus.mjs` rejects invalid control authorization and disallowed methods. Check `shared-status-webview` and `visual-input-webview` in `report.faults`. Verify original revisions and unchanged peer settings. Confirm browser and hidden child teardown.

## Gotchas

`--browser webview2` reports delegation and exits 2. The focused channel uses no Playwright browser. Both Windows subsets mark the full catalogue skipped. The status child sets the host block, but the shared console environment in `fixture.mjs:414-421` omits it. Require external loopback-only isolation for the suite. CDP cannot prove tray menus, login window focus, physical input, installed identity or native notifications.
