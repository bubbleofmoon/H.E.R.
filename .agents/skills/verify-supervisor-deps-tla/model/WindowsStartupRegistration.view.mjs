export const title = "HER Windows task and Run registration";

export const colors = {
  Scheduler: "blue",
  Desktop: "purple",
  Registry: "orange",
  Finished: "yellow",
};

export function group(v) {
  if (["install","register","inspect","compare","remove"].includes(v.phase)) return "Scheduler";
  if (["desktop","gui","cli"].includes(v.phase)) return "Desktop";
  if (["write","open"].includes(v.phase)) return "Registry";
  return "Finished";
}

export function state(v) {
  return v.phase + " " + JSON.stringify(Object.fromEntries(
    Object.keys(v).sort().map(key => [key, v[key]])
  ));
}

const steps = {
  "Define": "Build the task from the installing token and selected root",
  "Install": "Force registration under the fixed task name",
  "Compare": "Compare exported task semantics and resolved SIDs",
  "Interrupted": "Lose the independent scheduler readback",
  "Remove": "Delete the named task without checking its owner",
  "Prepare": "Require registration for installed desktop startup",
  "Gui": "Check the current GUI release image",
  "Cli": "Check the companion CLI release image",
  "WriteRun": "Set the current user's desktop Run value",
  "FailRun": "Propagate a registry write failure",
  "Open": "Enter the desktop event loop",
  "Readback": "Read the registered XML independently of installation",
  "RejectTask": "Return a scheduler installation failure",
  "Done": "Finish registration or inspection"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
