export const title = "HER Mimic wakes, first messages and waiting turns";

export const colors = {
  Admission: "blue",
  Scheduling: "purple",
  Waiting: "yellow",
  Delivery: "blue",
  Recovery: "orange",
  Stopped: "orange",
  Finished: "teal",
};

export function group(v) {
  if (["inbound", "voice", "patch", "patched", "first"].includes(v.phase)) return "Admission";
  if (["reminder", "scheduled", "manual", "queued", "taken", "timer", "ready", "preparing"].includes(v.phase)) return "Scheduling";
  if (v.phase === "waiting") return "Waiting";
  if (v.phase === "request") return "Delivery";
  if (["failed", "deferred", "repair", "rolledBack"].includes(v.phase)) return "Recovery";
  if (["launched", "observed", "offered", "firstClaimed"].includes(v.phase)) return "Finished";
  return "Stopped";
}

const policies = {
  withdrawn: "access withdrawn",
  uncovered: "outside service coverage",
  disabled: "social features disabled",
};

const phases = {
  inbound: "Record incoming voice",
  retry: "Retry after lost proof or pending access change",
  voice: "Transcribing voice",
  patch: "Transcript update pending",
  patched: "Transcript saved, token reread pending",
  first: "Check bootstrap eligibility",
  firstClaimed: "Voice claimed bootstrap",
  skipped: "Input or request set aside",
  manual: "Operator requests a wake",
  queued: "Check queued request",
  taken: "Request accepted",
  timer: "Timer due",
  reminder: "One-shot reminder due",
  dueHeld: "Reminder left due",
  scheduled: "Reminder marked done",
  ready: "Check dispatch authority",
  preparing: "Wake reserved",
  launched: "Task started",
  refused: "Participation refused",
  suspended: "Dispatch suspended",
  invalidated: "Token mismatch",
  rescheduled: "Deadline rejected",
  failed: "Launch preparation failed",
  deferred: "Undo write failed",
  repair: "Earlier wake needs repair",
  rolledBack: "Undo write completed",
  request: "Replace snapshot",
  offered: "Snapshot offered",
  denied: "Snapshot refused before assembly",
  expired: "Snapshot expired during assembly",
  waiting: "Wait handlers",
  observed: "Quiet result recorded",
};

function waiter(v, i) {
  const calls = v.waits;
  const who = Array.isArray(calls) && calls.length === 2 ? calls[i - 1] : calls[i];
  return who === "console" ? "operator" : who === "agent_e1" ? "original agent" : "new agent";
}

function waiting(v) {
  const parts = [];
  if (v.booked.includes("agent_e1")) parts.push("original agent reserved");
  if (v.booked.includes("agent_e2")) parts.push("new agent reserved");
  for (let i = 1; i <= v.waitLen; i++) {
    const who = waiter(v, i);
    const stale = who === "original agent" && v.epoch === "e2";
    const status = !v.running.includes(i) ? "returned" : v.owners.includes(i) ? "owns wait" : "replaced";
    parts.push("#" + i + " " + who + " " + status + (stale ? " (old token)" : ""));
    if (v.witness === i) parts.push("witness #" + i + (stale ? " ignored" : " live"));
    if (v.observed === i) parts.push("result #" + i);
  }
  return parts;
}

function read(v) {
  const s = v.sample;
  const details = [s.rev, s.token];
  if (s.pause) details.push("paused");
  if (s.count) details.push("reset recorded");
  if (!s.deadline) details.push("deadline changed");
  const status = { reading: "reading", verified: "gate held", claimed: "claimed" };
  return status[v.proof] + " [" + details.join(", ") + "]";
}

export function state(v) {
  const parts = [phases[v.phase]];
  parts.push(policies[v.grant] || (v.revision === "p1" ? "two allowed" : "one allowed"));
  if (v.paused) parts.push("paused");
  parts.push(v.epoch === "e1" ? "original token" : "original token retired");
  if (v.mode === "chatonly") parts.push("chat only");
  if (v.resetEpoch) parts.push("new reset root");
  if (v.resetCount) parts.push("session reset recorded");
  if (v.handover) parts.push(v.epoch === "e1" ? "summary available" : "old summary hidden");
  if (v.proof !== "none") parts.push(read(v));
  if (v.peerWon) parts.push("peer consumed marker");
  parts.push(v.bootstrapSent ? "bootstrap used" : "bootstrap unused");
  if (v.manual !== "empty") parts.push("manual " + v.manual);
  if (v.reason !== "none") parts.push(v.reason);
  if (!v.sameDeadline) parts.push("deadline changed");
  if (v.counted) parts.push("wake counted");
  if (v.reachOutPending) parts.push("contact pending");
  if (v.pendingWakeRollback) parts.push("repair on disk");
  if (v.cached) parts.push("repair in memory");
  if (v.requestRevision !== "none") parts.push("packet from " + v.requestRevision);
  if (v.receipts.length || ["request", "offered", "denied", "expired"].includes(v.phase)) {
    parts.push(v.receipts.length ? "stored seqs " + v.receipts.join(", ") : "slot empty");
    if (v.epoch !== "e1") parts.push("old receipts ignored");
  }
  if (v.phase === "waiting" || v.phase === "observed") parts.push(...waiting(v));
  return parts.join(" · ");
}

export function step(action, from, to) {
  switch (action) {
    case "EditPolicy": return policies[to.grant] || "reduce the message limit";
    case "Pause": return "pause service";
    case "Rotate": return to.mode === "chatonly" ? "switch to chat only and replace the session" : "replace the session token";
    case "ResetSession": return to.epoch === "e1" ? "record reset but fail to publish" : "replace the session";
    case "GlobalReset": return "replace the reset root";
    case "RevokeSession": return "retire the revoked session";
    case "BeginRead": return "reserve a marker and read settings";
    case "PeerFinishes": return "another reader consumes the shared marker";
    case "VerifyRead": return "accept the marker and keep the writer lock";
    case "RetryRead": return "discard the unverified read";
    case "RecordVoice": return "record the voice message and start transcription";
    case "RecheckVoice": return to.phase === "retry" ? "defer pending access repair" : "check the returning transcription";
    case "PatchVoice": return to.phase === "patched" ? "save the transcript for the original session" : "reject a late transcript";
    case "RecheckToken": return to.phase === "first" ? "confirm the token after patching" : "reject the changed token";
    case "ClaimFirst": return to.phase === "firstClaimed" ? "claim bootstrap under the gate" : "reject stale input";
    case "QueueManual": return from.bootstrapSent ? "queue an operator wake" : "reserve the first wake for the operator";
    case "TakeManual": return to.manual === "queued_e1" ? "leave queued after mode change" :
      to.manual === "settled" ? "take the queued request" : "discard the blocked request";
    case "FireDue": return from.phase === "scheduled" ? "enqueue the reminder" : "fire the scheduled wake";
    case "EditSleep": return "move the sleep deadline";
    case "ClaimWake": return "reserve and count the wake";
    case "RefuseWake": return "stop dispatch after checking current settings";
    case "Launch": return "start the turn task";
    case "FailPreparation": return "launch preparation fails after reservation";
    case "DeferRollback": return "keep a failed undo in memory";
    case "Rollback": return from.cached ? "retry the undo" : from.pendingWakeRollback ? "apply the saved repair" : "undo the wake count";
    case "SyncSchedule": return to.phase === "scheduled" ? "claim the one-shot reminder" : "leave the reminder due";
    case "GrantOffer": return "replace the previous message receipts";
    case "DenyOffer": return "refuse the request before replacement";
    case "ExpireOffer": return "clear the previous receipt before discovering expiry";
    case "ReserveAgent": return to.epoch === "e1" ? "reserve a slot for the original agent" : "reserve a slot for the new agent";
    case "AgentWait": {
      const who = waiter(to, to.waitLen);
      return who + (from.owners.length ? " takes over the wait" : " starts waiting");
    }
    case "ConsoleWait": return from.owners.length ? "operator replaces an earlier wait" : "operator starts waiting";
    case "PublishWait": return "publish live evidence for the " + waiter(to, to.witness);
    case "Observe": return "save the observation for the " + waiter(to, to.observed);
    case "Superseded": return "replaced handler returns without an observation";
    case "RefuseWait": return "reject the old authority and release the wait";
    case "Done": return null;
    default: return null;
  }
}
