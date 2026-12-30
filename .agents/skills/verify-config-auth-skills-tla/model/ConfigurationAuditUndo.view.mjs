export const title = "Configuration edits and audit reversal";
export const colors = { Start: "blue", Work: "orange", Recovery: "purple", Refused: "pink", Complete: "teal" };

export function group(v) {
  if (["failed", "denied", "blocked", "crashed"].includes(v.phase)) return "Refused";
  if (["done", "committed", "success"].includes(v.phase)) return "Complete";
  if (/^(repair|rollback|recover|compensate)/i.test(v.phase)) return "Recovery";
  return v.phase === "start" ? "Start" : "Work";
}

export function state(v) {
  const facts = Object.keys(v).sort().map(key => [key, v[key]]);
  return v.phase + "\n" + JSON.stringify(facts);
}

const steps = {
  "OtherEditor": "Commit another editor's change under the gate",
  "Validate": "Validate allowed backup paths and JSON",
  "Snapshot": "Check target digests and preview policy revisions",
  "WriteConfig": "Replace config while retaining registry members",
  "WriteRole": "Attempt the role map replacement",
  "ApplyPolicy": "Validate and commit the policy receipt",
  "PolicyError": "Fail the policy transaction",
  "ProbeStore": "Check whether compensation is safe",
  "RollbackRole": "Try restoring the role snapshot",
  "RollbackConfig": "Try restoring the config snapshot",
  "PageStore": "Commit the page settings in SQLite",
  "PageFile": "Publish the page file or report partial failure",
  "Interrupt": "Stop before the next durable step",
  "Reply": "Return the publication or cleanup result",
  "Audit": "Store a redacted configuration backup",
  "Done": "End the request"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
