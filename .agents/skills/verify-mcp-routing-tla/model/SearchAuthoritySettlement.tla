---------------- MODULE SearchAuthoritySettlement ----------------
(*
 * Sync commit: 6e2795e2
 * HER search permission, key rotation and observed usage
 *)
EXTENDS Naturals

VARIABLES phase, scope, provider, query, edit, grant, approved, booked, rechecked,
          revision, snapshot, key, cooldown, lost, sent, allowedAtSend, sentChecked, stale,
          seen, observed, report, charge, persisted
policy == <<scope, provider, query, edit, grant>>
checks == <<approved, booked, rechecked>>
pool == <<revision, snapshot, key, cooldown, lost>>
transfer == <<sent, allowedAtSend, sentChecked, stale>>
facts == <<seen, observed, report, charge, persisted>>
vars == <<phase, policy, checks, pool, transfer, facts>>

\* 0 Off, 1 Managed, 2 Native. Each row isolates a binding limit.
Scopes == {"global","conversation","task","noMenu","offRoute","managed","automation","native"}
Limit(x,y) == IF x < y THEN x ELSE y
Global == IF scope = "global" THEN 0 ELSE 2
Conversation == IF scope = "conversation" THEN 0 ELSE 2
Task == CASE scope = "task" -> 0 [] scope = "automation" -> 1 [] OTHER -> 2
Route == CASE scope = "offRoute" -> 0 [] scope = "managed" -> 1 [] OTHER -> 2
Admitted == IF scope = "noMenu" THEN 0 ELSE Limit(Route,Limit(Task,Limit(Global,Conversation)))
Live == IF edit = "same" THEN Admitted ELSE 0
Local == grant = 1 /\ provider = "keyed"
Events == {"none","completed","empty","unused","pending","lost","rejected"}
Reports == {"none","completed","no_sources","unused","unknown","failed"}
Phases == {"menu","destination","query","book","snapshot","keys","gate","send","withdraw",
           "wait","cool","rotate","progress","report","persist","end"}

Init ==
    /\ phase = "menu" /\ scope \in Scopes
    /\ provider \in (IF Admitted = 1 THEN {"keyed","responses"} ELSE {"responses"})
    /\ query \in {"clean","blocked"} /\ edit = "same" /\ grant = 0
    /\ approved = FALSE /\ booked = FALSE /\ rechecked = FALSE
    /\ revision \in (IF provider = "keyed" THEN {0,1} ELSE {0})
    /\ snapshot = 3 /\ key = 0 /\ cooldown = 3 /\ lost = FALSE
    /\ sent = 0 /\ allowedAtSend = 0 /\ sentChecked = FALSE /\ stale = FALSE
    /\ seen = "none" /\ observed = FALSE /\ report = "none" /\ charge = FALSE /\ persisted = FALSE

TypeOK ==
    /\ phase \in Phases /\ scope \in Scopes /\ provider \in {"keyed","responses"}
    /\ query \in {"clean","blocked"} /\ edit \in {"same","deny","route"}
    /\ grant \in 0..2 /\ approved \in BOOLEAN /\ booked \in BOOLEAN /\ rechecked \in BOOLEAN
    /\ revision \in 0..2 /\ snapshot \in 0..3 /\ key \in 0..2 /\ cooldown \in 0..3
    /\ lost \in BOOLEAN /\ sent \in 0..2 /\ allowedAtSend \in 0..2 /\ sentChecked \in BOOLEAN /\ stale \in BOOLEAN
    /\ seen \in Events /\ observed \in BOOLEAN /\ report \in Reports
    /\ charge \in BOOLEAN /\ persisted \in BOOLEAN

NarrowestPermission ==
    sent > 0 => sent <= Global /\ sent <= Conversation /\ sent <= Task /\ sent <= Route
                /\ scope # "noMenu" /\ sent = allowedAtSend
ManagedApprovalRequired ==
    sent = 1 => approved /\ query = "clean" /\ sentChecked /\ (Local \/ booked)
NoLateCapabilityExpansion == grant = 0 \/ grant = Admitted
CredentialPoolGeneration == ~lost /\ ~stale
ObservedSearchIsEvidence ==
    report \in {"completed","no_sources"} =>
        seen \in {"completed","empty"} /\ (sent = 2 => observed)
UnknownUsagePreserved ==
    seen \in {"pending","lost"} /\ report # "none" => report = "unknown" /\ charge

\* Edit the initial policy once. A changed route fails the exact same-route check.
EditPolicy ==
    /\ phase \in {"menu","destination","query","book","snapshot","keys","gate","send","wait"}
    /\ edit = "same" /\ edit' \in {"deny","route"}
    /\ UNCHANGED <<phase, scope, provider, query, grant, checks, pool, transfer, facts>>

Menu ==
    /\ phase = "menu" /\ grant' = Live
    /\ phase' = CASE grant' = 0 -> "end"
                  [] grant' = 2 -> "gate"
                  [] OTHER -> IF provider = "keyed" THEN "query" ELSE "destination"
    /\ UNCHANGED <<scope, provider, query, edit, checks, pool, transfer, facts>>

PrepareDestination ==
    /\ phase = "destination" /\ phase' \in {"query","end"}
    /\ UNCHANGED <<policy, checks, pool, transfer, facts>>

CheckQuery ==
    /\ phase = "query" /\ approved' = (Live = 1 /\ query = "clean")
    /\ phase' = IF ~approved' THEN "end" ELSE IF Local THEN "snapshot" ELSE "book"
    /\ UNCHANGED <<policy, booked, rechecked, pool, transfer, facts>>

BookSubmission ==
    /\ phase = "book" /\ phase' = "gate" /\ booked' = TRUE
    /\ UNCHANGED <<policy, approved, rechecked, pool, transfer, facts>>

\* Revision 0 is a singleton fallback without stored rows. 3 denotes absence.
ReadSecrets ==
    /\ phase = "snapshot" /\ phase' = "keys" /\ snapshot' = revision
    /\ UNCHANGED <<policy, checks, revision, key, cooldown, lost, transfer, facts>>

RotatePool ==
    /\ Local /\ revision # 2 /\ phase \in {"snapshot","keys","gate","send","wait","cool"}
    /\ revision' = 2
    /\ UNCHANGED <<phase, policy, checks, snapshot, key, cooldown, lost, transfer, facts>>

\* A concurrent call cools the shared first key at the replacement revision.
NewCooldown ==
    /\ phase \in {"keys","cool"} /\ key # 2 /\ revision = 2 /\ snapshot # 2 /\ cooldown = 3
    /\ cooldown' = 2
    /\ UNCHANGED <<phase, policy, checks, revision, snapshot, key, lost, transfer, facts>>

SelectKeys ==
    /\ phase = "keys" /\ phase' = "gate" /\ key' = 1
    /\ cooldown' = IF cooldown = snapshot THEN cooldown ELSE 3
    /\ lost' = (cooldown = 2 /\ snapshot # 2)
    /\ UNCHANGED <<policy, checks, revision, snapshot, transfer, facts>>

\* Final payload comparison or authorized_transfer. No secret revision argument.
Recheck ==
    /\ phase = "gate"
    /\ rechecked' = (Live = grant /\ (grant = 2 \/ (approved /\ query = "clean")))
    /\ phase' = IF rechecked' THEN "send" ELSE IF booked THEN "withdraw" ELSE "end"
    /\ UNCHANGED <<policy, approved, booked, pool, transfer, facts>>

Withdraw ==
    /\ phase = "withdraw" /\ booked' = FALSE /\ phase' = "end"
    /\ UNCHANGED <<policy, approved, rechecked, pool, transfer, facts>>

Send ==
    /\ phase = "send" /\ phase' = "wait" /\ sent' = grant
    /\ allowedAtSend' = Live /\ sentChecked' = rechecked /\ stale' = (Local /\ snapshot # revision)
    /\ UNCHANGED <<policy, checks, pool, facts>>

ProviderEvent ==
    /\ phase = "wait"
    /\ seen' \in (IF Local THEN {"completed","empty","lost","rejected"} ELSE Events \ {"none"})
    /\ phase' = IF Local /\ seen' = "rejected" THEN "cool"
                ELSE IF grant = 2 /\ seen' \in {"completed","empty"} THEN "progress" ELSE "report"
    /\ UNCHANGED <<policy, checks, pool, transfer, observed, report, charge, persisted>>

\* The cooldown map key excludes revision. The second key is a distinct digest.
RecordCooldown ==
    /\ phase = "cool"
    /\ cooldown' = IF key = 1 THEN snapshot ELSE cooldown
    /\ lost' = (lost \/ (key = 1 /\ cooldown = 2 /\ snapshot # 2))
    /\ phase' = IF key = 1 /\ snapshot # 0 THEN "rotate" ELSE "report"
    /\ UNCHANGED <<policy, checks, revision, snapshot, key, transfer, facts>>

NextKey ==
    /\ phase = "rotate" /\ key' = 2 /\ phase' = "gate"
    /\ UNCHANGED <<policy, checks, revision, snapshot, cooldown, lost, transfer, facts>>

RecordObservation ==
    /\ phase = "progress" /\ phase' = "report" /\ observed' = TRUE
    /\ UNCHANGED <<policy, checks, pool, transfer, seen, report, charge, persisted>>

Classify ==
    /\ phase = "report" /\ phase' = "persist"
    /\ report' = CASE seen = "completed" -> "completed"
                   [] seen = "empty" -> "no_sources"
                   [] seen = "unused" -> IF grant = 2 THEN "unused" ELSE "failed"
                   [] seen = "rejected" -> "failed"
                   [] OTHER -> "unknown"
    /\ charge' = (report' \in {"completed","no_sources","unknown"})
    /\ UNCHANGED <<policy, checks, pool, transfer, seen, observed, persisted>>

Persist ==
    /\ phase = "persist" /\ phase' = "end" /\ persisted' = TRUE
    /\ UNCHANGED <<policy, checks, pool, transfer, seen, observed, report, charge>>

Done == phase = "end" /\ UNCHANGED vars

Next ==
    \/ EditPolicy
    \/ Menu
    \/ PrepareDestination
    \/ CheckQuery
    \/ BookSubmission
    \/ ReadSecrets
    \/ RotatePool
    \/ NewCooldown
    \/ SelectKeys
    \/ Recheck
    \/ Withdraw
    \/ Send
    \/ ProviderEvent
    \/ RecordCooldown
    \/ NextKey
    \/ RecordObservation
    \/ Classify
    \/ Persist
    \/ Done

Spec == Init /\ [][Next]_vars
======================================================
