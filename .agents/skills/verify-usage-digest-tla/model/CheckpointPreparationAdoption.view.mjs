export const title = "Prepared checkpoints and foreground admission"
export const colors = { Start: "blue", Work: "orange", Review: "purple", Finished: "teal" }

export function group(v) {
  return v.stage === "done" ? "Finished" : v.stage === "scan" ? (v.lease ? "Work" : "Start") : "Review"
}

export function state(v) {
  const facts = Object.keys(v).sort().map(k => [k, v[k]])
  return v.stage + " / worker " + v.lease + " / packet " + v.candidate + "\n" + JSON.stringify(facts)
}

const steps = {
  "Claim": "take the first conversation lease",
  "Expire": "let the first lease expire",
  "Crash": "lose the first owner without dropping its lease",
  "Reclaim": "take over an expired or abandoned empty slot",
  "Cancel": "cancel preparation before publication",
  "Publish": "validate the prepared round and publish under the current lease",
  "Patch": "patch an anchor and revoke its candidate by trigger",
  "Advance": "commit a competing checkpoint boundary",
  "Change": "replace the memory file or revise policy or grant",
  "Inspect": "read the packet before opening the admission transaction",
  "Checksum": "verify the candidate checksum and generation",
  "Preflight": "return the bounded binding check",
  "Miss": "time out or lose the preflight worker",
  "Admit": "compare the raw packet, append and load history under one writer",
  "Rollback": "roll back a failed checkpoint append and turn",
  "Done": "finish this bounded run"
}

export function step(action, before, after) {
  return steps[action] ?? action
}
