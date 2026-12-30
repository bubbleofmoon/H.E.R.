export const title = "Digest evidence and cursor commits"
export const colors = { Start: "blue", Work: "orange", Review: "purple", Finished: "teal" }

export function group(v) {
  return v.phase === "done" ? "Finished" : v.phase === "read" ? "Start" : v.phase === "write" ? "Review" : "Work"
}

export function state(v) {
  const facts = Object.keys(v).sort().map(k => [k, v[k]])
  return v.phase + " / " + v.answer + " / cursors " + v.cursor + ", " + v.replies + "\n" + JSON.stringify(facts)
}

const steps = {
  "Assemble": "select original and reply rows that fit",
  "Respond": "parse output or construct a gap-only result",
  "Revise": "withdraw the captured learning policy",
  "Patch": "change a pinned original before its reread",
  "Recheck": "reread pinned sources and exclusions",
  "Verify": "check completeness, source list and exact quotes",
  "Hygiene": "filter unsupported notes and protect owner facts",
  "Correct": "install a newer manual owner fact",
  "Commit": "commit findings and both cursor positions in one transaction",
  "Retry": "reject a racing write against the advanced cursors or identities",
  "Abort": "reject withdrawn approval or roll back the transaction",
  "Validate": "verify the original packet before durable publication",
  "Fail": "record the legacy failure timestamp without advancing coverage",
  "Done": "finish this bounded run"
}

export function step(action, before, after) {
  return steps[action] ?? action
}
