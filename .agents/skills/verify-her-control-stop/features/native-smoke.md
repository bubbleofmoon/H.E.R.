# Native hidden fixture

## Sub-features

Exercise native Win32 button discovery, ownership, class, label and enabled state, local message delivery, receipt recording and result-label readback. Scripted Stop and takeover use the fixture's own queue.

## How to get to it (user POV)

Use an authorized Windows test desktop capable of creating a hidden window. The example creates its own non-activating fixture. Do not search the desktop, click a target, inject input or supply a window handle.

## Driving it with control_stop

```powershell
node $helper doctor --state $state --feature native-smoke
node $helper drive --state $state --feature native-smoke --allow-native
```

Only after authorization and a passing doctor, run the second command. It calls `control_stop --native-smoke FRESH_DIR` and reopens the result with `--reconcile`. Expect mode `native_smoke`, positive fixture DPI, both owner and interactive flags false, the full 18 groups and only controller-origin target receipts. Check the paired effect counts and Stop sources.

## Gotchas

Without the flag or Windows desktop prerequisite, record `blocked`. Setup refusal can produce only a manifest and `incomplete.json`. The hidden window has a synthetic grant. Scripted focus loss and takeover cannot certify owner interruption or interactive acceptance.
