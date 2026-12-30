export const title = "Card corrections, evidence and affinity";
export const colors = {
  Pending: "yellow",
  Review: "blue",
  Manual: "purple",
  Published: "teal",
  Digest: "tan",
};

export function group(v) {
  if (v.corrected !== "none") return "Manual";
  if (v.approved) return "Published";
  if (v.reviewed) return "Review";
  return v.pending ? "Pending" : "Digest";
}

export function state(v) {
  const fields = Object.keys(v).sort().map(key => [key, v[key]]);
  return group(v) + " " + JSON.stringify(Object.fromEntries(fields));
}

const steps = {
  ReviewPending: "Read the pending version for review",
  ReplacePending: "Save a newer pending version",
  OwnerCorrection: "Replace a line or append an owner fact",
  Approve: "Approve the current pointer and carry missing facts",
  SaveDigest: "Save an automated summary with current owner facts",
  ReadCard: "Check the scope of both evidence rows",
  LinkEvent: "Try linking an old event to a replacement",
  Sweep: "Apply any elapsed decay period",
  OwnerAffinity: "Submit a guarded or unconditional owner change",
  AutomatedAffinity: "Check the captured version before scoring",
  Done: "Keep the final card and score",
};

export function step(action, before, after) {
  return steps[action] ?? null;
}
