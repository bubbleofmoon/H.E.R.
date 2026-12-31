# Offline known-control suite

## Sub-features

Check a unique enabled target, missing, duplicate, disabled and changed controls, repeated Stop, Stop queued before delivery, Stop after receipt, takeover and focus loss. Cover lost, duplicate, stale and unrelated acknowledgements, delayed effects and two commands competing for one dispatch.

## How to get to it (user POV)

Use an offline ticket fixture. The logical controller receives the synthetic goal `Activate the known control`. No desktop, operator click or service is involved.

## Driving it with control_stop

```powershell
node $helper drive --state $state --feature offline-control
```

The helper runs `control_stop --offline FRESH_DIR` then `control_stop --reconcile EXISTING_DIR`. Expect one cold control, 100 warm trials for each of 16 cases and 100 sustained controls. Check all 1701 paired rows, 901 target receipts and visible effects, and 500 scripted Stop records. The proof must show complete effects and passing timing targets. Follow with [evidence reconciliation](evidence-reconciliation.md).

## Gotchas

A lost, stale or unrelated acknowledgement can leave the controller unresolved despite one witnessed effect. Retrying would invalidate the result. The control deadline measures appearance to correct receipt. Stop measures signal to blocked dispatch. Compare group p95 against 200 ms and 50 ms respectively. Inspect misses even when p95 passes.
