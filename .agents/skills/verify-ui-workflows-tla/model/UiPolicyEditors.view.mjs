export const title = "HER policy edits and read recovery";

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
  if (v.typed && v.draft === 0) return "Attention";
  if (v.phase === "force") return "Review";
  if (["refresh", "failed", "again"].includes(v.phase)) return "Recovery";
  if (v.phase === "start") return "Editing";
  if (v.phase === "done") return "Finished";
  return "Pending";
}

export function state(v) {
  const values = Object.fromEntries(Object.keys(v).sort().map(key => [key, v[key]]));
  return `${v.flow} · ${v.phase}\n${JSON.stringify(values)}`;
}

const steps = {
  Revise: "Change the stored revision in another editor",
  ChangeRoutes: "Revise the route chain during pinning",
  AssignEndpoint: "Change the active model endpoint",
  ReviseCredential: "Change the credential revision",
  RemoveScope: "Remove admission and its overrides",
  TypeLater: "Type a different draft during the save",
  StartWhitelist: "Submit the restriction first",
  WhitelistReply: "Check the prerequisite before continuing",
  BeginCheck: "Start checking the captured row",
  CheckRow: "Compare the current row with the draft baseline",
  QueueGlobal: "Queue the captured setting body",
  RunKey: "Start the write at the head of its key queue",
  EndpointReply: "Resolve the pending endpoint write",
  QueueSecret: "Check and queue the reviewed destination",
  RunSecret: "Send the frozen credential request",
  PostScoped: "Submit the conversation policy",
  PostAction: "Send the confirmed policy action",
  RequireForce: "Request a second decision after refusal",
  Apply: "Receive the conditional write result",
  Settle: "Run the editor's completion callback",
  ReadResult: "Reconcile the settings read",
  RetryRead: "Retry only the read",
  Done: "Stay at the final result",
};

export function step(action, before, after) {
  return steps[action] ?? null;
}
