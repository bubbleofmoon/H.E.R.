export const title = "Playbook approvals, activation and rollback";
export const colors = {
  "Bootstrap": "tan",
  "Digest": "teal",
  "Settings": "purple"
};

export function group(v) {
  if (v.boot !== "done") return "Bootstrap";
  return v.kind === "digest" ? "Digest" : "Settings";
}

export function state(v) {
  return group(v) + " " + JSON.stringify(Object.fromEntries(Object.entries(v).sort(([a], [b]) => a.localeCompare(b))));
}

const steps = {
  Import: "Commit the retained proposal and migration marker together",
  Interrupt: "Restart before renaming the legacy file",
  SkipImport: "Find the committed marker on restart",
  Rename: "Rename the imported file",
  Evaluate: "Evaluate supplied text with or without the optional critic",
  Propose: "Insert a pending or rejected proposal in the evolution transaction",
  Refuse: "Audit a forbidden target or blocked real evaluation",
  ReadApproval: "Read a pending proposal and enforce the editable tier",
  Recheck: "Pass the approval time Layer 1 and leakage checks",
  Reject: "Reject a still pending proposal in its ledger transaction",
  ApproveDigest: "Commit the Digest override, proposal and ledger",
  WriteSetting: "Apply the prompt under configuration authority before ledger commit",
  RecordSetting: "Commit approval if the row is still pending",
  ReadRollback: "Read an approved proposal by ID",
  RollbackDigest: "Restore only a matching Digest owner and record the reversal",
  RollbackSetting: "Write the saved previous text without a revision comparison",
  RecordRollback: "Commit the setting reversal in evolution storage",
  Lost: "Stop after a split write or lose the pending status race",
  FailStore: "Fail the evolution transaction and schedule best effort repair",
  Compensate: "Reapply saved text on a fresh configuration write",
  Done: "Stay at the end of this run",
};

export function step(action, before, after) {
  return steps[action] ?? null;
}
