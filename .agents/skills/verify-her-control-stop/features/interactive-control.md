# Owner-selected control suite

## Sub-features

Verify goal settlement, a fresh local mouse selection, desktop eligibility, revocation, native dispatch and independent readback across the full suite.

## How to get to it (user POV)

Require explicit owner authorization for this visible trial. Use an isolated, non-elevated, active nonzero Windows session with a visible window station and active Default input desktop. Have the owner verify the newly launched example's own **HER disposable control and Stop** fixture. A title alone cannot establish ownership. If uncertain, do nothing and let selection expire.

Within the new fixture the owner types exactly `Activate the known control` and clicks **Select this fixture and run** with the mouse. Leave the target and decoy alone. The owner can use **Stop (Esc)** immediately. Never automate consent or interact with another window.

## Driving it with control_stop

Default inspection records `not-run` and the manual command `control_stop --interactive FRESH_DIR`. With explicit consent the owner starts the following drive.

```powershell
node $helper drive --state $state --feature interactive-control --allow-interactive
```

Require mode `interactive`, both selection and desktop flags true, positive DPI, 18 complete groups and matching fresh-process reconciliation. Record display configuration, host load and isolation separately in private evidence.

## Gotchas

Selection times out after 120 seconds. Goal edits, takeover, further local input, foreground loss and closing revoke the grant. Lock or disconnect invalidates the session. An actual interruption ends the full suite and leaves missing trials in the denominator. Use a new consented [manual trial](cold-and-manual-stop.md) for that measurement. See [Stand-in Gaps](../SKILL.md#stand-in-gaps).
