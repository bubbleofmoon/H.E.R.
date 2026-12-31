# Dialogue and visual component boundaries

## Sub-features

Check literal dictation, permission changes, interrupted dialogue, stale edits, independent playback permission and revision-aware visual selection. Observation and input grants are separate.

## How to get to it (user POV)

In synthetic documents, grant a verified field, match press and release, then accept only a final result. Change the target or take over before completion and expect no late edit. Freeze both revisions for a two-document change. Expect two receipts on success and neither edit on a stale batch. Stop requires explicit resume.

Select one synthetic window and observe a crop. Grant input separately. Change geometry, scale, pixels or revision and expect stale proposals to fail. Compare the accepted point with the simulated recipient's hit index. Stop or reselection clears access.

## Driving it with control_stop

```powershell
node $helper drive --state $state --feature dialogue-and-visual-boundaries
```

Expect `not-run`, exit 2 and no child. There is no independent production CLI command. For separate component evidence use the repository validation slot with the `control_stop` example test filters `dialogue::` and `visual::`. Review [dialogue.rs](../../../../her/examples/control_stop/dialogue.rs) and [visual.rs](../../../../her/examples/control_stop/visual.rs).

## Gotchas

Literal insertion rejects control characters. Only multiline dialogue drafts admit line feeds. New speech or correction invalidates pending work. A visual point is one-shot and relative to the approved physical crop. No component result proves microphone access, application edits, playback latency, screen capture, model understanding or desktop input authority.
