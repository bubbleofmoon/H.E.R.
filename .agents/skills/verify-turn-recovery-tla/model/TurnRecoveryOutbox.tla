------------------------- MODULE TurnRecoveryOutbox -------------------------
(* Formal model of HER turn recovery and send-outbox settlement.
 * Covers her/src/turn_recovery.rs (decide, preserve_finalization_claim,
 * decide_evidence, reconcile_harness, apply_at, resolve, resolutions) and
 * her/src/send_outbox.rs (ItemState, resendable, needs_verification).
 * Sync commit: 458fa401.
 *)
EXTENDS Naturals

VARIABLES
  turnKind,          \* "mimic_harness" | "chat_harness" | "historic_dsh"
  phase,             \* "live" | "crashed" | "paused" | "resolving" | "handoff" | "done"
  outbox,            \* "none" | "attempted" | "confirmed" | "not_committed" | "unknown"
  outboxEverConfirmed,
  hasTools,          \* BOOLEAN: harness tool call recorded
  unsettledTools,    \* BOOLEAN: tool run still running/uncertain
  submitted,         \* BOOLEAN: model attempt started
  claim,             \* "none" | "cancel_requested" | "cancel_observation_sleep" | "completion_observed"
  row,               \* Harness evidence sampled during reconciliation
  authority,         \* only a replay candidate calls validity
  voided,            \* BOOLEAN: reset/revocation ended epoch after turn began
  ledgerState,       \* "open" | "paused" | "resumed" | "abandoned" | "completed" | "failed" | "cancelled" | "resolved"
  pauseReason,       \* "none" | "send-unresolved" | "harness-interrupted" | "dsh-retired"
  journalStage,      \* "processing" | "interrupted" | "received_replay" | "handled"
  resolution,        \* "none" | "retry" | "abandon"
  retryConfirmed,    \* BOOLEAN: operator passed confirm:true
  rotationRequested,      \* BOOLEAN: rotation requested, possibly a no-op
  outboxWritable,    \* BOOLEAN: send-outbox readable at restart
  legacyClaimed      \* BOOLEAN: started from a pre-fix claimed retry resolution

vars == << turnKind, phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
           submitted, claim, row, authority, voided, ledgerState, pauseReason,
           journalStage, resolution, retryConfirmed, rotationRequested, outboxWritable,
           legacyClaimed >>

Init ==
  \/ (/\ turnKind \in {"mimic_harness", "chat_harness", "historic_dsh"}
      /\ phase = "live"
      /\ outbox = "none"
      /\ outboxEverConfirmed = FALSE
      /\ hasTools = FALSE
      /\ unsettledTools = FALSE
      /\ submitted = FALSE
      /\ claim = "none"
      /\ row = "unchecked"
      /\ authority = "unchecked"
      /\ voided = FALSE
      /\ ledgerState = "open"
      /\ pauseReason = "none"
      /\ journalStage = "processing"
      /\ resolution = "none"
      /\ retryConfirmed = FALSE
      /\ rotationRequested = FALSE
      /\ outboxWritable = TRUE
      /\ legacyClaimed = FALSE)
  \* Pre-fix persisted state: an older build recorded resolution="retry" on a claimed turn.
  \/ (/\ turnKind = "mimic_harness"
      /\ phase = "resolving"
      /\ outbox = "unknown"
      /\ outboxEverConfirmed = FALSE
      /\ hasTools = FALSE
      /\ unsettledTools = FALSE
      /\ submitted = TRUE
      /\ claim \in {"cancel_requested", "completion_observed"}
      /\ row = "unchecked"
      /\ authority = "unchecked"
      /\ voided = FALSE
      /\ ledgerState = "resolved"
      /\ pauseReason = "send-unresolved"
      /\ journalStage = "interrupted"
      /\ resolution = "retry"
      /\ retryConfirmed = TRUE
      /\ rotationRequested = TRUE
      /\ outboxWritable = TRUE
      /\ legacyClaimed = TRUE)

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
                  claim, row, authority, voided, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, rotationRequested, outboxWritable, legacyClaimed >>

RunToolSettled ==
  /\ phase = "live"
  /\ turnKind # "historic_dsh"
  /\ submitted
  /\ ~hasTools
  /\ hasTools' = TRUE
  /\ unsettledTools' = FALSE
  /\ UNCHANGED << turnKind, phase, outbox, outboxEverConfirmed, submitted, claim, row, authority, voided,
                  ledgerState, pauseReason, journalStage, resolution,
                  retryConfirmed, rotationRequested, outboxWritable, legacyClaimed >>

RunToolUnsettled ==
  /\ phase = "live"
  /\ turnKind # "historic_dsh"
  /\ submitted
  /\ ~hasTools
  /\ hasTools' = TRUE
  /\ unsettledTools' = TRUE
  /\ UNCHANGED << turnKind, phase, outbox, outboxEverConfirmed, submitted, claim, row, authority, voided,
                  ledgerState, pauseReason, journalStage, resolution,
                  retryConfirmed, rotationRequested, outboxWritable, legacyClaimed >>

WriteOutboxAttempt ==
  /\ phase = "live"
  /\ submitted
  /\ outbox = "none"
  /\ outbox' = "attempted"
  /\ UNCHANGED << turnKind, phase, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, row, authority, voided, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, rotationRequested, outboxWritable, legacyClaimed >>

FinishOutboxConfirmed ==
  /\ phase = "live"
  /\ outbox = "attempted"
  /\ outbox' = "confirmed"
  /\ outboxEverConfirmed' = TRUE
  /\ UNCHANGED << turnKind, phase, hasTools, unsettledTools, submitted, claim, row, authority, voided,
                  ledgerState, pauseReason, journalStage, resolution,
                  retryConfirmed, rotationRequested, outboxWritable, legacyClaimed >>

FinishOutboxRefused ==
  /\ phase = "live"
  /\ outbox = "attempted"
  /\ outbox' = "not_committed"
  /\ UNCHANGED << turnKind, phase, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, row, authority, voided, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, rotationRequested, outboxWritable, legacyClaimed >>

FinishOutboxUnknown ==
  /\ phase = "live"
  /\ outbox = "attempted"
  /\ outbox' = "unknown"
  /\ UNCHANGED << turnKind, phase, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, row, authority, voided, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, rotationRequested, outboxWritable, legacyClaimed >>

RecordCancelClaim ==
  /\ phase = "live"
  /\ submitted
  /\ claim = "none"
  /\ claim' = "cancel_requested"
  /\ UNCHANGED << turnKind, phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, row, authority, voided, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, rotationRequested, outboxWritable, legacyClaimed >>

RecordObservationSleepCancel ==
  /\ phase = "live"
  /\ turnKind = "mimic_harness"
  /\ submitted
  /\ claim = "none"
  /\ claim' = "cancel_observation_sleep"
  /\ UNCHANGED << turnKind, phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, row, authority, voided, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, rotationRequested, outboxWritable, legacyClaimed >>

RecordCompletionClaim ==
  /\ phase = "live"
  /\ submitted
  /\ claim = "none"
  /\ claim' = "completion_observed"
  /\ UNCHANGED << turnKind, phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, row, authority, voided, ledgerState, pauseReason, journalStage,
                  resolution, retryConfirmed, rotationRequested, outboxWritable, legacyClaimed >>

\* Only inspect Harness after the send check. Missing work distinguishes an
\* attempt record from acceptance. A stored pause here has send-unresolved.
RowChoices(readable) ==
  IF turnKind = "historic_dsh" \/ ~readable \/ outbox \in {"attempted", "unknown"}
  THEN {"unchecked"}
  ELSE
    (IF turnKind = "mimic_harness" THEN {"mode_unreadable"} ELSE {})
    \cup {"store_unavailable"}
    \cup (IF submitted THEN {"running", "failed", "completed", "sleep", "cancelled", "paused", "missing_accepted"}
          ELSE {})
    \cup (IF ~hasTools THEN {"missing"} ELSE {})
    \cup (IF turnKind = "mimic_harness" /\ ~hasTools /\ outbox = "none" THEN {"missing_expired"} ELSE {})

Crash ==
  /\ phase = "live"
  /\ phase' = "crashed"
  /\ journalStage' = "interrupted"
  /\ outboxWritable' \in BOOLEAN
  /\ row' \in RowChoices(outboxWritable')
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, authority, voided, ledgerState, pauseReason,
                  resolution, retryConfirmed, rotationRequested, legacyClaimed >>

\* Pass::reconcile_harness and the historic DSH subset of decide_evidence.
\* Check effects before finalization and eligibility. Failed is deliberately
\* grouped with running, not with completed Harness work.
HarnessVerdict ==
  IF row \in {"mode_unreadable", "store_unavailable", "missing_accepted"}
  THEN "send-unresolved"
  ELSE IF row \in {"missing", "missing_expired"}
       THEN IF turnKind # "mimic_harness" \/ SendState # "none" THEN "send-unresolved"
            ELSE IF row = "missing_expired" THEN "cancelled" ELSE "resume"
  ELSE IF unsettledTools \/ row = "paused" THEN "send-unresolved"
  ELSE IF turnKind = "chat_harness" THEN "harness-interrupted"
  ELSE IF row \in {"completed", "sleep"} THEN "completed"
  ELSE IF row = "cancelled" THEN "cancelled"
  ELSE IF ~hasTools /\ SendState = "none" THEN "resume"
  ELSE "failed"

Evidence ==
  IF SendState \in {"unresolved", "unreadable"} THEN "send-unresolved"
  ELSE IF turnKind # "historic_dsh" THEN HarnessVerdict
  ELSE IF ~submitted THEN "resume"
  ELSE IF claim # "none" THEN "completed"
  ELSE "dsh-retired"

Pauses == {"send-unresolved", "harness-interrupted", "dsh-retired"}
Verdict ==
  IF Evidence \in Pauses THEN Evidence
  ELSE IF claim = "cancel_requested" THEN "cancelled"
  ELSE IF claim = "cancel_observation_sleep" THEN "completed"
  ELSE IF claim = "completion_observed" /\ Evidence # "failed" THEN "completed"
  ELSE Evidence

facts == <<turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
           submitted, claim, row, voided, resolution, retryConfirmed, outboxWritable, legacyClaimed>>

ReconcilePause ==
  /\ phase = "crashed"
  /\ Verdict \in Pauses
  /\ phase' = "paused"
  /\ ledgerState' = "paused"
  /\ pauseReason' = Verdict
  /\ rotationRequested' = TRUE
  /\ UNCHANGED <<facts, authority, journalStage>>

ReconcileTerminal ==
  /\ phase = "crashed"
  /\ Verdict \in {"completed", "failed", "cancelled"}
  /\ phase' = "done"
  /\ ledgerState' = Verdict
  /\ journalStage' = "handled"
  /\ rotationRequested' = (claim \in {"cancel_requested", "cancel_observation_sleep"} \/ row = "missing_expired")
  /\ UNCHANGED <<facts, authority, pauseReason>>

\* validity checks the wake/mode match, participation in BOTH views, token
\* epoch and any recorded live session. Storage/Unavailable leaves both
\* records untouched. A later pass may sample a different result.
Denials == {"mode_changed", "pass_denied", "fresh_denied", "service_lost", "epoch_changed", "session_changed"}
VerifyReplay ==
  /\ phase = "crashed"
  /\ Verdict = "resume"
  /\ authority \in {"unchecked", "unavailable"}
  /\ authority' \in Denials \cup {"admitted", "unavailable"}
  /\ UNCHANGED <<facts, phase, ledgerState, journalStage, pauseReason, rotationRequested>>

ReconcileResume ==
  /\ phase = "crashed"
  /\ Verdict = "resume"
  /\ authority = "admitted"
  /\ phase' = "done"
  /\ ledgerState' = "resumed"
  \* HER_FAULT_EXIT_AFTER_RESUMED leaves the receipt interrupted.
  /\ journalStage' \in {"received_replay", "interrupted"}
  /\ UNCHANGED <<facts, authority, pauseReason, rotationRequested>>

ReconcileAbandon ==
  /\ phase = "crashed"
  /\ Verdict = "resume"
  /\ authority \in Denials
  /\ phase' = "done"
  /\ ledgerState' = "abandoned"
  /\ journalStage' = "handled"
  /\ UNCHANGED <<facts, authority, pauseReason, rotationRequested>>

\* --- Operator paused-turn resolution (split durable commit + resolutions() apply) ---

OperatorConfirmRetry ==
  /\ phase = "paused"
  /\ ~retryConfirmed
  /\ retryConfirmed' = TRUE
  /\ UNCHANGED << turnKind, phase, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, row, authority, voided, ledgerState, pauseReason,
                  journalStage, resolution, rotationRequested, outboxWritable, legacyClaimed >>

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
                  submitted, claim, row, authority, pauseReason, journalStage,
                  retryConfirmed, rotationRequested, outboxWritable, legacyClaimed >>

OperatorResolveAbandon ==
  /\ phase = "paused"
  /\ ledgerState = "paused"
  /\ phase' = "resolving"
  /\ ledgerState' = "resolved"
  /\ resolution' = "abandon"
  /\ rotationRequested' = IF pauseReason = "send-unresolved" THEN TRUE ELSE rotationRequested
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, row, authority, voided, pauseReason, journalStage,
                  retryConfirmed, outboxWritable, legacyClaimed >>

ApplyResolutionReplay ==
  /\ phase = "resolving"
  /\ resolution = "retry"
  /\ ~voided
  /\ claim = "none"  \* also block persisted claimed retries
  /\ phase' = "handoff"
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, row, authority, voided, ledgerState, pauseReason,
                  journalStage, resolution, retryConfirmed, rotationRequested, outboxWritable,
                  legacyClaimed >>

HandBackInbound ==
  /\ phase = "handoff"
  /\ phase' = "done"
  /\ journalStage' = "received_replay"
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, row, authority, voided, ledgerState, pauseReason,
                  resolution, retryConfirmed, rotationRequested, outboxWritable,
                  legacyClaimed >>

\* Crash between Recorder::applied() and hand_back(): restart skips the applied
\* resolution and finished_with_cache settles the input as handled without replay.
CrashBetweenApplyAndHandBack ==
  /\ phase = "handoff"
  /\ phase' = "done"
  /\ journalStage' = "handled"
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, row, authority, voided, ledgerState, pauseReason,
                  resolution, retryConfirmed, rotationRequested, outboxWritable,
                  legacyClaimed >>

ApplyResolutionHandled ==
  /\ phase = "resolving"
  /\ (resolution = "abandon" \/ voided \/ claim # "none")
  /\ phase' = "done"
  /\ journalStage' = "handled"
  /\ UNCHANGED << turnKind, outbox, outboxEverConfirmed, hasTools, unsettledTools,
                  submitted, claim, row, authority, voided, ledgerState, pauseReason,
                  resolution, retryConfirmed, rotationRequested, outboxWritable,
                  legacyClaimed >>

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
  \/ ReconcilePause
  \/ ReconcileTerminal
  \/ VerifyReplay
  \/ ReconcileResume
  \/ ReconcileAbandon
  \/ OperatorConfirmRetry
  \/ OperatorResolveRetry
  \/ OperatorResolveAbandon
  \/ ApplyResolutionReplay
  \/ HandBackInbound
  \/ CrashBetweenApplyAndHandBack
  \/ ApplyResolutionHandled
  \/ Done

Spec == Init /\ [][Next]_vars

\* --- Safety invariants ---

TypeOK ==
  /\ turnKind \in {"mimic_harness", "chat_harness", "historic_dsh"}
  /\ phase \in {"live", "crashed", "paused", "resolving", "handoff", "done"}
  /\ outbox \in {"none", "attempted", "confirmed", "not_committed", "unknown"}
  /\ outboxEverConfirmed \in BOOLEAN
  /\ hasTools \in BOOLEAN
  /\ unsettledTools \in BOOLEAN
  /\ submitted \in BOOLEAN
  /\ claim \in {"none", "cancel_requested", "cancel_observation_sleep", "completion_observed"}
  /\ row \in {"unchecked", "mode_unreadable", "store_unavailable", "missing", "missing_expired",
             "missing_accepted", "running", "failed", "completed", "sleep", "cancelled", "paused"}
  /\ authority \in Denials \cup {"unchecked", "unavailable", "admitted"}
  /\ voided \in BOOLEAN
  /\ ledgerState \in {"open", "paused", "resumed", "abandoned", "completed", "failed", "cancelled", "resolved"}
  /\ pauseReason \in {"none", "send-unresolved", "harness-interrupted", "dsh-retired"}
  /\ journalStage \in {"processing", "interrupted", "received_replay", "handled"}
  /\ resolution \in {"none", "retry", "abandon"}
  /\ retryConfirmed \in BOOLEAN
  /\ rotationRequested \in BOOLEAN
  /\ outboxWritable \in BOOLEAN
  /\ legacyClaimed \in BOOLEAN

ReplayAuthority ==
  /\ (ledgerState = "resumed" =>
        /\ "admitted" = authority
        /\ row \in {"running", "failed", "missing", "unchecked"})
  /\ (ledgerState = "abandoned" => authority \in Denials)
  /\ (authority = "unavailable" => ledgerState = "open" /\ journalStage = "interrupted")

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
  /\ (claim = "cancel_requested" /\ ledgerState \notin {"open", "paused"} /\ ~legacyClaimed) =>
       (ledgerState = "cancelled" \/ (ledgerState = "resolved" /\ resolution = "abandon"))
  /\ (claim = "cancel_observation_sleep" /\ ledgerState \notin {"open", "paused"} /\ ~legacyClaimed) =>
       (ledgerState = "completed" \/ (ledgerState = "resolved" /\ resolution = "abandon"))
  /\ (claim = "completion_observed" /\ ledgerState \notin {"open", "paused"} /\ ~legacyClaimed) =>
       (ledgerState \in {"completed", "failed"} \/ (ledgerState = "resolved" /\ resolution = "abandon"))
  /\ (claim # "none") =>
       /\ journalStage # "received_replay"
       /\ ledgerState # "resumed"
       /\ (~legacyClaimed => resolution # "retry")

UnresolvedRetryRequiresConfirm ==
  (resolution = "retry" /\ pauseReason = "send-unresolved") => retryConfirmed

AttemptCrashNeverResumesWithoutConfirm ==
  (outbox \in {"attempted", "unknown"} /\ ~retryConfirmed) =>
    journalStage # "received_replay"

=============================================================================
