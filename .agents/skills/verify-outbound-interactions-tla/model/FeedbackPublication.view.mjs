export const title = "HER feedback publication and storage retries";

export const colors = {
  "Waiting": "blue",
  "Admission": "yellow",
  "Storage": "teal",
  "Complete": "purple"
};

export function group(v) {
  if (v.stage === "free") return v.finished.length === 3 ? "Complete" : "Waiting";
  return ["auth", "charge"].includes(v.stage) ? "Admission" : "Storage";
}

export function state(v) {
  const fields = Object.keys(v).sort().map(key => [key, v[key]]);
  return group(v) + " " + JSON.stringify(Object.fromEntries(fields));
}

const steps = {
  "Acquire": "Take both feedback locks for one attempt",
  "Revoke": "Withdraw agent authority outside its guard",
  "Authorize": "Check current authority or accept the console path",
  "RateCheck": "Charge the first admission only",
  "ReadLocked": "Read the list and quarantine damaged bytes",
  "StorageFailure": "Drop guards after a transient storage error",
  "Publish": "Replace the file with the append or clear result",
  "CheckTarget": "Check the published target and release the locks",
  "Notify": "Queue the owner error notice",
  "Done": "All requests finished"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
