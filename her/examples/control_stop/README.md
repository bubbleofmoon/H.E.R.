# Disposable Windows known-control pilot

This development-only example implements the same-device control and Stop experiment for #643. It creates its own fixture and uses the native button's actual Win32 class, label and enabled state to choose a unique control by meaning. The scope is one settled, synthetic typed goal and one explicitly selected fixture. The example has no runtime service entry point or installation step.

## Offline dictation and dialogue

Run `cargo test --example control_stop dialogue::` in the crate through a validation slot. These tests use synthetic documents and delayed callbacks. They never access devices, launch an editor, send a message or invoke a model.

Documents start with no permission. Grant a verified synthetic field single-line or multiline access with `set_permission`. A target change clears that grant. A window or field with a zero identifier is unknown.

For literal insertion, call `begin` on a verified press and `release` only on its matching release. Call `stop` if the button state becomes unknown or the owner interrupts. Pass only final text to `complete`. A newer press invalidates pending recognition. Literal insertion rejects control characters even in a multiline field.

For dialogue, supply the approved source and destination documents. A typed request or the start of owner speech freezes their identities and revisions. Build edits with the ticket returned by `typed` or `settle`. Only multiline drafts admit line feeds as text. Check `playback_allowed` against the current documents before each audio chunk. Microphone and playback permissions are independent. Start a correction or signal takeover to retire pending work immediately. Stop requires an explicit resume.

The tests verify separate receipts for two in-memory edits and reject a stale batch before either document changes. Device recognition, output latency, physical cancellation and independent application readback require separate evidence.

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
2. Click **Select this fixture and run** with the mouse. The button notification must coincide with the release of a queued press on that button. New input during the eligibility check cancels the pending selection. An isolated desktop and an owner witness are still required to establish who acted.
3. Let the complete run finish. Do not interact with the target or decoy. The displayed status reports the current condition and refuses ineligible controls.
4. Run `--reconcile` in a fresh process against the output directory.

The visible Stop button and Escape close the local dispatch gate. Takeover, an edit to the goal, keyboard, title-bar/system-menu or pointer-button input in the fixture after selection, actual loss of foreground, and closing the window also revoke the current owner grant. A real owner interruption ends the suite; the remaining planned attempts stay missing in the report. A separate fresh interactive launch requires new consent.

Use these single-trial modes to collect independently consented cold-process samples and to exercise actual owner interruption while the fake planner is held.

```powershell
./control_stop.exe --interactive-cold <fresh-output-directory>
./control_stop.exe --interactive-manual-stop <fresh-output-directory>
```

In manual Stop mode, type and select as above, wait until the target appears, then press Stop or Escape. Repeat in fresh directories for Takeover or actual foreground loss by leaving the selected fixture yourself. The planner stays held until the local signal or the manual deadline, and the resulting late proposal cannot dispatch. Each manual run reports its actual reason. Keep these separate from the scripted timing groups.

In manual trials, a signal before the worker is ready still blocks dispatch but cannot certify an interruption of a waiting worker. The check allows one millisecond for queued input timestamp resolution.

## Measurements and evidence

The full suite freezes the condition order, expected outcomes, seed, configured reveal delays, left/right placement, counts, build hash, display DPI reported for the fixture window and deadlines in the manifest. Interactive runs derive a fresh seed from the run identifier. Diagnostics use a repeatable seed. There is one cold first trial in the process, 100 warm trials for each of 16 conditions, and a separate 100-trial sustained control run. Repeat the explicit cold mode for additional cold-process samples. Record host activity and actual display configuration separately.

The conditions include ordinary control, missing, ambiguous, disabled and changed target, Stop before authorization (including repeated Stop), Stop pending at the final fixture dispatch boundary after the controller consumes the attempt, Stop after receipt, takeover, focus-loss gate, lost/duplicate/stale acknowledgements, delayed visible effect, and two distinct requests before one actual receipt. The native automated Stop and takeover cases queue an event for their own local Stop/takeover button. The scripted focus-loss condition exercises the local revocation gate. The manual mode is the separate physical owner-input exercise.

The unrelated-acknowledgement condition changes one field of the controller's copy after a real receipt. It alternates mismatches in action, attempt, receiving control and origin. The timestamp stays valid. The controller cannot settle or repeat the action, and reconciliation still requires one visible result for the correct control.

The fixture begins timing just before revealing its controls. A single monotonic clock records appearance, observation, planner submission and readiness, proposal, authorization, dispatch claim, delivery or refusal, receipt, visible effect and verification. The receiver identifies its actual child control and whether the event came from the controller. The final dispatch path drains pending local input, rechecks the scene and delivers only to the verified original target. The empty-queue and gate check orders already dispatched work against subsequent signals.

Local scripted Stop timestamps begin before queueing. For actual keyboard and pointer-button events the native path estimates queue arrival on the fixture clock from the Windows message's monotonic millisecond timestamp. Foreground-loss and other synchronous signals begin at their local observation. The Stop record declares `scripted_enqueue`, `native_queued_input` or `synchronous_observation`. Native queued input also records the observed fixture-clock time and millisecond message age so reconciliation can check the reconstructed signal. Report these sources separately when claiming latency. The fake planner has no model or hardware inference, and external connectivity status must be established outside the example.

The private evidence directory contains:

- `manifest.json` — measurement mode, run identity, frozen group expectations, seed, executable hash, counts, deadlines, fixture display DPI and owner-selection/desktop evidence.
- `controller.jsonl` — one attempted row per trial, exact requested action and attempt keys, timings, refusal/settlement, local Stop, acknowledgements and the effect checked against the result label.
- `witness.jsonl` — independently observed receiving-control events and visible effect/count, including extra or owner-originated events. The fixture's row is written before its controller row. Both rows bind the manifest bytes and use the same trial key.
- `summary.json` — recomputed per-condition cold/warm/sustained denominators, nearest-rank median and p95, successful timing distributions, missed trials and separate control/Stop misses. Missing or invalid required effects have no finite timing sample and rank beyond the deadline.
- `incomplete.json` — setup refusal when the selected desktop or consent was unavailable.

The control threshold is 200 ms to the correct receiving control. The Stop threshold is 50 ms from the recorded local signal to blocked dispatch. Refusals and intentional interruptions have their own groups. A lost or unrelated acknowledgement stays unresolved even when the fixture independently records an effect; it never authorizes a retry.

Reconciliation opens the synthetic metadata read-only, binds it to the same executable and frozen manifest, verifies keys, expected order, actual receiving identity, visible-effect count and receipt relationships, and recomputes timing instead of trusting the saved summary. It cannot recover an event interrupted before its witness row reaches storage. A partially recorded run remains incomplete, and collection always requires a fresh directory, so reopening can never replay an action.

On Windows the fixture holds the output directory chain open during collection and reconciliation. Evidence files must be ordinary, unlinked files. Truncated records, a setup failure marker, mismatched run identifiers and invalid event ordering prevent a passing result. A failure to verify an expected effect ends collection and leaves every remaining planned trial in the denominator. Losing a session cannot count as an intentional foreground change.

Keep all run output private and disposable. The example accepts no arbitrary window handles, global coordinates, system input injection, captures, credentials, production services or live model access.

## Offline visual target checks

Use `cargo test --example control_stop visual::` through a validation slot. A test observer reads a grayscale crop with one bright marker. The simulated recipient records the selected window and hit index. The test compares these against the original marker across repeated fixed and randomized challenges. No desktop or service is involved.

Select one nonzero fixture window. Selection permits observation. Call `grant_input` separately for the selected window. Supply an eligible view only when the approved source is visible and unambiguous. Assign increasing revisions at capture time for changed views within each selection. Discard all in-flight captures from the previous selection, even when reselecting the same window. Pixel coordinates are relative to the current physical crop. Revalidate the source, geometry, scale and pixels immediately before dispatch. Only the latest eligible crop remains pending. On takeover or permission loss call `stop`, then select and authorize afresh.

An accepted point is a one-shot decision. It does not measure application latency or prove that a model understood the image. Keep the originating window's receipt and timing measurements separately.
