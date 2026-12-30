export const title = "HER administrative confirmations and retained turns";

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
  if (v.dispatch.session === 2) return "Attention";
  if (v.phase === "review") return "Review";
  if (["error", "poll", "settled"].includes(v.phase)) return "Recovery";
  if (["direct", "list"].includes(v.family)) return "Inspection";
  if (v.phase === "done") return "Finished";
  return "Pending";
}

export function state(v) {
  const values = Object.fromEntries(Object.keys(v).sort().map(key => [key, v[key]]));
  return `${v.family} · ${v.phase}\n${JSON.stringify(values)}`;
}

const steps = {
  Rotate: "Rotate the browser session",
  Dismiss: "Clear the session and dismiss the dialog",
  ReplaceTarget: "Change the visible target",
  StartPreview: "Request an archive preview",
  ChangeScope: "Change restore scope and invalidate preview",
  PreviewReply: "Check the preview generation",
  ReviewRestore: "Review the archive, scope and confirmation",
  RejectPreview: "Block a stale restore confirmation",
  ConfirmUpdate: "Approve checking the live update policy",
  ChangePolicy: "Change update policy or pending approval",
  ReadPolicy: "Check update eligibility",
  Submit: "Dispatch the selected administrative action",
  Skip: "Decline an unavailable schedule action",
  Reply: "Interpret the receipt",
  RefreshQueue: "Read pending items after settlement",
  DropRead: "Ignore a detached inspector response",
  ListReply: "Validate the conversation page and cursor",
  Older: "Read older turns using the returned cursor",
  OpenTimeline: "Inspect the selected retained turn",
  TimelineReply: "Validate the echoed target and event positions",
  Poll: "Poll the live turn once",
  Retry: "Retry from the last retained event",
  Done: "Stay at the final result",
};

export function step(action, before, after) {
  return steps[action] ?? null;
}
