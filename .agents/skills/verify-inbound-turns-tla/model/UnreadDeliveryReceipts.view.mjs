export const title = "HER unread prefixes, urgent coverage and held replies"

export const colors = {
  Reading: "blue",
  Receipt: "orange",
  Revision: "purple",
  Holding: "yellow",
  Buffer: "teal",
}

export function group(v) {
  if (v.request !== 0) return "Reading"
  if (v.coverage !== "idle") return "Receipt"
  if (v.superseded) return "Revision"
  if (v.plan === "holding") return "Holding"
  return "Buffer"
}

export function state(v) {
  const entries = Object.keys(v).sort().map(key => [key, v[key]])
  return group(v) + " " + JSON.stringify(Object.fromEntries(entries))
}

const steps = {
  Arrive: "Append the urgent third message",
  Read: "Snapshot the first page or remaining buffer",
  Offer: "Revalidate and publish the offered page",
  RejectRead: "Reject an old token after waiting",
  Rotate: "Replace the token and invalidate old receipts",
  Ack: "Validate and commit the requested prefix",
  Deny: "Reject a rotated token or unseen prefix",
  MissingThrough: "Reject an agent request without throughSeq",
  AdminClear: "Clear all with administrator authority and no agent header",
  Hold: "Check incoming activity at the fixed deadline",
  Revision: "Apply the revision budget under the state gate",
  Discard: "Durably supersede the remaining send plan",
  Settle: "Finish the unsent reservation",
  Publish: "Publish the held revision and its receipts",
  Send: "Submit the still active plan",
  Query: "Request turn-specific urgent evidence",
  Handle: "Mark the covered key handled in the journal",
  Suppress: "Remove the covered follow-up from the queue",
  Done: "Keep the finished state",
}

export function step(action, before, after) {
  return steps[action] ?? null
}
