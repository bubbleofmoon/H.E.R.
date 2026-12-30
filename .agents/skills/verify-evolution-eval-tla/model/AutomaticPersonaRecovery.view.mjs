export const title = "Automatic persona edits and receipt recovery";
export const colors = {
  "Queue": "blue",
  "Publication": "purple",
  "Recovery": "orange",
  "Paused": "yellow"
};

export function group(v) {
  if (v.pause) return "Paused";
  if (v.phase !== "free") return "Publication";
  return JSON.stringify(v.row).includes("publishing") ? "Recovery" : "Queue";
}

export function state(v) {
  return group(v) + " " + JSON.stringify(Object.fromEntries(Object.entries(v).sort(([a], [b]) => a.localeCompare(b))));
}

const steps = {
  VerifyEvidence: "Check own messages against the saved library snapshot",
  Preflight: "Admit the proposal under current pause and limit checks",
  Checker: "Receive independent checker approval",
  QueueEarly: "Queue a paused edit or an unavailable checker",
  RetryKey: "Hand a repeated keyed call back to review",
  Insert: "Insert a new verifying row after checker approval",
  Evaluate: "Finish the unlocked regression check",
  Interrupt: "Lose the evaluator while its row remains recoverable",
  HandBack: "Return an error or stale base to manual review",
  ReassignEvidence: "Switch the separate conversation cited by the first edit",
  OwnerChange: "Withdraw automatic mode or select the base again",
  Pause: "Commit a drift or quota pause together with review",
  Resume: "Delete the pause on an explicit resume request",
  TakeWriter: "Renew authority and check the active selection under the writer",
  Seed: "Publish a positive prior receipt before the first reservation",
  Reserve: "Recheck the row and limits and commit the publication claim",
  Publish: "Replace the library with the receipt and active or failed candidate",
  Crash: "Release the writer before or after either file replacement",
  Finalize: "Commit the reserved outcome and ledger together",
  ReadRecovery: "Verify the displayed recovery digest against the loaded row",
  SyncClaim: "Renew authority and sync the directory under the writer",
  Recover: "Match the displayed digest and reconcile without replay",
  Done: "Stay at the end of this run",
};

export function step(action, before, after) {
  return steps[action] ?? null;
}
