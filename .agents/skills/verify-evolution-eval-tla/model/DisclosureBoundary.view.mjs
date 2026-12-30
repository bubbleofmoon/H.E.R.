export const title = "Credential binding, projection and capture";
export const colors = {
  "Credentials": "blue",
  "Model": "purple",
  "Capture": "orange",
  "Diagnostic": "teal"
};

export function group(v) {
  if (v.lane === "model") return "Model";
  if (v.lane === "capture") return "Capture";
  return v.diagnostic === "new" ? "Credentials" : "Diagnostic";
}

export function state(v) {
  return group(v) + " " + JSON.stringify(Object.fromEntries(Object.entries(v).sort(([a], [b]) => a.localeCompare(b))));
}

const steps = {
  Inspect: "Read the effective endpoint before preparing a credential",
  Redirect: "Commit a competing endpoint change",
  Rotate: "Commit the credential and both generations of scrub material",
  ProjectHistory: "Mask current values and retired hashes on original route coordinates",
  MaskFull: "Redact full structured values and decoded log text before clipping",
  AppendReason: "Append the sanitized and clipped reason as a collapse template",
  Repeat: "Count a repeated event without writing another line",
  Flush: "Write a repeat summary from the original template",
  Compact: "Replace the log with a whole parseable tail",
  CheckPolicy: "Load a checked blacklist snapshot",
  Ranges: "Collect shape matches before known token ranges",
  Replace: "Keep a match if the marker would expose a new denied edge",
  Remask: "Mask remaining whole tokens in the model projection",
  Arm: "Create a single route arming with an expiry",
  Offer: "Offer a request snapshot with the submission clock",
  Expire: "Advance past the configured lifetime",
  Precheck: "Check route and sampled time before renaming",
  Claim: "Win the atomic rename after the route precheck",
  Judge: "Read the claimed file and compare the sampled offer time",
  Disarm: "Remove the claim before the writer completes",
  CreateFile: "Create a private request file or an oversize count",
  CheckClaim: "Check that the claim still exists after creation",
  Release: "Remove the claim after a write or expired offer",
  RemoveStray: "Remove the file when the writer finds the claim gone",
  Sweep: "Project only counts and structural paths for diagnostics",
  Delete: "Remove the swept private file",
  Done: "Stay at the end of this run",
};

export function step(action, before, after) {
  return steps[action] ?? null;
}
