export const title = "Reminder approval, due claims and volatile dispatch";

export const colors = {
  Scheduling: "blue",
  Authority: "purple",
  Claimed: "orange",
  Dispatch: "teal",
  Recovery: "yellow",
  Finished: "tan",
};

export function group(v) {
  if (["idle"].includes(v.phase)) return "Scheduling";
  if (["peek", "gate"].includes(v.phase)) return "Authority";
  if (["claimed"].includes(v.phase)) return "Claimed";
  if (["ready"].includes(v.phase)) return "Dispatch";
  if (["retry", "down"].includes(v.phase)) return "Recovery";
  if (["end"].includes(v.phase)) return "Finished";
  return "Scheduling";
}

export function state(v) {
  const fields = Object.keys(v).sort().map(key => [key, v[key]]);
  return v.phase + " " + JSON.stringify(Object.fromEntries(fields));
}

const steps = {
  CreatePrivate: "Save a private one-shot reminder",
  RequestGroup: "Reserve capacity for a group approval",
  Approve: "Replace the pending request with its reminder",
  Deny: "Remove the request and record the denial",
  OwnerPause: "Give the owner control of the recurring pause",
  OwnerResume: "Resume the recurring reminder explicitly",
  RunNow: "Request an immediate run while paused",
  PublishMode: "Publish the next participation revision",
  Settle: "Apply retirement and resume eligible reminders",
  Peek: "Observe due work before taking authority",
  Withdraw: "Withdraw the conversation grant during the tick",
  CheckPolicy: "Verify the current Mimic selection under the gate",
  Skip: "Leave the occurrence for another tick",
  ClaimDue: "Save completion or advance the recurrence and record history",
  Enqueue: "Push the claimed reason into the volatile ready queue",
  Defer: "Keep a preparation retry in memory",
  Retry: "Return the retry to the ready queue",
  HandOff: "Hand the reason to the wake coordinator",
  Invalidate: "Discard volatile work on selection change",
  Crash: "Lose in-memory work while keeping the schedule",
  Restart: "Restart the scheduler from durable state",
  QuietTick: "Observe no eligible work at the end of the window",
  Done: "End the reminder observation",
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
