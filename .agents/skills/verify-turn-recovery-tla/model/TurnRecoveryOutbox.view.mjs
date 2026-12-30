export const title = "HER turn recovery and send-outbox settlement";

export const colors = {
  Live: "blue",
  Crashed: "orange",
  Paused: "yellow",
  Resolving: "purple",
  Done: "teal",
};

export function group(v) {
  if (v.phase === "live") return "Live";
  if (v.phase === "crashed") return "Crashed";
  if (v.phase === "paused") return "Paused";
  if (v.phase === "resolving" || v.phase === "handoff") return "Resolving";
  return "Done";
}

export function state(v) {
  if (v.phase === "live") {
    if (v.outbox === "attempted" || v.outbox === "unknown") return "Live, send in flight or unknown";
    if (v.outbox === "confirmed") return "Live, send confirmed";
    if (v.unsettledTools) return "Live, tool unsettled";
    if (v.hasTools) return "Live, tool settled";
    return "Live, no side effects";
  }
  if (v.phase === "crashed") {
    if (!v.outboxWritable || v.outbox === "attempted" || v.outbox === "unknown" || v.unsettledTools) {
      return "Crashed with unresolved effect";
    }
    if (v.claim === "cancel_requested") return "Crashed after cancel claim";
    if (v.claim === "cancel_observation_sleep") return "Crashed after observation sleep cancel";
    if (v.claim === "completion_observed") return "Crashed after completion claim";
    if (v.hasTools) return "Crashed after settled tool";
    if (v.turnKind === "historic_dsh" && v.submitted) return "Crashed historic DSH attempt";
    if (v.turnKind === "chat_harness" && v.submitted) return "Crashed chat harness attempt";
    return "Crashed, no side effects";
  }
  if (v.phase === "paused") {
    if (v.pauseReason === "dsh-retired") return "Paused: historic DSH retired";
    if (v.pauseReason === "harness-interrupted") return "Paused: chat turn interrupted";
    return "Paused: send unresolved";
  }
  if (v.phase === "resolving") {
    return v.resolution === "retry" ? "Resolving: retry committed" : "Resolving: abandon committed";
  }
  if (v.phase === "handoff") {
    return "Resolving: applied, inbound hand-back pending";
  }
  if (v.ledgerState === "resumed") return "Closed: resumed or stuck interrupted";
  if (v.ledgerState === "abandoned" || v.ledgerState === "cancelled") return "Closed: stopped without replay";
  if (v.ledgerState === "resolved") return "Closed: operator resolved";
  return "Closed: completed or failed";
}

export function step(action) {
  if (action === "Done") return null;
  if (action === "StartAttempt") return "model attempt starts";
  if (action === "RunToolSettled") return "tool call settles";
  if (action === "RunToolUnsettled") return "tool call stays unsettled";
  if (action === "WriteOutboxAttempt" || action === "FinishOutboxUnknown") return "send attempt becomes unverified";
  if (action === "FinishOutboxConfirmed") return "gateway confirms delivery";
  if (action === "FinishOutboxRefused") return "gateway refuses send";
  if (action === "RecordCancelClaim") return "cancel claim recorded";
  if (action === "RecordObservationSleepCancel") return "observation sleep cancel recorded";
  if (action === "RecordCompletionClaim") return "completion claim recorded";
  if (action === "Crash") return "process crashes";
  if (action === "ReconcilePauseUnresolved") return "recovery pauses for unresolved send";
  if (action === "ReconcilePauseChatInterrupted") return "recovery pauses chat turn";
  if (action === "ReconcilePauseDshRetired") return "recovery pauses retired DSH turn";
  if (action === "ReconcilePreserveCancel") return "recovery honors cancel claim";
  if (action === "ReconcilePreserveObservationSleep") return "recovery completes observation sleep";
  if (action === "ReconcilePreserveCompletion") return "recovery honors completion claim";
  if (action === "ReconcileResume") return "recovery hands input back";
  if (action === "ReconcileCrashAfterResumed") return "crashes after resumed ledger write";
  if (action === "ReconcileAbandon") return "recovery abandons invalid turn";
  if (action === "ReconcileFailAfterEffects" || action === "ReconcileFailAfterToolsOnly") return "recovery fails without replay";
  if (action === "OperatorConfirmRetry") return "operator confirms retry risk";
  if (action === "OperatorResolveRetry") return "operator records retry decision";
  if (action === "OperatorResolveAbandon") return "operator records abandon decision";
  if (action === "ApplyResolutionReplay") return "recovery marks retry applied";
  if (action === "HandBackInbound") return "recovery hands retry input back";
  if (action === "CrashBetweenApplyAndHandBack") return "crash leaves applied retry without replay";
  if (action === "ApplyResolutionHandled") return "recovery settles without replay";
  return null;
}
