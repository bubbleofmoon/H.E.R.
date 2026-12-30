export const title = "Legacy trait receipts and conditional cleanup";
export const colors = {
  Preflight: "blue",
  Import: "teal",
  Cleanup: "tan",
  Restore: "purple",
  Retry: "orange",
  Finished: "yellow",
};

export function group(v) {
  if (v.phase === "finished") return "Finished";
  if (["copied", "verified", "merged"].includes(v.phase)) return "Restore";
  if (v.phase === "between") return "Retry";
  if (v.phase === "cleanup") return "Cleanup";
  return v.phase === "sql" ? "Import" : "Preflight";
}

export function state(v) {
  const fields = Object.keys(v).sort().map(key => [key, v[key]]);
  return group(v) + " " + JSON.stringify(Object.fromEntries(fields));
}

const steps = {
  SampleDocument: "Read the source document",
  CheckDocument: "Compare the live source under restore protection",
  CheckStore: "Check the selected database identity",
  CollectPlan: "Classify sampled identities against stored exclusions",
  PersistConflict: "Commit new ambiguity fingerprints",
  AgeEvidence: "Let a conflicting message leave recent history",
  EditSource: "Change the source member metadata",
  ImportTrait: "Commit a member receipt and any new memory",
  Forget: "Delete the imported memory",
  Interrupt: "Stop before SQL commit or before social publication",
  Cleanup: "Recheck and clean only unchanged source traits",
  CopyArchive: "Stage a pre-import database",
  VerifyCopy: "Check the staged byte count",
  MergeFingerprints: "Merge the live ambiguity fingerprints",
  InstallArchive: "Install the staged database",
  Retry: "Begin a fresh import attempt",
  Done: "Retain the outcome",
};

export function step(action, before, after) {
  return steps[action] ?? null;
}
