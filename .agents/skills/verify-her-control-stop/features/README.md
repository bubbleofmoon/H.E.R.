# Control and Stop feature index

Use the variables and safety checks in [SKILL.md](../SKILL.md). Only the disposable development example is in scope.

| Feature | Entry point | Required conditions |
| --- | --- | --- |
| [Offline control](offline-control.md) | `--offline` | Windows or Linux, fresh output |
| [Native smoke](native-smoke.md) | `--native-smoke` | Windows hidden fixture and `--allow-native` |
| [Interactive control](interactive-control.md) | `--interactive` | Owner-selected Windows fixture and `--allow-interactive` |
| [Cold and manual Stop](cold-and-manual-stop.md) | `--interactive-cold`, `--interactive-manual-stop` | Separate owner grants, one trial per drive |
| [Evidence reconciliation](evidence-reconciliation.md) | `--reconcile` | Passing offline output from the same run |
| [Dialogue and visual boundaries](dialogue-and-visual-boundaries.md) | Component tests only | CLI drive reports `not-run` |
