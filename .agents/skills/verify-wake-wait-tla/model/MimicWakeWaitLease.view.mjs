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
  if (["manual", "queued", "taken", "timer", "ready", "preparing"].includes(v.phase)) return "Scheduling";
  if (v.phase === "waiting") return "Waiting";
  if (["request", "offer"].includes(v.phase)) return "Delivery";
  if (["failed", "deferred", "repair", "rolledBack"].includes(v.phase)) return "Recovery";
  if (["launched", "observed", "offered", "firstClaimed"].includes(v.phase)) return "Finished";
  return "Stopped";
}

function policy(v) {
  if (v.grant === "withdrawn") return "access withdrawn";
  return v.revision === "p1" ? "two messages allowed" : "one message allowed";
}

function reader(v) {
  if (v.proof === "verified_p1") return "Settings verified, writer lock held";
  if (v.proof === "none") return "Incoming voice message admitted";
  if (v.peerWon) return "Another reader used the marker";
  if (v.revision !== "p1" || v.epoch !== "e1") return "A write invalidated the read";
  return "Reading settings with a shared marker";
}

function waiter(v, i) {
  if (v.waits[i] === "console") return "operator";
  return v.waits[i] === "agent_e1" ? "original agent" : "new agent";
}

function waiting(v) {
  const calls = [];
  for (let i = 1; i <= v.waitLen; i++) calls.push(i);
  const reserved = [];
  if (v.booked.includes("agent_e1")) reserved.push("original agent has a slot");
  if (v.booked.includes("agent_e2")) reserved.push("new agent has a slot");
  if (!calls.length && !reserved.length) return "No wait requested";
  return calls.map(i => {
    const name = (i === 1 ? "First " : "Second ") + waiter(v, i);
    const agent = v.waits[i] !== "console";
    const stale = agent && v.waits[i] === "agent_e1" && v.epoch === "e2";
    let status = "owns the wait";
    if (!v.running.includes(i)) status = "returned";
    else if (!v.owners.includes(i)) status = "replaced";
    else if (stale || (agent && v.grant === "withdrawn")) status = "blocked, awaiting release";
    else if (agent && v.witness !== i) status = "owns the wait, publication pending";
    if (v.witness === i) status += stale ? ", old evidence ignored" : ", live evidence";
    if (v.observed === i) status += ", observation saved";
    return name + " " + status;
  }).concat(reserved).join(" / ");
}

function progress(v) {
  switch (v.phase) {
    case "inbound": return reader(v);
    case "retry": return v.peerWon ? "Read again after another reader" : "Read again after a write";
    case "voice": return "Transcribing the original voice message";
    case "patch": return "Input accepted, transcript update pending";
    case "patched": return "Transcript saved, first wake unchecked";
    case "first": return "First wake available at the last check";
    case "firstClaimed": return "Voice message took the first wake";
    case "manual": return "Operator requests a wake";
    case "queued": return v.mode === "mimic" ? "Operator request queued" : "Request left for a later tick";
    case "taken": return "Operator request accepted";
    case "timer": return "Timer due";
    case "ready": return "Wake ready for permission check";
    case "preparing": return "Wake reserved, launch pending";
    case "launched": return "Turn task started";
    case "refused": return "Wake refused by current access rules";
    case "suspended": return "Wake held until service resumes";
    case "invalidated": return "Queued wake lost its session";
    case "rescheduled": return "Old timer rejected";
    case "skipped": return v.manual === "discarded" ? "Old operator request discarded" : "Voice input set aside";
    case "failed": return "Launch failed, undo pending";
    case "deferred": return "Undo write failed";
    case "repair": return "Earlier wake needs repair";
    case "rolledBack": return "Undo write completed";
    case "request": return "Preparing a replacement message list";
    case "offer": return "Request settings loaded";
    case "offered": return "Message list offered";
    case "denied": return "Message list refused";
    case "expired": return "Offer expired during assembly";
    case "waiting":
    case "observed": return waiting(v);
  }
}

export function state(v) {
  const parts = [progress(v), policy(v)];
  parts.push(v.epoch === "e1" ? "original session" : "replacement session");
  if (v.mode === "chatonly") parts.push("chat only");
  if (v.handover) parts.push(v.epoch === "e1" ? "summary available" : "old summary hidden");
  parts.push(v.bootstrapSent ? "first wake used" : "first wake unused");
  if (v.manual === "settled") parts.push("operator request removed");
  if (v.reason !== "none") {
    parts.push({
      admin: "operator wake",
      bootstrap: "initial wake",
      timeout: "sleep timer",
      proactiveCheck: "proactive contact",
      atMention: "direct mention",
    }[v.reason]);
    if (!v.sameDeadline) parts.push("timer changed");
    if (v.counted) parts.push("wake counted");
    if (v.reachOutPending) parts.push("contact still pending");
    if (v.pendingWakeRollback) parts.push("repair saved on disk");
    if (v.cached) parts.push("repair held in memory");
  }
  if (v.phase === "request" || v.requestRevision !== "none") {
    if (v.requestRevision === "p1" && v.revision === "p2") parts.push("using earlier settings");
    parts.push(v.receipts.length === 0 ? "receipt cleared" :
      v.receipts.includes(2) ? "both messages credited" : "first message credited");
    if (v.epoch === "e2") parts.push("old receipts ignored");
  }
  return parts.join(" · ");
}

export function step(action, from, to) {
  switch (action) {
    case "EditPolicy": return to.grant === "withdrawn" ? "withdraw conversation access" : "reduce the message limit";
    case "Rotate": return to.mode === "chatonly" ? "switch to chat only and replace the session" : "replace the session token";
    case "ResetSession": return "reset the conversation";
    case "RevokeSession": return "retire the revoked session";
    case "BeginRead": return "reserve a marker and read settings";
    case "PeerFinishes": return "another reader consumes the shared marker";
    case "VerifyRead": return "accept the marker and keep the writer lock";
    case "RetryRead": return "discard the unverified read";
    case "RecordVoice": return "record the voice message and start transcription";
    case "RecheckVoice": return to.phase === "patch" ? "accept the returning transcription" : "reject the returning transcription";
    case "PatchVoice": return to.phase === "patched" ? "save the transcript for the original session" : "reject a late transcript";
    case "CheckFirst": return to.phase === "first" ? "find the first wake unused" : "skip the first wake";
    case "ClaimFirst": return "mark the first wake used";
    case "QueueManual": return from.bootstrapSent ? "queue an operator wake" : "reserve the first wake for the operator";
    case "TakeManual": return to.manual === "settled" ? "take the queued request" : "discard the old session's request";
    case "FireDue": return from.phase === "timer" ? "fire the scheduled wake" : "send the operator request to the scheduler";
    case "EditSleep": return "move the sleep deadline";
    case "ClaimWake": return "reserve and count the wake";
    case "RefuseWake": return "stop dispatch after checking current settings";
    case "Launch": return "start the turn task";
    case "FailPreparation": return "launch preparation fails after reservation";
    case "DeferRollback": return "keep a failed undo in memory";
    case "Rollback": return from.cached ? "retry the undo" : from.pendingWakeRollback ? "apply the saved repair" : "undo the wake count";
    case "ReadOffer": return "load settings for the message request";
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
