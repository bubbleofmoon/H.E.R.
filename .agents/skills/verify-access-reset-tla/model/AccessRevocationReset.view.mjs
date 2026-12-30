export const title = "HER access changes, restore and conversation resets";

export const colors = {
  Service: "blue",
  Restore: "purple",
  Revocation: "orange",
  Reset: "yellow",
  Blocked: "orange",
  Finished: "teal",
};

export function group(v) {
  if (v.phase === "refused" || v.failed) return "Blocked";
  if (v.binding !== "none") return "Restore";
  if (v.phase === "read" || v.phase === "removed") return "Finished";
  if (["prepared", "select", "fence", "invalidate", "cancel", "finish"].includes(v.phase)) {
    return "Revocation";
  }
  if (v.phase !== "idle" || v.marker !== "none") return "Reset";
  return v.pending === "none" ? "Service" : "Revocation";
}

const stages = {
  inspect: "Checking restored work",
  refused: "Restore refused",
  pause: "Token changed, pause still due",
  prepared: "Waiting for the policy write",
  select: "Selecting conversations to revoke",
  fence: "Ready to record the access cutoff",
  invalidate: "Ready to retire the current token",
  cancel: "Checking for turns to cancel",
  finish: "Deciding whether to keep the request",
  removed: "Revocation record removed",
  read: "Read granted",
  clearSql: "History deletion still due",
  project: "Fresh conversation still due",
  sweep: "Checking turns after local reset",
  globalSql: "Whole reset awaiting database commit",
  wipe: "Whole reset awaiting replacement",
  inbox: "Checking old incoming messages",
  unmark: "Ready to remove the reset notice",
};

function waiting(v) {
  if (v.marker === "clear_marked") {
    return v.boundary === "clear" ? "Recover the cleared conversation" : "Keep the previous history";
  }
  if (v.marker === "reset_marked") {
    if (v.wiped) return "Replacement available during cleanup";
    return v.boundary === "global" ? "Recover the committed reset" : "Discard the uncommitted reset";
  }
  if (v.pending !== "none") return "Access repair can retry";
  return v.token === "none" ? "Conversation absent" : "No operation in progress";
}

export function state(v) {
  const proof = {
    bound_matching: "archive matches",
    bound_conflict: "retained turn conflicts",
    older_session: "archived session predates the token",
  }[v.binding];
  const request = {
    none: "no pending request",
    intent: "removal requested",
    target: "conversation key saved",
  }[v.pending];
  const credential = {
    none: "no token",
    e1: "original token",
    e2: "successor token",
  }[v.token];
  const cutoff = {
    none: "no reset committed",
    session: "session reset committed",
    clear: "history deletion committed",
    global: "whole reset committed",
  }[v.boundary];
  const work = {
    none: "no turn",
    open: "original turn open",
    paused: "restored turn paused",
    cancelled: "turn cancelled",
    fresh: "new turn open",
    swept: "reset cancelled newer work",
  }[v.turn];
  return [
    v.phase === "idle" ? waiting(v) : stages[v.phase],
    proof,
    v.allowed ? "policy allows access" : "policy denies access",
    request,
    v.failed && "repair must retain the request",
    v.accessFence && "access cutoff recorded",
    credential,
    v.bootstrapSent && "first wake sent",
    v.engineHandover && "handover present",
    v.retiredReplacement && "revocation replaced a successor",
    cutoff,
    v.marker === "clear_marked" && "clear blocks reads",
    v.marker === "reset_marked" && (v.wiped ? "cleanup pending" : "whole reset blocks reads"),
    v.epochSet && "reset number matches",
    v.settled && "old messages settled",
    work,
    v.held && "input on hold",
  ].filter(Boolean).join(", ");
}

export function step(action, from, to) {
  switch (action) {
    case "RestoreArchive": return "restore a saved request and keep the live turn ledger";
    case "RefuseRestore": return "retained turn disagrees with the archive";
    case "RotateRestored": return from.binding === "older_session"
      ? "older session causes another token change"
      : "restore changes the token before pausing";
    case "PauseRestored": return "pause restored work for review";
    case "PrepareAccess": return "save the proposed access removal";
    case "AbortUnpublished": return "withdraw the unpublished change";
    case "PublishPolicy": return "publish the denial";
    case "RetryAccess": return from.allowed
      ? "retry the saved removal while access is still allowed"
      : "retry the saved removal after denial";
    case "RecordTarget": return from.pending === "target"
      ? "select the saved conversation again"
      : "save the conversation key";
    case "FenceAccess": return "record the access cutoff and drop held input";
    case "FenceBusy": return "cutoff write fails but repair continues";
    case "InvalidateCurrent":
      if (from.token === "none") return "find no conversation to retire";
      return from.token === "e2"
        ? "retire the replacement and clear its initialization"
        : "retire the original and clear its initialization";
    case "InvalidationFailed": return "cannot update the conversation";
    case "CancelAccess": return from.turn === to.turn
      ? "find no remaining turn to cancel"
      : "cancel work for the revoked conversation";
    case "CancellationFailed": return "turn lookup or cancellation fails";
    case "KeepPending": return "keep the request for another attempt";
    case "ForgetAccess": return "remove the finished request";
    case "ReleaseInteraction": return "release the lock on changes";
    case "ModeRotation": return "a mode change replaces the token";
    case "RotateIfEpoch": return "the old turn replaces its own token";
    case "AuthorizeRead": return "grant a read with the current token";
    case "SessionReset": return "reset the session and retain history";
    case "MarkClear": return "block reads before clearing history";
    case "CommitClear": return "delete history and record the cutoff together";
    case "PublishLocal": return from.phase === "idle"
      ? "recover the committed clear without a turn scan"
      : "publish a fresh conversation before scanning turns";
    case "SweepLocal": return to.turn === "swept"
      ? "the local scan cancels a newer turn"
      : "finish the local turn scan";
    case "MarkGlobal": return "block reads for a whole reset";
    case "CommitGlobal": return "commit the whole reset and cancel earlier work";
    case "UndoMarker": return "discard the uncommitted notice";
    case "PublishWipe": return to.token === "none"
      ? "remove the conversation and reopen the document"
      : "keep sticker obligations in a fresh conversation";
    case "BeginFresh": return "a new turn begins after the cutoff";
    case "SweepGlobal": return to.turn === "fresh"
      ? "the whole reset leaves newer work alone"
      : "check for earlier turns";
    case "SettleInbound": return "mark old incoming messages handled";
    case "FinishGlobal": return "remove the matching reset notice";
    case "Crash": return "process stops and loses its place";
    case "Done": return null;
    default: return null;
  }
}
