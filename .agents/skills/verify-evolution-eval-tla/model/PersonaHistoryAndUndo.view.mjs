export const title = "Persona history, assignments and Undo";
export const colors = {
  "Library": "blue",
  "Undo": "purple",
  "Assignment": "orange",
  "Damaged": "pink"
};

export function group(v) {
  if (v.damage !== "none") return "Damaged";
  if (v.undo !== "accepted") return "Undo";
  return v.switch === "ready" ? "Library" : "Assignment";
}

export function state(v) {
  return group(v) + " " + JSON.stringify(Object.fromEntries(Object.entries(v).sort(([a], [b]) => a.localeCompare(b))));
}

const steps = {
  EditDamaged: "Attempt an ordinary edit of an unreadable store or malformed entry",
  Create: "Create a second persona with an unapproved version",
  Approve: "Approve the second persona after name and budget checks",
  AppendDraft: "Append a draft and prune inside one library replacement",
  Select: "Select an approved version, invalidating even the same activation",
  Reject: "Reject an independent pending row and append its outcome",
  ReserveUndo: "Check the reviewed application, predecessor and accepted ledger under the writer",
  Replace: "Restore the predecessor and write the undo receipt together",
  Commit: "Record the verified reversal and ledger",
  Restart: "Lose the writer while retaining the reservation and library",
  SyncUndo: "Confirm library durability under a fresh writer",
  Reconcile: "Verify the undo claim and reconcile the actual receipt",
  Retry: "Return the completed reversal without another selection",
  Assign: "Publish the default or conversation assignment under the writer",
  StopAfterSwitch: "Restart before the separate social update",
  ClearDrops: "Clear stale exclusions under the separate social gate",
  UndoWords: "Reverse a logged addition while the word remains present",
  RestoreWords: "Undo the removal using word membership without a generation check",
  ReadWords: "Read the social exclusions for the wake view",
  ReadNames: "Read approved names for the previously sampled words",
  Done: "Stay at the end of this run",
};

export function step(action, before, after) {
  return steps[action] ?? null;
}
