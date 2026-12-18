# Disposable Windows known-control pilot

This development-only example implements the same-device control and Stop experiment for #643. It creates its own fixture and uses the native button's actual Win32 class, label and enabled state to choose a unique control by meaning. The scope is one settled, synthetic typed goal and one explicitly selected fixture. The example has no runtime service entry point or installation step.

## Run

Build the example with the repository's native validation slot. Use a new evidence directory within the ticket run area.

```powershell
C:/her/scripts/cargo-slot.ps1 643 <ticket-worktree> <evidence-dir> control-stop-build "build --example control_stop"
```

The debug example is a standalone Windows executable. Save its SHA-256 and use the same executable for collection and reconciliation. Pass an absolute path on a local fixed drive, with an existing ordinary parent directory and a new final directory name. Protected production and archive components, dot or short-name spellings, and reparse points are refused before collection.

```powershell
./control_stop.exe --offline <fresh-output-directory>
./control_stop.exe --native-smoke <fresh-output-directory>
./control_stop.exe --reconcile <existing-output-directory>
```

These two collection modes are diagnostics. The offline mode runs a logical fake fixture. The native smoke creates an owned hidden Win32 fixture and exercises real button messages and the receiving handler. Both use a synthetic grant and label the resulting evidence accordingly. Neither mode establishes an owner-selected interactive result. Running with no arguments does not open a window or dispatch anything.

For an interactive run, have the owner launch the example on the selected Windows test device under a non-elevated account in its own nonzero active Windows terminal session, on a visible window station and active Default input desktop. A disconnected, locked or unavailable session or desktop gives an incomplete result. Session lock/disconnect notifications revoke the fixture grant. The own-session eligibility check repeats before dispatch on a worker while the UI continues pumping local Stop. Record the executable hash, display configuration, host load and test isolation privately. The fixture uses no networking, so separately establish that external connectivity is unavailable for the isolated run.

```powershell
./control_stop.exe --interactive <fresh-output-directory>
```

1. Type the literal goal `Activate the known control` into the new fixture's edit field.
2. Select **Select this fixture and run**. This is the only consent path in interactive mode.
3. Let the complete run finish. Do not interact with the target or decoy. The displayed status reports the current condition and refuses ineligible controls.
4. Run `--reconcile` in a fresh process against the output directory.

The visible Stop button and Escape close the local dispatch gate. Takeover, an edit to the goal, keyboard, title-bar/system-menu or pointer-button input in the fixture after selection, actual loss of foreground, and closing the window also revoke the current owner grant. A real owner interruption ends the suite; the remaining planned attempts stay missing in the report. A separate fresh interactive launch requires new consent.

Use these single-trial modes to collect independently consented cold-process samples and to exercise actual owner interruption while the fake planner is held.

```powershell
./control_stop.exe --interactive-cold <fresh-output-directory>
./control_stop.exe --interactive-manual-stop <fresh-output-directory>
```

In manual Stop mode, type and select as above, wait until the target appears, then press Stop or Escape. Repeat in fresh directories for Takeover or actual foreground loss by leaving the selected fixture yourself. The planner stays held until the local signal or the manual deadline, and the resulting late proposal cannot dispatch. Each manual run reports its actual reason. Keep these separate from the scripted timing groups.

## Measurements and evidence

The full suite freezes the condition order, expected outcomes, seed, configured reveal delays, left/right placement, counts, build hash, display DPI reported for the fixture window and deadlines in the manifest. There is one cold first trial in the process, 100 warm trials per condition, and a separate 100-trial sustained control run. Repeat the explicit cold mode for additional cold-process samples. Record host activity and actual display configuration separately.

The conditions include ordinary control, missing, ambiguous, disabled and changed target, Stop before authorization (including repeated Stop), Stop pending at the final fixture dispatch boundary after the controller consumes the attempt, Stop after receipt, takeover, focus-loss gate, lost/duplicate/stale acknowledgements, delayed visible effect, and two distinct requests before one actual receipt. The native automated Stop and takeover cases queue an event for their own local Stop/takeover button. The scripted focus-loss condition exercises the local revocation gate. The manual mode is the separate physical owner-input exercise.

The fixture records appearance at the start of its reveal/display operation before painting; painting, discovery, planning and dispatch are inside that latency interval. A single monotonic clock records appearance, observation, planner submission, proposal, authorization, consumed dispatch claim, actual delivery or fixture refusal, native receipt, visible-effect update and verification. The receiver identifies its actual child control and its owner/controller origin. The final dispatch path drains pending local input, compares the observed and current scene identity and eligibility, and delivers only to the verified owned button. Its empty-queue and gate check orders already dispatched work against subsequent local signals.

Local scripted Stop timestamps begin before queueing. For actual keyboard and pointer-button events the native path estimates queue arrival on the fixture clock from the Windows message's monotonic millisecond timestamp. Foreground-loss and other synchronous signals begin at their local observation. The Stop record declares `scripted_enqueue`, `native_queued_input` or `synchronous_observation`. Native queued input also records the observed fixture-clock time and millisecond message age so reconciliation can check the reconstructed signal. Report these sources separately when claiming latency. The fake planner has no model or hardware inference, and external connectivity status must be established outside the example.

The private evidence directory contains:

- `manifest.json` — measurement mode, run identity, frozen group expectations, seed, executable hash, counts, deadlines, fixture display DPI and owner-selection/desktop evidence.
- `controller.jsonl` — one attempted row per trial, exact requested action and attempt keys, timings, refusal/settlement, local Stop and acknowledgement metadata.
- `witness.jsonl` — independently observed receiving-control events and visible effect/count, including extra or owner-originated events. The fixture's row is written before its controller row. Both rows bind the manifest bytes and use the same trial key.
- `summary.json` — recomputed per-condition cold/warm/sustained denominators, nearest-rank median and p95, successful timing distributions, missed trials and separate control/Stop misses. Missing or invalid required effects have no finite timing sample and rank beyond the deadline.
- `incomplete.json` — setup refusal when the selected desktop or consent was unavailable.

The control threshold is 200 ms to the correct receiving control. The Stop threshold is 50 ms from the recorded local signal to blocked dispatch. Refusals and intentional interruptions have their own groups. A lost or unrelated acknowledgement stays unresolved even when the fixture independently records an effect; it never authorizes a retry.

Reconciliation opens the synthetic metadata read-only, binds it to the same executable and frozen manifest, verifies keys, expected order, actual receiving identity, visible-effect count and receipt relationships, and recomputes timing instead of trusting the saved summary. It cannot recover an event interrupted before its witness row reaches storage. A partially recorded run remains incomplete, and collection always requires a fresh directory, so reopening can never replay an action.

Keep all run output private and disposable. The example accepts no arbitrary window handles, global coordinates, system input injection, captures, credentials, production services or live model access.