export const title = "HER turn recovery and send-outbox settlement";

export const colors = {
  Live: "blue",
  Crashed: "orange",
  Deferred: "purple",
  Paused: "yellow",
  Resolving: "purple",
  Done: "teal",
};

export function group(v) {
  if (v.phase === "live") return "Live";
  if (v.authority === "unavailable") return "Deferred";
  if (v.phase === "crashed") return "Crashed";
  if (v.phase === "paused") return "Paused";
  if (v.phase === "resolving" || v.phase === "handoff") return "Resolving";
  return "Done";
}

const authority = {
  unavailable: "Evidence unavailable, input stays interrupted",
  admitted: "Fresh authority verified",
  mode_changed: "Wake and current mode disagree",
  pass_denied: "Pass policy denies participation",
  fresh_denied: "Fresh policy denies participation",
  service_lost: "Service coverage lost",
  epoch_changed: "Token missing or replaced",
  session_changed: "Session missing or replaced",
};

const evidence = {
  mode_unreadable: "Wake mode unreadable",
  store_unavailable: "Harness store unreadable",
  missing_accepted: "Accepted turn missing",
  missing: "Missing row, no accepted attempt",
  missing_expired: "Expired before admission",
  completed: "Harness completed",
  sleep: "Harness observation sleep",
  cancelled: "Harness cancelled",
  paused: "Harness already paused",
  failed: "Harness failed",
  running: "Harness running",
};

export function state(v) {
  if (v.phase === "live") {
    if (v.outbox === "attempted" || v.outbox === "unknown") return "Live, send in flight or unknown";
    if (v.outbox === "confirmed") return "Live, send confirmed";
    if (v.outbox === "not_committed") return "Live, send refused";
    if (v.unsettledTools) return "Live, tool unsettled";
    if (v.hasTools) return "Live, tool settled";
    return "Live, no side effects";
  }
  if (v.phase === "crashed") {
    if (authority[v.authority]) return authority[v.authority];
    if (!v.outboxWritable) return "Outbox unreadable";
    if (v.outbox === "attempted" || v.outbox === "unknown") return "Unverified send";
    const work = evidence[v.row] || (v.submitted ? "Historic DSH attempt" : "Historic chat before attempt");
    const effect = v.unsettledTools ? "tool unsettled" : v.hasTools || v.outbox !== "none" ? "settled effects" : "";
    return [work, effect, v.claim === "none" ? "" : v.claim].filter(Boolean).join(", ");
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
  if (v.ledgerState === "resumed") return v.journalStage === "interrupted" ? "Resumed, hand-back lost" : "Resumed, input returned";
  if (v.ledgerState === "abandoned") return "Abandoned, " + authority[v.authority];
  if (v.ledgerState === "resolved") return v.journalStage === "received_replay" ? "Retry returned" : "Resolved without replay";
  return "Closed: " + v.ledgerState;
}

export function step(action, from, to) {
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
  if (action === "ReconcilePause") return "pause for " + to.pauseReason;
  if (action === "ReconcileTerminal") return "preserve claims and record " + to.ledgerState;
  if (action === "VerifyReplay") return authority[to.authority];
  if (action === "ReconcileResume") return to.journalStage === "interrupted" ? "crash after resumed commit" : "hand input back";
  if (action === "ReconcileAbandon") return "abandon invalid input";
  if (action === "OperatorConfirmRetry") return "operator confirms retry risk";
  if (action === "OperatorResolveRetry") return "operator records retry decision";
  if (action === "OperatorResolveAbandon") return "operator records abandon decision";
  if (action === "ApplyResolutionReplay") return "recovery marks retry applied";
  if (action === "HandBackInbound") return "recovery hands retry input back";
  if (action === "CrashBetweenApplyAndHandBack") return "crash leaves applied retry without replay";
  if (action === "ApplyResolutionHandled") return "recovery settles without replay";
  return null;
}
