export const title = "HER retained evidence during restore";

export const colors = {
  Archive: "blue",
  Capture: "tan",
  Replacement: "orange",
  Repair: "purple",
  Rollback: "yellow",
  Finished: "teal",
  Refused: "pink",
};

export function group(v) {
  if (v.pc === "refused") return "Refused";
  if (v.pc === "end") return "Finished";
  if (v.undo) return "Rollback";
  if (["scrub", "inspect", "stage"].includes(v.pc)) return "Archive";
  if (["snapshot", "recheck", "backup", "capture", "fingerprints", "memoryBackup"].includes(v.pc)) return "Capture";
  if (["history", "settings", "memory", "union"].includes(v.pc)) return "Replacement";
  return "Repair";
}

export function state(v) {
  const facts = Object.keys(v).sort().map(key => [key, v[key]]);
  return [v.input.kind + " / " + v.pc, v.input.rows + " receipts, rollback " + v.undo, JSON.stringify(facts)].join("\n");
}

const steps = {
  ScrubSnapshot: "delete browser sessions and operational auth state",
  ForeignArchive: "inspect an archive with operational rows",
  InspectAuth: "validate archived credentials",
  ScrubEndpoint: "scrub a known endpoint leak",
  Snapshot: "capture destination ledger and charge rows",
  Projection: "recheck retained history boundaries",
  Backup: "capture the full rollback image",
  Capture: "collect prior history and projection floors",
  HistoryFile: "replace or remove the conversation database",
  SettingsFile: "install the staged settings database",
  LedgerCommit: "invalidate candidates and restore ledger and charges",
  Merge: "merge history floors and digest exclusions",
  Reconcile: "reconcile unfinished conversations",
  ReadMarks: "read live ambiguity fingerprints",
  MemoryBackup: "save the rollback memory image",
  UnionMarks: "merge fingerprints into the staged memory database",
  InstallMemory: "install the selected memory image",
  Healthy: "accept the healthy restore",
  HealthFailure: "start rollback after a failed health check",
  Done: "remain at the terminal result",
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
