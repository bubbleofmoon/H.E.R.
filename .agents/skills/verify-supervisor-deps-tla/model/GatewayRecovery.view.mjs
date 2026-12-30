export const title = "HER gateway readiness, healing and login episodes";

export const colors = {
  Connection: "blue",
  Status: "purple",
  Healing: "orange",
  Recovery: "yellow",
  Login: "teal",
  Finished: "tan",
};

export function group(v) {
  if (["connect","watch","down"].includes(v.phase)) return "Connection";
  if (["reply","snapshot","publish","read"].includes(v.phase)) return "Status";
  if (["discover","plan","commit","mirror"].includes(v.phase)) return "Healing";
  if (["repair","load"].includes(v.phase)) return "Recovery";
  if (["episode","probe"].includes(v.phase)) return "Login";
  return "Finished";
}

export function state(v) {
  return v.phase + " " + JSON.stringify(Object.fromEntries(
    Object.keys(v).sort().map(key => [key, v[key]])
  ));
}

const steps = {
  "Connect": "Reset login and online evidence on connection",
  "Login": "Record the login reply for this socket",
  "Frame": "Accept a heartbeat with optional online and good fields",
  "Silence": "Let the last observed packet age past the warning threshold",
  "Poll": "Start a blocking status request with a captured configuration",
  "Disconnect": "Disconnect while the HTTP result is outstanding",
  "Reply": "Apply a status reply without a connection generation check",
  "Publish": "Write the live owner's readiness snapshot",
  "Read": "Check snapshot PID and timestamp before display",
  "Discover": "Probe a SnowLuma account endpoint",
  "Reconfigure": "Select OneBot before the healing writer acquires its gates",
  "Commit": "Commit the planned endpoint in settings without a kind recheck",
  "Mirror": "Write the JSON mirror or log the failure",
  "Crash": "Restart after settings commit before JSON publication",
  "Repair": "Reconcile the mirror only for SnowLuma and report failure",
  "Load": "Load authoritative settings at startup or after healing",
  "Episode": "Save an observation against an active undelivered login episode",
  "Snapshot": "Capture readiness while holding the health mutex",
  "Plan": "Plan the discovered HTTP URL under the follow setting",
  "LoginProbe": "Classify process and status evidence before taking the episode gate",
  "Done": "Finish this observation"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
