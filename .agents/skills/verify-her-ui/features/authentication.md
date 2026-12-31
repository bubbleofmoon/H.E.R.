# Browser authentication

## Sub-features

| Catalogue ID | Proof type | Chromium walk | Observation to check |
| --- | --- | --- | --- |
| `login-password` | positive | `auth.login` | Sign in after logout and verify the landing page |
| `setup-password` | positive | `auth.setup` | Initialize once and wait for authenticated shell reads |

## How to get to it (user POV)

Open `/` in a fresh browser. With no password the SPA moves to `/setup` (`首次设置管理员密码`). After setup an empty profile goes to `/login` (`HER 控制台登录`). `退出登录` ends the browser session.

## Driving it with Playwright and WebView2 CDP

Run the [scripted check](README.md) with `--feature overview-and-auth`. For the table use the full Chromium recipe.

Match `/api/auth/status` before submitting. On `http://her.localhost:<port>` fill `#setup-console-token`, `#setup-password` and `#setup-password-confirm`. Click `完成设置并进入控制台` to POST JSON `{consoleToken, password}` to `/api/auth/first-run`. Later fill `#login-password` and click `登录控制台` to POST `{password}` to `/api/auth/login`. Require HTTP 200, an HttpOnly SameSite=Strict path-root cookie, `authKind=browser` and `总览`. Repeat the drive to exercise login. Full Chromium also uses `/api/auth/logout`.

## Gotchas

Passwords require at least eight characters. The fixture pins `security.requirePasswordLocally` to prevent same-user auto-sign-in. Setup returns to `/`. Login accepts a safe same-origin `next` excluding auth pages. Machine requests use `x-console-token`. Desktop bearer capture and URL stripping belong to the separate WebView2 path. Never save storage state or filled forms.
