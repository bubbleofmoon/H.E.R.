export const title = "HER installation move, rollback and cleanup";
export const colors = {
  "Authorization": "blue",
  "Rollback": "orange",
  "Quarantine": "purple",
  "Delete": "pink",
  "Stopped": "teal",
  "Move": "tan"
};

export function group(v) {
  if (["claim","consume","plan","confirm"].includes(v.pc)) return "Authorization";
  if (["removeTask","stopNew","restoreTask","restart","aside","RolledBack"].includes(v.pc)) return "Rollback";
  if (["savePlan","preserve","hash","saveMemory","saveBackup","relocate","saveMove","destinations","certify","cutover"].includes(v.pc)) return "Quarantine";
  if (["freshPlan","saveDelete","scan","remove","saveRemoval","taskCheck","unregister","saveTask"].includes(v.pc)) return "Delete";
  if (["end"].includes(v.pc)) return "Stopped";
  return "Move";
}

export function state(v) {
  return `${v.pc} · ${JSON.stringify(v)}`;
}

const steps = {
  "Claim": "Flush the go identity under the exclusive handle",
  "ClaimCrash": "Interrupt before handle deletion and retry the claim",
  "Consume": "Delete the go file and reject a spent identity",
  "ReadPlan": "Validate inventory, saved roots and command prerequisites",
  "Confirm": "Check the exact owner word and age",
  "SavePhase": "Commit the pending move phase",
  "Stage": "Stage the release layout",
  "DisableTask": "Disable the legacy task",
  "CheckIdle": "Recheck conversation idleness",
  "StopOld": "Stop old production and verify quiescence",
  "CopyTree": "Copy one protected tree",
  "CompareManifest": "Compare counts, paths, sizes and hashes",
  "Configure": "Rewrite configuration for the new layout",
  "Register": "Register the new scheduled task",
  "SetRunning": "Request running state for the new layout",
  "StartNew": "Start the installed supervisor",
  "Health": "Check the new runtime health",
  "Heartbeat": "Verify a fresh live heartbeat",
  "MoveFault": "Catch a move failure and enter rollback",
  "AfterDone": "Keep the new layout or request rollback after cutover",
  "Crash": "Interrupt at a persistent boundary",
  "RemoveTask": "Remove the new task when registration was possible",
  "StopNew": "Stop new owners or remember a stop failure",
  "RestoreTask": "Restore the saved legacy task",
  "RestartOld": "Restart the original production layout",
  "MoveAside": "Move the attempted layout aside",
  "SavePlan": "Persist planned moves and reconcile interrupted renames",
  "ArchiveCopy": "Copy a unique artifact to the archive",
  "CheckHash": "Verify the archive digest",
  "SaveHash": "Save preservation evidence",
  "Relocate": "Rename one tree into quarantine",
  "SaveMove": "Record the completed rename",
  "CheckDestinations": "Check destination presence, mappings and access",
  "Certify": "Save quarantine completion",
  "BeginDelete": "Begin a separately authorized deletion",
  "RefreshPlan": "Recheck the plan after confirmation",
  "SaveDelete": "Create the deletion journal",
  "ScanTarget": "Check every protected digest in the next target",
  "RemoveTree": "Remove the validated tree without following links",
  "SaveRemoval": "Record removal in the journal",
  "CheckTask": "Recheck the legacy task name and disabled state",
  "Unregister": "Unregister the disabled task",
  "SaveTask": "Record task removal",
  "Done": "Remain at the terminal outcome"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
