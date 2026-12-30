export const title = "HER persona approval and recovery";

export const colors = {
  Evaluating: "blue",
  Deciding: "purple",
  Interrupted: "orange",
  Recovering: "yellow",
  Stopped: "orange",
  Recorded: "teal",
};

export function group(v) {
  if (v.phase === "interrupted") return "Interrupted";
  if (["recovering", "restored"].includes(v.phase)) return "Recovering";
  if (["evaluating", "evaluated", "opening"].includes(v.phase)) return "Evaluating";
  if (["guarded", "ready", "reserved", "published"].includes(v.phase)) return "Deciding";
  if (v.phase === "settled" || v.suggestion === "rejected") return "Recorded";
  return "Stopped";
}

const position = {
  evaluating: "Checking the edit",
  evaluated: "Awaiting fresh permission",
  opening: "First check passed, opening records",
  guarded: "Writer holds permission",
  ready: "Prior proof secured",
  reserved: "Ready to replace the library",
  published: "Library replaced, decision due",
  interrupted: "Interrupted, new request needed",
  recovering: "Rechecking durable proof",
  restored: "Returned to review, base check due",
  denied: "Permission refused",
  conflict: "Request refused",
  error: "Evaluation error returned",
  retry: "Storage or proof unavailable",
  settled: "Success returned",
};

const historyResult = {
  aborted: "history unavailable without a measured veto",
  baseline_veto: "incomplete comparison baseline despite a veto",
  independent_veto: "history unavailable with an independent quality veto",
};

const review = {
  gate_pass: "checks passed",
  gate_quality_veto: "quality objection",
  gate_unavailable: "no verdict",
};

const row = {
  pending: "awaiting review",
  publishing: "claim held",
  approved: "approval saved",
  rejected: "rejection saved",
};

const proof = {
  missing: "no proof",
  previous: "prior proof",
  token: "matching proof",
};

const outcome = {
  none: "no history entry",
  accepted: "acceptance logged",
  rejected: "rejection logged",
};

function active(v) {
  const count = Number(v.applications);
  if (count > 1) return "edit applied more than once";
  if (count === 1) return v.version === "v2" ? "edit active" : "edit superseded";
  return v.version === "v2" ? "another edit active" : "original active";
}

function changed(value) {
  return value === false || value === "FALSE";
}

export function state(v) {
  const parts = [position[v.phase]];
  if (v.miss === "BudgetCompaction") parts.push("budget checkpoint missed");
  if (v.miss === "IdleRotation") parts.push("idle checkpoint missed");
  if (historyResult[v.history]) parts.push(historyResult[v.history]);
  if (review[v.gate]) parts.push(review[v.gate]);
  if (v.authority === "revoked") parts.push("access withdrawn");
  if (changed(v.sameProposal)) parts.push("proposal replaced");
  if (changed(v.budgetMatches)) parts.push("allowance changed");
  parts.push(row[v.suggestion], active(v), proof[v.receipt]);
  if (v.write === "reserved_zero_row") parts.push("claim write skipped");
  if (v.write === "final_zero_row") parts.push("decision write skipped");
  if (v.write === "reserved_ok" && v.suggestion !== "publishing") parts.push("claim was saved");
  if (v.write === "final_ok" && v.suggestion !== "approved") parts.push("decision write succeeded");
  parts.push(outcome[v.ledger]);
  return parts.join(", ");
}

export function step(action, from, to) {
  if (action === "Done") return null;
  if (action === "MissCheckpoint") {
    return to.miss === "IdleRotation"
      ? "idle rotation could not check policy"
      : "budget compaction could not check policy";
  }
  if (action === "AbortHistory") return "abort compaction recovery and skip the alert check";
  if (action === "Evaluate") return review[to.gate];
  if (action === "Revoke") return "owner access is withdrawn";
  if (action === "ChangeActive") {
    return to.version === "v1" ? "owner restores the original" : "another edit takes effect";
  }
  if (action === "ReplacePending") return "the queued proposal changes";
  if (action === "Deny") return "fresh permission check fails";
  if (action === "OpenForError") return "check permission before opening records";
  if (action === "InspectPending") {
    return to.phase === "error" ? "confirm unchanged proposal and report evaluation error"
      : "fresh check finds a different proposal or base";
  }
  if (action === "OpenFailed") return "recheck permission and report storage failure";
  if (action === "TakeWriter") return "confirm permission and lock the original";
  if (action === "StaleBase") return "the active persona no longer matches";
  if (action === "StaleDecision") {
    return changed(from.sameProposal) ? "refuse the changed proposal" : "refuse the changed allowance";
  }
  if (action === "RecordVeto") return "save the quality rejection and its history together";
  if (action === "PrepareReceipt") {
    return from.receipt === "missing" ? "save the first proof" : "confirm the prior proof is durable";
  }
  if (action === "PreparationFailed") {
    return from.gate === "gate_pass" ? "prior proof could not be secured" : "rejection rolls back";
  }
  if (action === "Reserve") {
    return to.write === "reserved_ok" ? "save the claim and reserve a history entry"
      : "no row changed, stop before publication";
  }
  if (action === "Publish") return "activate the edit and save its proof together";
  if (action === "Crash") {
    return from.phase === "reserved" ? "process stops before replacement" : "process stops after replacement";
  }
  if (action === "StripReceipt") return "library loses its proof";
  if (action === "Reopen") return "renew permission and confirm the directory is durable";
  if (action === "SyncFailed") return "cannot confirm durability, retain the claim";
  if (action === "UnknownReceipt") return "cannot prove what happened, retain the claim";
  if (action === "RestorePending") return "prior proof rules out publication, restore review";
  if (action === "CheckRestoredBase") {
    return to.phase === "evaluating" ? "start a fresh evaluation" : "the original is no longer active";
  }
  if (action === "Finalize") {
    if (to.write === "final_zero_row") return "no row changed, library replacement stands";
    if (to.phase === "conflict") return "record the earlier approval and report it was superseded";
    return from.phase === "recovering" ? "log the proven approval without applying it again"
      : "save the approval and its history together";
  }
  return null;
}
