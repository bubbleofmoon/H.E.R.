export const title = "HER install trust and immutable release directories";
export const colors = {
  "Discovery": "blue",
  "Gates": "tan",
  "Verification": "purple",
  "Approval": "yellow",
  "Finished": "teal",
  "Publication": "orange"
};

export function group(v) {
  if (["feed","approve","select","claim","lookup"].includes(v.pc)) return "Discovery";
  if (["restore","lock","recover","empty","authority"].includes(v.pc)) return "Gates";
  if (["retry","fetch","create","write"].includes(v.pc)) return "Verification";
  if (["poll","fence"].includes(v.pc)) return "Approval";
  if (["end"].includes(v.pc)) return "Finished";
  return "Publication";
}

export function state(v) {
  return `${v.pc} · ${JSON.stringify(v)}`;
}

const steps = {
  "Discover": "Admit the newest eligible signed feed entry or refuse",
  "Approve": "Save the displayed tag and asset URLs",
  "SelectInstaller": "Schedule a CLI or manual installer",
  "Claim": "Recheck pending manual approval",
  "Lookup": "Inspect the installed tag before download",
  "RetryInstalled": "Reverify the occupied release under the restore gate",
  "TakeRestore": "Acquire the update and restore gate",
  "TakeInstall": "Acquire the release directory gate",
  "RecoverStage": "Remove abandoned private staging",
  "CheckEmpty": "Refuse an occupied tag",
  "ReadAuthority": "Resolve the selected or recovered trust floor",
  "FetchList": "Authenticate the fetched manifest and tag",
  "CreateStage": "Create a private staging directory",
  "WriteFile": "Write and sync one validated file",
  "BadImage": "Reject an image checksum mismatch",
  "Recheck": "Check the final directory again",
  "SyncStage": "Sync the staging directory",
  "Rename": "Publish the entire directory by rename",
  "SyncParent": "Sync the releases directory",
  "Interrupt": "Crash and release the installer handles",
  "ReleaseLocks": "Leave the installer and drop temporary files",
  "Poll": "Publish a poll result before the final gate",
  "HandoverFence": "Consume pending consent under the restore and release gates",
  "Done": "Remain at the terminal outcome"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
