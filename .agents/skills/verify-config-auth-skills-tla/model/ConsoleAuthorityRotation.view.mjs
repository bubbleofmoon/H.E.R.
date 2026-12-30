export const title = "Console token publication and authority checks";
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
  "Classify": "Classify an administrator-only request",
  "Admit": "Admit the original explicit proof",
  "RevokeBrowsers": "Revoke browser sessions",
  "ClearDesktop": "Remove desktop grants",
  "PublishIntent": "Publish the rotation journal",
  "PublishToken": "Replace the private token file",
  "PublishConfig": "Replace the configured token mode",
  "FailConfig": "Fail before config replacement",
  "RestoreFile": "Restore the previous token file",
  "ClearIntent": "Remove the resolved journal",
  "Crash": "Stop at a rotation boundary",
  "LoseFile": "Lose the protected token during downtime",
  "Reconcile": "Compare the journal with both digests",
  "RepairConfig": "Finish publishing the proposed config",
  "BeginRestore": "Publish the restore intent",
  "RotateGeneration": "Publish a new restore generation",
  "PurgeGrants": "Remove prior desktop grants",
  "InstallToken": "Install the destination or archive token",
  "InstallConfig": "Replace the restored config",
  "FinishRestore": "Publish the restore outcome",
  "PresentAgain": "Present the pre-restore bearer to the restarted console",
  "Writer": "Check settings authority or commit Hand rejection",
  "Capture": "Capture desktop issuer and native proof",
  "Peer": "Check the installing user",
  "ReplaceIssuer": "Replace the verified console owner",
  "Issue": "Recheck the issuer and publish the second grant",
  "SelectGrant": "Check the original desktop bearer",
  "ReadPrivate": "Verify the native token file ownership and ACL",
  "Transmit": "Check the native peer or navigation destination",
  "Done": "Finish or leave access blocked"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
