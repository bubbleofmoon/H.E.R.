export const title = "HER foreground turns, stop signals and settlement"

export const colors = {
  Waiting: "blue",
  Stopped: "orange",
  Effect: "purple",
  Admission: "yellow",
  Execution: "teal",
}

export function group(v) {
  if (v.phase === "wait") return "Waiting"
  if (v.stop) return "Stopped"
  if (v.effect) return "Effect"
  if (!v.attempt) return "Admission"
  return "Execution"
}

export function state(v) {
  const entries = Object.keys(v).sort().map(key => [key, v[key]])
  return group(v) + " " + JSON.stringify(Object.fromEntries(entries))
}

const steps = {
  Acquire: "Take the per-conversation turn gate",
  ExpireWaiter: "Expire the other request behind the occupied gate",
  Expire: "Reach the dispatch or derived turn deadline",
  Replace: "Rotate the queued token or reset the session",
  Route: "Check the optional dispatch deadline after waiting",
  Token: "Check access and any supplied dispatch token",
  Begin: "Commit begun with optional reset comparison",
  Cap: "Check current authority and effective cap",
  FinalCap: "Repeat the cap probe after prompt preparation",
  NoteExpiry: "Record expiry before admission",
  RevokeExpired: "Revoke an expired admission for repair",
  Attempt: "Write the attempt before harness admission",
  Own: "Lock the handler before checking tools",
  Verify: "Check the current tool generation",
  Admit: "Commit running and the user event",
  Accept: "Record acceptance after spawning the harness",
  Signal: "Publish a cap stop with or without observation sleep",
  Revoke: "Revoke authority while awaiting settlement",
  CheckModel: "Take the final pre-dispatch time sample",
  Submit: "Enter the streaming model call",
  Answer: "Resolve the model call or observe cancellation",
  CheckTool: "Validate a returned tool call",
  Intent: "Commit the tool intent",
  CheckWorker: "Recheck the watch on the blocking worker",
  DispatchTool: "Call the prepared handler",
  Settle: "Persist the handler outcome before releasing its owner",
  Finish: "Persist the harness result for admitted work",
  Unlock: "Drop the handler lock after result persistence",
  Classify: "Choose the terminal result path",
  FailureLine: "Initiate the configured persona failure response",
  ClaimCancel: "Commit cancellation intent",
  End: "Commit one compatible bridge ledger outcome",
  Release: "Release the outer gate and forget turn-local evidence",
  Done: "Keep the finished state",
}

export function step(action, before, after) {
  return steps[action] ?? null
}
