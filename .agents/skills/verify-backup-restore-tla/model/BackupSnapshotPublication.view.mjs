export const title = "HER backup publication and retention";

export const colors = {
  Scratch: "tan",
  Capture: "blue",
  Verify: "purple",
  Destination: "orange",
  Finished: "teal",
  Failure: "pink",
};

export function group(v) {
  if (v.seen.lost || v.pc === "abort") return "Failure";
  if (v.pc === "end" && v.peer === "end") return "Finished";
  if (v.dest.owner !== "free" || v.pc === "wait") return "Destination";
  if (["start", "dir", "locked"].includes(v.pc)) return "Scratch";
  return ["finish", "verify"].includes(v.pc) ? "Verify" : "Capture";
}

export function state(v) {
  const facts = Object.keys(v).sort().map(key => [key, v[key]]);
  return [v.sample + " / " + v.pc + ", peer " + v.peer,
    v.dest.file + ", lock " + v.dest.owner, JSON.stringify(facts)].join("\n");
}

const steps = {
  CreateDir: "create the private directory",
  LockDir: "lock the scratch file",
  ReadEpoch: "read clear epochs",
  Inventory: "select files for this archive",
  ReadSocial: "reject pending operations before packing social state",
  FileSet: "inspect the main file and sidecars",
  ChangeMain: "change the source database",
  ChangeWal: "change WAL bytes or add the WAL pair",
  BeforeCopy: "hash the main file",
  HashWal: "hash the existing WAL",
  CopyBytes: "copy and compare the main file",
  CopyWal: "copy and compare the WAL",
  AfterCopy: "hash the main file again",
  PostWal: "recheck the WAL digest",
  CheckFiles: "compare the source file set",
  RetryCopy: "retry once after drift",
  PrivateSnapshot: "finish the private SQLite backup",
  OnlineSnapshot: "finish a live SQLite backup",
  ClearHistory: "change the history clear epoch",
  History: "snapshot conversations",
  CompareEpoch: "check for a concurrent clear",
  Settings: "snapshot settings",
  PublishLibrary: "change or create the persona library",
  PublishEvolution: "create an evolution database",
  SampleLibrary: "compare library presence with inventory",
  Presence: "check evolution database presence",
  Evolution: "snapshot evolution",
  AddLibrary: "pack inventoried library bytes if present",
  CheckLibrary: "compare the manifest with the sampled library",
  CheckEvolution: "reject late evolution creation",
  FinishZip: "finish and sync the candidate ZIP",
  Verify: "accept a fully verified archive",
  Reject: "reject invalid archive evidence",
  Cancel: "cancel before acquiring the destination",
  Acquire: "lock the destination",
  Guard: "validate the migration incarnation",
  ReplaceSource: "replace the migration source",
  Link: "publish by hard link",
  CreateTarget: "reserve a new archive name",
  WriteTarget: "write the final chunk",
  SyncTarget: "sync the destination file",
  CancelCopy: "cancel during copy",
  SyncError: "fail to sync the target",
  Discard: "remove the incomplete target",
  LeavePartial: "fail to remove the target",
  Pin: "sync the initial retention pin",
  Prune: "remove one expired archive",
  Pruned: "finish the retention scan",
  PruneError: "stop on a retention error",
  Release: "unlock the destination",
  Probe: "check whether scratch appears idle",
  Sweep: "remove the previously observed directory",
  SkipSweep: "leave the observed directory alone",
  PeerScratch: "create and lock separate scratch",
  PeerInventory: "select the memory inventory",
  PeerSnapshot: "snapshot peer memory",
  PeerPack: "finish the peer archive",
  PeerVerify: "verify the peer archive",
  PeerAcquire: "lock the shared destination for the peer",
  PeerCreate: "reserve another archive name",
  PeerWrite: "finish copying the peer ZIP",
  PeerSync: "sync the peer ZIP",
  PeerPin: "sync the peer retention pin",
  PeerRelease: "release the peer destination lock",
  Done: "remain at the terminal result",
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
