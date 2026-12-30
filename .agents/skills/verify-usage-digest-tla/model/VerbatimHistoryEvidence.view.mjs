export const title = "Verbatim admissions, scoped detail and replay"
export const colors = { Start: "blue", Work: "orange", Review: "purple", Finished: "teal" }

export function group(v) {
  return v.stage === "done" ? "Finished" : v.stage === "pending" ? "Work" : v.stage === "replay" ? "Review" : "Start"
}

export function state(v) {
  const facts = Object.keys(v).sort().map(k => [k, v[k]])
  return v.stage + " / " + v.request + " / epoch " + v.epoch + "\n" + JSON.stringify(facts)
}

const steps = {
  "Inbound": "insert the scoped inbound receipt, text and index",
  "Begin": "capture the reply epoch before sending",
  "Lookup": "save the original scoped history window",
  "Retry": "repeat the inbound identity against retained receipts",
  "Confirm": "record positive transport confirmation with an optional message ID",
  "Check": "inspect confirmation and missing receipt before recovery",
  "Publish": "recheck the captured epoch under the social gate and insert once",
  "Clear": "retire A rows and rotate the reply epoch with receipts intact",
  "PatchVoice": "replace the retained voice marker and search terms",
  "Hide": "change the visible projection of the saved text",
  "Detail": "read the requested conversation even without an agent token",
  "Replay": "pin the source and compare the current visible row",
  "Done": "finish this bounded run"
}

export function step(action, before, after) {
  return steps[action] ?? action
}
