---- MODULE CheckpointPreparationAdoption ----
(*
 * Sync commit: 99c66fd0
 * Prepared checkpoints and foreground admission
 *)
EXTENDS Naturals, FiniteSets, Sequences

VARIABLES stage, lease, expired, workers, cancelled, dead, source, prior, policy, candidate, published, raw, verified, approved, missed, full, installed, admitted, validBase, validPolicy
vars == <<stage, lease, expired, workers, cancelled, dead, source, prior, policy, candidate, published, raw, verified, approved, missed, full, installed, admitted, validBase, validPolicy>>

Workers == {1,2}
\* Each worker captured the initial prior, source and binding. The first
\* worker can resume after loss of its lease. Zero means no packet.
Current == prior = 0 /\ source = 0
Live == IF expired THEN 0 ELSE lease

Init ==
  /\ stage = "scan" /\ lease = 0 /\ expired = FALSE /\ workers = {}
  /\ cancelled = FALSE /\ dead = FALSE /\ source = 0 /\ prior = 0 /\ policy = "same"
  /\ candidate = 0 /\ published = {} /\ raw = 0 /\ verified = FALSE
  /\ approved = FALSE /\ missed = FALSE /\ full \in BOOLEAN
  /\ installed = 0 /\ admitted = 0 /\ validBase = FALSE /\ validPolicy = FALSE

Claim ==
  /\ stage = "scan" /\ lease = 0
  /\ lease' = 1 /\ workers' = {1}
  /\ UNCHANGED <<stage, expired, cancelled, dead, source, prior, policy, candidate, published, raw, verified, approved, missed, full, installed, admitted, validBase, validPolicy>>

Expire ==
  /\ stage = "scan" /\ lease = 1 /\ ~expired /\ ~dead
  /\ expired' = TRUE
  /\ UNCHANGED <<stage, lease, workers, cancelled, dead, source, prior, policy, candidate, published, raw, verified, approved, missed, full, installed, admitted, validBase, validPolicy>>

Crash ==
  /\ stage = "scan" /\ lease = 1 /\ ~dead
  /\ dead' = TRUE /\ workers' = workers \ {1}
  /\ UNCHANGED <<stage, lease, expired, cancelled, source, prior, policy, candidate, published, raw, verified, approved, missed, full, installed, admitted, validBase, validPolicy>>

Reclaim ==
  /\ stage = "scan" /\ lease = 1 /\ (dead \/ expired)
  /\ candidate = 0 /\ Current /\ policy = "same"
  /\ lease' = 2 /\ expired' = FALSE /\ workers' = workers \cup {2}
  /\ UNCHANGED <<stage, cancelled, dead, source, prior, policy, candidate, published, raw, verified, approved, missed, full, installed, admitted, validBase, validPolicy>>

Cancel ==
  /\ stage = "scan" /\ lease # 0 /\ ~cancelled
  /\ cancelled' = TRUE
  /\ UNCHANGED <<stage, lease, expired, workers, dead, source, prior, policy, candidate, published, raw, verified, approved, missed, full, installed, admitted, validBase, validPolicy>>

Publish ==
  /\ stage = "scan" /\ ~cancelled /\ Current /\ policy = "same"
  /\ full /\ candidate = 0
  /\ candidate' \in workers /\ candidate' = Live
  /\ published' = published \cup {<<candidate',Live>>}
  /\ UNCHANGED <<stage, lease, expired, workers, cancelled, dead, source, prior, policy, raw, verified, approved, missed, full, installed, admitted, validBase, validPolicy>>

Patch ==
  /\ stage \notin {"done","scan"} /\ source = 0
  /\ source' = 1 /\ candidate' = 0
  /\ UNCHANGED <<stage, lease, expired, workers, cancelled, dead, prior, policy, published, raw, verified, approved, missed, full, installed, admitted, validBase, validPolicy>>

Advance ==
  /\ stage # "done" /\ prior = 0 /\ lease # 0
  /\ prior' = 1
  /\ UNCHANGED <<stage, lease, expired, workers, cancelled, dead, source, policy, candidate, published, raw, verified, approved, missed, full, installed, admitted, validBase, validPolicy>>

Change ==
  /\ stage # "done" /\ policy = "same" /\ lease # 0
  /\ policy' \in {"grant","settings","file"}
  /\ UNCHANGED <<stage, lease, expired, workers, cancelled, dead, source, prior, candidate, published, raw, verified, approved, missed, full, installed, admitted, validBase, validPolicy>>

Inspect ==
  /\ stage = "scan" /\ lease # 0
  /\ raw' = candidate /\ stage' = IF raw' = 0 THEN "admit" ELSE "checksum"
  /\ UNCHANGED <<lease, expired, workers, cancelled, dead, source, prior, policy, candidate, published, verified, approved, missed, full, installed, admitted, validBase, validPolicy>>

Checksum ==
  /\ stage = "checksum" /\ verified' \in BOOLEAN
  /\ stage' = IF verified' THEN "probe" ELSE "admit"
  /\ UNCHANGED <<lease, expired, workers, cancelled, dead, source, prior, policy, candidate, published, raw, approved, missed, full, installed, admitted, validBase, validPolicy>>

Preflight ==
  /\ stage = "probe" /\ approved' = (policy = "same")
  /\ stage' = "admit"
  /\ UNCHANGED <<lease, expired, workers, cancelled, dead, source, prior, policy, candidate, published, raw, verified, missed, full, installed, admitted, validBase, validPolicy>>

Miss ==
  /\ stage = "probe" /\ missed' = TRUE /\ stage' = "admit"
  /\ UNCHANGED <<lease, expired, workers, cancelled, dead, source, prior, policy, candidate, published, raw, verified, approved, full, installed, admitted, validBase, validPolicy>>

Admit ==
  /\ stage = "admit"
  /\ LET consume == raw # 0 /\ candidate = raw /\ verified /\ approved /\ policy = "same"
         usePacket == consume /\ prior = 0 /\ full
     IN /\ installed' = IF usePacket THEN raw ELSE 0
        /\ candidate' = IF consume \/ (raw # 0 /\ ~verified) THEN 0 ELSE candidate
  /\ admitted' = installed'
  /\ validBase' = (Current /\ candidate = raw)
  /\ validPolicy' = (policy = "same" /\ verified)
  /\ stage' = "done"
  /\ UNCHANGED <<lease, expired, workers, cancelled, dead, source, prior, policy, published, raw, verified, approved, missed, full>>

Rollback ==
  /\ stage = "admit" /\ stage' = "done"
  /\ UNCHANGED <<lease, expired, workers, cancelled, dead, source, prior, policy, candidate, published, raw, verified, approved, missed, full, installed, admitted, validBase, validPolicy>>

Done == (stage = "done") /\ UNCHANGED vars
Next == Claim \/ Expire \/ Crash \/ Reclaim \/ Cancel \/ Publish \/ Patch \/ Advance \/ Change \/ Inspect \/ Checksum \/ Preflight \/ Miss \/ Admit \/ Rollback \/ Done
Spec == Init /\ [][Next]_vars

TypeOK ==
  /\ stage \in {"scan","checksum","probe","admit","done"}
  /\ {lease,candidate,raw,installed,admitted} \subseteq 0..2
  /\ workers \subseteq Workers /\ published \subseteq (Workers \X (0..2))
  /\ {prior,source} \subseteq 0..1 /\ policy \in {"same","grant","settings","file"}
  /\ {expired,cancelled,dead,verified,approved,missed,full,validBase,validPolicy} \subseteq BOOLEAN

ExclusivePreparationLease == Cardinality(published) <= 1 /\ \A p \in published : p[1] = p[2]

MatchingReplayBase == installed # 0 => validBase /\ raw = installed

CurrentPolicyAndStore == installed # 0 => validPolicy

NoPartialRound == (installed # 0 \/ published # {}) => full

AtomicAdoption == admitted = installed

MissDoesNotFabricateCoverage == (~approved \/ missed) => installed = 0
====
