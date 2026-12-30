export const title = "HER console edits, confirmation and session recovery";

export const colors = {
  Editing: "blue",
  Confirmation: "yellow",
  Saving: "purple",
  Recovery: "orange",
  Attention: "pink",
  Finished: "teal",
};

export function group(v) {
  if (v.staleRows || v.leftDirty || v.auth === "expired_401") return "Attention";
  if (v.auth === "reconnecting" || v.misses === 2) return "Recovery";
  if (v.returned || v.phase === "away") return "Finished";
  if (v.notice === "failure") return "Attention";
  if (v.phase === "finished") return "Finished";
  if (v.modal === "open_unconfirmed") return "Confirmation";
  if (v.phase === "ready") return "Editing";
  return "Saving";
}

const pages = {
  settings: "Protected settings",
  models: "Model settings",
  security: "Security switch",
  overview: "Participation mode",
};

const edits = {
  clean: "unchanged",
  dirty_draft: "edited",
  saving: "save pending",
  committed: "saved",
  failed_dirty: "failed, edit kept",
};

const replies = {
  ok: "write acknowledged",
  conflict_409: "conflict reported by server",
  partial_fail: "one write failed",
  auth_401: "session refused",
  timeout: "reply timed out",
};

const status = {
  expected: "original selection observed",
  changed: "different selection observed",
  match: "requested selection observed",
  stale: "no current reading",
};

function keys(list) {
  const names = [];
  if (list.includes("a")) names.push("first");
  if (list.includes("b")) names.push("second");
  if (list.includes("mode")) names.push("mode edit");
  return names.join(" and ");
}

function blocked(v) {
  return v.batch.some(key => v.saved.includes(key));
}

function activity(v) {
  if (v.auth === "expired_401") return "sign-in required";
  if (v.auth === "reconnecting") return "checking new session";
  if (v.returned) return "signed back in";
  if (v.phase === "away") return "editor left";
  if (v.phase === "leave") return "discard decision pending";
  if (v.phase === "prompt") return blocked(v) ? "retry includes a saved item" : "review change";
  if (v.phase === "checking") return blocked(v) ? "saved item lacks original values" : "checking original values";
  if (v.phase === "writing") return "request in progress";
  if (v.phase === "reading") return v.page === "overview" ? "verifying selection" : "refreshing after save";
  if (v.phase === "finished") return "request settled";
  return "editor open";
}

function polls(v) {
  if (v.epoch === "r1") return v.pending.includes("r1") ? "first refresh pending" : "first refresh ended";
  const old = v.pending.includes("r1");
  const latest = v.pending.includes("r2");
  if (old && latest) return "older and newer refreshes pending";
  if (old) return "older reply outstanding";
  if (latest) return "newer refresh pending";
  return "no background replies due";
}

export function state(v) {
  const parts = [pages[v.page], activity(v)];
  if (v.modal === "confirmed_submit") parts.push("approved");
  if (v.modal === "open_unconfirmed") parts.push("approval pending");
  if (v.page === "settings" || v.page === "models") {
    parts.push("first " + edits[v.entries.a], "second " + edits[v.entries.b]);
    if (v.batch.length) parts.push("batch covers " + keys(v.batch));
    if (v.saved.length) parts.push("accepted " + keys(v.saved));
  }
  if (v.page === "overview") {
    parts.push(v.modeDraft ? "mode edit kept" : "no mode edit", status[v.seen]);
  }
  if (v.outcome !== "none") parts.push(replies[v.outcome]);
  if (v.notice === "failure") parts.push("last result failed");
  if (v.notice === "success") parts.push("last result successful");
  if (v.beforeExpiry.length) parts.push("unsaved at sign-out " + keys(v.beforeExpiry));
  if (v.staleRows) parts.push("obsolete reply applied");
  if (v.leftDirty) parts.push("left without approval");
  if (v.misses === 1) parts.push("one refresh missed");
  if (v.misses === 2) parts.push("connection warning");
  parts.push(polls(v));
  return parts.join(" · ");
}

export function step(action, from, to) {
  if (action === "Done") return null;
  if (action === "Refresh") return "start a newer refresh";
  if (action === "PublishPoll") return to.staleRows ? "apply an obsolete reply" : "accept current data";
  if (action === "MissPoll") return to.misses === 2 ? "show connection warning" : "all refresh sources fail";
  if (action === "IgnorePoll") return from.returned ? "ignore previous session reply" : "ignore superseded refresh";
  if (action === "Unauthorized") return to.beforeExpiry.length ? "login replaces the editor and loses unsaved input" : "session expires";
  if (action === "Reconnect") return "login accepted, check session";
  if (action === "EnterWorkbench") return "session verified, reopen workbench";
  if (action === "Edit") return from.entries.a !== to.entries.a ? "edit first setting" : "edit second setting";
  if (action === "RequestSave") return "request save of " + keys(to.batch);
  if (action === "RequestSwitch") return "ask to change the security switch";
  if (action === "ConfirmSave") return from.notice === "failure" ? "retry the original request" : "approve change";
  if (action === "RejectCheck") return blocked(from) ? "already saved item blocks retry" : "cannot verify original values";
  if (action === "PostBatch") return "send checked changes";
  if (action === "BatchReply") return "server accepts " + keys(to.saved) + ", refresh settings";
  if (action === "AllConflict") return "server rejects the batch for a conflict";
  if (action === "SettleBatch") return to.notice === "failure" ? "keep failed edits and report the error" : "clear saved edits";
  if (action === "SwitchReply") return to.notice === "success" ? "switch change accepted" : "switch change refused";
  if (action === "EditMode") return "choose another participation mode";
  if (action === "PostMode") return "send selection with its original values";
  if (action === "ModeReply") return replies[to.outcome] + ", check current mode";
  if (action === "ReadMode") return to.notice === "success" ? "verify and clear selection" : "retain unverified or rejected edit";
  if (action === "TryLeave") return to.phase === "leave" ? "ask before leaving unsaved edits" : "leave editor";
  if (action === "DiscardAndLeave") return "approve discard and leave";
  if (action === "Cancel") return "cancel and keep editing";
  return null;
}
