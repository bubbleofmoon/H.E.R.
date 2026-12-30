export const title = "HER access repair, restore and reset boundaries";

export const colors = {
  Policy: "orange",
  Restore: "purple",
  Reset: "yellow",
  Blocked: "pink",
  Finished: "teal",
};

export function group(v) {
  if (v.failed || ["blocked", "refused"].includes(v.phase)) return "Blocked";
  if (["read", "removed", "retained", "admitted", "aborted"].includes(v.phase)) return "Finished";
  if (v.intent || ["snapshot", "stage"].includes(v.phase)) return "Restore";
  if (v.phase === "start" && !v.siblingHeld) return "Reset";
  return v.marker !== "none" || v.boundary !== "none" || v.phase === "idle" ||
    v.phase === "localSql" ? "Reset" : "Policy";
}

// Include even false, empty and unchanged evidence. The readable prefix
// helps locate a trace. The complete, ordered valuation distinguishes it.
export function state(v) {
  const facts = Object.keys(v).sort().map(key => [key, v[key]]);
  return [
    v.sample + " / " + v.phase,
    "token " + v.token + ", " + v.old + " turn",
    v.pending !== "none" && v.pending + " repair",
    v.stampDue && "fence required",
    v.bound && "archive bound",
    v.marker !== "none" && v.marker + " notice",
    v.boundary !== "none" && v.boundary + " committed",
    v.admitted && (v.freshOpen ? "new turn open" : "new turn lost"),
    v.failed && "retry required",
    JSON.stringify(facts),
  ].filter(Boolean).join("\n");
}

const steps = {
  RecordPriorInventory: "save issued epochs and available ledger evidence",
  AbortUnpublished: "withdraw the unpublished change",
  PublishPolicy: "publish denial and release social",
  PrepareOutage: "upgrade prior inventory to a pending ledger marker",
  KeepPrior: "retain prior evidence during the outage",
  RetryAccess: "retry from the durable record",
  LedgerUnavailable: "the pending ledger remains unreadable",
  CancelRotation: "cancel the original token under the social gate",
  InvalidatePending: "check the original epoch and stamp any rotation",
  ReplaceAgain: "replace the token and clear its old fence",
  Freeze: "check replacement evidence before freezing duties",
  CommitAccess: "verify receipts and end selected holds atomically",
  InvalidateTargets: "try the social write and consume the matching fence",
  SettleTurn: "check the turn identity and confirm final state",
  WriteBusy: "stop this attempt and retain the request",
  KeepPending: "leave failed work for retry",
  ForgetAccess: "remove the verified request and binding",
  AccessCrash: "lose the repair caller",
  TryAdmission: "admit after checking pending access",
  Snapshot: "validate the stopped live snapshot",
  PublishIntent: "publish recovery intent",
  BindArchive: "select retained policy or bind the archive source",
  RestoreMetadata: "validate and restore live access metadata",
  RefuseIdentity: "reject the retained key or backend",
  RotateRestored: "rotate before recording a pause",
  CancelImported: "cancel under restore authority without a local stamp",
  PauseRestored: "pause the unfinished harness turn",
  IntersectArchive: "intersect archived work with destination authority",
  StartLocal: "check pending access and mark any clear",
  CommitLocal: "commit the session cutoff and drop held input",
  PublishLocal: "publish the replacement projection",
  UndoClear: "remove an uncommitted clear notice",
  LocalCrash: "lose local reset control",
  BeginFresh: "begin a later turn before settlement",
  SweepLocal: "settle only earlier turns for the selected key",
  SkipOwner: "skip a turn still owned by its handler",
  PrepareGlobal: "bind the prior decision and inbound boundary",
  CommitGlobal: "commit the decision and cancel older turns",
  GlobalCrash: "reread durable evidence after interruption",
  Decision: "compare the root and ledger decision",
  PublishWipe: "publish the root and wiped marker together",
  SweepGlobal: "recheck the decision and scan earlier turns",
  PublishJournal: "publish the complete first-use journal",
  SettleInbound: "verify the journal and commit the reset receipt",
  ProbeOwners: "probe harness owners outside interaction",
  FinishGlobal: "recheck the decision, receipt and notice",
  AuthorizeRead: "read with current authority",
};

export function step(action, from, to) {
  if (action === "Done") return null;
  if (action === "PublishLocal" && from.phase === "idle") return "recover the clear without repeating the sweep";
  if (action === "FinishGlobal" && to.phase === "decide") return "retain the notice for a live owner";
  if (action === "CommitAccess" && from.receipt && to.phase !== "blocked") return "reuse the existing cutoff";
  return steps[action] ?? action;
}
