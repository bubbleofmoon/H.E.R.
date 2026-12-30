export const title = "HER staged writes and create-only races";

export const colors = {
  Harden: "purple",
  Staging: "blue",
  Publication: "teal",
  Uncertain: "orange",
};

export function group(v) {
  if (v.api === "harden") return "Harden";
  if (JSON.stringify(v.pc).includes("uncertain")) return "Uncertain";
  return v.dst === "none" || v.dst === "old" ? "Staging" : "Publication";
}

export function state(v) {
  const facts = Object.keys(v).sort().map(key => [key, v[key]]);
  return `${v.api} / ${v.dst} / reader ${v.seen}` + "\n" + JSON.stringify(facts);
}

const steps = {
  InspectLeaf: "inspect the destination type",
  CreateTemp: "create an exclusive sibling with initial permissions",
  RefuseCreate: "fail the open or permission setup",
  CopyBytes: "finish the stream copy",
  SyncTemp: "sync the sibling file",
  CloseTemp: "close the staged handle",
  Crash: "lose one writer at this boundary",
  Substitute: "change the closed sibling to another regular file",
  ValidateTemp: "check regular file metadata",
  Recheck: "run the caller recheck",
  CheckTarget: "check the replacement leaf",
  InspectDestination: "test for an existing destination",
  MoveFile: "attempt the atomic name change",
  MarkPublished: "disarm removal of the temporary file",
  SyncParent: "finish the directory barrier",
  VerifyPath: "resolve the final path",
  Uncertain: "retain the rename after a barrier or verification error",
  DropUnpublished: "remove only the failed temporary name",
  ReadDestination: "sample visible contents",
  LinkChange: "change the open file link count",
  StatHandle: "check the opened object and link count",
  ApplyMode: "change permissions through the pinned handle",
  Done: "retain the final observations",
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
