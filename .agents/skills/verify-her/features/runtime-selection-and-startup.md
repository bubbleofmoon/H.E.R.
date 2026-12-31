# Runtime selection and startup

## Sub-features

Positive, negative/refusal checks

- `her-cli --console-port`
- `her-cli --console-serve`
- `her-cli --install-root`
- `her-cli --live`
- `her-cli --live-groups`
- `her-cli --mcp-host-serve`
- `her-cli --mcp-serve`
- `her-cli --mcp-web-search-serve`
- `her-cli --no-reconnect`
- `her-cli --runtime-root`
- `her-cli app`
- `her-cli install-root`
- `her-cli supervise`

## How to get to it (user POV)

Choose a runtime and inspect the installation layout before starting a service.

## Driving it with HTTP and her-cli

`her-cli install-root layout`

The helper sets `HER_INSTALL_ROOT`. Compare layout against a separate clean invocation of `her-cli install-root layout --install-root I` without that variable. `HER_RUNTIME_ROOT` and `--runtime-root` are also mutually exclusive. Compare `install-root check-development --runtime-root R` and `install-root check-supervisor --runtime-root R --executable EXE`. Verify refusal of a relative root, duplicate selector and port zero. Launch uses `--runtime-root R --console-serve --console-port P`. Check a second owner cannot take the same root.

## Gotchas

Top-level `--help` and `--version` fall outside the entry allowlist. Use `report --help` or `upstream-capture --help` for command help. Use separate harnesses for `--live --live-groups K --no-reconnect`, the three stdio MCP services, `supervise --runtime-root R` and the desktop default (no arguments or `app`). Only use simulated services. Desktop options include `--hidden`, `--register-logon` and `--run-store`. Do not launch these owners in the headless fixture.
