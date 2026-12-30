export const title = "HER destination checks, transfer budgets and HTTP framing";

export const colors = {
  Policy: "blue",
  Connection: "purple",
  Redirect: "orange",
  Body: "yellow",
  Done: "tan",
};

export function group(v) {
  if (["syntax","resolve"].includes(v.phase)) return "Policy";
  if (["connect","head"].includes(v.phase)) return "Connection";
  if (["redirect"].includes(v.phase)) return "Redirect";
  if (["body","finish"].includes(v.phase)) return "Body";
  return "Done";
}

export function state(v) {
  return [v.phase, ...Object.keys(v).sort().filter(k => k !== "phase")
    .map(k => k + "=" + JSON.stringify(v[k]))].join("\n");
}

const steps = {
  "Tick": "Advance the shared clock",
  "Syntax": "Validate the URL and begin a hop",
  "Resolve": "Classify every destination and choose a pin",
  "Connect": "Use the selected address and endpoint headers",
  "Redirect": "Decide whether to follow the redirect",
  "JoinLocation": "Resolve the new URL against the current URL",
  "ReadHead": "Check header framing at the separator",
  "ReadChunk": "Account for decoded bytes and chunk framing",
  "FinishBody": "Check the final body and trailer limits",
  "Done": "Remain at the terminal state"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
