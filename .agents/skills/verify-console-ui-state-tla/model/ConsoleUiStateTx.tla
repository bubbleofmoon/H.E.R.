------------------------- MODULE ConsoleUiStateTx --------------------------
(* HER console: checked settings, protected writes, login and participation.
 * See SKILL.md for the source map and bounds. Sync commit: 34a298c8.
 *)
EXTENDS Naturals

Keys == {"a", "b"}
Empty == [k \in Keys |-> "clean"]

VARIABLES
  page,             \* Mounted editor at the start of the trace
  phase,            \* Event handler or outstanding continuation
  auth, returned,   \* Login status and replacement session
  session, reqSession, \* Active browser session revision and in-flight r1 request revision
  epoch, pending,   \* liveSeqRef projected onto the first and latest polls
  misses,           \* consecutiveLiveFailuresRef saturated at the banner threshold
  entries,          \* Local drafts overlaid with the pending or settled write
  batch, saved,     \* saveAll snapshots and successful saveOne keys
  modal,            \* confirmRequest and ConfirmModal busy state
  outcome, notice,  \* Request outcome and visible result
  modeDraft, seen,  \* useModeEditor draft and accepted status relative to it
  staleRows,        \* Witness of a superseded settings publication
  draftCleared,     \* Witness of a refresh altering local drafts
  beforeExpiry,     \* Unsaved input observed just before the login redirect
  leftDirty         \* Input still present when an ordinary route change runs

vars == << page, phase, auth, returned, session, reqSession, epoch, pending, misses, entries,
           batch, saved, modal, outcome, notice, modeDraft, seen, staleRows,
           draftCleared, beforeExpiry, leftDirty >>

Dirty == {k \in Keys : entries[k] \in {"dirty_draft", "saving", "failed_dirty"}}
Input == Dirty \cup (IF modeDraft THEN {"mode"} ELSE {})
Editor == page \in {"settings", "models"}
Protected == page \in {"settings", "security"}
Live == auth = "authed" /\ ~returned /\ phase \notin {"away", "finished"}
Idle == Live /\ phase = "ready"

Init ==
  /\ page \in {"settings", "models", "security", "overview"}
  /\ phase = "ready"
  /\ auth = "authed"
  /\ returned = FALSE
  /\ session = "s1"
  /\ reqSession = "s1"
  /\ epoch = "r1"
  /\ pending = {"r1"}
  /\ misses = 0
  /\ entries = Empty
  /\ batch = {}
  /\ saved = {}
  /\ modal = "closed"
  /\ outcome = "none"
  /\ notice = "none"
  /\ modeDraft = FALSE
  /\ seen = "expected"
  /\ staleRows = FALSE
  /\ draftCleared = FALSE
  /\ beforeExpiry = {}
  /\ leftDirty = FALSE

\* --- ConsoleProvider.refreshLiveData ---
\* A visibility refresh can overtake the timer. Only the first delayed request
\* and the newest one matter. Post-write reads below also advance the sequence.
Refresh ==
  /\ Live
  /\ phase # "reading"
  /\ "r2" \notin pending
  /\ epoch' = "r2"
  /\ pending' = pending \cup {"r2"}
  /\ UNCHANGED << page, phase, auth, returned, session, reqSession, misses, entries, batch, saved,
                  modal, outcome, notice, modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

PublishPoll ==
  \E request \in pending :
    /\ Live
    /\ request = epoch
    /\ pending' = pending \ {request}
    /\ misses' = 0
    /\ staleRows' = (request # epoch)
    /\ seen' \in IF page = "overview" /\ modeDraft THEN {"expected", "changed"} ELSE {"expected"}
    /\ UNCHANGED << page, phase, auth, returned, session, reqSession, epoch, entries, batch, saved,
                    modal, outcome, notice, modeDraft, beforeExpiry, leftDirty >>
    /\ draftCleared' = (entries' # entries)

MissPoll ==
  /\ Live
  /\ epoch \in pending
  /\ pending' = pending \ {epoch}
  /\ misses' = IF misses < 2 THEN misses + 1 ELSE 2
  /\ seen' = IF page = "overview" THEN "stale" ELSE seen
  /\ UNCHANGED << page, phase, auth, returned, session, reqSession, epoch, entries, batch, saved,
                  modal, outcome, notice, modeDraft, staleRows, draftCleared, beforeExpiry, leftDirty >>

IgnorePoll ==
  /\ "r1" \in pending
  /\ epoch = "r2"
  /\ pending' = pending \ {"r1"}
  /\ UNCHANGED << page, phase, auth, returned, session, reqSession, epoch, misses, entries, batch, saved,
                  modal, outcome, notice, modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

\* --- apiRequest 401 callback, ConsoleRouter unmount and browser login ---
\* client.ts compares the request's session revision against the active session.
\* A late 401 from an earlier session fails its own request without redirecting.
Unauthorized ==
  /\ auth = "authed"
  /\ phase \notin {"away", "finished"}
  /\ pending # {} \/ phase \in {"checking", "writing", "reading"}
  /\ reqSession = session
  /\ auth' = "expired_401"
  /\ phase' = "ready"
  /\ epoch' = "r2"
  /\ pending' = IF pending = {"r1"} /\ phase \in {"ready", "prompt", "leave"}
                THEN {} ELSE pending \cap {"r1"}
  /\ misses' = 0
  /\ beforeExpiry' = Input \ saved
  /\ entries' = Empty
  /\ modeDraft' = FALSE
  /\ modal' = "closed"
  /\ batch' = {}
  /\ saved' = {}
  /\ outcome' = "auth_401"
  /\ notice' = "failure"
  /\ UNCHANGED << page, returned, session, reqSession, seen, staleRows, draftCleared, leftDirty >>

Reconnect ==
  /\ auth = "expired_401"
  /\ auth' = "reconnecting"
  /\ UNCHANGED << page, phase, returned, session, reqSession, epoch, pending, misses, entries, batch, saved,
                  modal, outcome, notice, modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

EnterWorkbench ==
  /\ auth = "reconnecting"
  /\ returned' = TRUE
  /\ session' = "s2"
  /\ auth' = "authed"
  /\ UNCHANGED << page, phase, reqSession, epoch, pending, misses, entries, batch, saved,
                  modal, outcome, notice, modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

\* --- setDraft, saveDirtyPage and saveAll ---
Edit ==
  \E k \in Keys :
    /\ Idle
    /\ Editor
    /\ misses = 0
    /\ entries[k] = "clean"
    /\ entries' = [entries EXCEPT ![k] = "dirty_draft"]
    /\ UNCHANGED << page, phase, auth, returned, session, reqSession, epoch, pending, misses, batch, saved,
                    modal, outcome, notice, modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

\* The registry sample has two protected rows. The model page has ordinary rows.
RequestSave ==
  /\ Idle
  /\ Editor
  /\ Dirty # {}
  /\ misses = 0
  /\ batch' = Dirty
  /\ saved' = {}
  /\ phase' = IF Protected THEN "prompt" ELSE "checking"
  /\ modal' = IF Protected THEN "open_unconfirmed" ELSE "closed"
  /\ outcome' = "none"
  /\ notice' = "none"
  /\ UNCHANGED << page, auth, returned, session, reqSession, epoch, pending, misses, entries,
                  modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

\* SecurityPage.toggleSecuritySwitch is independent of the settings batch.
RequestSwitch ==
  /\ Idle
  /\ page = "security"
  /\ phase' = "prompt"
  /\ modal' = "open_unconfirmed"
  /\ UNCHANGED << page, auth, returned, session, reqSession, epoch, pending, misses, entries, batch, saved,
                  outcome, notice, modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

ConfirmSave ==
  /\ Live
  /\ phase = "prompt"
  /\ modal = "open_unconfirmed"
  /\ modal' = "confirmed_submit"
  /\ phase' = IF page = "security" THEN "writing" ELSE "checking"
  /\ notice' = "none"
  /\ UNCHANGED << page, auth, returned, session, reqSession, epoch, pending, misses, entries, batch, saved,
                  outcome, modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

\* executeSaveBatch checks every captured baseline. Settling a key deletes
\* its base but does not increment its draft revision. A retry in the SAME
\* dialog still includes it. Missing bases short-circuit haveCurrentSettings.
RejectCheck ==
  /\ Live
  /\ phase = "checking"
  /\ phase' = IF Protected THEN "prompt" ELSE "ready"
  /\ modal' = IF Protected THEN "open_unconfirmed" ELSE "closed"
  /\ notice' = "failure"
  /\ UNCHANGED << page, auth, returned, session, reqSession, epoch, pending, misses, entries, batch, saved,
                  outcome, modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

PostBatch ==
  /\ Live
  /\ phase = "checking"
  /\ batch \cap saved = {}
  /\ phase' = "writing"
  /\ entries' = [k \in Keys |-> IF k \in batch THEN "saving" ELSE entries[k]]
  /\ outcome' = "none"
  /\ UNCHANGED << page, auth, returned, session, reqSession, epoch, pending, misses, batch, saved,
                  modal, notice, modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

\* Promise.all joins independent saveOne outcomes. A nonempty settled list
\* starts refreshLiveData. A total rejection goes straight to error reporting.
BatchReply ==
  /\ Live
  /\ Editor
  /\ phase = "writing"
  /\ saved' \in SUBSET batch
  /\ saved' # {}
  /\ outcome' \in IF saved' = batch THEN {"ok"} ELSE {"partial_fail", "conflict_409"}
  /\ phase' = "reading"
  /\ epoch' = "r2"
  /\ pending' = pending \cap {"r1"}
  /\ UNCHANGED << page, auth, returned, session, reqSession, misses, entries, batch, modal,
                  notice, modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

AllConflict ==
  /\ Live
  /\ Editor
  /\ phase = "writing"
  /\ outcome' = "conflict_409"
  /\ notice' = "failure"
  /\ entries' = [k \in Keys |-> IF k \in batch THEN "failed_dirty" ELSE entries[k]]
  /\ phase' = IF Protected THEN "prompt" ELSE "ready"
  /\ modal' = IF Protected THEN "open_unconfirmed" ELSE "closed"
  /\ UNCHANGED << page, auth, returned, session, reqSession, epoch, pending, misses, batch, saved,
                  modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

SettleBatch ==
  /\ Live
  /\ Editor
  /\ phase = "reading"
  /\ entries' = [k \in Keys |-> IF k \in saved THEN "committed"
                  ELSE IF k \in batch THEN "failed_dirty" ELSE entries[k]]
  /\ misses' = 0
  /\ notice' = IF saved = batch THEN "success" ELSE "failure"
  /\ phase' = IF Protected /\ saved # batch THEN "prompt" ELSE "ready"
  /\ modal' = IF Protected /\ saved # batch THEN "open_unconfirmed" ELSE "closed"
  /\ UNCHANGED << page, auth, returned, session, reqSession, epoch, pending, batch, saved,
                  outcome, modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

SwitchReply ==
  /\ Live
  /\ page = "security"
  /\ phase = "writing"
  /\ outcome' \in {"ok", "conflict_409"}
  /\ notice' = IF outcome' = "ok" THEN "success" ELSE "failure"
  /\ modal' = "closed"
  /\ phase' = "finished"
  /\ UNCHANGED << page, auth, returned, session, reqSession, epoch, pending, misses, entries, batch, saved,
                  modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

\* --- OverviewPage, useModeEditor and commitMode ---
EditMode ==
  /\ Idle
  /\ page = "overview"
  /\ ~modeDraft
  /\ seen = "expected"
  /\ modeDraft' = TRUE
  /\ UNCHANGED << page, phase, auth, returned, session, reqSession, epoch, pending, misses, entries, batch,
                  saved, modal, outcome, notice, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

PostMode ==
  /\ Idle
  /\ modeDraft
  /\ seen = "expected"
  /\ phase' = "writing"
  /\ UNCHANGED << page, auth, returned, session, reqSession, epoch, pending, misses, entries, batch,
                  saved, modal, outcome, notice, modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

ModeReply ==
  /\ Live
  /\ page = "overview"
  /\ phase = "writing"
  /\ outcome' \in {"ok", "conflict_409", "timeout"}
  /\ epoch' = "r2"
  /\ pending' = pending \cap {"r1"}
  /\ phase' = "reading"
  /\ UNCHANGED << page, auth, returned, session, reqSession, misses, entries, batch, saved, modal,
                  notice, modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

\* readLiveData follows the latest observation. A hard rejection wins even
\* if another operator installed exactly the requested mode and preset.
ReadMode ==
  /\ Live
  /\ page = "overview"
  /\ phase = "reading"
  /\ seen' \in {"expected", "changed", "match", "stale"}
  /\ notice' = IF outcome # "conflict_409" /\ seen' = "match" THEN "success" ELSE "failure"
  /\ modeDraft' = (notice' # "success")
  /\ phase' = "finished"
  /\ UNCHANGED << page, auth, returned, session, reqSession, epoch, pending, misses, entries, batch,
                  saved, modal, outcome, staleRows, draftCleared, beforeExpiry, leftDirty >>

\* --- navigateWithGuard / useGuardedTab and ConfirmModal ---
TryLeave ==
  /\ Idle
  /\ phase' = IF Input # {} THEN "leave" ELSE "away"
  /\ modal' = IF phase' = "leave" THEN "open_unconfirmed" ELSE "closed"
  /\ leftDirty' = (phase' = "away" /\ Input # {})
  /\ UNCHANGED << page, auth, returned, session, reqSession, epoch, pending, misses, entries, batch, saved,
                  outcome, notice, modeDraft, seen, staleRows, draftCleared, beforeExpiry >>

DiscardAndLeave ==
  /\ Live
  /\ phase = "leave"
  /\ modal = "open_unconfirmed"
  /\ phase' = "away"
  /\ modal' = "closed"
  /\ entries' = Empty
  /\ modeDraft' = FALSE
  /\ UNCHANGED << page, auth, returned, session, reqSession, epoch, pending, misses, batch, saved,
                  outcome, notice, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

Cancel ==
  /\ Live
  /\ phase \in {"prompt", "leave"}
  /\ modal = "open_unconfirmed"
  /\ phase' = "ready"
  /\ modal' = "closed"
  /\ UNCHANGED << page, auth, returned, session, reqSession, epoch, pending, misses, entries, batch, saved,
                  outcome, notice, modeDraft, seen, staleRows, draftCleared, beforeExpiry, leftDirty >>

Done ==
  /\ phase \in {"away", "finished"} \/ (returned /\ pending = {})
  /\ UNCHANGED vars

Next ==
  \/ Refresh
  \/ PublishPoll
  \/ MissPoll
  \/ IgnorePoll
  \/ Unauthorized
  \/ Reconnect
  \/ EnterWorkbench
  \/ Edit
  \/ RequestSave
  \/ RequestSwitch
  \/ ConfirmSave
  \/ RejectCheck
  \/ PostBatch
  \/ BatchReply
  \/ AllConflict
  \/ SettleBatch
  \/ SwitchReply
  \/ EditMode
  \/ PostMode
  \/ ModeReply
  \/ ReadMode
  \/ TryLeave
  \/ DiscardAndLeave
  \/ Cancel
  \/ Done

Spec == Init /\ [][Next]_vars

\* --- Safety invariants ---
TypeOK ==
  /\ page \in {"settings", "models", "security", "overview"}
  /\ phase \in {"ready", "prompt", "leave", "checking", "writing", "reading", "away", "finished"}
  /\ auth \in {"authed", "expired_401", "reconnecting"}
  /\ returned \in BOOLEAN
  /\ session \in {"s1", "s2"}
  /\ reqSession \in {"s1"}
  /\ epoch \in {"r1", "r2"}
  /\ pending \subseteq {"r1", "r2"}
  /\ misses \in 0..2
  /\ entries \in [Keys -> {"clean", "dirty_draft", "saving", "failed_dirty", "committed"}]
  /\ batch \subseteq Keys
  /\ saved \subseteq batch
  /\ modal \in {"closed", "open_unconfirmed", "confirmed_submit"}
  /\ outcome \in {"none", "ok", "conflict_409", "auth_401", "partial_fail", "timeout"}
  /\ notice \in {"none", "success", "failure"}
  /\ modeDraft \in BOOLEAN
  /\ seen \in {"expected", "changed", "match", "stale"}
  /\ staleRows \in BOOLEAN
  /\ draftCleared \in BOOLEAN
  /\ beforeExpiry \subseteq (Keys \cup {"mode"})
  /\ leftDirty \in BOOLEAN

NoStalePublication == ~staleRows /\ ~draftCleared

PartialSaveKeepsFailures ==
  (Editor /\ phase \in {"ready", "prompt", "leave", "checking"} /\
   saved # {} /\ saved # batch) =>
    /\ \A k \in saved : entries[k] = "committed"
    /\ \A k \in batch \ saved : entries[k] = "failed_dirty"
    /\ notice # "success"

ConfirmationRequired ==
  /\ (Protected /\ phase \in {"writing", "reading"}) => modal = "confirmed_submit"
  /\ ~leftDirty
  /\ (phase = "away") => Input = {}

SessionChangePreservesInput ==
  /\ (outcome = "auth_401") => (returned = (auth = "authed"))
  /\ beforeExpiry \subseteq Input

ConflictKeepsDraft ==
  (outcome = "conflict_409" /\ phase \in {"ready", "prompt", "leave", "finished"}) =>
    /\ notice = "failure"
    /\ Editor => (\A k \in batch \ saved : entries[k] = "failed_dirty")
    /\ (page = "overview") => modeDraft

ModeRequiresVerification ==
  (page = "overview" /\ phase = "finished") =>
    /\ (notice = "success") = (seen = "match" /\ outcome \in {"ok", "timeout"})
    /\ modeDraft = (notice # "success")

=============================================================================
