export const title = "HER route submission, retries and late observations";

export const colors = {
  Admission: "blue",
  Provider: "purple",
  Choice: "orange",
  Persistence: "yellow",
  Done: "tan",
};

export function group(v) {
  if (["start","route","binding","cancel","clock"].includes(v.phase)) return "Admission";
  if (["send","receive","seal"].includes(v.phase)) return "Provider";
  if (["decide","transition","advance"].includes(v.phase)) return "Choice";
  if (["health","quota","clear","complete"].includes(v.phase)) return "Persistence";
  return "Done";
}

export function state(v) {
  return [v.phase, ...Object.keys(v).sort().filter(k => k !== "phase")
    .map(k => k + "=" + JSON.stringify(v[k]))].join("\n");
}

const steps = {
  "Intervene": "Edit a route, rotate the account, cancel or expire",
  "Start": "Check the remaining walk budget",
  "CheckRoute": "Match the live route and capacity",
  "CheckBinding": "Compare the live endpoint and key",
  "CheckCancellation": "Read the cancellation signal",
  "CheckDeadline": "Read the deadline clock",
  "Submit": "Hand the request to the provider",
  "Receive": "Classify the provider outcome",
  "PreventReplay": "Seal a dropped hosted search against replay",
  "Decide": "Choose retry, failover or stop",
  "Transition": "Check the transition and defer a bare quota hint",
  "RecordQuota": "Commit a throttle under the pool gate",
  "NewFailure": "Commit a newer route failure",
  "NewQuota": "Commit a newer pool throttle",
  "ObserveHealth": "Apply the outcome under the health gate",
  "ClearPool": "Remove the answered pool entry",
  "Advance": "Retry in place or remember the next route",
  "Complete": "Reset spent failovers and retain the sticky route",
  "Done": "Remain at the terminal state"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
