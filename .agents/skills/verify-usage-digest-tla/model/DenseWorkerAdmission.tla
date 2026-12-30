---- MODULE DenseWorkerAdmission ----
(*
 * Sync commit: 99c66fd0
 * Dense admission and sparse fallback
 *)
EXTENDS Naturals, FiniteSets, Sequences

VARIABLES stage, busy, owners, batch, stop, selected, cache, vector, encoded, ranked, expired, stale, result, hook, later
vars == <<stage, busy, owners, batch, stop, selected, cache, vector, encoded, ranked, expired, stale, result, hook, later>>

Keys == {1,2}
Finished == later /\ owners = {}

Init ==
  /\ stage = "new" /\ busy = FALSE /\ owners = {} /\ batch = FALSE /\ stop = FALSE
  /\ selected \in Keys /\ cache \in Keys /\ vector \in Keys
  /\ encoded = 0 /\ ranked = FALSE /\ expired = FALSE /\ stale = FALSE /\ result = "pending"
  /\ hook = FALSE /\ later = FALSE

Batch ==
  /\ stage = "new" /\ ~stop /\ ~batch /\ ~busy
  /\ busy' = TRUE /\ owners' = {"batch"} /\ batch' = TRUE
  /\ UNCHANGED <<stage, stop, selected, cache, vector, encoded, ranked, expired, stale, result, hook, later>>

Shutdown ==
  /\ ~stop /\ ~Finished /\ stop' = TRUE
  /\ UNCHANGED <<stage, busy, owners, batch, selected, cache, vector, encoded, ranked, expired, stale, result, hook, later>>

DropBatch ==
  /\ "batch" \in owners /\ busy' = FALSE /\ owners' = owners \ {"batch"}
  /\ UNCHANGED <<stage, batch, stop, selected, cache, vector, encoded, ranked, expired, stale, result, hook, later>>

Query ==
  /\ stage = "new" /\ ~busy
  /\ busy' = TRUE /\ owners' = owners \cup {"query"} /\ stage' = "load"
  /\ UNCHANGED <<batch, stop, selected, cache, vector, encoded, ranked, expired, stale, result, hook, later>>

Fallback ==
  /\ stage = "new" /\ stage' = "closed" /\ result' = "sparse"
  /\ UNCHANGED <<busy, owners, batch, stop, selected, cache, vector, encoded, ranked, expired, stale, hook, later>>

Load ==
  /\ stage = "load" /\ ~expired
  /\ cache' = IF cache = selected THEN cache ELSE selected
  /\ encoded' = cache' /\ stage' = "rank"
  /\ UNCHANGED <<busy, owners, batch, stop, selected, vector, ranked, expired, stale, result, hook, later>>

Unavailable ==
  /\ stage \in {"load","rank"} /\ stage' = "reply"
  /\ UNCHANGED <<busy, owners, batch, stop, selected, cache, vector, encoded, ranked, expired, stale, result, hook, later>>

Arm ==
  /\ stage = "rank" /\ ~expired /\ hook' = TRUE /\ stage' = "sql"
  /\ UNCHANGED <<busy, owners, batch, stop, selected, cache, vector, encoded, ranked, expired, stale, result, later>>

Rank ==
  /\ stage = "sql" /\ ranked' = (~expired /\ vector = encoded)
  /\ stage' = "cleanup"
  /\ UNCHANGED <<busy, owners, batch, stop, selected, cache, vector, encoded, expired, stale, result, hook, later>>

Disarm ==
  /\ stage = "cleanup" /\ hook' = FALSE /\ stage' = "reply"
  /\ UNCHANGED <<busy, owners, batch, stop, selected, cache, vector, encoded, ranked, expired, stale, result, later>>

Reply ==
  /\ stage = "reply" /\ stage' = "sent"
  /\ UNCHANGED <<busy, owners, batch, stop, selected, cache, vector, encoded, ranked, expired, stale, result, hook, later>>

Release ==
  /\ stage = "sent" /\ stage' = "closed"
  /\ owners' = owners \ {"query"} /\ busy' = FALSE
  /\ UNCHANGED <<batch, stop, selected, cache, vector, encoded, ranked, expired, stale, result, hook, later>>

Timeout ==
  /\ result = "pending" /\ stage # "new" /\ ~expired /\ expired' = TRUE
  /\ UNCHANGED <<stage, busy, owners, batch, stop, selected, cache, vector, encoded, ranked, stale, result, hook, later>>

Supersede ==
  /\ stage = "closed" /\ result = "pending" /\ ~stale /\ stale' = TRUE
  /\ UNCHANGED <<stage, busy, owners, batch, stop, selected, cache, vector, encoded, ranked, expired, result, hook, later>>

Receive ==
  /\ result = "pending" /\ (expired \/ stage \in {"sent","closed"})
  /\ result' = IF ranked /\ ~expired /\ ~stale THEN "hybrid" ELSE "sparse"
  /\ UNCHANGED <<stage, busy, owners, batch, stop, selected, cache, vector, encoded, ranked, expired, stale, hook, later>>

Reuse ==
  /\ stage = "closed" /\ result # "pending" /\ ~later /\ later' = TRUE
  /\ UNCHANGED <<stage, busy, owners, batch, stop, selected, cache, vector, encoded, ranked, expired, stale, result, hook>>

Done == Finished /\ UNCHANGED vars
Next == Batch \/ Shutdown \/ DropBatch \/ Query \/ Fallback \/ Load \/ Unavailable \/ Arm \/ Rank \/ Disarm \/ Reply \/ Release \/ Timeout \/ Supersede \/ Receive \/ Reuse \/ Done
Spec == Init /\ [][Next]_vars

TypeOK ==
  /\ stage \in {"new","load","rank","sql","cleanup","reply","sent","closed"}
  /\ owners \subseteq {"query","batch"} /\ {selected,cache,vector} \subseteq Keys /\ encoded \in 0..2
  /\ result \in {"pending","hybrid","sparse"}
  /\ {busy,batch,stop,ranked,expired,stale,hook,later} \subseteq BOOLEAN

BoundedWorkerOwnership == Cardinality(owners) <= 1 /\ busy = (owners # {})

ExpiredResultDiscarded == (expired \/ stale) => result # "hybrid"

FingerprintConsistency == (encoded # 0 => encoded = selected) /\ (ranked => vector = selected)

SparseFallbackPreserved == result # "pending" /\ (~ranked \/ stale \/ expired) => result = "sparse"

NoLingeringCancellation == (stage \in {"reply","sent","closed"} \/ later) => ~hook
====
