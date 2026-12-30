------------------------- MODULE UiPolicyEditors -------------------------
(* Sync commit: 799517c8
   One editor workflow per run and a second, independent writer.
   Zero in a wire revision field means the JSON member is absent. *)
EXTENDS Naturals

Secrets == {"single","batch","existing"}
Global == Secrets \cup {"move","pin","clear"}
Scoped == {"route","search","temporary","visual"}
History == {"undoNull","undoInherit"}
Local == Scoped \cup History \cup {"remove"}
Flows == Global \cup Local \cup {"whitelist","rule","audit"}
Stages == {"start","restrict","target","relax","checking","checked","queued",
           "endpoint","destination","credential","posted","acked","refresh",
           "failed","again","force","done"}
Modes == {"named","inherit","null","off","removed"}
VARIABLES flow, phase, issued, confirmed, failedAt, forced,
          wl, env, edit, wire, check, draft, typed, allDropped, shown

\* env.rev is the competing revision of the primary row. For a pending URL
\* this is the URL row. env.keyRev is the independent credential revision.
counts == <<issued, confirmed, failedAt, forced>>
input == <<draft, typed, allDropped>>
vars == <<flow, phase, counts, wl, env, edit, wire, check, input, shown>>
Goal == CASE flow \in {"route","undoNull"} -> "null"
           [] flow \in {"undoInherit","search"} -> "inherit"
           [] flow = "remove" -> "removed"
           [] OTHER -> "off"
Pending == flow \in {"single","batch"}

Init ==
    /\ flow \in Flows /\ phase = "start"
    /\ issued = 0 /\ confirmed = 0 /\ failedAt = 0 /\ forced = FALSE
    /\ wl = [sent |-> {}, ok |-> {}, bad |-> {}, dirty |-> 1..3]
    /\ env = [rev |-> 1, keyRev |-> 1, chainRev |-> 1, endpoint |-> 1, mode |-> "named", admitted |-> TRUE]
    /\ edit \in [scope : (IF flow \in Local THEN 1..2 ELSE {1}),
                 rev : (IF flow \in {"search","temporary","visual","route"} \cup Global
                        THEN 0..1 ELSE {1}),
                 keyRev : (IF flow \in Secrets \cup {"clear"} THEN 0..1 ELSE {1}),
                 plan : (IF Pending THEN {2} ELSE {1})]
    /\ wire = [scope |-> 0, rev |-> 0, endpoint |-> 0, keyRev |-> 0,
               bound |-> 0, mode |-> "named", readMode |-> "named"]
    /\ check = "none"
    /\ draft = (IF flow \in Scoped \cup Secrets \cup {"clear"} THEN 1 ELSE 0)
    /\ typed = FALSE /\ allDropped = {} /\ shown = "named"

\* The environment may race every wait, including after a successful check.
Revise ==
    /\ flow \in Scoped \cup Global \cup History /\ phase # "done"
    /\ env.rev = 1
    /\ env' = [env EXCEPT !.rev = 2]
    /\ UNCHANGED <<flow, phase, counts, wl, edit, wire, check, input, shown>>

ChangeRoutes ==
    /\ flow = "pin" /\ phase # "done" /\ env.chainRev = 1
    /\ env' = [env EXCEPT !.chainRev = 2]
    /\ UNCHANGED <<flow, phase, counts, wl, edit, wire, check, input, shown>>

AssignEndpoint ==
    /\ flow \in Secrets /\ phase # "done" /\ env.endpoint # 3
    /\ env' = [env EXCEPT !.endpoint = 3, !.rev = 2]
    /\ UNCHANGED <<flow, phase, counts, wl, edit, wire, check, input, shown>>

ReviseCredential ==
    /\ flow \in Secrets \cup {"clear"} /\ phase # "done" /\ env.keyRev = 1
    /\ env' = [env EXCEPT !.keyRev = 2]
    /\ UNCHANGED <<flow, phase, counts, wl, edit, wire, check, input, shown>>

RemoveScope ==
    /\ flow \in Scoped \cup History /\ phase # "done" /\ env.admitted
    /\ env' = [env EXCEPT !.admitted = FALSE, !.mode = "removed", !.rev = 2]
    /\ UNCHANGED <<flow, phase, counts, wl, edit, wire, check, input, shown>>

\* Reordering disables the buttons, but does not disable SettingField.
TypeLater ==
    /\ ~typed
    /\ (\/ flow \in {"move","pin"} /\ phase \in {"checking","checked","queued","posted","acked"}
        \/ flow \in Scoped /\ phase \in {"checking","checked","posted"})
    /\ typed' = TRUE /\ draft' = 2
    /\ UNCHANGED <<flow, phase, counts, wl, env, edit, wire, check, allDropped, shown>>

\* The confirmed live spec has one operation per sorted phase. No revision
\* is supplied for these writes. wlSavingRef excludes local changes.
StartWhitelist ==
    /\ flow = "whitelist" /\ phase = "start"
    /\ phase' = "restrict" /\ issued' = issued + 1
    /\ wl' = [wl EXCEPT !.sent = {1}]
    /\ UNCHANGED <<flow, confirmed, failedAt, forced, env, edit, wire, check, input, shown>>

WhitelistReply ==
    /\ phase \in {"restrict","target","relax"}
    /\ LET n == issued
       IN \E ok \in BOOLEAN :
           /\ wl' = [wl EXCEPT !.ok = IF ok THEN @ \cup {n} ELSE @,
                               !.bad = IF ok THEN @ ELSE @ \cup {n},
                               !.sent = IF ok /\ n < 3 THEN @ \cup {n+1} ELSE @]
           /\ confirmed' = IF ok THEN n ELSE confirmed
           /\ issued' = IF n+1 \in wl'.sent THEN n+1 ELSE n
           /\ phase' = IF issued' = n THEN "refresh" ELSE IF n = 1 THEN "target" ELSE "relax"
    /\ UNCHANGED <<flow, failedAt, forced, env, edit, wire, check, input, shown>>

\* Separate read, preflight result and conditional write. Route and visual
\* reject absent revisions. Search and temporary accept two absent tokens.
BeginCheck ==
    /\ phase = "start" /\ flow \in Scoped \cup {"move","pin","single","batch"}
    /\ phase' = IF flow \in {"route","visual"} /\ edit.rev = 0 THEN "done" ELSE "checking"
    /\ UNCHANGED <<flow, counts, wl, env, edit, wire, check, input, shown>>

CheckRow ==
    /\ phase = "checking"
    /\ check' = IF env.admitted /\ env.mode = "named" /\ (edit.rev = 0 \/ edit.rev = env.rev)
                   /\ (~Pending \/ env.endpoint = 1) /\ env.chainRev = 1
                THEN "match" ELSE "stale"
    /\ phase' = IF check' = "match" THEN "checked" ELSE "done"
    /\ UNCHANGED <<flow, counts, wl, env, edit, wire, input, shown>>

\* runWithSettingWriteLock queues a frozen body, not the preceding GET.
QueueGlobal ==
    /\ (\/ phase = "checked" /\ flow \in Global
        \/ phase = "start" /\ flow = "clear")
    /\ phase' = "queued"
    /\ wire' = [wire EXCEPT !.rev = IF flow = "clear" THEN edit.keyRev ELSE edit.rev, !.keyRev = edit.keyRev]
    /\ UNCHANGED <<flow, counts, wl, env, edit, check, input, shown>>

RunKey ==
    /\ phase = "queued"
    /\ phase' = IF Pending THEN "endpoint" ELSE "posted"
    /\ issued' = issued + 1
    /\ UNCHANGED <<flow, confirmed, failedAt, forced, wl, env, edit, wire, check, input, shown>>

EndpointReply ==
    /\ phase = "endpoint"
    /\ LET ok == wire.rev = 0 \/ wire.rev = env.rev
       IN /\ env' = IF ok THEN [env EXCEPT !.endpoint = edit.plan, !.rev = 2] ELSE env
          /\ phase' = IF ok THEN "destination" ELSE "done"
          /\ confirmed' = IF ok THEN issued ELSE confirmed
    /\ UNCHANGED <<flow, issued, failedAt, forced, wl, edit, wire, check, input, shown>>

\* For a pending URL the callback uses its resolved receipt or planned URL.
\* Existing uses the captured active endpoint and can reject a changed view.
QueueSecret ==
    /\ (\/ phase = "destination"
        \/ phase = "start" /\ flow = "existing")
    /\ LET target == IF Pending THEN 2 ELSE env.endpoint
       IN /\ phase' = IF target = edit.plan THEN "credential" ELSE "done"
          /\ wire' = [wire EXCEPT !.endpoint = IF phase' = "credential" THEN target ELSE 0,
                                  !.keyRev = edit.keyRev]
    /\ UNCHANGED <<flow, counts, wl, env, edit, check, input, shown>>

RunSecret ==
    /\ phase = "credential"
    /\ issued' = issued + 1 /\ phase' = "posted"
    /\ UNCHANGED <<flow, confirmed, failedAt, forced, wl, env, edit, wire, check, input, shown>>

PostScoped ==
    /\ flow \in Scoped /\ phase = "checked"
    /\ phase' = "posted" /\ issued' = issued + 1
    /\ wire' = [wire EXCEPT !.scope = edit.scope, !.rev = edit.rev,
                !.mode = CASE flow = "route" -> "null"
                           [] flow = "search" -> "inherit"
                           [] OTHER -> "off"]
    /\ UNCHANGED <<flow, confirmed, failedAt, forced, wl, env, edit, check, input, shown>>

\* Undo carries the audit entry, whose identity includes the scope and old
\* stored value. The remove operation carries the conversation and confirm.
PostAction ==
    /\ flow \in History \cup {"remove","rule","audit"} /\ phase \in {"start","force"}
    /\ phase' = "posted" /\ issued' = issued + 1 /\ forced' = (phase = "force")
    /\ wire' = [wire EXCEPT !.scope = edit.scope, !.mode = Goal]
    /\ UNCHANGED <<flow, confirmed, failedAt, wl, env, edit, check, input, shown>>

RequireForce ==
    /\ flow = "audit" /\ phase = "posted" /\ ~forced
    /\ phase' = "force"
    /\ UNCHANGED <<flow, counts, wl, env, edit, wire, check, input, shown>>

CanApply ==
    CASE flow \in Secrets -> wire.endpoint = env.endpoint /\ (wire.keyRev = 0 \/ wire.keyRev = env.keyRev)
      [] flow = "clear" -> wire.keyRev = 0 \/ wire.keyRev = env.keyRev
      [] flow \in History -> env.rev = 1
      [] flow \in Scoped \cup {"move","pin"} -> env.admitted /\ (wire.rev = 0 \/ wire.rev = env.rev)
      [] OTHER -> TRUE

Apply ==
    /\ phase = "posted"
    /\ phase' = IF CanApply THEN "acked" ELSE "done"
    /\ confirmed' = IF CanApply THEN issued ELSE confirmed
    /\ wire' = IF CanApply /\ flow \in Secrets THEN [wire EXCEPT !.bound = env.endpoint] ELSE wire
    /\ env' = IF CanApply /\ flow \in Local
              THEN [env EXCEPT !.mode = wire.mode, !.admitted = flow # "remove", !.rev = 2]
              ELSE env
    /\ UNCHANGED <<flow, issued, failedAt, forced, wl, edit, check, input, shown>>

\* The pin callback unconditionally clears firstRoute after saveSetting.
Settle ==
    /\ phase = "acked"
    /\ phase' = "refresh"
    /\ draft' = IF flow \in Secrets \cup {"pin","clear"} THEN 0 ELSE draft
    /\ allDropped' = IF draft' = 0 /\ draft # 0 THEN allDropped \cup {draft} ELSE allDropped
    /\ UNCHANGED <<flow, counts, wl, env, edit, wire, check, typed, shown>>

\* An accepted, checked read can retire a matching choice. A different
\* later choice remains dirty. A failed read never claims settlement.
ReadResult ==
    /\ phase \in {"refresh","again"}
    /\ \E ok \in BOOLEAN, matched \in (IF flow = "whitelist" THEN SUBSET wl.bad ELSE {{}}) :
        /\ phase' = IF ~ok /\ phase = "refresh" /\ confirmed > 0 THEN "failed" ELSE "done"
        /\ failedAt' = IF phase' = "failed" THEN issued ELSE failedAt
        /\ wire' = [wire EXCEPT !.readMode = IF ok /\ flow \in Local THEN env.mode ELSE @]
        /\ shown' = IF ok /\ flow \in Local THEN env.mode ELSE shown
        /\ draft' = IF ok /\ flow \in Scoped /\ draft = 1 /\ shown' = wire.mode THEN 0 ELSE draft
        /\ allDropped' = IF draft' = 0 /\ draft # 0 THEN allDropped \cup {draft} ELSE allDropped
        /\ wl' = [wl EXCEPT !.dirty = IF ok THEN @ \ (wl.ok \cup matched) ELSE @ \ wl.ok]
    /\ UNCHANGED <<flow, issued, confirmed, forced, env, edit, check, typed>>

RetryRead ==
    /\ phase = "failed" /\ phase' = "again" /\ issued' = issued
    /\ UNCHANGED <<flow, confirmed, failedAt, forced, wl, env, edit, wire, check, input, shown>>

Done == phase = "done" /\ UNCHANGED vars
Next ==
    \/ Revise \/ ChangeRoutes \/ AssignEndpoint \/ ReviseCredential \/ RemoveScope \/ TypeLater
    \/ StartWhitelist \/ WhitelistReply \/ BeginCheck \/ CheckRow \/ QueueGlobal
    \/ RunKey \/ EndpointReply \/ QueueSecret \/ RunSecret \/ PostScoped
    \/ PostAction \/ RequireForce \/ Apply \/ Settle \/ ReadResult \/ RetryRead \/ Done
Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ flow \in Flows /\ phase \in Stages /\ forced \in BOOLEAN
    /\ issued \in 0..3 /\ confirmed \in 0..3 /\ failedAt \in 0..3
    /\ wl \in [sent : SUBSET (1..3), ok : SUBSET (1..3), bad : SUBSET (1..3), dirty : SUBSET (1..3)]
    /\ env \in [rev : 1..2, keyRev : 1..2, chainRev : 1..2, endpoint : 1..3, mode : Modes, admitted : BOOLEAN]
    /\ edit \in [scope : 1..2, rev : 0..1, keyRev : 0..1, plan : 1..2]
    /\ wire \in [scope : 0..2, rev : 0..1, endpoint : 0..3, keyRev : 0..1, bound : 0..3, mode : Modes, readMode : Modes]
    /\ check \in {"none","match","stale"} /\ draft \in 0..2
    /\ typed \in BOOLEAN /\ allDropped \subseteq 1..2 /\ shown \in Modes
RestrictionBeforeRelaxation ==
    /\ (2 \in wl.sent => 1 \in wl.ok /\ 1 \notin wl.bad)
    /\ (3 \in wl.sent => {1,2} \subseteq wl.ok /\ ({1,2} \cap wl.bad) = {})
    /\ (phase = "relax" => {1,2} \subseteq wl.ok /\ ({1,2} \cap wl.bad) = {})
    /\ wl.bad \subseteq wl.dirty
ReviewedEndpointOnly ==
    /\ (wire.endpoint # 0 => wire.endpoint = edit.plan /\ wire.keyRev = edit.keyRev)
    /\ (wire.bound # 0 => wire.bound = edit.plan)
    /\ (flow = "clear" /\ issued > 0 => wire.rev = edit.keyRev)
    /\ (flow \in Secrets /\ phase \in {"credential","posted"} => wire.endpoint = edit.plan)
OriginalScopedRevision ==
    (flow \in Scoped /\ issued > 0) =>
        (check = "match" /\ wire.scope = edit.scope /\ wire.rev = edit.rev /\ wire.rev # 0)
LaterTypingPreserved ==
    /\ 2 \notin allDropped /\ (typed => draft = 2)
    /\ (1 \in allDropped => draft # 1)
ExplicitInheritance ==
    /\ (flow \in Local /\ issued > 0 => wire.mode = Goal /\ wire.scope = edit.scope)
    /\ (flow \in Local /\ confirmed > 0 /\ env.admitted => env.mode = Goal)
    /\ shown = wire.readMode
    /\ (shown \in {"inherit","null"} => shown = Goal)
    /\ (flow = "route" /\ 1 \in allDropped => shown = "null" /\ draft = 0)
NoMutationReplayOnReadFailure ==
    /\ (failedAt > 0 => issued = failedAt /\ phase \in {"failed","again","done"})
    /\ (phase \in {"failed","again"} => failedAt > 0 /\ confirmed > 0)
=============================================================================
