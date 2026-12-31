# Reopen and challenge evidence

## Sub-features

Check build identity, frozen plan, raw manifest digest, paired trial keys, ordering, acknowledgements, receiving control, visible effects and recomputed timing. Exercise missing and truncated input independently.

## How to get to it (user POV)

Finish [offline control](offline-control.md) and retain its run tree. Review the same measurements without repeating a control action. No new window, consent or delivery is required.

## Driving it with control_stop

```powershell
node $helper drive --state $state --feature evidence-reconciliation
```

A fresh `control_stop --reconcile EXISTING_DIR` process prints a JSON summary. Compare it with the saved summary and verify all four original file hashes against the offline receipt. Require exit 0 for complete, on-target results.

The helper also requires exit 1 for a nonexistent directory and for a private copy missing the final witness newline. The latter retains the original passing summary. Require the truncation diagnostic, unchanged copy hashes, an absent missing directory and unchanged original files.

## Gotchas

No passing offline proof means `blocked`. Changed or lost files after a recorded pass fail integrity checks. The pilot recomputes from `manifest.json`, `controller.jsonl` and `witness.jsonl`. A missing saved summary alone is an invalid negative test. A setup marker, truncated row or incomplete trial set cannot pass. Missing effects have no finite sample and remain in the denominator.
