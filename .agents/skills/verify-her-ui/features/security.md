# Security and access

## Sub-features

| Catalogue ID | Proof type | Chromium walk | Observation to check |
| --- | --- | --- | --- |
| `password-change` | positive | `security.password-change` | Change the password and verify fresh login |
| `local-password` | positive | `security.local-password` | Confirm the local password policy and restore |
| `browser-sessions` | positive | `security.browser-sessions` | List and revoke browser sessions |
| `allow-list` | positive | `security.allow-list` | Save and verify allowed IDs |
| `deny-list` | positive | `security.deny-list` | Save and verify denied IDs |
| `owner` | positive | `security.owner` | Change the synthetic owner |
| `security-notify` | positive | `security.security-notify` | Confirm interception notification changes |
| `security-harden` | positive | `security.security-harden` | Submit a hardening request and inspect its result |
| `authorize-read` | positive | `security.authorize-read` | Check authorization for the seeded conversation |
| `memory-access` | positive | `security.memory-access` | Grant and revoke a scoped ACL |
| `token-rotate` | positive | `security.token-rotate` | Rotate the disposable console credential last |

## How to get to it (user POV)

Open `/security` (`权限与安全`). Find the password form, `本机回环仍需密码登录`, browser sessions, owner and lists, notifications and access tools. Use the read check before changing an ACL.

## Driving it with Playwright and WebView2 CDP

Use the [full-suite recipe](README.md) with `HER_UI_BROWSER=chromium`. Match `security.*` checks in both viewports.

Run the separate auth and security fixture in Chromium. Use `#sec-current-password`, `#sec-new-password` and `#sec-confirm-password`. Sign in a second browser, revoke it and verify refusal on its next read. Refresh `/api/whitelist` after list changes. Grant then revoke one synthetic reader. Rotate last and check prior grants independently. WebView2 needs its own revocation evidence.

## Gotchas

Use only disposable identities. Never retain secrets in screenshots or requests. An HTTP success on hardening cannot establish elevated Windows ACL behavior. Keep desktop grants, browser sessions and conversation permissions distinct.
