export const title = "HER schedule timing and backup retries";

export const colors = {
  Editing: "blue",
  Review: "yellow",
  Pending: "purple",
  Recovery: "orange",
  Inspection: "tan",
  Attention: "pink",
  Finished: "teal",
};

export function group(v) {
  if (v.phase === "review") return "Review";
  if (["read", "refresh", "retry"].includes(v.phase)) return "Recovery";
  if (v.phase === "ready" && v.peer === "ready") return "Editing";
  if (v.phase === "done") return "Finished";
  return "Pending";
}

export function state(v) {
  const values = Object.fromEntries(Object.keys(v).sort().map(key => [key, v[key]]));
  return `${v.kind} · ${v.phase}\n${JSON.stringify(values)}`;
}

const steps = {
  PeerStart: "Start the other editor's digest save",
  PeerReply: "Receive the digest result and start reading",
  PeerRead: "Refresh the digest and release the writer",
  PeerEdit: "Type a new digest time",
  ChangeMinute: "Change the check minute in another client",
  DelayedRead: "Deliver an older settings read",
  SessionChanged: "Dismiss a review from the old session",
  OpenReview: "Show the captured triple for review",
  Retire: "Retire the proposal while review is open",
  CancelStale: "Reject a stale confirmation",
  Submit: "Send the conditional timing request",
  ContinueBackup: "Edit the same backup draft again",
  Reply: "Receive a timing result and start readback",
  Readback: "Check all three values and release the writer",
  FinishView: "Finish refreshing the editor",
  RetryPolicy: "Retry the remaining backup policy",
  PolicyReply: "Receive the policy result",
  Done: "Stay at the final result",
};

export function step(action, before, after) {
  return steps[action] ?? null;
}
