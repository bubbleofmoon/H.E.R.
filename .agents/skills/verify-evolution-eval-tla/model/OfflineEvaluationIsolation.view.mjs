export const title = "Offline evidence, blind votes and receipt claims";
export const colors = {
  "Replay": "blue",
  "Receipt": "tan",
  "Vote": "purple",
  "Report": "teal"
};

export function group(v) {
  if (v.stage === "report") return "Report";
  if (v.suite === "shadow") return "Replay";
  return v.shown ? "Vote" : "Receipt";
}

export function state(v) {
  return group(v) + " " + JSON.stringify(Object.fromEntries(Object.entries(v).sort(([a], [b]) => a.localeCompare(b))));
}

const steps = {
  ReadRoot: "Admit a canonical development root",
  ValidateFloors: "Reject relaxed safety floors",
  CheckOutput: "Refuse runtime input paths and remember the chosen audience",
  ReadConfig: "Verify the read only overlay and reject invalid rows",
  Isolate: "Replace model settings for disposable shadow replay",
  SelectHistory: "Sample history from a single admitted buffer",
  CheckGold: "Verify the label checksum, count and ordered turns",
  Freeze: "Copy evidence once into the shared disposable source",
  HashInputs: "Bind replay identity to the buffer, labels and copied files",
  SourceChanges: "Replace source evidence independently of evaluation",
  Baseline: "Run sparse replay in its own disposable runtime",
  Candidate: "Run hybrid replay from the same frozen inputs",
  RecheckPath: "Recheck the private destination after protected staging",
  LinkSample: "Publish the owner only sample with a new hard link",
  CheckBaseline: "Check baseline replay and safety measurements",
  CheckCandidate: "Check candidate safety before returning the aggregate report",
  AdmitLocal: "Validate a loopback evaluation endpoint or refuse it",
  CreateBlind: "Persist a randomized blind session in the evaluation store",
  Vote: "Record a blind choice before reveal",
  Reveal: "Reveal the mapping even if the session has no vote",
  Scenario: "Collect a scenario or preserve an incomplete checkpoint",
  Assess: "Return unavailable evidence or keep an independent veto",
  ClaimDevelopment: "Exclusively create the development phase marker",
  FreezeReceipt: "Publish the receipt after writing the grid and timings",
  CopyReceipt: "Place a development bundle in a separate output directory",
  VerifyReceipt: "Independently verify receipt identities and source artifacts",
  ClaimDirectory: "Exclusively claim one regression output directory",
  Consume: "Create the shared digest marker before regression work",
  Done: "Stay at the end of this run",
};

export function step(action, before, after) {
  return steps[action] ?? null;
}
