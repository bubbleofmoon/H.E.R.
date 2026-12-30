export const title = "Settings writers and schedule conflicts";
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
  "EarlyRead": "Let the second writer read before the first commits",
  "Snapshot": "Read a current or earlier edit snapshot",
  "Busy": "Time out waiting for the writer gate",
  "Acquire": "Acquire the gate and check the proposed schedule",
  "Reject": "Refuse a stale edit or skip unchanged bytes",
  "Edit": "Commit changed values and audit rows",
  "Abort": "Roll back a failed transaction",
  "Advance": "Release the gate to the next request",
  "ChooseEntry": "Select an audit ID for undo",
  "RefuseUndo": "Refuse missing, stale or conflicting history",
  "Undo": "Commit the prior value and undo audit",
  "Done": "Finish both writers and undo"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
