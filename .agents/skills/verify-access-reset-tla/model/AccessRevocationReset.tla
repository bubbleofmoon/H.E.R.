----------------------- MODULE AccessRevocationReset -----------------------
(* HER access revocation, full restore, session reset and history clear.
 * Sync commit: 34a298c8. One explicitly listed conversation.
 * A pending target is a key. Only rotate_if_epoch compares epochs.
 * See SKILL.md for the lock boundaries and counterexample witnesses.
 *)
EXTENDS Naturals

VARIABLES
  phase,           \* control point of the current call
  pending,         \* durable entry, with or without the target key
  allowed,         \* effective policy still admits this key
  failed,          \* accumulated error in this revocation attempt
  binding,         \* archived unfinished row versus retained ID and social token
  token,           \* e1 = original, e2 = any fresh successor, none = absent
  bootstrapSent, engineHandover,
  retiredReplacement, \* history of revoke_key_with rotating a successor
  marker, wiped,   \* pendingHistoryClear or pendingGlobalReset and its wiped bit
  epochSet,        \* top-level resetEpoch equals this global reset's nonce
  settled,         \* old inbound event handled by global settlement
  boundary,        \* single administrative reset committed in SQLite
  accessFence,     \* at least one record_reset_why committed
  turn,            \* fresh and swept distinguish work begun after the cutoff
  held             \* pre-boundary turn_ledger_held row

policy == <<pending, allowed>>
social == <<token, bootstrapSent, engineHandover>>
reset == <<marker, wiped, epochSet, settled>>
ledger == <<boundary, accessFence, turn, held>>
vars == <<phase, policy, failed, binding, social, retiredReplacement, reset, ledger>>

Init ==
  /\ binding = "none"
  /\ phase = "idle"
  /\ pending = "none"
  /\ allowed = TRUE
  /\ failed = FALSE
  /\ token = "e1"
  /\ bootstrapSent = TRUE
  /\ engineHandover = FALSE
  /\ retiredReplacement = FALSE
  /\ marker = "none"
  /\ wiped = FALSE
  /\ epochSet = FALSE
  /\ settled = FALSE
  /\ boundary = "none"
  /\ accessFence = FALSE
  /\ turn \in {"open", "none"}
  /\ held = (turn = "open")

\* conversation_state::published checks the bit, not the SQL nonce.
Published ==
  /\ marker # "clear_marked"
  /\ (marker = "reset_marked" => wiped)

Open == turn \in {"open", "paused", "fresh"}
BeforeCutoff == turn \in {"open", "paused"}
LocalEnd == IF turn = "fresh" THEN "swept" ELSE "cancelled"

\* --- Full restore with writers stopped until reconciliation returns ---
\* One archive fixture, taken before policy publication with a saved
\* target and legacy handover. The retained turn and held input survive.
RestoreArchive ==
  /\ phase = "idle"
  /\ marker = "none"
  /\ turn = "open"
  /\ boundary = "none" /\ ~accessFence  \* fixture precedes any ledger reset
  /\ binding' \in {"bound_matching", "bound_conflict", "older_session"}
  /\ pending' = "target"
  /\ allowed' = TRUE
  /\ token' = IF binding' = "older_session" THEN "e2" ELSE "e1"
  /\ bootstrapSent' = TRUE
  /\ engineHandover' = TRUE
  /\ phase' = "inspect"
  /\ UNCHANGED <<failed, retiredReplacement, reset, ledger>>

\* reconcile_conversations finds the same ID. A different backend fails.
RefuseRestore ==
  /\ phase = "inspect"
  /\ binding = "bound_conflict"
  /\ phase' = "refused"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement, reset, ledger>>

RotateRestored ==
  /\ phase = "inspect"
  /\ binding # "bound_conflict"
  /\ phase' = "pause"
  /\ token' = "e2"
  /\ UNCHANGED <<policy, failed, binding, bootstrapSent, engineHandover,
                 retiredReplacement, reset, ledger>>

PauseRestored ==
  /\ phase = "pause"
  /\ phase' = "idle"
  /\ turn' = "paused"
  /\ binding' = "none"
  /\ UNCHANGED <<policy, failed, social, retiredReplacement, reset,
                 boundary, accessFence, held>>

\* --- commit_access_lists: interaction and social gates through publication ---
PrepareAccess ==
  /\ phase = "idle"
  /\ allowed
  /\ pending = "none"
  /\ pending' = "intent"
  /\ phase' = "prepared"
  /\ UNCHANGED <<allowed, failed, binding, social, retiredReplacement, reset, ledger>>

AbortUnpublished ==
  /\ phase = "prepared"
  /\ pending' = "none"
  /\ phase' = "idle"
  /\ UNCHANGED <<allowed, failed, binding, social, retiredReplacement, reset, ledger>>

PublishPolicy ==
  /\ phase = "prepared"
  /\ allowed' = FALSE
  /\ phase' = "select"
  /\ UNCHANGED <<pending, failed, binding, social, retiredReplacement, reset, ledger>>

\* finish_pending_revocations_locked uses the saved before/after even
\* when the process died before the settings commit.
RetryAccess ==
  /\ phase = "idle"
  /\ pending # "none"
  /\ phase' = "select"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement, reset, ledger>>

RecordTarget ==
  /\ phase = "select"
  /\ pending' = "target"
  /\ phase' = "fence"
  /\ UNCHANGED <<allowed, failed, binding, social, retiredReplacement, reset, ledger>>

\* revoke_key_with accumulates failures and continues through cancellation.
FenceAccess ==
  /\ phase = "fence"
  /\ accessFence' = TRUE
  /\ held' = FALSE
  /\ phase' = "invalidate"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement, reset, boundary, turn>>

FenceBusy ==
  /\ phase = "fence"
  /\ failed' = TRUE
  /\ phase' = "invalidate"
  /\ UNCHANGED <<policy, binding, social, retiredReplacement, reset, ledger>>

InvalidateCurrent ==
  /\ phase = "invalidate"
  /\ Published
  /\ token' = IF token = "none" THEN "none" ELSE "e2"
  /\ bootstrapSent' = FALSE
  /\ engineHandover' = FALSE
  /\ retiredReplacement' = (retiredReplacement \/ token = "e2")
  /\ phase' = "cancel"
  /\ UNCHANGED <<policy, failed, binding, reset, ledger>>

InvalidationFailed ==
  /\ phase = "invalidate"
  /\ failed' = TRUE
  /\ phase' = "cancel"
  /\ UNCHANGED <<policy, binding, social, retiredReplacement, reset, ledger>>

CancelAccess ==
  /\ phase = "cancel"
  /\ turn' = IF Open THEN "cancelled" ELSE turn
  /\ phase' = "finish"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement, reset,
                 boundary, accessFence, held>>

CancellationFailed ==
  /\ phase = "cancel"
  /\ failed' = TRUE
  /\ phase' = "finish"
  /\ UNCHANGED <<policy, binding, social, retiredReplacement, reset, ledger>>

KeepPending ==
  /\ phase = "finish"
  /\ failed
  /\ phase' = "idle"
  /\ failed' = FALSE
  /\ UNCHANGED <<policy, binding, social, retiredReplacement, reset, ledger>>

ForgetAccess ==
  /\ phase = "finish"
  /\ ~failed
  /\ pending' = "none"
  /\ phase' = "removed"
  /\ UNCHANGED <<allowed, failed, binding, social, retiredReplacement, reset, ledger>>

ReleaseInteraction ==
  /\ phase = "removed"
  /\ phase' = "idle"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement, reset, ledger>>

\* --- Other social writers and a successful authorize_read observation ---
\* A mode change holds the interaction gate. An old turn's conditional
\* rotation needs only the social gate, free between revocation writes.
ModeRotation ==
  /\ phase = "idle"
  /\ Published
  /\ token = "e1"
  /\ token' = "e2"
  /\ UNCHANGED <<phase, policy, failed, binding, bootstrapSent, engineHandover,
                 retiredReplacement, reset, ledger>>

RotateIfEpoch ==
  /\ phase \in {"idle", "select", "fence", "invalidate", "cancel", "finish"}
  /\ Published
  /\ turn = "open"
  /\ token = "e1"
  /\ token' = "e2"
  /\ UNCHANGED <<phase, policy, failed, binding, bootstrapSent, engineHandover,
                 retiredReplacement, reset, ledger>>

AuthorizeRead ==
  /\ phase = "idle"
  /\ allowed
  /\ token # "none"
  /\ Published
  /\ phase' = "read"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement, reset, ledger>>

\* --- reset_session: no pending-access check. Only clear has an intent. ---
SessionReset ==
  /\ phase = "idle"
  /\ boundary = "none"
  /\ Published
  /\ token # "none"
  /\ boundary' = "session"
  /\ held' = FALSE
  /\ phase' = "project"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement, reset, accessFence, turn>>

MarkClear ==
  /\ phase = "idle"
  /\ boundary = "none"
  /\ Published
  /\ token # "none"
  /\ marker' = "clear_marked"
  /\ phase' = "clearSql"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement,
                 wiped, epochSet, settled, ledger>>

CommitClear ==
  /\ phase = "clearSql"
  /\ boundary' = "clear"
  /\ held' = FALSE
  /\ phase' = "project"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement, reset, accessFence, turn>>

\* finish_clear_locked publishes only on an epoch match. It does not
\* resume the normal reset_session post-publication cancellation loop.
PublishLocal ==
  /\ (phase = "project" \/
        (phase = "idle" /\ marker = "clear_marked" /\ boundary = "clear"))
  /\ marker' = "none"
  /\ token' = "e2"
  /\ bootstrapSent' = FALSE
  /\ engineHandover' = FALSE
  /\ phase' = IF phase = "project" THEN "sweep" ELSE "idle"
  /\ UNCHANGED <<policy, failed, binding, retiredReplacement, wiped, epochSet, settled, ledger>>

SweepLocal ==
  /\ phase = "sweep"
  /\ turn' = IF Open THEN LocalEnd ELSE turn
  /\ phase' = "idle"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement, reset,
                 boundary, accessFence, held>>

\* --- reset_all_v2_with and recover_global_reset_with ---
MarkGlobal ==
  /\ phase = "idle"
  /\ boundary = "none"
  /\ marker = "none"
  /\ marker' = "reset_marked"
  /\ phase' = "globalSql"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement,
                 wiped, epochSet, settled, ledger>>

CommitGlobal ==
  /\ phase = "globalSql"
  /\ boundary' = "global"
  /\ held' = FALSE
  /\ turn' = IF Open /\ BeforeCutoff THEN "cancelled" ELSE turn
  /\ phase' = "wipe"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement, reset, accessFence>>

\* A missing or different SQL nonce removes an uncommitted intent.
UndoMarker ==
  /\ phase = "idle"
  /\ marker # "none"
  /\ boundary = "none"
  /\ marker' = "none"
  /\ UNCHANGED <<phase, policy, failed, binding, social, retiredReplacement,
                 wiped, epochSet, settled, ledger>>

PublishWipe ==
  /\ phase \in {"wipe", "idle"}
  /\ marker = "reset_marked"
  /\ boundary = "global"
  /\ ~wiped
  /\ token' \in {"none", "e2"}  \* only sticker liabilities keep a projection
  /\ bootstrapSent' = FALSE
  /\ engineHandover' = FALSE
  /\ epochSet' = TRUE
  /\ wiped' = TRUE
  /\ phase' = "idle"
  /\ UNCHANGED <<policy, failed, binding, retiredReplacement, marker, settled, ledger>>

\* A fresh admission after publication can win the race to the ledger.
BeginFresh ==
  /\ (phase = "sweep" \/ (phase = "idle" /\ marker = "reset_marked" /\ wiped))
  /\ Published
  /\ allowed
  /\ token # "none"
  /\ turn = "none"
  /\ turn' = "fresh"
  /\ UNCHANGED <<phase, policy, failed, binding, social, retiredReplacement, reset,
                 boundary, accessFence, held>>

SweepGlobal ==
  /\ phase = "idle"
  /\ marker = "reset_marked"
  /\ wiped
  /\ turn' = IF Open /\ BeforeCutoff THEN LocalEnd ELSE turn
  /\ phase' = "inbox"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement, reset,
                 boundary, accessFence, held>>

SettleInbound ==
  /\ phase = "inbox"
  /\ settled' = TRUE
  /\ phase' = "unmark"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement, marker,
                 wiped, epochSet, ledger>>

FinishGlobal ==
  /\ phase = "unmark"
  /\ marker = "reset_marked"
  /\ marker' = "none"
  /\ wiped' = FALSE
  /\ phase' = "idle"
  /\ UNCHANGED <<policy, failed, binding, social, retiredReplacement, epochSet, settled, ledger>>

\* Drop volatile control and error state only. A subsequent caller
\* sees the same files and SQLite commits, including any retained target.
Crash ==
  /\ phase \in {"prepared", "select", "fence", "invalidate", "cancel", "finish",
                "clearSql", "project", "sweep", "globalSql", "wipe", "inbox", "unmark"}
  /\ phase' = "idle"
  /\ failed' = FALSE
  /\ UNCHANGED <<policy, binding, social, retiredReplacement, reset, ledger>>

Done ==
  /\ (phase \in {"read", "refused"} \/
        (phase = "idle" /\ pending = "none" /\ marker = "none" /\ boundary # "none"))
  /\ UNCHANGED vars

Next ==
  \/ RestoreArchive
  \/ RefuseRestore
  \/ RotateRestored
  \/ PauseRestored
  \/ PrepareAccess
  \/ AbortUnpublished
  \/ PublishPolicy
  \/ RetryAccess
  \/ RecordTarget
  \/ FenceAccess
  \/ FenceBusy
  \/ InvalidateCurrent
  \/ InvalidationFailed
  \/ CancelAccess
  \/ CancellationFailed
  \/ KeepPending
  \/ ForgetAccess
  \/ ReleaseInteraction
  \/ ModeRotation
  \/ RotateIfEpoch
  \/ AuthorizeRead
  \/ SessionReset
  \/ MarkClear
  \/ CommitClear
  \/ PublishLocal
  \/ SweepLocal
  \/ MarkGlobal
  \/ CommitGlobal
  \/ UndoMarker
  \/ PublishWipe
  \/ BeginFresh
  \/ SweepGlobal
  \/ SettleInbound
  \/ FinishGlobal
  \/ Crash
  \/ Done

Spec == Init /\ [][Next]_vars

\* --- Safety invariants ---

TypeOK ==
  /\ phase \in {"idle", "inspect", "refused", "pause", "prepared", "select",
                "fence", "invalidate", "cancel", "finish", "removed", "read",
                "clearSql", "project", "sweep", "globalSql", "wipe", "inbox", "unmark"}
  /\ pending \in {"none", "intent", "target"}
  /\ allowed \in BOOLEAN
  /\ failed \in BOOLEAN
  /\ binding \in {"none", "bound_matching", "bound_conflict", "older_session"}
  /\ token \in {"none", "e1", "e2"}
  /\ bootstrapSent \in BOOLEAN
  /\ engineHandover \in BOOLEAN
  /\ retiredReplacement \in BOOLEAN
  /\ marker \in {"none", "clear_marked", "reset_marked"}
  /\ wiped \in BOOLEAN
  /\ epochSet \in BOOLEAN
  /\ settled \in BOOLEAN
  /\ boundary \in {"none", "session", "clear", "global"}
  /\ accessFence \in BOOLEAN
  /\ turn \in {"none", "open", "paused", "cancelled", "fresh", "swept"}
  /\ held \in BOOLEAN

RepairBeforeRemoval ==
  phase = "removed" =>
    /\ ~failed
    /\ accessFence
    /\ ~held
    /\ ~Open
    /\ token # "e1"
    /\ ~bootstrapSent
    /\ ~engineHandover

RestoreChecksIdentity ==
  /\ (binding = "bound_conflict" => phase \in {"inspect", "refused"})
  /\ (phase = "pause" =>
        (binding \in {"bound_matching", "older_session"} /\
         token = "e2" /\ bootstrapSent /\ engineHandover))

OnlyPublishedReads ==
  phase = "read" =>
    /\ allowed
    /\ token # "none"
    /\ marker # "clear_marked"
    /\ (marker = "reset_marked" => (wiped /\ epochSet /\ boundary = "global"))
    /\ (boundary = "global" => epochSet)

ClearFollowsCommit ==
  /\ (boundary = "clear" /\ marker = "none" =>
        (token = "e2" /\ ~bootstrapSent /\ ~engineHandover))
  /\ (phase = "sweep" =>
        (boundary \in {"session", "clear"} /\ marker = "none" /\
         token = "e2" /\ ~bootstrapSent /\ ~engineHandover))

BoundaryDropsHeld ==
  (accessFence \/ boundary # "none") => ~held

\* retiredReplacement stays a diagnostic witness at 34a298c8 because
\* her/src/access_pending_tests.rs:146-166 expects key-only retry before
\* epoch-bound repair exists.
ResetCutoff ==
  /\ (boundary # "none" => turn # "swept")
  /\ (boundary \in {"session", "clear"} /\ phase = "idle" /\ marker = "none" =>
       turn \notin {"open", "paused"})
  /\ (boundary = "global" =>
       /\ turn \notin {"open", "paused", "swept"}
       /\ (marker = "none" => (epochSet /\ settled)))

=============================================================================
