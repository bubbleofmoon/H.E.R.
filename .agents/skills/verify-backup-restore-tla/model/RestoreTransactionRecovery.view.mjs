export const title = "HER restore transaction and restart obligations";

export const colors = {
  Review: "blue",
  Stopped: "tan",
  Replace: "orange",
  Recovery: "purple",
  Restart: "yellow",
  Finished: "teal",
  Blocked: "pink",
};

export function group(v) {
  if (v.pc === "end") return "Finished";
  if (v.pc === "blocked") return "Blocked";
  if (["queue", "open", "confirm"].includes(v.pc)) return "Review";
  if (["resume", "restart", "renew", "health", "pin", "refuse"].includes(v.pc)) return "Restart";
  if (["stop", "owners", "gates", "writers", "snapshot", "verify", "endpoint", "stage", "check", "intent"].includes(v.pc)) return "Stopped";
  if (["generation", "grants", "sidecar", "inventory", "conversation", "memory", "remove", "token", "config", "ledger", "release"].includes(v.pc)) return "Replace";
  return "Recovery";
}

export function state(v) {
  const facts = Object.keys(v).sort().map(key => [key, v[key]]);
  return [v.plan.scope + " / " + v.pc, v.d.phase + " / outcome " + v.d.outcome,
    "restart owed " + v.run.owed + ", crashes " + v.crashes, JSON.stringify(facts)].join("\n");
}

const steps = {
  Queue: "accept the queued preview",
  Reopen: "reopen and verify the archive",
  Confirm: "compare confirmation with the new plan",
  LateState: "publish a previously absent state file",
  StopDesired: "request the stopped state",
  StopOwners: "stop verified owners",
  HoldOwners: "hold stopped lifecycle and owner gates",
  HoldWriters: "acquire exclusive writer access",
  Snapshot: "create the scoped rollback archive",
  VerifyRollback: "open the verified rollback plan",
  Refusal: "refuse an unavailable rollback plan",
  Endpoint: "compare the live endpoint again",
  StagePart: "write one protected recovery artifact",
  CheckConfig: "check the staged forward configuration",
  PublishIntent: "publish forward intent",
  PublishRollback: "publish rollback intent",
  Generation: "rotate the restore generation",
  DropGrants: "remove desktop grants",
  RemoveSidecar: "remove a scoped database sidecar",
  Inventory: "read the current replacement inventory",
  Conversation: "replace conversations",
  Memory: "replace memory",
  RemoveExtra: "delete a current-only state file",
  RestoreExtra: "restore the captured state file",
  Token: "install the selected token",
  Config: "install the paired configuration",
  Ledger: "restore the live ledger",
  ReleaseStopped: "release stopped writer and owner gates",
  Verifying: "publish the verifying phase",
  Resume: "request the running state",
  Restart: "request owner restart",
  Healthy: "candidate health passes",
  Unhealthy: "candidate health fails",
  Pin: "renew rollback retention",
  Commit: "publish committed intent",
  RolledBack: "publish rolled-back intent",
  RetryTerminal: "republish terminal intent",
  SaveOutcome: "write the terminal outcome",
  UnlinkIntent: "remove the recovery intent",
  CleanPart: "delete one recovery artifact",
  CleanOutcome: "remove the outcome last",
  CleanupError: "defer failed cleanup",
  Migrate: "attempt settings migration",
  MigrateOnly: "migrate and return without restart",
  WriteError: "report a failed file operation",
  InspectFailure: "check for an existing terminal decision",
  ReadArtifacts: "validate rollback artifacts",
  InvalidArtifacts: "refuse unusable rollback material",
  Crash: "lose the coordinator and its locks",
  Recover: "select recovery from persistent markers",
  Done: "remain at the terminal result",
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
