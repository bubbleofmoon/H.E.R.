export const title = "HER pinned dependency supervision";

export const colors = {
  Preparation: "blue",
  Health: "purple",
  Launch: "orange",
  Persistence: "yellow",
  Finished: "teal",
};

export function group(v) {
  if (["prepare","backoff","holder"].includes(v.phase)) return "Preparation";
  if (["probe","refusal","stop"].includes(v.phase)) return "Health";
  if (["ensure","scan","gate","spawn"].includes(v.phase)) return "Launch";
  if (["failed","save","restore","gone"].includes(v.phase)) return "Persistence";
  return "Finished";
}

export function state(v) {
  return v.phase + " " + JSON.stringify(Object.fromEntries(
    Object.keys(v).sort().map(key => [key, v[key]])
  ));
}

const steps = {
  "Prepare": "Validate the pin and run the required relay protection sweep",
  "Backoff": "Block launch while the restart deadline is outstanding",
  "Change": "Change desired revision or change configuration outside this pass",
  "Holder": "Inspect the listener and adopt only a matching process",
  "Probe": "Classify ready, failed or inconclusive health evidence",
  "Stop": "Recheck identity and require TCP refusal under the desired gate",
  "Scan": "Look for matching processes including non-listeners",
  "Gate": "Recheck desired state and listener under the launch transition lock",
  "Spawn": "Attempt the configured child spawn",
  "Fail": "Compute the next restart deadline in memory",
  "Checkpoint": "Atomically publish the backoff snapshot",
  "Crash": "Lose volatile timers before or after the checkpoint",
  "Restore": "Rebase persisted time and clear transient probe counts",
  "Gone": "Rediscover the dead recorded instance after restart",
  "Ensure": "Recheck the listener before scanning for matching processes",
  "Refusal": "Persist the relay threshold observation before hang recovery",
  "Done": "End the pass"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
