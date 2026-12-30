export const title = "HER reconnect gaps and history evidence"

export const colors = {
  Opening: "blue",
  Fetching: "orange",
  Settling: "purple",
  Unresolved: "yellow",
  Covered: "teal",
}

export function group(v) {
  if (v.phase === "offline") return "Opening"
  if (["fetch", "record", "judge"].includes(v.phase)) return "Fetching"
  if (["result", "release"].includes(v.phase)) return "Settling"
  if (v.status !== "recovered") return "Unresolved"
  return "Covered"
}

export function state(v) {
  const entries = Object.keys(v).sort().map(key => [key, v[key]])
  return group(v) + " " + JSON.stringify(Object.fromEntries(entries))
}

const steps = {
  Open: "Commit group and unsupported private gaps",
  Acquire: "Acquire the recovery guard",
  Select: "Read gaps whose backoff has elapsed",
  Reset: "Clear backoff without taking ownership",
  Fetch: "Read a history page with overlap",
  Unavailable: "Receive a failed or unsupported response",
  Backfill: "Insert history with the backfilled stage",
  Live: "Record an overlapping live receipt",
  Inspect: "Check cursor progress and coverage",
  Commit: "Store the result and advance backoff",
  Release: "Drop the worker guard",
  Claim: "Queue the private gap notice",
  RecoverQueued: "Restore an unattempted notice on startup",
  BeginNotice: "Mark delivery uncertain before sending",
  RetryNotice: "Release an uncommitted notice",
  Confirm: "Record notice success separately",
  Unknown: "Keep the attempted notice unresolved after an ambiguous outcome",
  Done: "Keep the finished state",
}

export function step(action, before, after) {
  return steps[action] ?? null
}
