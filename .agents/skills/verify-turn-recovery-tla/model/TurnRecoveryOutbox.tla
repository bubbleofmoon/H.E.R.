------------------------- MODULE TurnRecoveryOutbox -------------------------
(* Formal model of HER turn recovery and send-outbox settlement.
 * Covers her/src/turn_recovery.rs (decide, preserve_finalization_claim,
 * decide_evidence, reconcile_harness, apply_at, resolve, resolutions) and
 * her/src/send_outbox.rs (ItemState, resendable, needs_verification).
 * Sync commit: her/verify-skills (post-2536fcec).
 *)
EXTENDS Naturals

VARIABLES
  turnKind,          \* "mimic_harness" | "chat_harness" | "historic_dsh"
  phase,             \* "live" | "crashed" | "paused" | "resolving" | "done"
  outbox,            \* "none" | "attempted" | "confirmed" | "not_committed" | "unknown"
  outboxEverConfirmed,
  hasTools,          \* BOOLEAN: harness tool call recorded
  unsettledTools,    \* BOOLEAN: tool run still running/uncertain
  submitted,         \* BOOLEAN: model attempt started
  claim,             \* "none" | "cancel_requested" | "cancel_observation_sleep" | "completion_observed"
  valid,             \* BOOLEAN: epoch/session/allowlist still valid
  voided,            \* BOOLEAN: reset/revocation ended epoch after turn began
  ledgerState,       \* "open" | "paused" | "resumed" | "abandoned" | "completed" | "failed" | "cancelled" | "resolved"
  pauseReason,       \* "none" | "send-unresolved" | "harness-interrupted" | "dsh-retired"
  journalStage,      \* "processing" | "interrupted" | "received_replay" | "handled"
  resolution,        \* "none" | "retry" | "abandon"
  retryConfirmed,    \* BOOLEAN: operator passed confirm:true
  epochRotated,      \* BOOLEAN: token epoch rotated on pause/abandon
  outboxWritable     \* BOOLEAN: send-outbox readable at restart

vars == << turnKind, phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
           submitted, claim, valid, voided, ledgerState, pauseReason,
           journalStage, resolution, retryConfirmed, epochRotated, outboxWritable >>

Init ==
  /\ turnKind \in {"mimic_harness", "chat_harness", "historic_dsh"}
  /\ phase = "live"
  /\ outbox = "none"
  /\ outboxEverConfirmed = FALSE
  /\ hasTools = FALSE
  /\ unsettledTools = FALSE
  /\ submitted = FALSE
  /\ claim = "none"
  /\ valid \in {TRUE, FALSE}
  /\ voided = FALSE
  /\ ledgerState = "open"
  /\ pauseReason = "none"
  /\ journalStage = "processing"
  /\ resolution = "none"
  /\ retryConfirmed = FALSE
  /\ epochRotated = FALSE
  /\ outboxWritable = TRUE

\* Mirrors send_outbox::ItemState + turn_recovery::send_state folding.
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
  /\ UNCHANGED << turnKind, phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  claim, valid, voided, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, epochRotated, outboxWritable >>

RunToolSettled ==
  /\ phase = "live"
  /\ turnKind # "historic_dsh"
  /\ submitted
  /\ ~hasTools
  /\ hasTools' = TRUE
  /\ unsettledTools' = FALSE
  /\ UNCHANGED << turnKind, phase, outbox, outboxEverConfirmed, submitted, claim, valid, voided,
                  ledgerState, pauseReason, journalStage, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

RunToolUnsettled ==
  /\ phase = "live"
  /\ turnKind # "historic_dsh"
  /\ submitted
  /\ ~hasTools
  /\ hasTools' = TRUE
  /\ unsettledTools' = TRUE
  /\ UNCHANGED << turnKind, phase, outbox, outboxEverConfirmed, submitted, claim, valid, voided,
                  ledgerState, pauseReason, journalStage, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

WriteOutboxAttempt ==
  /\ phase = "live"
  /\ submitted
  /\ outbox = "none"
  /\ outbox' = "attempted"
  /\ UNCHANGED << turnKind, phase, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, epochRotated, outboxWritable >>

FinishOutboxConfirmed ==
  /\ phase = "live"
  /\ outbox = "attempted"
  /\ outbox' = "confirmed"
  /\ outboxEverConfirmed' = TRUE
  /\ UNCHANGED << turnKind, phase, hasTools, unsettledTools, submitted, claim, valid, voided,
                  ledgerState, pauseReason, journalStage, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

FinishOutboxRefused ==
  /\ phase = "live"
  /\ outbox = "attempted"
  /\ outbox' = "not_committed"
  /\ UNCHANGED << turnKind, phase, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, epochRotated, outboxWritable >>

FinishOutboxUnknown ==
  /\ phase = "live"
  /\ outbox = "attempted"
  /\ outbox' = "unknown"
  /\ UNCHANGED << turnKind, phase, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, epochRotated, outboxWritable >>

RecordCancelClaim ==
  /\ phase = "live"
  /\ submitted
  /\ claim = "none"
  /\ claim' = "cancel_requested"
  /\ UNCHANGED << turnKind, phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, valid, voided, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, epochRotated, outboxWritable >>

RecordObservationSleepCancel ==
  /\ phase = "live"
  /\ turnKind = "mimic_harness"
  /\ submitted
  /\ claim = "none"
  /\ claim' = "cancel_observation_sleep"
  /\ UNCHANGED << turnKind, phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, valid, voided, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, epochRotated, outboxWritable >>

RecordCompletionClaim ==
  /\ phase = "live"
  /\ submitted
  /\ claim = "none"
  /\ claim' = "completion_observed"
  /\ UNCHANGED << turnKind, phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, valid, voided, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, epochRotated, outboxWritable >>

Crash ==
  /\ phase = "live"
  /\ phase' = "crashed"
  /\ journalStage' = "interrupted"
  /\ outboxWritable' \in {TRUE, FALSE}
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, ledgerState, pauseReason,
                  resolution, retryConfirmed, epochRotated >>

\* --- Restart reconciliation (reconcile_harness + decide_evidence + preserve_finalization_claim) ---

ReconcilePauseUnresolved ==
  /\ phase = "crashed"
  /\ (SendState \in {"unresolved", "unreadable"} \/ unsettledTools \/ (turnKind = "chat_harness" /\ ~submitted))
  /\ phase' = "paused"
  /\ ledgerState' = "paused"
  /\ pauseReason' = "send-unresolved"
  /\ epochRotated' = TRUE
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, journalStage, resolution,
                  retryConfirmed, outboxWritable >>

ReconcilePauseChatInterrupted ==
  /\ phase = "crashed"
  /\ turnKind = "chat_harness"
  /\ SendState \notin {"unresolved", "unreadable"}
  /\ ~unsettledTools
  /\ submitted
  /\ phase' = "paused"
  /\ ledgerState' = "paused"
  /\ pauseReason' = "harness-interrupted"
  /\ epochRotated' = TRUE
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, journalStage, resolution,
                  retryConfirmed, outboxWritable >>

ReconcilePauseDshRetired ==
  /\ phase = "crashed"
  /\ turnKind = "historic_dsh"
  /\ SendState \notin {"unresolved", "unreadable"}
  /\ ~unsettledTools
  /\ submitted
  /\ claim = "none"
  /\ phase' = "paused"
  /\ ledgerState' = "paused"
  /\ pauseReason' = "dsh-retired"
  /\ epochRotated' = TRUE
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, journalStage, resolution,
                  retryConfirmed, outboxWritable >>

ReconcilePreserveCancel ==
  /\ phase = "crashed"
  /\ turnKind # "chat_harness"
  /\ SendState \notin {"unresolved", "unreadable"}
  /\ ~unsettledTools
  /\ claim = "cancel_requested"
  /\ phase' = "done"
  /\ ledgerState' = "cancelled"
  /\ journalStage' = "handled"
  /\ epochRotated' = TRUE
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, pauseReason, resolution,
                  retryConfirmed, outboxWritable >>

ReconcilePreserveObservationSleep ==
  /\ phase = "crashed"
  /\ turnKind # "chat_harness"
  /\ SendState \notin {"unresolved", "unreadable"}
  /\ ~unsettledTools
  /\ claim = "cancel_observation_sleep"
  /\ phase' = "done"
  /\ ledgerState' = "completed"
  /\ journalStage' = "handled"
  /\ epochRotated' = TRUE
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, pauseReason, resolution,
                  retryConfirmed, outboxWritable >>

ReconcilePreserveCompletion ==
  /\ phase = "crashed"
  /\ turnKind # "chat_harness"
  /\ SendState \notin {"unresolved", "unreadable"}
  /\ ~unsettledTools
  /\ claim = "completion_observed"
  /\ ((SendState = "none" /\ ~hasTools) \/ turnKind = "historic_dsh")
  /\ phase' = "done"
  /\ ledgerState' = "completed"
  /\ journalStage' = "handled"
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, pauseReason, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

ReconcileResume ==
  /\ phase = "crashed"
  /\ SendState = "none"
  /\ ~unsettledTools
  /\ ~hasTools
  /\ claim = "none"
  /\ valid
  /\ (turnKind = "mimic_harness" \/ (turnKind = "historic_dsh" /\ ~submitted))
  /\ phase' = "done"
  /\ ledgerState' = "resumed"
  /\ journalStage' = "received_replay"
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, pauseReason, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

ReconcileCrashAfterResumed ==
  /\ phase = "crashed"
  /\ SendState = "none"
  /\ ~unsettledTools
  /\ ~hasTools
  /\ claim = "none"
  /\ valid
  /\ (turnKind = "mimic_harness" \/ (turnKind = "historic_dsh" /\ ~submitted))
  /\ phase' = "done"
  /\ ledgerState' = "resumed"
  \* HER_FAULT_EXIT_AFTER_RESUMED boundary: journal stays interrupted, never re-runs.
  /\ journalStage' = "interrupted"
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, pauseReason, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

ReconcileAbandon ==
  /\ phase = "crashed"
  /\ SendState = "none"
  /\ ~unsettledTools
  /\ ~hasTools
  /\ claim = "none"
  /\ ~valid
  /\ (turnKind = "mimic_harness" \/ (turnKind = "historic_dsh" /\ ~submitted))
  /\ phase' = "done"
  /\ ledgerState' = "abandoned"
  /\ journalStage' = "handled"
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, pauseReason, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

\* Matches preserve_finalization_claim (turn_recovery.rs:414-417 & 885-896):
\* completion-observed preserves Verdict::Fail when tool/send effects already ran.
ReconcileFailAfterEffects ==
  /\ phase = "crashed"
  /\ turnKind = "mimic_harness"
  /\ SendState = "settled"
  /\ ~unsettledTools
  /\ claim \in {"none", "completion_observed"}
  /\ phase' = "done"
  /\ ledgerState' = "failed"
  /\ journalStage' = "handled"
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, pauseReason, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

ReconcileFailAfterToolsOnly ==
  /\ phase = "crashed"
  /\ turnKind = "mimic_harness"
  /\ SendState = "none"
  /\ hasTools
  /\ ~unsettledTools
  /\ claim \in {"none", "completion_observed"}
  /\ phase' = "done"
  /\ ledgerState' = "failed"
  /\ journalStage' = "handled"
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, pauseReason, resolution,
                  retryConfirmed, epochRotated, outboxWritable >>

\* --- Operator paused-turn resolution (split durable commit + resolutions() apply) ---

OperatorConfirmRetry ==
  /\ phase = "paused"
  /\ ~retryConfirmed
  /\ retryConfirmed' = TRUE
  /\ UNCHANGED << turnKind, phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, ledgerState, pauseReason,
                  journalStage, resolution, epochRotated, outboxWritable >>

OperatorResolveRetry ==
  /\ phase = "paused"
  /\ ledgerState = "paused"
  /\ claim = "none"
  /\ (pauseReason = "send-unresolved" => retryConfirmed)
  /\ phase' = "resolving"
  /\ ledgerState' = "resolved"
  /\ resolution' = "retry"
  /\ voided' \in {TRUE, FALSE}
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, pauseReason, journalStage,
                  retryConfirmed, epochRotated, outboxWritable >>

OperatorResolveAbandon ==
  /\ phase = "paused"
  /\ ledgerState = "paused"
  /\ phase' = "resolving"
  /\ ledgerState' = "resolved"
  /\ resolution' = "abandon"
  /\ epochRotated' = IF pauseReason = "send-unresolved" THEN TRUE ELSE epochRotated
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, pauseReason, journalStage,
                  retryConfirmed, outboxWritable >>

ApplyResolutionReplay ==
  /\ phase = "resolving"
  /\ resolution = "retry"
  /\ ~voided
  /\ claim = "none"
  /\ phase' = "done"
  /\ journalStage' = "received_replay"
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, ledgerState, pauseReason,
                  resolution, retryConfirmed, epochRotated, outboxWritable >>

ApplyResolutionHandled ==
  /\ phase = "resolving"
  /\ (resolution = "abandon" \/ voided \/ claim # "none")
  /\ phase' = "done"
  /\ journalStage' = "handled"
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, valid, voided, ledgerState, pauseReason,
                  resolution, retryConfirmed, epochRotated, outboxWritable >>

Done ==
  /\ phase = "done"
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
  \/ RecordObservationSleepCancel
  \/ RecordCompletionClaim
  \/ Crash
  \/ ReconcilePauseUnresolved
  \/ ReconcilePauseChatInterrupted
  \/ ReconcilePauseDshRetired
  \/ ReconcilePreserveCancel
  \/ ReconcilePreserveObservationSleep
  \/ ReconcilePreserveCompletion
  \/ ReconcileResume
  \/ ReconcileCrashAfterResumed
  \/ ReconcileAbandon
  \/ ReconcileFailAfterEffects
  \/ ReconcileFailAfterToolsOnly
  \/ OperatorConfirmRetry
  \/ OperatorResolveRetry
  \/ OperatorResolveAbandon
  \/ ApplyResolutionReplay
  \/ ApplyResolutionHandled
  \/ Done

Spec == Init /\ [][Next]_vars

\* --- Safety invariants ---

TypeOK ==
  /\ turnKind \in {"mimic_harness", "chat_harness", "historic_dsh"}
  /\ phase \in {"live", "crashed", "paused", "resolving", "done"}
  /\ outbox \in {"none", "attempted", "confirmed", "not_committed", "unknown"}
  /\ outboxEverConfirmed \in BOOLEAN
  /\ hasTools \in BOOLEAN
  /\ unsettledTools \in BOOLEAN
  /\ submitted \in BOOLEAN
  /\ claim \in {"none", "cancel_requested", "cancel_observation_sleep", "completion_observed"}
  /\ valid \in BOOLEAN
  /\ voided \in BOOLEAN
  /\ ledgerState \in {"open", "paused", "resumed", "abandoned", "completed", "failed", "cancelled", "resolved"}
  /\ pauseReason \in {"none", "send-unresolved", "harness-interrupted", "dsh-retired"}
  /\ journalStage \in {"processing", "interrupted", "received_replay", "handled"}
  /\ resolution \in {"none", "retry", "abandon"}
  /\ retryConfirmed \in BOOLEAN
  /\ epochRotated \in BOOLEAN
  /\ outboxWritable \in BOOLEAN

NoBlindReplayOnEffects ==
  (journalStage = "received_replay" /\ ~retryConfirmed /\ pauseReason # "harness-interrupted" /\ pauseReason # "dsh-retired") =>
    /\ outbox = "none"
    /\ ~hasTools
    /\ ~unsettledTools
    /\ claim = "none"
    /\ outboxWritable
    /\ (turnKind = "mimic_harness" \/ (turnKind = "historic_dsh" /\ ~submitted))

ConfirmedDeliveryNeverLost ==
  outboxEverConfirmed =>
    /\ outbox = "confirmed"
    /\ ledgerState \notin {"resumed", "abandoned"}

FinalizationClaimPreserved ==
  /\ (claim = "cancel_requested" /\ ledgerState \notin {"open", "paused"}) =>
       (ledgerState = "cancelled" \/ (ledgerState = "resolved" /\ resolution = "abandon"))
  /\ (claim = "cancel_observation_sleep" /\ ledgerState \notin {"open", "paused"}) =>
       (ledgerState = "completed" \/ (ledgerState = "resolved" /\ resolution = "abandon"))
  /\ (claim = "completion_observed" /\ ledgerState \notin {"open", "paused"}) =>
       (ledgerState \in {"completed", "failed"} \/ (ledgerState = "resolved" /\ resolution = "abandon"))
  /\ (claim # "none") =>
       (resolution # "retry" /\ journalStage # "received_replay" /\ ledgerState # "resumed")

UnresolvedRetryRequiresConfirm ==
  (resolution = "retry" /\ pauseReason = "send-unresolved") => retryConfirmed

AttemptCrashNeverResumesWithoutConfirm ==
  (outbox \in {"attempted", "unknown"} /\ ~retryConfirmed) =>
    journalStage # "received_replay"

=============================================================================
