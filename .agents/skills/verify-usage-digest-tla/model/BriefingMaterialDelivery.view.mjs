export const title = "Briefing delivery and recoverable recall hits"
export const colors = { Start: "blue", Work: "orange", Review: "purple", Finished: "teal" }

export function group(v) {
  return v.phase === "done" ? "Finished" : v.confirmed ? "Review" : v.phase === "plan" ? "Start" : "Work"
}

export function state(v) {
  const facts = Object.keys(v).sort().map(k => [k, v[k]])
  return v.phase + " / attempt " + v.attempt + " / memory " + v.db + "\n" + JSON.stringify(facts)
}

const steps = {
  "Bump": "invalidate installed material after a persona change",
  "Plan": "choose full delivery unless a current installation exists",
  "Hold": "hold the two prepared IDs under the selected generation",
  "Revise": "supersede a relationship section before revalidation",
  "Replace": "replace memory storage with a new incarnation",
  "Check": "compare required relationship revisions and reproject material",
  "Fit": "fit only the surviving material prefix",
  "Poll": "poll the client with the fitted prompt",
  "Submit": "persist the attempt submission separately from confirmation",
  "Retry": "abandon the first attempt and recheck material",
  "Confirm": "confirm the assistant or prepared tool with explicit IDs",
  "DefaultConfirm": "finish without explicit IDs and recover the pending IDs",
  "Crash": "lose the process before confirmation or before hit acknowledgement",
  "Recover": "read the durable unacknowledged confirmation",
  "Apply": "insert a turn receipt and count only its first insertion",
  "Ack": "finish the separate conversation acknowledgement or skip empty IDs",
  "Done": "finish this bounded run"
}

export function step(action, before, after) {
  return steps[action] ?? action
}
