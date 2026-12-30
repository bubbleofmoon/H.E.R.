---------------- MODULE SettingsTransactions ----------------
(*
 * Sync commit: 623923d6
 * settings/store.rs 2965-3028, 4315-4430, 4813-4879. conversation.rs 423-456.
 *)
EXTENDS Naturals, Sequences

CONSTANT Profiles
VARIABLES phase, kind, writer, draft, expected, supplied, value, revision, history, prior, wanted, stale, superseded, target, actor, timingExpected, early
vars == <<phase, kind, writer, draft, expected, supplied, value, revision, history, prior, wanted, stale, superseded, target, actor, timingExpected, early>>

\* Ordinary rows use slot 1. Codes 0 absent, 1 set, 2 JSON null, 3 global default.
Empty == <<0,0,0>>
Initial == IF kind = "timing" THEN <<60,120,5>> ELSE Empty
ResetValue == CASE kind = "route" -> <<2,0,0>>
                [] kind = "global" -> <<3,0,0>>
                [] OTHER -> Empty
Choices == IF kind = "timing"
           THEN {<<91,151,7>>, <<120,180,9>>, <<90,100,3>>, <<60,120,0>>}
           ELSE {<<1,0,0>>, ResetValue}
Valid(t) ==
    LET gap == IF t[1] > t[2] THEN t[1] - t[2] ELSE t[2] - t[1]
    IN gap >= 30 /\ gap <= 1410 /\ t[1] % 30 # t[3] /\ t[2] % 30 # t[3]

Init ==
    /\ kind \in Profiles /\ phase = "start" /\ writer = 1
    /\ early = FALSE /\ timingExpected = Initial
    /\ draft = Initial /\ expected = 0 /\ supplied = FALSE /\ value = Initial
    /\ revision = 0 /\ history = <<>> /\ prior = Initial /\ wanted = Initial
    /\ stale = FALSE /\ superseded = FALSE /\ target = 0 /\ actor = 0

\* Writer 2 either took its snapshot before writer 1 or reads after release.
EarlyRead ==
    /\ phase = "waiting" /\ writer = 1 /\ ~early
    /\ early' = TRUE
    /\ UNCHANGED <<phase, kind, writer, draft, expected, supplied, value, revision, history, prior, wanted, stale, superseded, target, actor, timingExpected>>

Snapshot ==
    /\ phase = "start"
    /\ expected' = IF writer = 2 /\ early THEN 0 ELSE revision
    /\ supplied' \in (IF kind = "timing" THEN {TRUE} ELSE BOOLEAN)
    /\ draft' \in Choices
    /\ phase' = "waiting"
    /\ UNCHANGED <<kind, writer, value, revision, history, prior, wanted, stale, superseded, target, actor, timingExpected, early>>

Busy ==
    /\ phase = "waiting" /\ phase' = "released"
    /\ UNCHANGED <<kind, writer, draft, expected, supplied, value, revision, history, prior, wanted, stale, superseded, target, actor, timingExpected, early>>

\* console_settings.rs 244-247. Expected timing uses effective values.
Acquire ==
    /\ phase = "waiting"
    /\ phase' = IF kind = "timing" /\
                    (~Valid(draft) \/ (expected = 0 /\ value # Initial))
                THEN "released" ELSE "locked"
    /\ UNCHANGED <<kind, writer, draft, expected, supplied, value, revision, history, prior, wanted, stale, superseded, target, actor, timingExpected, early>>

\* console_settings.rs 153-155,286-290 and store.rs 3003-3005,4078-4079 allow
\* omitting expectedRevision on ordinary edits; compare only when supplied.
Compare == kind = "timing" \/ ~supplied \/ expected = revision
Reject ==
    /\ phase = "locked" /\ (~Compare \/ draft = value)
    /\ phase' = "released"
    /\ UNCHANGED <<kind, writer, draft, expected, supplied, value, revision, history, prior, wanted, stale, superseded, target, actor, timingExpected, early>>

\* history projects all changed rows of a batch to one vector, with writer identity.
Edit ==
    /\ phase = "locked" /\ Compare /\ draft # value
    /\ stale' = (kind # "timing" /\ expected # Len(history))
    /\ actor' = writer /\ prior' = value /\ wanted' = draft
    /\ value' = draft
    /\ revision' = Len(history) + 1
    /\ history' = Append(history, <<writer, value, draft>>)
    /\ phase' = "released"
    /\ UNCHANGED <<kind, writer, draft, expected, supplied, superseded, target, timingExpected, early>>

Abort ==
    /\ phase \in {"locked","undo"} /\ phase' = "released"
    /\ UNCHANGED <<kind, writer, draft, expected, supplied, value, revision, history, prior, wanted, stale, superseded, target, actor, timingExpected, early>>

Advance ==
    /\ phase = "released" /\ writer < 3
    /\ writer' = writer + 1
    /\ phase' = IF writer = 1 THEN "start" ELSE "choose"
    /\ UNCHANGED <<kind, draft, expected, supplied, value, revision, history, prior, wanted, stale, superseded, target, actor, timingExpected, early>>

ChooseEntry ==
    /\ phase = "choose"
    /\ target' \in 1..(Len(history) + 1)
    /\ timingExpected' \in (IF kind = "timing" THEN {Initial,value} ELSE {Initial})
    /\ phase' = "undo"
    /\ UNCHANGED <<kind, writer, draft, expected, supplied, value, revision, history, prior, wanted, stale, superseded, actor, early>>

\* Schedule undo addresses only the digest key, with an optional stale triple.
Restore == IF kind = "timing"
           THEN <<history[target][2][1],value[2],value[3]>>
           ELSE history[target][2]
Latest == target = Len(history)
CanUndo ==
    /\ target <= Len(history)
    /\ Latest
    /\ (IF kind = "timing" THEN timingExpected = value /\ history[target][3][1] = value[1] /\ Valid(Restore)
        ELSE history[target][3] = value)

RefuseUndo ==
    /\ phase = "undo" /\ ~CanUndo
    /\ phase' = "released"
    /\ UNCHANGED <<kind, writer, draft, expected, supplied, value, revision, history, prior, wanted, stale, superseded, target, actor, timingExpected, early>>

Undo ==
    /\ phase = "undo" /\ CanUndo
    /\ superseded' = (target # Len(history))
    /\ actor' = writer /\ prior' = value /\ wanted' = Restore
    /\ value' = Restore
    /\ revision' = revision + 1
    /\ history' = Append(history, <<writer, value, Restore>>)
    /\ phase' = "released"
    /\ UNCHANGED <<kind, writer, draft, expected, supplied, stale, target, timingExpected, early>>

Done == phase = "released" /\ writer = 3 /\ UNCHANGED vars

Vector(t) == DOMAIN t = 1..3 /\ \A j \in 1..3 : t[j] \in 0..180
TypeOK ==
    /\ phase \in {"start","waiting","locked","released","choose","undo"}
    /\ kind \in {"global","switch","route","timing"} /\ writer \in 1..3 /\ actor \in 0..3
    /\ expected \in 0..1 /\ supplied \in BOOLEAN /\ revision \in 0..3 /\ target \in 0..3
    /\ stale \in BOOLEAN /\ superseded \in BOOLEAN
    /\ early \in BOOLEAN /\ Vector(timingExpected)
    /\ Vector(draft) /\ Vector(value) /\ Vector(prior) /\ Vector(wanted)
    /\ Len(history) <= 3
    /\ \A i \in 1..Len(history) :
        history[i][1] \in 1..3 /\ Vector(history[i][2]) /\ Vector(history[i][3])

CompareInsideCommit == ~stale
NoRevisionABA == revision = Len(history)
AtomicTimingTriple == kind = "timing" => (Valid(value) /\ value = wanted)
AuditMatchesValue ==
    IF history = <<>> THEN value = Initial
    ELSE LET last == history[Len(history)]
         IN last[2] = prior /\ last[3] = value /\
            last[1] = actor
ScopedOverrideIntegrity ==
    kind \in {"route","switch"} => (value = wanted /\ (value = Empty \/ value \in Choices))
UndoRejectsSupersession == ~superseded

Next ==
    \/ EarlyRead
    \/ Snapshot
    \/ Busy
    \/ Acquire
    \/ Reject
    \/ Edit
    \/ Abort
    \/ Advance
    \/ ChooseEntry
    \/ RefuseUndo
    \/ Undo
    \/ Done

Spec == Init /\ [][Next]_vars
====
