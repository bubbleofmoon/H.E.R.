export const title = "HER voice, forwarded replies and text fallback";

export const colors = {
  Preparing: "blue",
  Sending: "teal",
  Checking: "yellow",
  Stopped: "orange",
  Finished: "purple",
};

const routes = {
  voice: "Spoken reply",
  tool: "Forward from a tool",
  chat: "Forward from ordinary chat",
  media: "Forward from chat with an attachment",
};

const stages = {
  admit: "waiting for admission",
  synth: "waiting for speech",
  voiceGuard: "checking permission to speak",
  begin: "ready to record the plan",
  check: "checking before the attempt",
  log: "ready to record the attempt",
  acquire: "waiting for transport authority",
  dispatchCheck: "authority held for the final guard",
  dispatch: "authority held after the guard",
  cancel: "authority released or unavailable, cancellation due",
  wire: "request write started under authority",
  pending: "authority released, waiting for the reply",
  connectFailed: "authority released, no request written",
  writeUnknown: "authority released, write outcome uncertain",
  history: "checking recent messages",
  decide: "choosing how to finish",
  textAdmission: "checking the replacement text",
  finish: "deciding whether to notify the owner",
  done: "finished",
};

const service = {
  listening: "transcription listener running",
  ready: "transcription available",
  busy: "transcription at capacity",
  stopped: "transcription listener stopped",
};

const speech = {
  ready: "audio prepared",
  synth_failed: "speech generation timed out",
  auth_rejected: "speech service denied access",
};

const access = {
  allowed: "permission current",
  withdrawn: "permission withdrawn",
  uncovered: "outside Mimic service coverage",
  media_stopped: "media deadline expired",
  suspended: "conversation paused",
  secret_refused: "sensitive content blocked",
};

const restrictions = {
  unmuted: "group open",
  personal_muted: "bot muted",
  whole_group_muted: "whole group muted",
};

const receipts = {
  none: "no plan recorded",
  intent: "plan recorded",
  attempted: "attempt recorded",
  confirmed: "delivery confirmed",
  not_committed_tech: "technical rejection",
  not_committed_policy: "gateway denied access",
  not_committed_mute: "gateway reported a mute",
  unknown: "delivery unverified",
  cancelled: "attempt cancelled",
  superseded: "new arrival cancelled the plan",
};

const proofs = {
  missing: "no unique match",
  claimed: "match already used",
  text: "one matching text",
  record: "one matching voice message",
  digest: "one matching set of forwarded messages",
};

const refusals = {
  policy: "permission check failed",
  mute: "local mute check failed",
  quota: "rate limit reached",
  revision: "reply needs revision",
  secret: "content check failed",
};

export function group(v) {
  if (v.phase === "history") return "Checking";
  if (v.phase === "done") {
    const result = v.onText ? v.textItem : v.primary;
    if (result === "unknown") return "Checking";
    return result === "confirmed" ? "Finished" : "Stopped";
  }
  if (v.phase === "finish" && v.refusal !== "none") return "Stopped";
  if (v.phase === "admit" || v.phase === "synth" || v.phase === "voiceGuard") return "Preparing";
  return "Sending";
}

export function state(v) {
  const parts = [
    routes[v.route],
    v.onText ? "replacement text" : "original reply",
    stages[v.phase],
    service[v.sidecar],
    access[v.authority],
    restrictions[v.mute],
    "original reply — " + receipts[v.primary],
  ];
  if (!v.voiceTool) parts.push("voice tool disabled");
  if (v.synth !== "none") parts.push(speech[v.synth]);
  if (!v.room) parts.push("original quota exhausted");
  if (!v.textRoom) parts.push("text quota exhausted");
  if (v.charged) parts.push("voice quota spent");
  if (v.formatRejected) parts.push("forward format rejected");
  if (v.recordError) parts.push("rejection could not be saved");
  if (v.onText) parts.push("replacement — " + receipts[v.textItem]);
  if (v.evidence !== "none") parts.push(proofs[v.evidence]);
  if (v.refusal !== "none") parts.push(refusals[v.refusal]);
  if (v.fallback === "sent") parts.push("text dispatched");
  if (v.fallback === "suppressed") parts.push("text withheld");
  if (v.alert === "alerted") parts.push("failure notice requested");
  if (v.alert === "suppressed") parts.push("no failure notice");
  return parts.join(" · ");
}

export function step(action, from, to) {
  if (action === "Done") return null;
  if (action === "ObserveListener") return service[to.sidecar];
  if (action === "RecordMute") return restrictions[to.mute];
  if (action === "LosePermission") return access[to.authority];
  if (action === "ExpireMedia") return "media deadline expires";
  if (action === "DisableVoice") return "operator disables the voice tool";
  if (action === "Admit") return refusals[to.refusal] ?? "initial checks pass";
  if (action === "Synthesize") return speech[to.synth];
  if (action === "VoiceGuard") return refusals[to.refusal] ?? "voice permission still holds";
  if (action === "BeginItem") return to.phase === "finish" ? "mute blocks the plan" : "save the send plan";
  if (action === "PassGuard") return "last check before recording passes";
  if (action === "CancelItem") return "cancel before recording an attempt";
  if (action === "SupersedeItem") return "new arrival calls for a revised reply";
  if (action === "WriteAttempt") return "save the attempt";
  if (action === "AcquireAuthority") return to.phase === "cancel" ? "transport authority unavailable" : "acquire transport authority";
  if (action === "CheckDispatch") return refusals[to.refusal] ?? "final guard passes under authority";
  if (action === "RecordCancellation") return "record cancellation without transmitting";
  if (action === "ConnectFailed") return "release authority after failure before writing";
  if (action === "Dispatch") {
    if (from.onText) return "submit the replacement text";
    return from.route === "voice" ? "submit the audio" : "submit the forwarded messages";
  }
  if (action === "ReleaseAuthority") return to.phase === "pending" ? "finish writing and release authority" : "write fails after starting, release authority";
  if (action === "SettleReply") {
    if (from.phase === "connectFailed") return "record definite pre-write failure";
    if (from.phase === "writeUnknown") return "record uncertain transmission before checking history";
    if (!to.onText && to.recordError) return "cannot save the gateway rejection";
    if (!to.onText && to.formatRejected) return "gateway rejects the forward format";
    return "read reply and record outcome — " + receipts[to.onText ? to.textItem : to.primary];
  }
  if (action === "CheckHistory") {
    const result = to.onText ? to.textItem : to.primary;
    return result === "confirmed" ? "history proves delivery" : "leave delivery unverified without resending";
  }
  if (action === "DecideFallback") {
    if (to.charged) return "charge one voice delivery";
    if (to.phase !== "textAdmission") return "close this batch without another send";
    return from.route === "voice" ? "request a text reply" : "release the forward and split the reply";
  }
  if (action === "AdmitText") return to.phase === "finish" ? "withhold replacement text" : "admit a separate text batch";
  if (action === "Finish") return to.alert === "alerted" ? "request a failure notice" : "finish without a failure notice";
  return null;
}
