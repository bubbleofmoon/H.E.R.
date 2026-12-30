export const title = "Shared extraction, reservation and settlement"
export const colors = { Start: "blue", Work: "orange", Review: "purple", Finished: "teal" }

export function group(v) {
  return v.phase === "done" ? "Finished" : v.phase === "claim" ? "Start" : v.sends ? "Review" : "Work"
}

export function state(v) {
  const facts = Object.keys(v).sort().map(k => [k, v[k]])
  return v.phase + " / " + v.mode + " / lease " + v.owner + "\n" + JSON.stringify(facts)
}

const steps = {
  "Claim": "claim for preparation or the scheduled Digest worker",
  "Plan": "check mode, prompt compatibility and exact overlap",
  "ReservePrep": "reserve input and output in the checkpoint store",
  "ReserveDigest": "reserve the same cost against independent Digest headroom",
  "Submit": "stamp the current lease submission once before dispatch",
  "Send": "mark the sole paid request as possibly sent",
  "Unsent": "return before the sent flag and establish non-dispatch",
  "ReleaseDigest": "delete only an unmeasured unsent Digest reservation",
  "Withdraw": "withdraw the unsent checkpoint reservation",
  "Expire": "expire the original lease without undoing its charge",
  "SettlePrep": "settle measured preparation or keep the unknown charge",
  "VerifySummary": "validate the continuation independently",
  "VerifyMemory": "check the complete memory section against pinned originals",
  "Publish": "publish valid halves together under the current lease",
  "Reject": "reject expired publication or an entirely invalid response",
  "Crash": "stop after dispatch or while a durable packet awaits consumption",
  "Reclaim": "recover the pending packet under the other worker's lease",
  "SettleDigest": "apply measured spend once or retain the Digest hold",
  "Commit": "commit verified coverage or recognize previously durable coverage",
  "Invalidate": "acknowledge a packet whose pinned source disappeared",
  "Acknowledge": "clear the consumed pending packet by lease ID",
  "Repeat": "refuse another submission with the same extraction ID",
  "LoseSource": "fail pinned source verification before consumption",
  "Done": "finish this bounded run"
}

export function step(action, before, after) {
  return steps[action] ?? action
}
