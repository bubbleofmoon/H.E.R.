export const title = "Participation mode publication and inbox replay";

export const colors = {
  Selection: "blue",
  Retirement: "purple",
  Replacement: "orange",
  Inbox: "yellow",
  Settlement: "teal",
  Replay: "pink",
  Finished: "tan",
};

export function group(v) {
  if (["request", "prepare", "rotate", "stage"].includes(v.phase)) return "Selection";
  if (["revoke", "reserve", "social"].includes(v.phase)) return "Retirement";
  if (["temp", "replace", "sync", "read", "retry", "reread"].includes(v.phase)) return "Replacement";
  if (["commit", "rollback"].includes(v.phase)) return "Inbox";
  if (["affinity", "settle", "complete", "repair"].includes(v.phase)) return "Settlement";
  if (["adopt", "reconnect", "validate", "dispatch"].includes(v.phase)) return "Replay";
  if (["end"].includes(v.phase)) return "Finished";
  return "Selection";
}

export function state(v) {
  const fields = Object.keys(v).sort().map(key => [key, v[key]]);
  return v.phase + " " + JSON.stringify(Object.fromEntries(fields));
}

const steps = {
  Select: "Compare the optional selection and prepare the requested file",
  Prepare: "Prepare the affected affinity scopes",
  Rotate: "Rotate tokens in the proposed social document",
  Stage: "Stage the mode file under transport authority",
  Revoke: "Mark withdrawn scopes as revoking",
  Reserve: "Mark live receipts handled inside the open transaction",
  WriteSocial: "Replace the social document with rotated tokens",
  NotReplaced: "Stop before replacing the mode file",
  CheckTemp: "Validate the target and reread staged bytes",
  Rename: "Install the mode file independently of SQLite",
  SyncParent: "Observe the directory sync result",
  ReadInstalled: "Check the installed bytes after replacement",
  RetrySync: "Retry the failed directory sync",
  ReadAgain: "Verify the installed bytes again after retry",
  CommitInbox: "Observe the separate inbox commit result",
  RollbackInbox: "Roll back provisional receipt retirement",
  Affinity: "Settle affinity from file publication evidence",
  Settle: "Attempt reminder settlement under the interaction lock",
  ReturnToMimic: "Begin a return to Mimic with the last retirement marker",
  Crash: "Lose volatile stamps and abort any open inbox transaction",
  Finish: "Release the interaction lock after publication",
  Repair: "Repair reminders from the current mode file",
  Adopt: "Adopt the new selection and discard obsolete driver state",
  Reconnect: "Read eligible receipts and recover their queue stamps",
  Validate: "Recheck admission and the pending receipt",
  Dispatch: "Pass the eligible row to the selected handler",
  Done: "End the publication observation",
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
