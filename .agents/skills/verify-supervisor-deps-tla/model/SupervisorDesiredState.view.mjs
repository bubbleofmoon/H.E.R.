export const title = "HER supervisor decisions and restart requests";

export const colors = {
  Watchdog: "blue",
  Live: "purple",
  Console: "orange",
  Restart: "yellow",
  Finished: "teal",
};

export function group(v) {
  if (["tick","decide","next"].includes(v.phase)) return "Watchdog";
  if (["live","kill","release","health"].includes(v.phase)) return "Live";
  if (["console","probe","spawn"].includes(v.phase)) return "Console";
  if (["queue","dispatch","execute","cleanup"].includes(v.phase)) return "Restart";
  return "Finished";
}

export function state(v) {
  return v.phase + " " + JSON.stringify(Object.fromEntries(
    Object.keys(v).sort().map(key => [key, v[key]])
  ));
}

const steps = {
  "Write": "Commit a checked or unconditional administrator change",
  "Reject": "Reject a stale or unreadable expected revision",
  "Expire": "Reach the maintenance deadline",
  "Observe": "Read effective desired state",
  "Decide": "Choose the watchdog effect from the snapshot",
  "Kill": "Recheck need and identity under the desired gate",
  "Release": "Observe the live lock free",
  "StartLive": "Check desired state and spawn under the gate",
  "CheckConsole": "Read console permission without the desired gate",
  "Probe": "Confirm the console port is absent",
  "Spawn": "Launch the console after the unlocked check",
  "Advance": "Finish this tick or sample again",
  "Health": "Classify the owner heartbeat for live status",
  "Queue": "Publish a confirmed request under the social gate",
  "Claim": "Claim the task or deduplicate its retained request ID",
  "Restart": "Recheck and replace under watch, social and desired locks",
  "Clear": "Remove the request or leave it for redispatch on failure",
  "SetAside": "Rename an unreadable record before an unconditional write",
  "PublishDesired": "Publish revision one or crash with the record absent",
  "Done": "Finish the bounded observation"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
