export const title = "Settings startup and required stores";
export const colors = { Start: "blue", Work: "orange", Recovery: "purple", Refused: "pink", Complete: "teal" };

export function group(v) {
  if (["failed", "denied", "blocked", "crashed"].includes(v.phase)) return "Refused";
  if (["done", "committed", "success"].includes(v.phase)) return "Complete";
  if (/^(repair|rollback|recover|compensate)/i.test(v.phase)) return "Recovery";
  return v.phase === "start" ? "Start" : "Work";
}

export function state(v) {
  const facts = Object.keys(v).sort().map(key => [key, v[key]]);
  return v.phase + "\n" + JSON.stringify(facts);
}

const steps = {
  "Probe": "Check whether migration is needed",
  "Replan": "Rebuild the plan under the config gate",
  "OpenWriter": "Create schema one if fresh",
  "Prepare": "Stage seed rows and identify removable members",
  "Preserve": "Publish or reuse the private original",
  "Verify": "Verify the protected copy byte for byte",
  "CommitRows": "Commit eligible settings and the digest",
  "Strip": "Replace the bootstrap document",
  "MarkRequired": "Commit legacy policy requirements",
  "RegisterPolicy": "Register a random binding in SQLite",
  "BindPolicy": "Publish the policy binding file",
  "Interrupt": "Stop the startup process",
  "Finish": "Release the configuration gate",
  "NextStartup": "Start the second caller or resume its wait",
  "LoseStore": "Remove or substitute the bound database",
  "Inspect": "Check a read-only overlay snapshot",
  "Done": "Finish both startup attempts"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
