---------------- MODULE ConsoleAuthorityRotation ----------------
(*
 * Sync commit: 623923d6
 * console_auth.rs 443-595, 652-790. restore.rs 1021-1026, 1242-1250.
 *)
EXTENDS Naturals

VARIABLES phase, path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted
vars == <<phase, path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

\* Token labels 1 and 2. Config 0 selects the file. File 0 denotes loss.
Paths == {"settings","reject","restore","grant","native","url","route"}
Init ==
    /\ path \in Paths
    /\ caller \in (CASE path = "route" -> {"agent","public","browser","machine"}
                     [] path \in {"native","url","grant"} -> {"desktop"}
                     [] OTHER -> {"desktop","machine"})
    /\ fault \in (CASE path = "native" -> {"none","acl","peer"}
                    [] path = "url" -> {"none","destination"}
                    [] path = "grant" -> {"none","peer","issuer","expired"}
                    [] path = "route" -> {"none","host","site","fetch"}
                    [] OTHER -> {"none"})
    /\ prior \in (IF path \in {"settings","reject"} THEN {0,1} ELSE {1})
    /\ proposed \in (CASE path \in {"settings","reject"} -> {0,2}
                       [] path = "restore" -> {0,2}
                       [] OTHER -> {1})
    /\ phase = "start" /\ file = 1 /\ config = prior /\ intent = FALSE
    /\ grants = {1} /\ issuer = 1 /\ browsers = TRUE /\ generation = 1
    /\ interrupted = FALSE
    /\ admitted = FALSE /\ written = FALSE /\ sent = FALSE

Effective == IF config = 0 THEN file ELSE config
GrantLive == 1 \in grants /\ issuer = 1 /\ fault # "expired"
Current == Effective = 1 /\ (caller = "machine" \/ GrantLive)
Admin == caller \in {"browser","machine"}
RequestOK == fault = "none" \/ (caller = "browser" /\ fault = "fetch")

Classify ==
    /\ phase = "start" /\ path = "route"
    /\ admitted' = (Admin /\ RequestOK)
    /\ phase' = IF admitted' THEN "success" ELSE "denied"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, written, sent, interrupted>>

Admit ==
    /\ phase = "start" /\ path \in {"settings","reject","restore"} /\ Current
    /\ admitted' = TRUE
    /\ phase' = IF path = "restore" THEN "restoreIntent" ELSE "revoke"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, written, sent, interrupted>>

\* Credential mutation and social gates remain held across rotation.
RevokeBrowsers ==
    /\ phase = "revoke" /\ browsers' = FALSE /\ phase' = "remove"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, generation, admitted, written, sent, interrupted>>

ClearDesktop ==
    /\ phase = "remove" /\ grants' = {} /\ phase' = "journal"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, issuer, browsers, generation, admitted, written, sent, interrupted>>

PublishIntent ==
    /\ phase = "journal" /\ intent' = TRUE /\ phase' = "token"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

PublishToken ==
    /\ phase = "token" /\ file' = 2 /\ phase' = "config"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, config, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

PublishConfig ==
    /\ phase = "config" /\ config' = proposed /\ phase' = "clear"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

FailConfig ==
    /\ phase = "config" /\ config = prior /\ phase' = "rollback"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

RestoreFile ==
    /\ phase = "rollback" /\ file' = 1 /\ phase' = "clear"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, config, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

ClearIntent ==
    /\ phase = "clear" /\ intent' = FALSE
    /\ phase' = IF interrupted THEN "done" ELSE "check"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

Crash ==
    /\ phase \in {"revoke","remove","journal","token","config","clear","rollback"}
    /\ interrupted' = TRUE
    /\ phase' = IF intent THEN "recover" ELSE "done"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, admitted, written, sent>>

LoseFile ==
    /\ phase = "recover" /\ file # 0 /\ file' = 0
    /\ UNCHANGED <<phase, path, caller, fault, prior, proposed, config, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

Reconcile ==
    /\ phase = "recover"
    /\ phase' = CASE file = 2 /\ config \in {prior,proposed} ->
                         IF config = proposed THEN "clear" ELSE "repair"
                  [] file = 1 /\ config = prior -> "clear"
                  [] OTHER -> "blocked"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

RepairConfig ==
    /\ phase = "repair" /\ config' = proposed /\ phase' = "clear"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

\* Separate full-restore path. Prior holder may present the same bearer again.
BeginRestore ==
    /\ phase = "restoreIntent" /\ phase' = "generation"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

RotateGeneration ==
    /\ phase = "generation" /\ generation' = 2 /\ phase' = "purge"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, admitted, written, sent, interrupted>>

PurgeGrants ==
    /\ phase = "purge" /\ grants' = {} /\ phase' = "restoreFile"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, issuer, browsers, generation, admitted, written, sent, interrupted>>

InstallToken ==
    /\ phase = "restoreFile"
    /\ file' = IF proposed = 0 THEN 1 ELSE 2
    /\ phase' = "restoreConfig"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, config, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

InstallConfig ==
    /\ phase = "restoreConfig" /\ config' = proposed /\ phase' = "outcome"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

FinishRestore ==
    /\ phase = "outcome" /\ phase' = "present"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

PresentAgain ==
    /\ phase = "present"
    /\ admitted' = Current
    /\ phase' = IF admitted' THEN "check" ELSE "denied"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, written, sent, interrupted>>

\* Settings gate rechecks. Rejection dispatch passes just the runtime and ID.
Writer ==
    /\ phase = "check" /\ ~intent /\ admitted
    /\ written' = (path = "reject" \/ Current)
    /\ phase' = IF written' THEN "success" ELSE "denied"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, admitted, sent, interrupted>>

\* Desktop native proof captured under the first gate, then peer check outside it.
Capture ==
    /\ phase = "start" /\ path = "grant"
    /\ phase' = "peer"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

Peer ==
    /\ phase = "peer" /\ phase' = IF fault = "peer" THEN "denied" ELSE "issue"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

ReplaceIssuer ==
    /\ phase = "issue" /\ issuer = 1 /\ fault = "issuer"
    /\ issuer' = 2 /\ grants' = {}
    /\ UNCHANGED <<phase, path, caller, fault, prior, proposed, file, config, intent, browsers, generation, admitted, written, sent, interrupted>>

Issue ==
    /\ phase = "issue"
    /\ grants' = IF issuer = 1 THEN {1,2} ELSE grants
    /\ phase' = IF issuer = 1 THEN "select" ELSE "denied"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, issuer, browsers, generation, admitted, written, sent, interrupted>>

SelectGrant ==
    /\ phase = "select"
    /\ admitted' = GrantLive
    /\ phase' = IF admitted' THEN "success" ELSE "denied"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, written, sent, interrupted>>

ReadPrivate ==
    /\ phase = "start" /\ path = "native"
    /\ phase' = IF fault = "acl" THEN "denied" ELSE "connect"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, admitted, written, sent, interrupted>>

Transmit ==
    /\ (phase = "connect" \/ (phase = "start" /\ path = "url"))
    /\ sent' = (fault \notin {"peer","destination"})
    /\ phase' = IF sent' THEN "success" ELSE "denied"
    /\ UNCHANGED <<path, caller, fault, prior, proposed, file, config, intent, grants, issuer, browsers, generation, admitted, written, interrupted>>

Done == phase \in {"done","success","denied","blocked"} /\ UNCHANGED vars

TypeOK ==
    /\ interrupted \in BOOLEAN
    /\ phase \in {"start","done","connect","success","denied","blocked","revoke","remove","journal","token","config","clear",
                   "rollback","recover","repair","check","restoreIntent","generation","purge","restoreFile",
                   "restoreConfig","outcome","present","peer","issue","select"}
    /\ path \in Paths /\ caller \in {"desktop","machine","browser","agent","public"}
    /\ fault \in {"none","acl","peer","destination","issuer","expired","host","site","fetch"}
    /\ prior \in 0..1 /\ proposed \in 0..2 /\ file \in 0..2 /\ config \in 0..2
    /\ issuer \in 1..2 /\ generation \in 1..2 /\ grants \subseteq {1,2}
    /\ browsers \in BOOLEAN /\ intent \in BOOLEAN /\ admitted \in BOOLEAN /\ written \in BOOLEAN /\ sent \in BOOLEAN

RotationRecoverable ==
    path \in {"settings","reject"} =>
       ((phase = "blocked" => intent) /\
        (~intent => ((file = 1 /\ config = prior) \/ (file = 2 /\ config = proposed))))
GrantIssuerCurrent ==
    /\ (2 \in grants => issuer = 1 /\ fault # "peer")
    /\ (path = "grant" /\ admitted => issuer = 1 /\ fault # "expired" /\ 1 \in grants)
RestoreInvalidatesPriorProofs == (generation = 2 /\ phase \in {"check","success","denied"}) => ~admitted
RouteAuthoritySeparation ==
    (path = "route" /\ admitted) =>
        (caller \in {"machine","browser"} /\ fault \notin {"host","site"} /\ (caller # "machine" \/ fault # "fetch"))
WriterRecheck == written => (Current /\ ~intent)
NoUnverifiedCredentialTransmission == sent => fault = "none"

Next ==
    \/ Classify
    \/ Admit
    \/ RevokeBrowsers
    \/ ClearDesktop
    \/ PublishIntent
    \/ PublishToken
    \/ PublishConfig
    \/ FailConfig
    \/ RestoreFile
    \/ ClearIntent
    \/ Crash
    \/ LoseFile
    \/ Reconcile
    \/ RepairConfig
    \/ BeginRestore
    \/ RotateGeneration
    \/ PurgeGrants
    \/ InstallToken
    \/ InstallConfig
    \/ FinishRestore
    \/ PresentAgain
    \/ Writer
    \/ Capture
    \/ Peer
    \/ ReplaceIssuer
    \/ Issue
    \/ SelectGrant
    \/ ReadPrivate
    \/ Transmit
    \/ Done

Spec == Init /\ [][Next]_vars
====
