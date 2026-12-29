------------------------- MODULE TurnRecoveryOutbox -------------------------
(* Formal model of HER turn recovery and send-outbox settlement.
 * Covers her/src/turn_recovery.rs (decide, preserve_finalization_claim,
 * reconcile_harness, apply_at, resolve) and her/src/send_outbox.rs
 * (ItemState, send_state). Sync commit: 078513ce.
 *)
EXTENDS Naturals

VARIABLES
  phase,             \* "live" | "crashed" | "paused" | "resolved" | "done"
  outbox,            \* "none" | "attempted" | "confirmed" | "not_committed" | "unknown"
  outboxEverConfirmed,
  hasTools,          \* BOOLEAN: harness tool call recorded
  unsettledTools,    \* BOOLEAN: tool run still running/uncertain
  submitted,         \* BOOLEAN: model attempt started
  claim,             \* "none" | "cancel_requested" | "completion_observed"
  valid,             \* BOOLEAN: epoch/session/allowlist still valid
  ledgerState,       \* "open" | "paused" | "resumed" | "abandoned" | "completed" | "failed" | "cancelled" | "resolved"
  pauseReason,       \* "none" | "send-unresolved" | "harness-interrupted"
  journalStage,      \* "processing" | "interrupted" | "received_replay" | "handled"
  resolution,        \* "none" | "retry" | "abandon"
  retryConfirmed,    \* BOOLEAN: operator passed confirm:true
  epochRotated,      \* BOOLEAN: token epoch rotated on pause/abandon
  outboxWritable     \* BOOLEAN: send-outbox readable at restart

vars == << phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
           submitted, claim, valid, ledgerState, pauseReason,
           journalStage, resolution, retryConfirmed, epochRotated, outboxWritable >>

Init ==
  /\ phase = "live"
  /\ outbox = "none"
  /\ outboxEverConfirmed = FALSE
  /\ hasTools = FALSE
  /\ unsettledTools = FALSE
  /\ submitted = FALSE
  /\ claim = "none"
  /\ valid \in {TRUE, FALSE}
  /\ ledgerState = "open"
  /\ pauseReason = "none"
  /\ journalStage = "processing"
  /\ resolution = "none"
  /\ retryConfirmed = FALSE
  /\ epochRotated = FALSE
  /\ outboxWritable = TRUE

\* Mirrors send_outbox::ItemState + send_recovery::send_state folding.
SendState ==
  IF ~outboxWritable THEN "unreadable"
  ELSE IF outbox = "none" THEN "none"
  ELSE IF outbox \in {"attempted", "unknown"} THEN "unresolved"
  ELSE "settled"

\* --- Live execution actions ---

StartAttempt ==
  /\ phase = "live"
  /\ ~submitted
  /\ submitted' = TRUE
  /\ UNCHANGED << phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  claim, valid, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, epochRotated, outboxWritable >>

RunToolSettled ==
  /\ phase = "live"
  /\ submitted
  /\ ~hasTools
  /\ hasTools' = TRUE
  /\ unsettledTools' = FALSE
  /\ UNCHANGED << phase, outbox, outboxEverConfirmed, submitted, claim, valid,
                  ledgerState, pauseReason, journalStage, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

RunToolUnsettled ==
  /\ phase = "live"
  /\ submitted
  /\ ~hasTools
  /\ hasTools' = TRUE
  /\ unsettledTools' = TRUE
  /\ UNCHANGED << phase, outbox, outboxEverConfirmed, submitted, claim, valid,
                  ledgerState, pauseReason, journalStage, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

WriteOutboxAttempt ==
  /\ phase = "live"
  /\ submitted
  /\ outbox = "none"
  /\ outbox' = "attempted"
  /\ UNCHANGED << phase, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, ledgerState, pauseReason,
                  journalStage, resolution, retryConfirmed, epochRotated, outboxWritable >>

FinishOutboxConfirmed ==
  /\ phase = "live"
  /\ outbox = "attempted"
  /\ outbox' = "confirmed"
  /\ outboxEverConfirmed' = TRUE
  /\ UNCHANGED << phase, hasTools, unsettledTools, submitted, claim, valid,
                  ledgerState, pauseReason, journalStage, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

FinishOutboxRefused ==
  /\ phase = "live"
  /\ outbox = "attempted"
  /\ outbox' = "not_committed"
  /\ UNCHANGED << phase, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, ledgerState, pauseReason,
                  journalStage, resolution, retryConfirmed, epochRotated, outboxWritable >>

FinishOutboxUnknown ==
  /\ phase = "live"
  /\ outbox = "attempted"
  /\ outbox' = "unknown"
  /\ UNCHANGED << phase, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, ledgerState, pauseReason,
                  journalStage, resolution, retryConfirmed, epochRotated, outboxWritable >>

RecordCancelClaim ==
  /\ phase = "live"
  /\ submitted
  /\ claim = "none"
  /\ claim' = "cancel_requested"
  /\ UNCHANGED << phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, valid, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, epochRotated, outboxWritable >>

RecordCompletionClaim ==
  /\ phase = "live"
  /\ submitted
  /\ claim = "none"
  /\ claim' = "completion_observed"
  /\ UNCHANGED << phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, valid, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, epochRotated, outboxWritable >>

Crash ==
  /\ phase = "live"
  /\ phase' = "crashed"
  /\ journalStage' = "interrupted"
  /\ outboxWritable' \in {TRUE, FALSE}
  /\ UNCHANGED << outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, ledgerState, pauseReason,
                  resolution, retryConfirmed, epochRotated >>

\* --- Restart reconciliation (reconcile_harness + preserve_finalization_claim + apply_at) ---

ReconcilePauseUnresolved ==
  /\ phase = "crashed"
  /\ (SendState \in {"unresolved", "unreadable"} \/ unsettledTools)
  /\ phase' = "paused"
  /\ ledgerState' = "paused"
  /\ pauseReason' = "send-unresolved"
  /\ epochRotated' = TRUE
  /\ UNCHANGED << outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, journalStage, resolution,
                  retryConfirmed, outboxWritable >>

ReconcilePreserveCancel ==
  /\ phase = "crashed"
  /\ SendState \notin {"unresolved", "unreadable"}
  /\ ~unsettledTools
  /\ claim = "cancel_requested"
  /\ phase' = "done"
  /\ ledgerState' = "cancelled"
  /\ journalStage' = "handled"
  /\ epochRotated' = TRUE
  /\ UNCHANGED << outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, pauseReason, resolution,
                  retryConfirmed, outboxWritable >>

ReconcilePreserveCompletion ==
  /\ phase = "crashed"
  /\ SendState \notin {"unresolved", "unreadable"}
  /\ ~unsettledTools
  /\ claim = "completion_observed"
  /\ phase' = "done"
  /\ ledgerState' = "completed"
  /\ journalStage' = "handled"
  /\ UNCHANGED << outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, pauseReason, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

ReconcileResume ==
  /\ phase = "crashed"
  /\ SendState = "none"
  /\ ~unsettledTools
  /\ ~hasTools
  /\ claim = "none"
  /\ valid
  /\ phase' = "done"
  /\ ledgerState' = "resumed"
  /\ journalStage' = "received_replay"
  /\ UNCHANGED << outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, pauseReason, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

ReconcileCrashAfterResumed ==
  /\ phase = "crashed"
  /\ SendState = "none"
  /\ ~unsettledTools
  /\ ~hasTools
  /\ claim = "none"
  /\ valid
  /\ phase' = "done"
  /\ ledgerState' = "resumed"
  \* HER_FAULT_EXIT_AFTER_RESUMED boundary: journal stays interrupted, never re-runs.
  /\ journalStage' = "interrupted"
  /\ UNCHANGED << outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, pauseReason, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

ReconcileAbandon ==
  /\ phase = "crashed"
  /\ SendState = "none"
  /\ ~unsettledTools
  /\ ~hasTools
  /\ claim = "none"
  /\ ~valid
  /\ phase' = "done"
  /\ ledgerState' = "abandoned"
  /\ journalStage' = "handled"
  /\ UNCHANGED << outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, pauseReason, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

ReconcileFailAfterEffects ==
  /\ phase = "crashed"
  /\ SendState = "settled"
  /\ ~unsettledTools
  /\ claim = "none"
  /\ phase' = "done"
  /\ ledgerState' = "failed"
  /\ journalStage' = "handled"
  /\ UNCHANGED << outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, pauseReason, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

ReconcileFailAfterToolsOnly ==
  /\ phase = "crashed"
  /\ SendState = "none"
  /\ hasTools
  /\ ~unsettledTools
  /\ claim = "none"
  /\ phase' = "done"
  /\ ledgerState' = "failed"
  /\ journalStage' = "handled"
  /\ UNCHANGED << outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, pauseReason, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

\* --- Operator paused-turn resolution (turn_recovery::resolve) ---

OperatorRetryConfirmed ==
  /\ phase = "paused"
  /\ ledgerState = "paused"
  /\ pauseReason = "send-unresolved"
  /\ claim = "none"
  /\ phase' = "resolved"
  /\ ledgerState' = "resolved"
  /\ resolution' = "retry"
  /\ retryConfirmed' = TRUE
  /\ journalStage' = "received_replay"
  /\ UNCHANGED << outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, pauseReason, epochRotated, outboxWritable >>

OperatorAbandon ==
  /\ phase = "paused"
  /\ ledgerState = "paused"
  /\ pauseReason = "send-unresolved"
  /\ phase' = "done"
  /\ ledgerState' = "resolved"
  /\ resolution' = "abandon"
  /\ epochRotated' = TRUE
  /\ journalStage' = "handled"
  /\ UNCHANGED << outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, pauseReason, retryConfirmed, outboxWritable >>

Done ==
  /\ phase \in {"resolved", "done"}
  /\ UNCHANGED vars

Next ==
  \/ StartAttempt
  \/ RunToolSettled
  \/ RunToolUnsettled
  \/ WriteOutboxAttempt
  \/ FinishOutboxConfirmed
  \/ FinishOutboxRefused
  \/ FinishOutboxUnknown
  \/ RecordCancelClaim
  \/ RecordCompletionClaim
  \/ Crash
  \/ ReconcilePauseUnresolved
  \/ ReconcilePreserveCancel
  \/ ReconcilePreserveCompletion
  \/ ReconcileResume
  \/ ReconcileCrashAfterResumed
  \/ ReconcileAbandon
  \/ ReconcileFailAfterEffects
  \/ ReconcileFailAfterToolsOnly
  \/ OperatorRetryConfirmed
  \/ OperatorAbandon
  \/ Done

Spec == Init /\ [][Next]_vars

\* --- Safety invariants ---

TypeOK ==
  /\ phase \in {"live", "crashed", "paused", "resolved", "done"}
  /\ outbox \in {"none", "attempted", "confirmed", "not_committed", "unknown"}
  /\ outboxEverConfirmed \in BOOLEAN
  /\ hasTools \in BOOLEAN
  /\ unsettledTools \in BOOLEAN
  /\ submitted \in BOOLEAN
  /\ claim \in {"none", "cancel_requested", "completion_observed"}
  /\ valid \in BOOLEAN
  /\ ledgerState \in {"open", "paused", "resumed", "abandoned", "completed", "failed", "cancelled", "resolved"}
  /\ pauseReason \in {"none", "send-unresolved", "harness-interrupted"}
  /\ journalStage \in {"processing", "interrupted", "received_replay", "handled"}
  /\ resolution \in {"none", "retry", "abandon"}
  /\ retryConfirmed \in BOOLEAN
  /\ epochRotated \in BOOLEAN
  /\ outboxWritable \in BOOLEAN

NoBlindReplayOnEffects ==
  (journalStage = "received_replay" /\ ~retryConfirmed) =>
    /\ outbox = "none"
    /\ ~hasTools
    /\ ~unsettledTools
    /\ claim = "none"
    /\ outboxWritable

ConfirmedDeliveryNeverLost ==
  outboxEverConfirmed =>
    /\ outbox = "confirmed"
    /\ ledgerState \notin {"resumed", "abandoned"}

FinalizationClaimPreserved ==
  /\ (claim = "cancel_requested" /\ ledgerState \notin {"open", "paused"}) =>
       (ledgerState = "cancelled" \/ (ledgerState = "resolved" /\ resolution = "abandon" /\ journalStage = "handled"))
  /\ (claim = "completion_observed" /\ ledgerState \notin {"open", "paused"}) =>
       (ledgerState = "completed" \/ (ledgerState = "resolved" /\ resolution = "abandon" /\ journalStage = "handled"))
  /\ (claim # "none") =>
       (resolution # "retry" /\ journalStage # "received_replay" /\ ledgerState # "resumed")

UnresolvedRetryRequiresConfirm ==
  (resolution = "retry" /\ pauseReason = "send-unresolved") => retryConfirmed

AttemptCrashNeverResumesWithoutConfirm ==
  (outbox \in {"attempted", "unknown"} /\ ~retryConfirmed) =>
    journalStage # "received_replay"

=============================================================================
