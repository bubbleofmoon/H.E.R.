export const title = "Slang learning and interrupted publication";
export const colors = {
  Queue: "blue",
  Extraction: "tan",
  Commit: "teal",
  Recovery: "purple",
  Finished: "yellow",
};

export function group(v) {
  if (v.phase === "finished") return "Finished";
  if (["loaded", "checked"].includes(v.recovery)) return "Recovery";
  if (["reserve", "ready", "release"].includes(v.phase)) return "Queue";
  return ["stage", "publish", "mark"].includes(v.phase) ? "Commit" : "Extraction";
}

export function state(v) {
  const fields = Object.keys(v).sort().map(key => [key, v[key]]);
  return group(v) + " " + JSON.stringify(Object.fromEntries(fields));
}

const steps = {
  Reserve: "Offer a manual or automatic ticket under the queue gate",
  StartJob: "Prune abandoned markers and lock the FIFO head",
  InspectPending: "Read the pending batch under the window lock",
  Snapshot: "Capture the requested input window",
  CheckSignature: "Check the persisted consumption signature",
  CheckBackoff: "Read refusal state for automatic extraction",
  DecideBackoff: "Skip blocked work or continue to extraction",
  ModelReply: "Receive an extraction result",
  RepairReply: "Try once to repair malformed output",
  RecordRefusal: "Save a refusal for this signature",
  Preview: "Read entries and sample the library hash",
  Stage: "Persist pending upserts with their input",
  ConsoleEdit: "Confirm, reject or delete an entry",
  TriggerRead: "Read pending work from a concurrent trigger",
  ReconcileStore: "Compare the hash and replay matching upserts",
  Publish: "Upsert the learner result under the store lock",
  ReconcileWindows: "Consume the reconciled batch",
  MarkConsumed: "Record the signature and remove captured messages",
  Crash: "Lose the worker and release its OS locks",
  ReleaseJob: "Remove the finished ticket",
  Done: "Keep the final queue and library",
};

export function step(action, before, after) {
  return steps[action] ?? null;
}
