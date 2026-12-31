# Desktop entry, tray and login

## Sub-features

`her/src/desktop.rs` implements installed discovery, development root checks, startup registration, WebView2, tray health, restart, login and update actions. The desktop is independent of supervisor lifetime.

## How to get to it (user POV)

Open HER, close to tray, reopen, request Restart, approve an offered update or select Open QQ login window during a synthetic login episode. Quit desktop app should leave the bot and console available.

## Driving it with Windows fixtures and herupdate

Run `node $helper drive --state $state --feature desktop-startup-and-guards`. Verify `her.exe app --help`, missing development root and protected runtime refusals. On Windows the helper runs `app --runtime-root R --register-logon --run-store desktop-run.json` twice and exits before GUI startup. Inspect `R/data/desktop-run.json` for the quoted current GUI, `app` and `--hidden`, with the unrelated entry preserved.

`physical-tray-smoke` is manual. Follow [release smoke](../../../../docs/release-smoke.md) in an approved interactive Windows session with a separate installed fixture, fresh WebView2 profile, file scheduler and synthetic peers. Use `I/current/her.exe app --run-store desktop-run.json` on every open. Omit `--register-logon`. Repeat with `--hidden`. Verify installed discovery, missing twin and WebView failure separately. Check protected sign-in at `/api/desktop/sign-in`, query removal, session-only grant, separate browser challenge, loopback-only navigation, denied new windows, renewal and rotation invalidation.

Capture sanitized window and menu observations, Windows and WebView2 versions, icon and tooltip changes for healthy, unhealthy and unknown states, restart request and replacement PID/start/image. Confirm close, Open, Quit and reopen behavior. Drive disconnected, connected but logged-out, unknown and recovered fake hook states. Observe `#her-qq-login`, one native balloon per episode, administrator notice retry and mismatched or closed window refusal. Use only approved synthetic window targets. Record visible focus separately or leave it unproved. Match tray Updates with Overview, System and synthetic private approval. Change the displayed candidate and require refusal.

## Gotchas

A development image can write the redirected Run fixture. Real registration requires installed images. Never omit `--run-store` on an installed launch. Hidden WebView checks cannot establish physical interaction, notification display or foreground focus. No real QQ service or account is permitted.
