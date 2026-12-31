# Single cold and manual Stop trials

## Sub-features

Separate one first-process control sample from one physical interruption while the fake planner is waiting. Each trial requires a fresh process, output directory and owner selection.

## How to get to it (user POV)

Follow the [interactive desktop and selection procedure](interactive-control.md) for each authorized trial. In cold mode let the fixture finish by itself. In manual mode wait for target appearance and planner readiness, then use **Stop (Esc)** or Escape in the selected fixture. Use separately consented trials for **Takeover** or actual foreground loss. Never direct input to another application.

## Driving it with control_stop

Without opt-in the drive records `not-run`. The manual commands are `control_stop --interactive-cold FRESH_DIR` and `control_stop --interactive-manual-stop FRESH_DIR`. The owner chooses one command below per grant.

```powershell
node $helper drive --state $state --feature cold-and-manual-stop --allow-interactive --trial cold
node $helper drive --state $state --feature cold-and-manual-stop --allow-interactive --trial manual-stop
```

Expect one Cold group. Cold control needs one target receipt and visible effect. Manual Stop needs zero dispatches or effects, a blocked late proposal, an actual interruption reason and a matching fresh-process report. Keep separate launches for separate retained proofs.

## Gotchas

The manual wait has a 30 second deadline. Early Stop can prevent dispatch without proving a waiting planner was interrupted. Queued input has millisecond timestamp resolution. Separate `native_queued_input` and `synchronous_observation` from scripted timing. Neither single trial measures warm or sustained performance. See [Stand-in Gaps](../SKILL.md#stand-in-gaps).
