export const title = "HER turn recovery and send-outbox settlement";

export const colors = {
  Live: "blue",
  Crashed: "orange",
  Paused: "yellow",
  Done: "teal",
};

export function group(v) {
  if (v.phase === "live") return "Live";
  if (v.phase === "crashed") return "Crashed";
  if (v.phase === "paused") return "Paused";
  return "Done";
}

export function state(v) {
  if (v.phase === "live") {
    if (v.outbox === "attempted" || v.outbox === "unknown") return "Live, send in flight or unknown";
    if (v.outbox === "confirmed") return "Live, send confirmed";
    if (v.unsettledTools) return "Live, tool unsettled";
    return "Live, no unverified send";
  }
  if (v.phase === "crashed") {
    if (!v.outboxWritable || v.outbox === "attempted" || v.outbox === "unknown" || v.unsettledTools) {
      return "Crashed with unresolved effect";
    }
    if (v.claim === "cancel_requested") return "Crashed after cancel claim";
    if (v.claim === "completion_observed") return "Crashed after completion claim";
    return "Crashed, effect settled or none";
  }
  if (v.phase === "paused") return "Paused awaiting operator";
  if (v.ledgerState === "resumed") return "Closed: resumed or stuck interrupted";
  if (v.ledgerState === "abandoned" || v.ledgerState === "cancelled") return "Closed: stopped without replay";
  if (v.ledgerState === "resolved") return "Closed: operator resolved";
  return "Closed: completed or failed";
}

export function step(action, _from, to) {
  if (action === "Done") return null;
  if (action === "WriteOutboxAttempt" || action === "FinishOutboxUnknown") return "send attempt becomes unverified";
  if (action === "FinishOutboxConfirmed") return "gateway confirms delivery";
  if (action === "FinishOutboxRefused") return "gateway refuses send";
  if (action === "RunToolUnsettled") return "tool call stays unsettled";
  if (action === "RecordCancelClaim") return "cancel claim recorded";
  if (action === "RecordCompletionClaim") return "completion claim recorded";
  if (action === "Crash") return "process crashes";
  if (action === "ReconcilePauseUnresolved") return "recovery pauses for operator";
  if (action === "ReconcilePreserveCancel") return "recovery honors cancel claim";
  if (action === "ReconcilePreserveCompletion") return "recovery honors completion claim";
  if (action === "ReconcileResume") return "recovery hands input back";
  if (action === "ReconcileCrashAfterResumed") return "crashes after resumed ledger write";
  if (action === "ReconcileAbandon") return "recovery abandons invalid turn";
  if (action === "ReconcileFailAfterEffects" || action === "ReconcileFailAfterToolsOnly") return "recovery fails without replay";
  if (action === "OperatorRetryConfirmed") return "operator confirms retry";
  if (action === "OperatorAbandon") return "operator abandons paused turn";
  return null;
}
