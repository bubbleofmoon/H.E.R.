export const title = "HER search permission, key rotation and observed usage";

export const colors = {
  Admission: "blue",
  Authorization: "purple",
  Rotation: "orange",
  Provider: "yellow",
  Evidence: "teal",
  Done: "tan",
};

export function group(v) {
  if (["menu","destination","query"].includes(v.phase)) return "Admission";
  if (["book","gate","withdraw"].includes(v.phase)) return "Authorization";
  if (["snapshot","keys","cool","rotate"].includes(v.phase)) return "Rotation";
  if (["send","wait"].includes(v.phase)) return "Provider";
  if (["progress","report","persist"].includes(v.phase)) return "Evidence";
  return "Done";
}

export function state(v) {
  return [v.phase, ...Object.keys(v).sort().filter(k => k !== "phase")
    .map(k => k + "=" + JSON.stringify(v[k]))].join("\n");
}

const steps = {
  "EditPolicy": "Revoke search or change the selected route",
  "Menu": "Intersect the captured menu and current permission",
  "PrepareDestination": "Compare the managed endpoint and credential",
  "CheckQuery": "Check the query and its normalized forms",
  "BookSubmission": "Record provisional search usage",
  "ReadSecrets": "Read one credential snapshot",
  "RotatePool": "Replace the stored key pool",
  "NewCooldown": "Cool the first key under the new revision",
  "SelectKeys": "Prune cooldowns and choose available keys",
  "Recheck": "Verify the exact grant and query again",
  "Withdraw": "Withdraw the provisional usage record",
  "Send": "Hand the request to the provider",
  "ProviderEvent": "Observe the delayed provider outcome",
  "RecordCooldown": "Commit a cooldown for the rejected key",
  "NextKey": "Try the second key from the saved list",
  "RecordObservation": "Commit hosted completion evidence",
  "Classify": "Classify search activity and possible charge",
  "Persist": "Commit the report and uncertainty marker",
  "Done": "Remain at the terminal state"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
