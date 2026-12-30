export const title = "HER deadline reconstruction and targeted timer cancellation"

export const colors = {
  Pending: "blue",
  Retry: "orange",
  Replacement: "purple",
  Retired: "yellow",
  Repaired: "teal",
  Checking: "tan",
}

export function group(v) {
  if (v.phase === "pending") return "Pending"
  if (v.failed && v.phase !== "done") return "Retry"
  if (v.newConfig) return "Replacement"
  if (v.retired) return "Retired"
  if (v.phase === "done") return "Repaired"
  return "Checking"
}

export function state(v) {
  const entries = Object.keys(v).sort().map(key => [key, v[key]])
  return group(v) + " " + JSON.stringify(Object.fromEntries(entries))
}

const steps = {
  Consume: "Clear the claimed sleep after ledger publication",
  Rotate: "Replace the conversation token",
  Replace: "Publish a new confirmed operator deadline",
  ReadToken: "Read the current generation for repair",
  ReadHistory: "Read durable wake claims or use the saved deadline",
  FindClaim: "Inspect claim history for the same epoch and confirmation",
  StoreError: "Leave the obligation pending after inconclusive storage",
  Retire: "Retire an expired startup timeout without a token argument",
  Repair: "Recheck token and wake configuration under the state gate",
  Observe: "Validate a fresh published reply check at time one",
  Queue: "Persist the observed cancellation",
  Reschedule: "Replace the driver timer with time two",
  Take: "Take a nonexpired request from the schedule store",
  Apply: "Clear only the matching driver time",
  Done: "Keep the finished state",
}

export function step(action, before, after) {
  return steps[action] ?? null
}
