export const title = "Receipt evidence, eviction and startup accounting"
export const colors = { Start: "blue", Work: "orange", Review: "purple", Finished: "teal" }

export function group(v) {
  return v.phase === "done" ? "Finished" : v.phase === "turn" ? "Start" : v.compacted || v.reset ? "Review" : "Work"
}

export function state(v) {
  const facts = Object.keys(v).sort().map(k => [k, v[k]])
  return v.phase + " / folded " + v.folded + " / reset " + v.reset + "\n" + JSON.stringify(facts)
}

const steps = {
  "Attempt": "commit a harness attempt event",
  "AppendTurn": "append the turn at its billing place",
  "Submit": "sync the unmeasured preparation receipt",
  "Withdraw": "withdraw a proven unsent preparation",
  "Record": "append a missing or measured preparation result",
  "Duplicate": "merge another observation at the same billing place",
  "Compact": "rewrite the locked ledger with one paid sample and an eviction aggregate",
  "Mark": "advance the eviction marker for an identified turn",
  "Truncate": "clear both ledgers and the sidecar under the reset locks",
  "FinishReset": "return success even if reading or saving the watermark failed",
  "Crash": "restart before an append or after the compact rewrite",
  "Reconcile": "append a missing attempt under a fresh turn number",
  "Skip": "skip an already recorded or fenced attempt",
  "Advance": "save the reconciled event sequence",
  "Summarize": "select only submitted unused preparation IDs",
  "Done": "finish this bounded run"
}

export function step(action, before, after) {
  return steps[action] ?? action
}
