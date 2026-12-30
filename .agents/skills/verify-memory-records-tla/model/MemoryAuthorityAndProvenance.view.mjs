export const title = "Memory authority and message provenance";
export const colors = {
  Admission: "blue",
  Prepared: "purple",
  Forgotten: "tan",
  Corrected: "teal",
  Finished: "yellow",
};

export function group(v) {
  if (v.allForgotten) return "Forgotten";
  if (v.successor === 2) return "Corrected";
  if (v.phase === "prepared") return "Prepared";
  return v.phase === "idle" ? "Admission" : "Finished";
}

export function state(v) {
  const fields = Object.keys(v).sort().map(key => [key, v[key]]);
  return group(v) + " " + JSON.stringify(Object.fromEntries(fields));
}

const steps = {
  GrantAccess: "Grant B access to A",
  Withdraw: "Withdraw the grant",
  ChangeLearning: "Disable learning or re-enable with a new revision",
  Archive: "Archive the original row",
  PrepareReader: "Authorize a session search or forget request",
  ReaderTransaction: "Check visibility and read or delete in one transaction",
  AuthorizeWrite: "Check the token, learning permission and message evidence",
  WriteNote: "Upsert the note using its admitted authority",
  Correct: "Validate the predecessor and commit or refuse the correction",
  Done: "Keep the final result",
};

export function step(action, before, after) {
  return steps[action] ?? null;
}
