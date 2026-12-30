export const title = "HER handover, health and recovery";
export const colors = {
  "Retirement": "tan",
  "Links": "purple",
  "Interrupted": "orange",
  "Startup": "blue",
  "Rollback": "pink",
  "Complete": "teal",
  "Admission": "yellow"
};

export function group(v) {
  if (["turn","collect","ledger","retire","exit"].includes(v.pc)) return "Retirement";
  if (["create","park","publish","clean","sync"].includes(v.pc)) return "Links";
  if (["crash","repair","discard","restart"].includes(v.pc)) return "Interrupted";
  if (["start","record","threshold","judge","mark"].includes(v.pc)) return "Startup";
  if (["recover","wait","rollback","save","stop","boot","finish"].includes(v.pc)) return "Rollback";
  if (["prune","end"].includes(v.pc)) return "Complete";
  return "Admission";
}

export function state(v) {
  return `${v.pc} · ${JSON.stringify(v)}`;
}

const steps = {
  "CheckOwner": "Verify the current supervisor identity",
  "PublishHelper": "Publish the verified helper bytes",
  "ReleaseGate": "Drop the launcher restore gate",
  "SpawnHelper": "Start the fixed helper",
  "AcquireGate": "Reacquire the restore gate",
  "VerifyHandover": "Verify candidate against current authority",
  "Trial": "Run the read-only trial",
  "VerifyFallback": "Verify the independent fallback and decide whether to seed it",
  "DrainTurns": "Wait for exclusive turn admission",
  "CollectOwners": "Collect matching owners before retirement",
  "RecheckIdle": "Recheck durable idle for automatic retirement",
  "Retire": "Retire verified owners and classify partial failure",
  "WaitOld": "Check that the old supervisor exited",
  "CreateNext": "Create the pending link",
  "ParkLink": "Rename the old link to previous",
  "PublishLink": "Rename the pending link into place",
  "RemovePrevious": "Unlink the previous target name",
  "SyncLink": "Sync the directory after switching",
  "Crash": "Interrupt the helper at a link boundary",
  "Reopen": "Open a subsequent gated helper inspection",
  "RecoverPrevious": "Restore the displaced link or remove the stale previous name",
  "DiscardNext": "Discard any unpublished pending link",
  "StartupSelection": "Select the release for an independent startup",
  "StartCandidate": "Try to start the new supervisor",
  "RecordStart": "Record a start in the ten-minute window",
  "Threshold": "Defer to the judging helper or request crash recovery",
  "Judge": "Evaluate health, timeout or child exit",
  "ClearStarts": "Clear successful start history",
  "RecoveryHelper": "Verify last-good for the recovery helper",
  "WaitRequester": "Wait for the requesting process to exit",
  "Reverify": "Reverify the fallback before rollback",
  "SaveAlert": "Attempt to save a pending rollback alert",
  "StopFailed": "Stop the failed candidate",
  "StartFallback": "Attempt to start last-good",
  "FinishRollback": "Finish the matching rollback alert",
  "Prune": "Consider a directory outside the newest three",
  "Done": "Remain at the terminal outcome"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
