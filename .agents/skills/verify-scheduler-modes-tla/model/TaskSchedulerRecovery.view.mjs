export const title = "Task claims, retained history and restart";

export const colors = {
  Scheduling: "blue",
  Admission: "purple",
  Execution: "teal",
  Recovery: "orange",
  Settlement: "tan",
  Observed: "yellow",
};

export function group(v) {
  if (["clock", "idle"].includes(v.phase)) return "Scheduling";
  if (["queued", "registered", "admitted", "refused"].includes(v.phase)) return "Admission";
  if (["running"].includes(v.phase)) return "Execution";
  if (["orphan", "unknown"].includes(v.phase)) return "Recovery";
  if (["terminal"].includes(v.phase)) return "Settlement";
  if (["observed"].includes(v.phase)) return "Observed";
  return "Scheduling";
}

export function state(v) {
  const fields = Object.keys(v).sort().map(key => [key, v[key]]);
  return v.phase + " " + JSON.stringify(Object.fromEntries(fields));
}

const steps = {
  TickFold: "Emit the first occurrence of the folded local time",
  Refresh: "Refresh the changed schedule past the old due time",
  TickNext: "Emit the next civil slot",
  Lookup: "Return the retained run or a cross-task conflict",
  Busy: "Refuse work while a runner or group survives",
  Claim: "Take the task lock and append a queued run",
  RecordMissed: "Record the uncovered slot as missed",
  Register: "Register the cancellation flag",
  Admit: "Pass admission and retain the applicable guard",
  Refuse: "Refuse the scheduled start at admission",
  MarkRunning: "Append the running event",
  Cancel: "Set the registered cancellation flag",
  Finish: "Append a terminal result under the cancellation mutex",
  Compact: "Replace history with the newest settled run",
  Release: "Finish the lock span and retire cancellation",
  Crash: "Lose the runner before terminal publication",
  GroupExit: "Observe the last group member exit",
  Recover: "Append an unknown result for the orphan",
  Done: "End the bounded observation",
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
