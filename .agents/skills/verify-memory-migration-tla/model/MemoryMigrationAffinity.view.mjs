export const title = "HER memory upgrades, access changes and recall previews";

export const colors = {
  Upgrade: "blue",
  Review: "purple",
  Withdrawal: "orange",
  Repair: "purple",
  Withheld: "yellow",
  Returned: "teal",
};

export function group(v) {
  if (v.preview === "published") return "Returned";
  if (v.preview === "invalidated_409" || v.preview === "denied_403" || v.preview === "busy_503") {
    return "Withheld";
  }
  if (v.repair !== "clear") return "Repair";
  if (v.scope === "revoking_g1") return "Withdrawal";
  return v.preview === "none" ? "Upgrade" : "Review";
}

function review(v) {
  if (v.preview === "none") return "No request yet";
  if (v.preview === "published") return "Block returned";
  if (v.preview === "denied_403") return "Access denied (403)";
  if (v.preview === "busy_503") return "Verification unavailable (503)";
  if (v.preview === "invalidated_409") {
    if (v.checked) return "Source conflict (409)";
    if (v.planChecked) return "Briefing conflict (409)";
    return "Settings conflict (409)";
  }
  if (v.preview === "selected") return "Block chosen, awaiting settings";
  if (v.checked) return "Sources checked, awaiting return";
  if (v.lease) return "Conversation checked, restore blocked";
  if (v.planChecked) return "Briefing checked, awaiting conversation";
  return "Settings matched, awaiting briefing";
}

function store(v) {
  const progress = {
    pre_v7: "Legacy store",
    previewed: v.incarnation === "inc2" ? "Upgrade refused on replacement" : "Store inspected",
    migrating: "Upgrade in progress",
    migrated: "Upgrade committed",
    rolled_back: "Upgrade undone",
  };
  const identity = { none: "no identity", inc1: "original identity", inc2: "new identity" };
  const parts = [progress[v.phase], "version " + v.version, identity[v.metadata]];
  if (v.legacyTag === false && v.metadata !== "none") parts.push("began unmarked");
  if (v.tables !== (v.version === 7)) parts.push(v.tables ? "early affinity tables" : "missing affinity tables");
  if (v.metadata !== "none" && v.metadata !== v.incarnation) parts.push("identity mismatch");
  return parts.join(", ");
}

function admission(v) {
  const states = {
    none: "No generation row",
    active_g1: "First admission",
    revoking_g1: v.change === "unchanged" ? "Removal in progress" : "Access removed",
    active_g2: v.change === "unchanged" ? "Removal undone" : "Access granted again",
  };
  const policy = {
    mimic: "Mimic grant served",
    chat_fallback: "Chat empty-list fallback",
    chat: "Chat admitted",
    mimic_unlisted: "Mimic grant missing",
    unserved: "Service coverage lost",
    denied: "Session denied",
    closed_owner: "Closed agent owner, preview disabled",
    closed_other: "Closed agent non-owner",
    unavailable: "Policy unavailable",
  };
  const parts = [policy[v.policy], states[v.scope]];
  if (v.generation) parts.push("generation " + v.generation);
  if (v.rotated) parts.push("old token retired");
  if (v.score === "applied") parts.push(v.eligible ? "score saved" : "stale score saved");
  if (v.score === "rejected") parts.push("score refused");
  if (v.projection === "admitted") parts.push("score read under admission");
  if (v.projection === "fenced") parts.push("score read during withdrawal");
  return parts.join(", ");
}

function repair(v) {
  const status = {
    outage: "Inventory unavailable, repair pending",
    preparing: "Restore holds a pending operation",
    rollback_match: "Prior baseline verified",
    rollback_mismatch: "Prior baseline disagrees",
    rebound: "Repair bound to replacement",
    verified_rollback: "Prior row bound to rotated identity",
    identity_conflict: "Prior binding retained, repair blocked",
    restore_pending: "Full restore pending",
  };
  return status[v.repair] || "";
}

function material(v) {
  if (v.change === "row_changed") return v.clipped ? "Text beyond excerpt changed" : "Memory archived";
  if (v.change === "settings_changed") return "Settings edited";
  if (v.plan === "held") return "Memory used by another briefing";
  if (v.plan === "new_generation") return "Briefing replaced";
  return "";
}

function backfill(v) {
  if (v.batch === "idle") return "";
  if (v.batch === "pending") return "Memory queued for indexing";
  if (v.batch === "encoded") return "Vector ready for review";
  if (v.batch === "refused") return "Index update refused";
  const result = v.cached ? "Vector saved" : "Vector skipped";
  return result + (v.cursor ? ", progress advanced" : ", progress held");
}

export function state(v) {
  return [review(v), store(v), admission(v), repair(v), material(v), backfill(v)].filter(Boolean).join(" · ");
}

export function step(action, from, to) {
  if (action === "Done") return null;
  if (action === "Preflight") return "inspect the legacy database without writing";
  if (action === "BeginUpgrade") return "match the backed-up source and open the transaction";
  if (action === "CommitUpgrade") return from.legacyTag ? "keep the identity and install version 7" : "install version 7 and its first identity";
  if (action === "RollbackUpgrade") return "discard the unfinished upgrade";
  if (action === "ReplaceStore") return "restore a copy with a fresh identity";
  if (action === "SelectBatch") return "choose a memory missing from the index";
  if (action === "EncodeBatch") return "compute its vector outside the database";
  if (action === "SettleBatch") {
    if (to.batch === "refused") return "refuse work for the former database";
    return to.cached ? "save the vector and progress together" : "skip the changed memory and retain its place";
  }
  if (action === "SamplePolicy") return "read normalized policy for the selected mode";
  if (action === "FenceIndependent") return "withdraw the grant for an already unserved key";
  if (action === "UnverifiedMode") return "retain the fence after an uncertain mode write";
  if (action === "SwitchMode") return "retire tokens and publish the new mode";
  if (action === "LosePolicyRead") return "lose access to current settings or mode";
  if (action === "DeferRepair") return "retain pending work during an outage";
  if (action === "RetryInventory") return "read the inventory again";
  if (action === "PrepareMemory") return "bind the pending operation before replacement";
  if (action === "CheckRollback") return "compare the rollback member with the prior baseline";
  if (action === "FinishMemory") return to.repair === "identity_conflict"
    ? "rotate identity and retain the conflict" : "rotate identity and bind verified evidence";
  if (action === "RestorePending") return "full restore requires recovery";
  if (action === "RegisterScope") return "record the first admission";
  if (action === "FenceScope") return "block score updates before removing access";
  if (action === "RemoveAccess") return "save the narrower access policy";
  if (action === "RetireToken") return "retire the conversation token";
  if (action === "ActivateAgain") return from.rotated ? "grant fresh access" : "undo the failed removal with a fresh generation";
  if (action === "TryScore") return to.score === "applied" ? "save the interaction score" : "reject the old or missing admission";
  if (action === "ReadScore") return to.projection === "fenced" ? "read the stored score despite withdrawal" : "read the stored score";
  if (action === "SelectRecall") return to.preview === "selected" ? "choose a visible memory" : "withhold before selection";
  if (action === "ArchiveRow") return "archive the chosen memory";
  if (action === "EditClippedTail") return "edit text outside the displayed excerpt";
  if (action === "ChangeSettings") return "edit the recall settings";
  if (action === "AdvanceWake") return to.plan === "held" ? "another briefing uses this memory" : "start a new briefing generation";
  if (action === "ConfirmView") {
    if (to.preview === "busy_503") return "cannot verify preview authority";
    if (to.preview === "denied_403") return "deny participation or changed mode";
    return to.preview === "confirmed" ? "match the refreshed settings" : "withhold after a settings change";
  }
  if (action === "CheckPlan") return to.plan === "original" ? "match the briefing and unused memory" : "withhold after the briefing changed";
  if (action === "CheckConversation") {
    if (to.preview === "busy_503") return "withhold while access or restore blocks the read";
    return to.lease ? "match the token and retain restore protection" : "deny the retired token";
  }
  if (action === "CheckSources") return to.preview === "confirmed" ? "match the database, full source and rendered text" : "withhold the conflicting block";
  if (action === "Publish") return "return the checked block within the deadline";
  return null;
}
