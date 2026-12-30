---- MODULE ReleaseInstallTrust ----
(*
 * Sync commit: 623923d6
 * HER install trust and immutable release directories
 *)
EXTENDS Naturals

VARIABLES pc, root, todo, actor, tag, gen, proof, files, slots, peak,
          replaced, decreased, pending, launched
vars == <<pc, root, todo, actor, tag, gen, proof, files, slots, peak,
          replaced, decreased, pending, launched>>

Tags == 2..3
Actors == {"manual","cli"}
Roots == {"current1","current2","pins","recorded","scan","lost","refuse"}
Proofs == {"same","other","badSignature","wrongTag","lostSigner","flatRotation"}
Phases == {"feed","approve","select","claim","lookup","retry","restore",
           "lock","recover","empty","authority","fetch","create","write",
           "recheck","sync","rename","parent","release","poll","fence","end"}
Empty == [generation |-> 0, body |-> 0, count |-> 0, valid |-> FALSE]
Slot == [generation : 0..2, body : 0..2, count : 0..5, valid : BOOLEAN]
Base == CASE root = "pins" -> 0
          [] root \in {"current2","scan"} -> 2
          [] OTHER -> 1

Init ==
    /\ pc = "feed" /\ root \in Roots
    /\ todo = IF root \in {"current1","current2"} THEN Actors ELSE {"cli"}
    /\ actor = "cli" /\ tag = 2 /\ gen = 1 /\ proof = "same"
    /\ files = 0 /\ slots = [i \in Tags |-> Empty] /\ peak = Base
    /\ replaced = FALSE /\ decreased = FALSE
    /\ pending = FALSE /\ launched = FALSE

TypeOK ==
    /\ pc \in Phases /\ root \in Roots /\ todo \subseteq Actors
    /\ actor \in Actors /\ tag \in Tags /\ gen \in 1..2 /\ proof \in Proofs
    /\ files \in 0..5 /\ slots \in [Tags -> Slot] /\ peak \in 0..2
    /\ replaced \in BOOLEAN /\ decreased \in BOOLEAN
    /\ pending \in BOOLEAN /\ launched \in BOOLEAN

Occupied(i) == slots[i].body # 0
AuthenticatedCandidate == \A i \in Tags : Occupied(i) => slots[i].valid
MonotonicTrust == ~decreased /\ (\A i \in Tags : Occupied(i) => slots[i].generation >= Base)
ImmutableInstalledTag == ~replaced
AtomicReleaseVisibility == \A i \in Tags : Occupied(i) => slots[i].count = 5
ApprovalStillCurrent ==
    launched => (slots[2].body = 1 /\ slots[2].generation = Base)

request == <<root, todo, actor, tag>>
content == <<gen, proof>>
disk == <<files, slots, peak, replaced, decreased>>
consent == <<pending, launched>>
data == <<request, content, disk, consent>>
Advance(src, dst) == pc = src /\ pc' = dst /\ UNCHANGED data

\* One successful discovery selects the highest eligible tag in its feed.
\* Manual display is tag 2, payload 1, generation Base. CLI can see a newer feed.
Discover ==
    Advance("feed", CASE root = "refuse" -> "end"
                      [] "manual" \in todo -> "approve"
                      [] OTHER -> "select")
Approve ==
    /\ pc = "approve" /\ pc' = "select" /\ pending' = TRUE
    /\ UNCHANGED <<request, content, disk, launched>>
SelectInstaller ==
    /\ pc = "select" /\ todo # {}
    /\ actor' \in todo /\ todo' = todo \ {actor'}
    /\ tag' \in (IF actor' = "manual" THEN {2}
                 ELSE IF root = "lost" THEN {3} ELSE Tags)
    /\ pc' = IF actor' = "manual" THEN "claim" ELSE "restore"
    /\ UNCHANGED <<root, content, disk, consent>>
Claim == Advance("claim", IF pending THEN "lookup" ELSE "release")
Lookup == Advance("lookup", IF Occupied(tag) THEN "retry" ELSE "restore")
RetryInstalled ==
    Advance("retry", IF slots[tag].valid /\ slots[tag].count = 5
                     THEN "poll" ELSE "release")

\* release.rs 291-313. Each actor runs once, in either gate order.
TakeRestore == Advance("restore", "lock")
TakeInstall == Advance("lock", "recover")
RecoverStage ==
    /\ pc = "recover" /\ pc' = "empty" /\ files' = 0
    /\ UNCHANGED <<request, content, slots, peak, replaced, decreased, consent>>
TargetExists == Occupied(tag)
CheckEmpty == Advance("empty", IF TargetExists THEN "release" ELSE "authority")
ReadAuthority == Advance("authority", "fetch")

\* signed_list re-fetches the bytes. A rotation must retain a transition signer.
\* Lost current is version 2 with verified version 1 fallback.
Valid(p) == p \in {"same","other"} /\ tag > (IF root = "lost" THEN 2 ELSE 1)
FetchList ==
    /\ pc = "fetch"
    /\ gen' \in 1..2
    /\ proof' \in (IF gen' = Base THEN Proofs ELSE Proofs \ {"flatRotation","same"})
    /\ pc' = IF Valid(proof') /\ gen' >= Base THEN "create" ELSE "release"
    /\ UNCHANGED <<request, disk, consent>>
CreateStage == Advance("create", "write")
WriteFile ==
    /\ pc = "write"
    /\ files' = files + 1
    /\ pc' = IF files' = 5 THEN "recheck" ELSE "write"
    /\ UNCHANGED <<request, content, slots, peak, replaced, decreased, consent>>
BadImage == pc = "write" /\ files < 3 /\ Advance("write", "release")
Recheck == Advance("recheck", IF TargetExists THEN "release" ELSE "sync")
SyncStage == Advance("sync", "rename")
Rename ==
    /\ pc = "rename" /\ pc' = "parent"
    /\ slots' = [slots EXCEPT ![tag] =
          [generation |-> gen, body |-> IF proof = "same" THEN 1 ELSE 2,
           count |-> files, valid |-> Valid(proof)]]
    /\ replaced' = (replaced \/ Occupied(tag))
    /\ decreased' = (decreased \/ gen < peak)
    /\ peak' = IF gen > peak THEN gen ELSE peak
    /\ files' = 0
    /\ UNCHANGED <<request, content, consent>>
SyncParent == Advance("parent", IF actor = "manual" THEN "poll" ELSE "release")

\* Process exit releases both handles. Only a crash leaves private staging.
Interrupt ==
    /\ pc \in {"write","recheck","sync","rename","parent"}
    /\ pc' = IF todo = {} THEN "end" ELSE "select"
    /\ UNCHANGED data
ReleaseLocks ==
    /\ pc = "release" /\ pc' = IF todo = {} THEN "end" ELSE "select"
    /\ files' = 0
    /\ UNCHANGED <<request, content, slots, peak, replaced, decreased, consent>>

\* Poll error clears consent. Success keeps the pending tag and feed URL.
Poll ==
    /\ pc = "poll" /\ pc' = "fence" /\ pending' \in {FALSE, pending}
    /\ UNCHANGED <<request, content, disk, launched>>
HandoverFence ==
    /\ pc = "fence" /\ launched' = pending /\ pending' = FALSE
    /\ pc' = IF todo = {} THEN "end" ELSE "select"
    /\ UNCHANGED <<request, content, disk>>
Done == pc = "end" /\ UNCHANGED vars

Next ==
    \/ Discover
    \/ Approve
    \/ SelectInstaller
    \/ Claim
    \/ Lookup
    \/ RetryInstalled
    \/ TakeRestore
    \/ TakeInstall
    \/ RecoverStage
    \/ CheckEmpty
    \/ ReadAuthority
    \/ FetchList
    \/ CreateStage
    \/ WriteFile
    \/ BadImage
    \/ Recheck
    \/ SyncStage
    \/ Rename
    \/ SyncParent
    \/ Interrupt
    \/ ReleaseLocks
    \/ Poll
    \/ HandoverFence
    \/ Done

Spec == Init /\ [][Next]_vars
====
