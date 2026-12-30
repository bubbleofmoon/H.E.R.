export const title = "Dense admission and sparse fallback"
export const colors = { Start: "blue", Work: "orange", Review: "purple", Finished: "teal" }

export function group(v) {
  return v.later ? "Finished" : v.stage === "new" ? "Start" : v.result !== "pending" ? "Review" : "Work"
}

export function state(v) {
  const facts = Object.keys(v).sort().map(k => [k, v[k]])
  return v.stage + " / " + v.result + " / model " + v.selected + "\n" + JSON.stringify(facts)
}

const steps = {
  "Batch": "start background encoding",
  "Shutdown": "signal migration shutdown between batch items",
  "DropBatch": "release the batch permit on return or interruption",
  "Query": "take the permit for live demand",
  "Fallback": "use sparse evidence on busy or unavailable admission",
  "Load": "load or reuse a model and encode under the state lock",
  "Unavailable": "fail loading or snapshot validation",
  "Arm": "install a connection-local deadline hook",
  "Rank": "rank matching cached vectors within the deadline",
  "Disarm": "drop the progress handler on success or timeout",
  "Reply": "queue the response or lose the receiver",
  "Release": "drop the permit after the callback",
  "Timeout": "reach the deadline even with a queued result",
  "Supersede": "observe a newer request ID after release",
  "Receive": "check deadline and latest ID before accepting the response",
  "Reuse": "begin unrelated SQL after the guarded call returns",
  "Done": "finish this bounded run"
}

export function step(action, before, after) {
  return steps[action] ?? action
}
