export const title = "HER dependency publication and recovery";

export const colors = {
  Selection: "blue",
  Package: "purple",
  Install: "orange",
  Recovery: "yellow",
  Result: "teal",
  Finished: "tan",
};

export function group(v) {
  if (["select","begin","validate"].includes(v.phase)) return "Selection";
  if (["archive","digest","inspect","stageAcl","publish","prepare","binary","manifest","move","place"].includes(v.phase)) return "Package";
  if (["retire","stop","copy","restrict","pinning","pin","pending","starting","start","judging","ready","health"].includes(v.phase)) return "Install";
  if (["recover","liveCheck","why","undo","kill","restoring","reverse","restarting","resume"].includes(v.phase)) return "Recovery";
  if (["success","failure","reconcile","selectPass","racing"].includes(v.phase)) return "Result";
  return "Finished";
}

export function state(v) {
  return v.phase + " " + JSON.stringify(Object.fromEntries(
    Object.keys(v).sort().map(key => [key, v[key]])
  ));
}

const steps = {
  "Snapshot": "Read old configuration before a CLI upgrade takes the launch gate",
  "Approve": "Accept or reject the displayed feed candidate under both gates",
  "Local": "Check the operator's local archive before taking locks",
  "Begin": "Record staging and the previous configuration before installation",
  "Voice": "Select the voice folder version and supplied executable",
  "CopyBinary": "Copy the caller-supplied helper without checking its version",
  "Acquire": "Fetch or copy archive bytes into staging",
  "Digest": "Independently verify the archive digest",
  "Inspect": "Check the extracted entry and detect a bundled interpreter",
  "Manifest": "Write the staged voice manifest",
  "Move": "Move an existing voice version to its backup name",
  "Place": "Publish the voice directory in a separate move",
  "Publish": "Rename the restricted SnowLuma stage to its new version",
  "Retiring": "Checkpoint the prepared candidate and retirement intent",
  "Stop": "Retire the old verified instance with expected desired state",
  "Copy": "Copy the last mutable tree after stopping the old instance",
  "Restrict": "Protect the copied tree",
  "Pinning": "Checkpoint intent to replace the pin",
  "Pin": "Swap dependency paths in one configuration write",
  "Pending": "Publish pending dependency state",
  "Starting": "Checkpoint startup intent",
  "Start": "Launch or adopt the new dependency",
  "Judging": "Checkpoint the candidate identity",
  "Health": "Require the shared health verdict after readiness",
  "Undo": "Checkpoint candidate retirement",
  "Kill": "Stop the verified candidate without an expected revision",
  "Restoring": "Record intent to restore the previous pin",
  "Reverse": "Reverse a matching candidate pin under the social gate",
  "Restarting": "Checkpoint old dependency restart",
  "Resume": "Resume the restored dependency or defer recovery",
  "Finish": "Save the result and clear the completed transaction",
  "Crash": "Interrupt publication or rollback and lose volatile health evidence",
  "Recover": "Choose recovery from the durable checkpoint and surviving candidate",
  "Race": "Continue the previously admitted pass after the CLI releases its gate",
  "Reconcile": "Skip unfinished work or reconcile the previously loaded pin",
  "Validate": "Revalidate the captured pin, directory and applicable feed policy",
  "StageAcl": "Check staging protection before rename",
  "Prepare": "Verify the installed program, script and working directory",
  "RecordReason": "Persist failure before rollback",
  "Survivor": "Check candidate pin, desired revision and surviving process",
  "Ready": "Publish listener readiness before shared health verification",
  "SelectPass": "Apply the worker's blocked dependency decision",
  "Ordinary": "Launch from the admitted pass with an empty listener and process scan",
  "Done": "End this publication attempt"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
