----------------------- MODULE AccessRevocationReset -----------------------
\* Sync commit: 458fa401
\* A single operation per run. Durable writes are separate transitions.
EXTENDS Naturals, Sequences
CONSTANT Focus

VARIABLES
    phase, sample,
    allowed, pending, epochs, receipt, failed,
    token, bootstrapSent, engineHandover, fence, stampDue, protectedEpoch,
    old, held, siblingHeld, admitted, freshOpen,
    intent, bound, basis, frozenEpoch,
    marker, boundary, installed, wiped,
    journal, proof, handled, newerPending, liveOwner

policy == <<allowed, pending, epochs, receipt, failed>>
social == <<token, bootstrapSent, engineHandover, fence, stampDue, protectedEpoch>>
work == <<old, held, siblingHeld, admitted, freshOpen>>
restore == <<intent, bound, basis, frozenEpoch>>
notice == <<marker, boundary, installed, wiped>>
inbox == <<journal, proof, handled, newerPending, liveOwner>>
vars == <<phase, sample, policy, social, work, restore, notice, inbox>>

Local == Focus \in {"Local", "LocalInterrupted"}
Outage == Focus = "Outage"
Archive == Focus = "Archive"
Global == Focus = "Global"

Outages == {"known", "noOrder", "laterTurn", "laterHold", "liveSession",
             "badKeys", "wrongLedger", "changedHold", "changedReceipt"}
Archives == {"plain", "olderSession", "wrongKey", "wrongBackend",
              "badRow", "duplicateSeq", "missingIdentity", "retainOK",
              "needSqlite", "needLegacy", "wrongBinding", "retainBadRow",
              "exact", "missingKey", "otherEpoch", "noInventory", "wrongStop",
              "wrongTurn", "siblingMismatch", "observedMatch", "observedMissing",
              "importPrior", "importLedger", "destinationChanged"}
Globals == {"existing", "firstUse", "changedFile", "wrongId", "shortJournal",
            "wrongReceipt", "staleSeq", "rootConflict", "lostLedger",
            "decisionChanged", "liveOwner"}
Samples == CASE Outage -> Outages
             [] Archive -> Archives
             [] Global -> Globals
             [] Local -> {"session", "clear"}

\* Ledger orders are distinct from the inbound allocator.
OldOrder == 1
ResetSeq == 2
NewOrder == 3
Open == old \in {"open", "paused", "pausedClaimed"}
Published == marker # "clear" /\ (marker # "global" \/ wiped)
NoFence == <<>>
LocalStamp == <<"entry", 2>>
NoEpochs == <<>>
Prior == <<1>>
Targets == <<1, 0>>   \* A issued, B explicitly selected but never issued
ImportedDuty == <<0>> \* retained turn intersects, rotated token does not

Init ==
    /\ sample \in Samples
    /\ phase = IF Archive THEN "snapshot" ELSE "start"
    /\ allowed = TRUE
    /\ pending = "none"
    /\ epochs = NoEpochs
    /\ receipt = 0
    /\ failed = FALSE
    /\ token = IF sample = "olderSession" THEN 2 ELSE 1
    /\ bootstrapSent = TRUE
    /\ engineHandover = TRUE
    /\ fence = NoFence
    /\ stampDue = FALSE
    /\ protectedEpoch = 0
    /\ old \in (IF Local THEN {"open", "paused", "pausedClaimed", "none"}
                ELSE IF Global THEN {"open", "paused", "none"}
                ELSE {"open"})
    /\ held = Open
    /\ siblingHeld = Outage
    /\ admitted = FALSE
    /\ freshOpen = FALSE
    /\ intent = FALSE
    /\ bound = FALSE
    /\ basis = "none"
    /\ frozenEpoch = 0
    /\ marker = "none"
    /\ boundary = "none"
    /\ installed = FALSE
    /\ wiped = FALSE
    /\ journal = (Global /\ sample # "firstUse")
    /\ proof = <<>>
    /\ handled = FALSE
    /\ newerPending = Global
    /\ liveOwner = (sample = "liveOwner" /\ Open)

\* Policy publication under interaction and social. A crash can strand
\* priorInventoryV1 with either effective policy. Stops alone never block.
RecordPriorInventory ==
    /\ Outage /\ phase = "start"
    /\ pending' = "prior" /\ epochs' = Prior
    /\ phase' = "prepared"
    /\ UNCHANGED <<sample, allowed, receipt, failed, social, work, restore, notice, inbox>>

AbortUnpublished ==
    /\ phase = "prepared"
    /\ pending' = "none" /\ epochs' = NoEpochs
    /\ phase' = "aborted"
    /\ UNCHANGED <<sample, allowed, receipt, failed, social, work, restore, notice, inbox>>

PublishPolicy ==
    /\ phase = "prepared"
    /\ allowed' = FALSE /\ phase' = "fresh"
    /\ UNCHANGED <<sample, pending, epochs, receipt, failed, social, work, restore, notice, inbox>>

\* Only a fresh call with unavailable sessions AND required existing
\* SQLite may upgrade. Historical outages preserve holds and max order.
PrepareOutage ==
    /\ phase = "fresh"
    /\ pending' = "ledger"
    /\ epochs' = Append(epochs, 0)
    /\ phase' = "unavailable"
    /\ UNCHANGED <<sample, allowed, receipt, failed, social, work, restore, notice, inbox>>

KeepPrior ==
    /\ phase \in {"fresh", "select"} /\ pending = "prior"
    /\ phase' = "retry"
    /\ UNCHANGED <<sample, policy, social, work, restore, notice, inbox>>

RetryAccess ==
    /\ phase = "retry"
    /\ phase' = IF pending = "frozen" THEN "commit" ELSE "select"
    /\ UNCHANGED <<sample, policy, social, work, restore, notice, inbox>>

LedgerUnavailable ==
    /\ phase = "select" /\ pending = "ledger"
    /\ phase' = "unavailable"
    /\ UNCHANGED <<sample, policy, social, work, restore, notice, inbox>>

\* Compare and rotate plus both initialization changes and the optional
\* (entry ID, new epoch) fence share a single social replacement.
Retire(stamp) ==
    /\ token' = token + 1
    /\ bootstrapSent' = FALSE /\ engineHandover' = FALSE
    /\ fence' = IF stamp THEN <<"entry", token + 1>> ELSE NoFence

CancelRotation ==
    /\ Outage /\ phase \in {"fresh", "select", "retry", "unavailable", "commit", "invalidate"}
    /\ token = epochs[1] /\ Open
    /\ Retire(pending \in {"prior", "ledger"})
    /\ stampDue' = (pending # "frozen")
    /\ protectedEpoch' = 2
    /\ UNCHANGED <<phase, sample, policy, work, restore, notice, inbox>>

InvalidatePending ==
    /\ phase = "unavailable" /\ pending = "ledger" /\ ~bound
    /\ IF token = epochs[1]
          THEN /\ Retire(TRUE) /\ stampDue' = TRUE /\ protectedEpoch' = 2
          ELSE UNCHANGED social
    /\ phase' = "retry"
    /\ UNCHANGED <<sample, policy, work, restore, notice, inbox>>

\* A further independent rotation consumes any old stamp. It cannot give
\* pendingLedgerV1 authority over this replacement.
ReplaceAgain ==
    /\ Outage /\ phase \in {"select", "retry", "commit", "invalidate", "settle"}
    /\ token = 2
    /\ token' = 3 /\ protectedEpoch' = 3
    /\ fence' = NoFence /\ stampDue' = FALSE
    /\ UNCHANGED <<phase, sample, policy, bootstrapSent, engineHandover, work, restore, notice, inbox>>

\* check_epochs rejects a missing B entry, even though B has no token.
\* A later different-epoch turn counts even after completion.
SelectedCount == IF sample = "badKeys" THEN 1 ELSE 2
CheckedKeys ==
    /\ SelectedCount = Len(Targets)
    /\ IF pending = "ledger" THEN epochs = Targets ELSE epochs = Prior
ReplacementTurn == sample = "laterTurn" /\ NewOrder > OldOrder
PriorSafe == sample \notin {"noOrder", "laterHold", "liveSession"} /\ ~ReplacementTurn
StampMatches == fence = <<"entry", token>> /\ sample # "liveSession"
CanFreeze ==
    /\ CheckedKeys
    /\ (token = epochs[1] \/ (IF pending = "prior" THEN PriorSafe ELSE StampMatches))
    /\ pending # "ledger" \/ sample # "laterTurn"

Freeze ==
    /\ phase \in {"fresh", "select"}
    /\ frozenEpoch' = IF CanFreeze THEN token ELSE frozenEpoch
    /\ basis' = IF CanFreeze THEN
                    (IF token = 1 THEN pending ELSE
                       (IF pending = "prior" THEN "priorRotated" ELSE "ledgerRotated"))
                ELSE basis
    /\ IF CanFreeze
          THEN /\ pending' = "frozen" /\ epochs' = Targets /\ phase' = "commit"
          ELSE /\ phase' = "blocked" /\ UNCHANGED <<pending, epochs>>
    /\ UNCHANGED <<sample, allowed, receipt, failed, social, work, intent, bound, notice, inbox>>

\* One SQLite transaction checks ledger, existing receipt and held tuples.
\* A retry reuses the same sequence. A restored duty without a token only
\* ends intersecting holds and does not issue a new destination cutoff.
CommitOK ==
    /\ sample \notin {"wrongLedger", "changedHold"}
    /\ receipt = 0 \/ sample # "changedReceipt"

CommitAccess ==
    /\ phase = "commit"
    /\ IF CommitOK
          THEN /\ receipt' = IF bound THEN 0 ELSE ResetSeq
               /\ held' = FALSE /\ siblingHeld' = FALSE
               /\ phase' = IF bound THEN "settle" ELSE "invalidate"
          ELSE /\ phase' = "blocked" /\ UNCHANGED <<receipt, held, siblingHeld>>
    /\ UNCHANGED <<sample, allowed, pending, epochs, failed, social, old, admitted,
                   freshOpen, restore, notice, inbox>>

\* try_acquire + write_social_once. Removing our own fence is part of
\* this write, before settle. A mismatch must not rotate the current epoch.
InvalidateTargets ==
    /\ phase = "invalidate"
    /\ protectedEpoch' = IF token = 1 THEN 2 ELSE protectedEpoch
    /\ IF epochs[1] = token
          THEN Retire(FALSE)
          ELSE /\ fence' = NoFence
               /\ UNCHANGED <<token, bootstrapSent, engineHandover>>
    /\ stampDue' = FALSE
    /\ phase' = "settle"
    /\ UNCHANGED <<sample, policy, work, restore, notice, inbox>>

SettleTurn ==
    /\ phase = "settle" /\ (receipt = 0 \/ OldOrder < receipt)
    /\ old' = "ended" /\ phase' = "finish"
    /\ UNCHANGED <<sample, policy, social, held, siblingHeld, admitted, freshOpen, restore, notice, inbox>>

\* No later work on failure. Retain the last durable record for retry.
WriteBusy ==
    /\ phase \in {"unavailable", "commit", "invalidate", "settle", "finish"}
    /\ failed' = TRUE /\ phase' = "finish"
    /\ UNCHANGED <<sample, allowed, pending, epochs, receipt, social, work, restore, notice, inbox>>

KeepPending ==
    /\ phase = "finish" /\ failed
    /\ failed' = FALSE /\ phase' = "retry"
    /\ UNCHANGED <<sample, allowed, pending, epochs, receipt, social, work, restore, notice, inbox>>

ForgetAccess ==
    /\ phase = "finish" /\ ~failed
    /\ phase' = "removed" /\ pending' = "none" /\ bound' = FALSE
    /\ UNCHANGED <<sample, allowed, epochs, receipt, failed, social, work, intent, basis, frozenEpoch, notice, inbox>>

AccessCrash ==
    /\ phase \in {"prepared", "fresh", "select", "unavailable", "commit", "invalidate", "settle", "finish"}
    /\ phase' = "retry" /\ failed' = FALSE
    /\ UNCHANGED <<sample, allowed, pending, epochs, receipt, social, work, restore, notice, inbox>>

\* Access admission and local reset both check the pending policy. A read
\* uses the published document, current token and effective policy instead.
NoPending == pending = "none"
TryAdmission ==
    /\ phase \in {"retry", "aborted", "removed"} /\ allowed
    /\ NoPending
    /\ phase' = "admitted"
    /\ UNCHANGED <<sample, policy, social, work, restore, notice, inbox>>

\* Quiescence excludes access writers through reconciliation. Retained
\* policies additionally require their original stores and ledger binding.
Retaining == sample \in {"retainOK", "needSqlite", "needLegacy", "wrongBinding", "retainBadRow"}
LedgerID == IF sample = "missingIdentity" THEN 0 ELSE 1
RowMatches == sample \notin {"badRow", "retainBadRow"}
SecondSeq == IF sample = "duplicateSeq" THEN 1 ELSE 2
MetadataOK == LedgerID = 1 /\ RowMatches /\ SecondSeq # 1
RequirementsMet == sample \notin {"needSqlite", "needLegacy", "wrongBinding"}
SnapshotOK == MetadataOK /\ (~Retaining \/ RequirementsMet)

Snapshot ==
    /\ phase = "snapshot"
    /\ phase' = IF SnapshotOK THEN "stage" ELSE "refused"
    /\ UNCHANGED <<sample, policy, social, work, restore, notice, inbox>>

PublishIntent ==
    /\ phase = "stage"
    /\ intent' = TRUE /\ phase' = "install"
    /\ UNCHANGED <<sample, policy, social, work, bound, basis, frozenEpoch, notice, inbox>>

NoPolicy == sample \in {"plain", "olderSession", "wrongKey", "wrongBackend"}
Direct == sample \in {"importPrior", "importLedger"}
BindArchive ==
    /\ phase = "install"
    /\ bound' = (~Retaining /\ ~NoPolicy)
    /\ pending' = CASE Retaining \/ NoPolicy -> "none"
                     [] sample = "importPrior" -> "prior"
                     [] sample = "importLedger" -> "ledger"
                     [] OTHER -> "historical"
    /\ epochs' = IF Direct THEN Prior ELSE NoEpochs
    /\ phase' = "reinstate"
    /\ UNCHANGED <<sample, allowed, receipt, failed, social, work, intent, basis, frozenEpoch, notice, inbox>>

RestoreMetadata ==
    /\ phase = "reinstate" /\ MetadataOK
    /\ phase' = CASE Retaining -> "retained"
                   [] Direct -> "cancelImported"
                   [] OTHER -> "inspect"
    /\ UNCHANGED <<sample, policy, social, work, restore, notice, inbox>>

\* Key A is the rotating key. Presence of B with the right value cannot
\* establish A. Zero denotes absence, never an epoch that can match.
Source(k) == IF k = "B" THEN 1 ELSE
                CASE sample = "missingKey" -> 0
                  [] sample = "otherEpoch" -> 2
                  [] OTHER -> 1
Observed(k) == IF k = "A" THEN (IF sample = "observedMissing" THEN 0 ELSE 1)
               ELSE (IF sample = "siblingMismatch" THEN 2 ELSE 1)
HasObserved == sample \in {"observedMatch", "observedMissing", "siblingMismatch"}
SourceMatches(ep) ==
    /\ Source("A") = ep
    /\ sample # "noInventory"
    /\ ~HasObserved \/ (Observed("A") = ep /\ Observed("B") = Source("B"))
    /\ sample \notin {"wrongStop", "wrongTurn"}

IdentityConflict == sample \in {"wrongKey", "wrongBackend"}
RefuseIdentity ==
    /\ phase = "inspect" /\ IdentityConflict
    /\ phase' = "refused"
    /\ UNCHANGED <<sample, policy, social, work, restore, notice, inbox>>

\* ensure_or_rotate does not request stamping. Cancellation does, but
\* restoreAccessV1 suppresses pending_ledger_id even for a direct match.
RotateRestored ==
    /\ phase = "inspect" /\ ~IdentityConflict
    /\ token' = token + 1 /\ protectedEpoch' = token + 1
    /\ bootstrapSent' = ~(bound /\ SourceMatches(token))
    /\ engineHandover' = bootstrapSent'
    /\ phase' = "pause"
    /\ UNCHANGED <<sample, policy, fence, stampDue, work, restore, notice, inbox>>

CancelImported ==
    /\ phase = "cancelImported" /\ token = epochs[1]
    /\ Retire(~bound) /\ protectedEpoch' = 2
    /\ phase' = "intersection"
    /\ UNCHANGED <<sample, policy, stampDue, work, restore, notice, inbox>>

PauseRestored ==
    /\ phase = "pause"
    /\ old' = "paused"
    /\ phase' = IF bound /\ SourceMatches(1) THEN "intersection" ELSE "paused"
    /\ UNCHANGED <<sample, policy, social, held, siblingHeld, admitted, freshOpen, restore, notice, inbox>>

\* Freeze the exact retained (A, id, epoch) and held tuple. The new
\* destination token is outside the archived duty.
IntersectArchive ==
    /\ phase = "intersection"
    /\ frozenEpoch' = IF sample = "destinationChanged" THEN frozenEpoch ELSE token
    /\ basis' = IF sample = "destinationChanged" THEN basis ELSE "archive"
    /\ IF sample = "destinationChanged"
          THEN /\ phase' = "blocked" /\ UNCHANGED <<pending, epochs>>
          ELSE /\ phase' = "commit" /\ pending' = "frozen" /\ epochs' = ImportedDuty
    /\ UNCHANGED <<sample, allowed, receipt, failed, social, work, intent, bound, notice, inbox>>

\* Local commit drops held input but does not cancel the turn in SQL.
\* A clear has a nonce marker. A plain session reset has no such marker.
StartLocal ==
    /\ Local /\ phase = "start" /\ NoPending
    /\ marker' = IF sample = "clear" THEN "clear" ELSE "none"
    /\ phase' = "localSql"
    /\ UNCHANGED <<sample, policy, social, work, restore, boundary, installed, wiped, inbox>>

CommitLocal ==
    /\ phase = "localSql"
    /\ boundary' = sample
    /\ held' = FALSE  \* local SQL commit
    /\ phase' = "project"
    /\ UNCHANGED <<sample, policy, social, old, siblingHeld, admitted, freshOpen,
                   restore, marker, installed, wiped, inbox>>

PublishLocal ==
    /\ phase = "project" \/ (phase = "idle" /\ marker = "clear" /\ boundary = "clear")
    /\ marker' = "none" /\ token' = 2
    /\ bootstrapSent' = FALSE /\ engineHandover' = FALSE
    /\ phase' = IF phase = "project" THEN "sweep" ELSE "idle"
    /\ UNCHANGED <<sample, policy, fence, stampDue, protectedEpoch, work, restore,
                   boundary, installed, wiped, inbox>>

UndoClear ==
    /\ phase = "idle" /\ marker = "clear"
    /\ boundary = "none"  \* no matching clear nonce
    /\ marker' = "none"
    /\ UNCHANGED <<phase, sample, policy, social, work, restore, boundary, installed, wiped, inbox>>

\* The uninterrupted profile also explores crashes with no older turn.
\* LocalInterrupted includes every crash and a busy harness owner.
LocalCrash ==
    /\ phase \in {"localSql", "project", "sweep"}
    /\ Focus = "LocalInterrupted" \/ ~Open \/ boundary = "none"
    /\ phase' = "idle"
    /\ UNCHANGED <<sample, policy, social, work, restore, notice, inbox>>

BeginFresh ==
    /\ phase \in {"sweep", "cleanup"} /\ Published /\ token = 2 /\ ~admitted
    /\ admitted' = TRUE /\ freshOpen' = TRUE
    /\ UNCHANGED <<phase, sample, policy, social, old, held, siblingHeld, restore, notice, inbox>>

SweepLocal ==
    /\ phase = "sweep"
    /\ old' = IF old \in {"open", "paused"} /\ OldOrder < ResetSeq THEN "ended" ELSE old
    /\ freshOpen' = freshOpen /\ ~(NewOrder < ResetSeq)
    /\ phase' = "idle"
    /\ UNCHANGED <<sample, policy, social, held, siblingHeld, admitted, restore, notice, inbox>>

SkipOwner ==
    /\ Focus = "LocalInterrupted" /\ phase = "sweep" /\ old = "open"
    /\ phase' = "idle"
    /\ UNCHANGED <<sample, policy, social, work, restore, notice, inbox>>

\* boundaryV1 binds prior root and ledger snapshot plus the inbound
\* allocator, journal identity and file. One new decision can follow it.
ReceiptCutoff == IF sample = "firstUse" THEN 0 ELSE 1
ExpectedProof == <<ResetSeq, "new", ReceiptCutoff>>
LedgerPriorMatches == sample # "lostLedger"
RollbackMatches == sample \notin {"lostLedger", "rootConflict"}
DecisionSeq == IF sample = "staleSeq" THEN 1 ELSE ResetSeq
DecisionMatches ==
    /\ boundary = "global" /\ DecisionSeq > 1
    /\ installed \/ sample # "rootConflict"
JournalOK == journal /\ sample \notin {"changedFile", "wrongId", "shortJournal"}

PrepareGlobal ==
    /\ Global /\ phase = "start" /\ NoPending
    /\ marker' = "global" /\ phase' = "globalSql"
    /\ UNCHANGED <<sample, policy, social, work, restore, boundary, installed, wiped, inbox>>

CommitGlobal ==
    /\ phase = "globalSql" /\ LedgerPriorMatches
    /\ boundary' = "global" /\ held' = FALSE
    /\ old' = IF Open /\ OldOrder < ResetSeq THEN "ended" ELSE old
    /\ phase' = "decide"
    /\ UNCHANGED <<sample, policy, social, siblingHeld, admitted, freshOpen,
                   restore, marker, installed, wiped, inbox>>

\* Lost acknowledgement and restart both require reading the decision.
GlobalCrash ==
    /\ phase \in {"globalSql", "publish", "cleanup", "journal", "owners", "verify"}
    /\ phase' = "decide"
    /\ UNCHANGED <<sample, policy, social, work, restore, notice, inbox>>

Decision ==
    /\ phase = "decide"
    /\ IF DecisionMatches
          THEN /\ phase' = IF wiped THEN "cleanup" ELSE "publish"
               /\ UNCHANGED marker
          ELSE IF boundary = "none" /\ RollbackMatches /\ ~installed /\ ~wiped
               THEN /\ phase' = "idle" /\ marker' = "none"
               ELSE /\ phase' = "blocked" /\ UNCHANGED marker
    /\ UNCHANGED <<sample, policy, social, work, restore, boundary, installed, wiped, inbox>>

PublishWipe ==
    /\ phase = "publish"
    /\ installed' = TRUE /\ wiped' = TRUE
    /\ token' \in {0, 2}
    /\ bootstrapSent' = FALSE /\ engineHandover' = FALSE
    /\ phase' = "cleanup"
    /\ UNCHANGED <<sample, policy, fence, stampDue, protectedEpoch, work, restore,
                   marker, boundary, inbox>>

SweepGlobal ==
    /\ phase = "cleanup" /\ installed /\ DecisionMatches
    /\ old' = IF Open /\ OldOrder < ResetSeq THEN "ended" ELSE old
    /\ freshOpen' = IF NewOrder < ResetSeq THEN FALSE ELSE freshOpen
    /\ phase' = "journal"
    /\ UNCHANGED <<sample, policy, social, held, siblingHeld, admitted, restore, notice, inbox>>

\* Complete, checkpointed first-use journal is published without overwrite.
PublishJournal ==
    /\ phase = "journal" /\ ~journal /\ sample = "firstUse"
    /\ journal' = TRUE
    /\ UNCHANGED <<phase, sample, policy, social, work, restore, notice,
                   proof, handled, newerPending, liveOwner>>

\* Old stamped admission belongs to the prior root. For existing
\* journals include unstamped seq 1. Seq 2 is newer in both fixtures.
SettleInbound ==
    /\ phase = "journal" /\ journal
    /\ IF JournalOK /\ proof \in {<<>>, ExpectedProof}
          THEN /\ handled' = TRUE
               /\ newerPending' = (2 > ReceiptCutoff)
               /\ proof' = ExpectedProof
               /\ phase' = "owners"
          ELSE /\ phase' = "blocked" /\ UNCHANGED <<handled, newerPending, proof>>
    /\ UNCHANGED <<sample, policy, social, work, restore, notice, journal, liveOwner>>

\* Owner probes release interaction. Model loss of the exact receipt in
\* that interval separately from an invalid journal before settlement.
ProbeOwners ==
    /\ phase = "owners"
    /\ proof' = IF sample = "wrongReceipt" THEN <<ResetSeq, "new", 0>> ELSE proof
    /\ phase' = "verify"
    /\ UNCHANGED <<sample, policy, social, work, restore, notice,
                   journal, handled, newerPending, liveOwner>>

FinishGlobal ==
    /\ phase = "verify"
    /\ IF sample # "decisionChanged" /\ proof = ExpectedProof /\ JournalOK /\ installed /\ marker = "global"
          THEN IF liveOwner
               THEN /\ phase' = "decide" /\ liveOwner' = FALSE /\ UNCHANGED <<marker, wiped>>
               ELSE /\ phase' = "idle" /\ marker' = "none" /\ wiped' = FALSE /\ UNCHANGED liveOwner
          ELSE /\ phase' = "blocked" /\ UNCHANGED <<marker, wiped, liveOwner>>
    /\ UNCHANGED <<sample, policy, social, work, restore, boundary, installed,
                   journal, proof, handled, newerPending>>

AuthorizeRead ==
    /\ phase \in {"idle", "decide", "cleanup", "retry", "removed", "aborted"}
    /\ allowed /\ token # 0
    /\ Published
    /\ phase' = "read"
    /\ UNCHANGED <<sample, policy, social, work, restore, notice, inbox>>

Done ==
    /\ (phase \in {"read", "refused", "retained", "paused", "blocked", "admitted", "removed", "aborted"}
        \/ (phase = "idle" /\ marker = "none"))
    /\ UNCHANGED vars

Next ==
    \/ RecordPriorInventory \/ AbortUnpublished \/ PublishPolicy
    \/ PrepareOutage \/ KeepPrior \/ RetryAccess \/ LedgerUnavailable
    \/ CancelRotation \/ InvalidatePending \/ ReplaceAgain \/ Freeze
    \/ CommitAccess \/ InvalidateTargets \/ SettleTurn \/ WriteBusy
    \/ KeepPending \/ ForgetAccess \/ AccessCrash \/ TryAdmission
    \/ Snapshot \/ PublishIntent \/ BindArchive \/ RestoreMetadata
    \/ RefuseIdentity \/ RotateRestored \/ CancelImported \/ PauseRestored \/ IntersectArchive
    \/ StartLocal \/ CommitLocal \/ PublishLocal \/ UndoClear \/ LocalCrash
    \/ BeginFresh \/ SweepLocal \/ SkipOwner
    \/ PrepareGlobal \/ CommitGlobal \/ GlobalCrash \/ Decision
    \/ PublishWipe \/ SweepGlobal \/ PublishJournal \/ SettleInbound
    \/ ProbeOwners \/ FinishGlobal \/ AuthorizeRead \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ Focus \in {"Outage", "Archive", "Global", "Local", "LocalInterrupted"}
    /\ sample \in Samples
    /\ phase \in {"start", "prepared", "aborted", "fresh", "select", "unavailable",
                  "retry", "commit", "invalidate", "settle", "finish", "removed",
                  "blocked", "admitted", "snapshot", "refused", "stage", "install",
                  "reinstate", "retained", "inspect", "cancelImported", "pause",
                  "paused", "intersection", "localSql", "project", "sweep", "idle",
                  "globalSql", "decide", "publish", "cleanup", "journal", "owners",
                  "verify", "read"}
    /\ basis \in {"none", "prior", "ledger", "priorRotated", "ledgerRotated", "archive"}
    /\ pending \in {"none", "prior", "ledger", "historical", "frozen"}
    /\ epochs \in {NoEpochs, Prior, Targets, ImportedDuty}
    /\ receipt \in {0, ResetSeq}
    /\ token \in 0..3
    /\ frozenEpoch \in 0..3
    /\ fence \in {NoFence, LocalStamp}
    /\ protectedEpoch \in {0, 2, 3}
    /\ old \in {"none", "open", "paused", "pausedClaimed", "ended"}
    /\ marker \in {"none", "clear", "global"}
    /\ boundary \in {"none", "session", "clear", "global"}
    /\ proof \in {<<>>, <<ResetSeq, "new", 0>>, <<ResetSeq, "new", 1>>}
    /\ {allowed, failed, bootstrapSent, engineHandover, stampDue, held, siblingHeld,
        admitted, freshOpen, intent, bound, installed, wiped, journal, handled,
        newerPending, liveOwner} \subseteq BOOLEAN

RepairBeforeRemoval ==
    phase = "removed" =>
        /\ ~failed /\ pending = "none" /\ ~bound
        /\ (IF Archive THEN basis = "archive" /\ epochs = ImportedDuty /\ receipt = 0
                       ELSE epochs = Targets /\ receipt = ResetSeq)
        /\ ~held /\ ~siblingHeld /\ old = "ended"
        /\ token # 1 /\ ~bootstrapSent /\ ~engineHandover /\ fence = NoFence

NoSuccessorRetirement ==
    /\ (protectedEpoch # 0 => token = protectedEpoch)
    /\ (basis = "archive" => token = frozenEpoch /\ epochs = ImportedDuty)
    /\ (Archive /\ phase = "paused" => bootstrapSent /\ engineHandover)

FenceIntegrity ==
    /\ (stampDue => (Outage /\ fence = <<"entry", token>> /\ token = 2))
    /\ (~stampDue => fence = NoFence)
    /\ (fence # NoFence => (~bound /\ ~bootstrapSent /\ ~engineHandover))
    /\ (Outage /\ pending = "ledger" => epochs = Targets)
    /\ (basis \in {"ledger", "ledgerRotated"} => sample \notin {"laterTurn", "badKeys"})
    /\ (basis \in {"prior", "priorRotated"} => sample # "badKeys")
    /\ (basis = "priorRotated" => sample \notin {"noOrder", "laterHold", "liveSession", "laterTurn"})
    /\ (basis = "ledgerRotated" => frozenEpoch = 2 /\ sample # "liveSession")

PendingBlocksAdmission ==
    phase = "admitted" => pending = "none" /\ allowed

SnapshotBeforeIntent ==
    intent => MetadataOK /\ RequirementsMet

RestoreChecksIdentity ==
    /\ (IdentityConflict => phase \in {"snapshot", "stage", "install", "reinstate", "inspect", "refused"})
    /\ (phase = "pause" =>
          /\ token = (IF sample = "olderSession" THEN 3 ELSE 2)
          /\ bootstrapSent = (sample \notin {"exact", "observedMatch", "destinationChanged"})
          /\ engineHandover = bootstrapSent)
    /\ (Archive /\ phase = "intersection" => bound /\ ~bootstrapSent /\ ~engineHandover)
    /\ (basis = "archive" => sample # "destinationChanged")

OnlyPublishedReads ==
    phase = "read" =>
        /\ allowed /\ token # 0 /\ marker # "clear"
        /\ (marker = "global" => (wiped /\ installed /\ boundary = "global"))
        /\ (boundary = "global" => installed)

ClearFollowsCommit ==
    /\ (boundary = "clear" /\ marker = "none" =>
          token = 2 /\ ~bootstrapSent /\ ~engineHandover)
    /\ (phase = "sweep" =>
          boundary \in {"session", "clear"} /\ marker = "none" /\
          token = 2 /\ ~bootstrapSent /\ ~engineHandover)

BoundaryDropsHeld ==
    (receipt # 0 \/ boundary # "none") => ~held /\ ~siblingHeld

ResetCutoff ==
    /\ (admitted => freshOpen)
    /\ (boundary \in {"session", "clear"} /\ phase = "idle" /\ marker = "none" => ~Open)
    /\ (boundary = "global" =>
          /\ ~Open
          /\ (marker = "none" => installed /\ handled))

GlobalEvidence ==
    /\ (installed => boundary = "global" /\ sample \notin {"staleSeq", "rootConflict"}
                     /\ (marker = "global" => wiped))
    /\ (Global => newerPending)
    /\ (handled => installed /\ journal /\ sample \notin {"wrongId", "changedFile", "shortJournal"})
    /\ (sample \in {"lostLedger", "rootConflict"} /\ phase # "start" => marker = "global")
    /\ (boundary = "global" /\ marker = "none" =>
          /\ journal /\ proof = ExpectedProof /\ ~liveOwner
          /\ sample \notin {"decisionChanged", "wrongReceipt", "wrongId", "changedFile", "shortJournal"})

=============================================================================
