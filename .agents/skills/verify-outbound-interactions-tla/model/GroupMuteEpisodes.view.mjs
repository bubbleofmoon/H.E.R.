export const title = "HER group restrictions and notice claims";

export const colors = {
  "Refresh": "blue",
  "Claim": "purple",
  "Muted": "orange",
  "Clear": "teal"
};

export function group(v) {
  if (Number(v.seen) < 2) return "Refresh";
  if (Number(v.failed) || v.sending.length) return "Claim";
  return v.whole || v.personal === "unknown" || (v.personal === "timed" && !v.late) ? "Muted" : "Clear";
}

export function state(v) {
  const fields = Object.keys(v).sort().map(key => [key, v[key]]);
  return group(v) + " " + JSON.stringify(Object.fromEntries(fields));
}

const steps = {
  "StartQuery": "Read the sequence before gateway queries",
  "Observe": "Apply a self notice, refusal or group invalidation",
  "Refresh": "Apply parsed answers only at the observed sequence",
  "Expire": "Reach the known personal deadline",
  "Notify": "Try to queue a claimed owner notice",
  "ClearClaim": "Undo the failed claim if its episode still owns it",
  "Flush": "Reclaim a deferred active notice under the gate",
  "ResetConversation": "Reset social state independently",
  "Restart": "Lose volatile notice work and in-flight queries",
  "Done": "Finish the episode sample"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
