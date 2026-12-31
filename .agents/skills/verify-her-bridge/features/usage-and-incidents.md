# Usage receipts and dependency incidents

## Sub-features

Per-attempt accounting, cached input, included reasoning, unknown measurements, failed attempts, preparation and digest receipts. Dependency outage, login episode, crash, refusal and recovery alerts.

## How to get to it (user POV)

Review usage after a retry and a preparation run. Simulate a failed gateway, then recover it and inspect owner notifications.

## Driving it with fake-world and MCP stdio

Script usage frames with known totals, omitted fields and partial failure in `harness/usage.rs` fixtures. Compare attempt IDs, cache and reasoning inclusion, failed-route costs and deduplicated task receipts with console totals.

Use `dependency_watch.rs` and `admin_alert.rs` in an isolated fault fixture. Vary login and status independently, trigger a crash marker, repeat a key through the hourly limit and restore service. Compare incident transitions, suppression counts, masked owner-only delivery and absence of group sends.

## Gotchas

Unknown usage stays unknown. Keep provider billing outside the proof. Recovery needs both a fresh healthy probe and a preceding incident. Never interrupt an unowned process.
