export const title = "HER inbound receipts and ordered replay"

export const colors = {
  Ingress: "blue",
  Interrupted: "orange",
  Working: "purple",
  Retention: "yellow",
  Replay: "teal",
}

export function group(v) {
  if (v.phase === "save") return "Ingress"
  if (v.phase === "recover") return "Interrupted"
  if (v.scheduled) return "Working"
  if (["aged", "end"].includes(v.phase)) return "Retention"
  return "Replay"
}

export function state(v) {
  const entries = Object.keys(v).sort().map(key => [key, v[key]])
  return group(v) + " " + JSON.stringify(Object.fromEntries(entries))
}

const steps = {
  Busy: "Retry a busy journal attempt without dispatch",
  Record: "Commit the next held live receipt",
  Duplicate: "Insert the repeated message ID or count a conflict",
  PublishMode: "Commit retirement of pending live input on mode change",
  Reconnect: "Load pending keys in database order",
  Defer: "Keep the blocked suffix for another scan",
  Select: "Take the earliest eligible replay",
  Park: "Return a temporarily unverifiable head to the front",
  Validate: "Recheck the queued admission and pending status",
  Bind: "Reuse the receipt key when reconstructing the event",
  ReadPolicy: "Read suppression and retain only the original learning grant",
  Dispatch: "Schedule the recorded chat input",
  Process: "Move received input to processing",
  Requeue: "Return an unsubmitted job to the journal",
  Finish: "Mark the processed event handled",
  Crash: "Lose volatile replay and worker state",
  Interrupt: "Convert abandoned processing rows to interrupted",
  HandBack: "Restore a verified unexecuted orphan",
  RetireOrphan: "Retire an orphan after a mode mismatch",
  Prune: "Prune after the interrupted retention period",
  Done: "Keep the finished state",
}

export function step(action, before, after) {
  return steps[action] ?? null
}
