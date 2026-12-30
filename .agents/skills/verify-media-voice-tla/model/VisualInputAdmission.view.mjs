export const title = "HER visual admission from receipt to model submission";
export const colors = {
  "Receipt": "blue",
  "Offer": "purple",
  "Preparation": "yellow",
  "Submission": "teal",
  "Finished": "tan"
};

export function group(v) {
  if (v.phase === "done") return "Finished";
  if (["capture", "grant", "publish"].includes(v.phase)) return "Receipt";
  if (["restrict", "view", "position", "partial", "take"].includes(v.phase)) return "Offer";
  if (["source", "check", "fetch"].includes(v.phase)) return "Preparation";
  return "Submission";
}

export function state(v) {
  const ordered = Object.fromEntries(Object.keys(v).sort().map(k => [k, v[k]]));
  return group(v) + " " + JSON.stringify(ordered);
}

const steps = {
  "Preflight": "Check current batch permission before reading the view",
  "Restrict": "Intersect the Wake read mask with the tool settings",
  "Revise": "Change the visual permission revision",
  "Capture": "Capture original sender permission",
  "Bind": "Bind the event and mode to its conversation",
  "Publish": "Check generation and publish the receipt",
  "Clip": "Clip the final tool projection",
  "RetryRead": "Try a complete read again",
  "Position": "Match the exact visible row and read access",
  "Take": "Consume the one-use receipt",
  "Sources": "Check original access and generation",
  "CheckGrant": "Read current permission before fetching",
  "AppendItem": "Charge and retain one original",
  "Exhausted": "Omit an item that cannot fit",
  "Trim": "Archive echo evidence and release an original",
  "Fit": "Fit the newest original on the eligible route",
  "Validate": "Recheck before submission",
  "Withdraw": "Withhold material after a revision",
  "Cancel": "Stop the attempt",
  "Submit": "Record the submitted originals",
  "RetryRoute": "Retry on a backup route",
  "Arrival": "Handle the live arrival",
  "Echo": "Filter echoes against retained and archived originals",
  "Done": "Finish the turn"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
