# Console credentials and sessions

## Sub-features

Positive, negative/refusal checks

- `her-cli console`

- `GET /api/auth/sessions`
- `GET /api/auth/status`
- `GET /api/security`

- `POST /api/auth/change-password`
- `POST /api/auth/first-run`
- `POST /api/auth/login`
- `POST /api/auth/logout`
- `POST /api/auth/sessions/revoke`
- `POST /api/console/token`
- `POST /api/desktop/sign-in`
- `POST /api/security`

## How to get to it (user POV)

Use first-run setup, then inspect sessions and security settings.

## Driving it with HTTP and her-cli

`node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature auth-and-security-tokens`

The peer rejects absent and incorrect headers. It posts `consoleToken` and `password` on the canonical browser origin, checks the HttpOnly cookie and explicit header precedence, rotates via `{"token":...}`, then checks both publications and refusal of both old grants.

## Gotchas

Fetch Metadata disables raw machine authority. Manually check login, change-password, revoke and logout in a second session. For `console set-password --runtime-root R` feed proof, new password and repeat on separate lines via stdin. Check mismatch and `console reset-password --runtime-root R` on a separate fixture. Desktop sign-in and state-directory hardening need native proofs.
