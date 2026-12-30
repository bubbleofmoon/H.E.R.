export const title = "HER job and process group cleanup";

export const colors = {
  Setup: "blue",
  Work: "teal",
  Grace: "purple",
  Fallback: "orange",
  Result: "tan",
};

export function group(v) {
  if (["noSpawn", "failed", "complete"].includes(v.phase)) return "Result";
  if (v.fallback) return "Fallback";
  if (v.phase === "work") return "Work";
  return ["stdio", "spawn", "attach", "resume"].includes(v.phase) ? "Setup" : "Grace";
}

export function state(v) {
  const facts = Object.keys(v).sort().map(key => [key, v[key]]);
  return `${v.os} / ${v.phase} / descendant ${v.child}` + "\n" + JSON.stringify(facts);
}

const steps = {
  ClearStdio: "try to clear inheritance on the incoming pipe",
  SpawnFailure: "fail setup before the child starts",
  Spawn: "start suspended or in a new group",
  Attach: "assign the suspended root to the job",
  Resume: "resume the primary thread",
  SetupFailure: "clean up after assignment or resume failure",
  Fork: "start a descendant",
  LeaveGroup: "move the descendant out of the Unix group",
  RootExit: "the root exits",
  ChildExit: "the descendant exits",
  ObserveRoot: "observe and reap the early root exit",
  BeginCleanup: "start bounded cleanup",
  SelectCleanup: "choose the cleanup path for this child",
  PinMembers: "snapshot current job members for waiting",
  JobStop: "request termination of the job",
  JobEmpty: "confirm signaled handles and empty accounting",
  KillRoot: "request direct root termination",
  ReapWindows: "confirm the root process exited",
  JobError: "fall back after an observation or termination error",
  CloseJob: "close the job with kill on close",
  ForceRoot: "find the root still running",
  ReuseGroup: "reuse the released process group number",
  SignalGroup: "signal the recorded Unix process group",
  ReapUnix: "reap the Unix root",
  GroupEmpty: "confirm no live group members remain",
  Expire: "exhaust this cleanup deadline",
  Report: "report cleanup complete",
  Unassigned: "check the suspended child before direct termination",
  DrainAccounting: "drop the job count before the child handle signals",
  DirectKill: "also request termination of the unreaped root",
  Done: "retain the cleanup result",
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
