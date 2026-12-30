export const title = "Private evidence from snapshot to public decision";

export const colors = {
  Snapshot: "blue",
  Export: "orange",
  Key: "purple",
  Strip: "teal",
  Posting: "pink",
  History: "yellow",
  Finished: "tan",
};

export function group(v) {
  switch (v.pc) {
    case "done":
      return "Finished";
    case "backup": case "directory": case "digest": case "seal": case "discard":
      return "Snapshot";
    case "create": case "restrict": case "checkWrite": case "openKey":
    case "writeKey": case "checkLoad": case "load": case "removeKey":
      return "Key";
    case "records": case "strip": case "self": case "stage": case "secret":
    case "report": case "stageReport": case "bodyMove": case "reportMove":
    case "rollback": case "retryStrip":
      return "Strip";
    case "select": case "bodyScan": case "field": case "argv": case "launch":
      return "Posting";
    case "whole": case "blob": case "decision":
      return "History";
    default:
      return "Export";
  }
}

function sortedRecord(_, value) {
  if (!value || typeof value !== "object" || Array.isArray(value)) return value;
  return Object.fromEntries(Object.keys(value).sort().map(key => [key, value[key]]));
}

export function state(v) {
  return group(v) + " " + v.pc + " " + JSON.stringify(v, sortedRecord);
}

const steps = {
  Backup: "Back up the read-only source into a fresh copy",
  CheckDirectory: "Compare live directory names again after close",
  HashCopy: "Read the copy digest for the marker",
  WriteMarker: "Write the snapshot marker",
  DiscardCopy: "Remove the failed snapshot copy",
  ReplaceCopy: "Exchange the copy for the other generation",
  ToggleSidecar: "Change whether a copy sidecar exists",
  CheckOutput: "Refuse an existing export before reading",
  VerifyBefore: "Check the marker and sidecars before reading",
  ReadRows: "Fetch both rows from the opened generation",
  VerifyAfter: "Check the marker and sidecars again after close",
  OpenPartial: "Open the temporary output with truncation",
  WriteRow: "Write one normalized record",
  CommitExport: "Rename the temporary export into place",
  Acknowledge: "Report a completed export",
  InterruptExport: "Stop before the export acknowledges success",
  WriteError: "Encounter an output or rename error",
  CleanPartial: "Try to unlink the temporary output",
  RetryExport: "Start a second export with the same paths",
  CreateEmpty: "Create the empty key file exclusively",
  RestrictAccess: "Apply private file permissions",
  ChangeAccess: "Change the file permissions independently",
  CheckWrite: "Check access before opening the key for writing",
  OpenKey: "Open the empty key file for writing",
  WriteKey: "Write the mapping key",
  RemoveKey: "Try to remove the rejected key file",
  CheckLoad: "Check access again before loading",
  LoadKey: "Read the key from the checked path",
  ReadRecords: "Admit one or two readable records",
  StripOne: "Transform the next record",
  SelfScan: "Check fields and residual text for one record",
  StageRow: "Stage a transformed record",
  ReplaceStaged: "Exchange the staged body before its rename",
  ScanStage: "Scan the staged body for secrets",
  MakeReport: "Compute the aggregate report",
  StageReport: "Write the report beside the staged body",
  MoveBody: "Rename the body into place",
  MoveReport: "Rename the report into place",
  InterruptStrip: "Stop between the two renames",
  ReportError: "Fail the report rename",
  RollbackBody: "Attempt to remove the published body",
  RetryStrip: "Refuse another strip because the body exists",
  ParsePost: "Resolve a body path and parse the supplied fields",
  ReplaceBody: "Change the content at the resolved posting path",
  ScanBody: "Scan the body read from the posting path",
  ScanField: "Scan the next supplied title or label",
  BuildArgs: "Rebuild arguments with the resolved path and fields",
  Dispatch: "Let the posting process read the body by path",
  CollectAdded: "Collect added blobs or request a full tree",
  CollectWhole: "Read the full tree for a missing or unreadable parent",
  ScanBlob: "Scan the materialized blob by path and object identity",
  DecideBlob: "Return the history scan decision",
  Done: "Remain at the end of the run",
};

export function step(action, before, after) {
  return steps[action] ?? null;
}
