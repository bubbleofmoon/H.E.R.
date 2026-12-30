---- MODULE SharedExtractionSettlement ----
(*
 * Sync commit: 99c66fd0
 * Shared extraction, reservation and settlement
 *)
EXTENDS Naturals, FiniteSets, Sequences

VARIABLES submitted, lost, reserved, phase, mode, scheduled, owner, expired, joint, prep, digest, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed
vars == <<submitted, lost, reserved, phase, mode, scheduled, owner, expired, joint, prep, digest, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

Modes == {"shared","scheduled","disabled","exclusive","custom","disjoint"}
Budget == 2
\* Input and output each cost one symbolic unit in each independent book.
Fits == cap >= Budget
Eligible == mode = "shared" \/ (mode = "scheduled" /\ scheduled)
States == {"none","held","unknown","measured"}

Init ==
  /\ submitted = FALSE /\ lost = FALSE /\ reserved = FALSE
  /\ phase = "claim" /\ mode \in Modes /\ scheduled \in BOOLEAN
  /\ owner = 0 /\ expired = FALSE /\ joint = FALSE
  /\ prep = "none" /\ digest = "none" /\ sends = 0 /\ cap \in 1..2
  /\ proof = FALSE /\ released = FALSE /\ measured = FALSE /\ summary = FALSE /\ memory = FALSE
  /\ candidate = FALSE /\ pending = FALSE /\ published = FALSE /\ committed = FALSE /\ acked = FALSE /\ crashed = FALSE

Claim ==
  /\ phase = "claim" /\ owner' = IF scheduled THEN 2 ELSE 1
  /\ phase' = "plan"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, expired, joint, prep, digest, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

Plan ==
  /\ phase = "plan" /\ joint' = Eligible
  /\ phase' = IF joint' THEN "reserve" ELSE "done"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, prep, digest, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

ReservePrep ==
  /\ phase = "reserve"
  /\ prep' = IF Fits THEN "held" ELSE "none"
  /\ phase' = IF Fits THEN "second" ELSE "done"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, digest, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

ReserveDigest ==
  /\ phase = "second" /\ digest' \in {"held","none"}
  /\ phase' = IF digest' = "held" THEN "submit" ELSE "unsent"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, prep, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

Submit ==
  /\ phase = "submit" /\ ~expired /\ ~submitted /\ submitted' = TRUE /\ phase' = "stamped"
  /\ UNCHANGED <<lost, reserved, mode, scheduled, owner, expired, joint, prep, digest, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

Send ==
  /\ phase = "stamped" /\ submitted /\ sends = 0 /\ sends' = sends + 1
  /\ reserved' = (prep = "held" /\ digest = "held" /\ Fits)
  /\ phase' = "response"
  /\ UNCHANGED <<submitted, lost, mode, scheduled, owner, expired, joint, prep, digest, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

Unsent ==
  /\ phase \in {"submit","stamped","unsent"} /\ proof' = TRUE
  /\ phase' = "release"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, prep, digest, sends, cap, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

ReleaseDigest ==
  /\ phase = "release" /\ proof /\ digest' = "none"
  /\ released' = TRUE /\ phase' = "withdraw"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, prep, sends, cap, proof, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

Withdraw ==
  /\ phase = "withdraw" /\ prep' = "none" /\ phase' = "done"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, digest, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

Expire ==
  /\ phase \in {"submit","stamped","response","summary","memory","publish","settle","commit","ack"}
  /\ ~expired /\ expired' = TRUE
  /\ UNCHANGED <<submitted, lost, reserved, phase, mode, scheduled, owner, joint, prep, digest, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

SettlePrep ==
  /\ phase \in {"response","duplicate"} /\ measured' \in BOOLEAN
  /\ prep' = IF measured' THEN "measured" ELSE "unknown"
  /\ phase' = "summary"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, digest, sends, cap, proof, released, summary, memory, candidate, pending, published, committed, acked, crashed>>

VerifySummary ==
  /\ phase = "summary" /\ summary' \in BOOLEAN /\ phase' = "memory"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, prep, digest, sends, cap, proof, released, measured, memory, candidate, pending, published, committed, acked, crashed>>

VerifyMemory ==
  /\ phase = "memory" /\ memory' \in BOOLEAN /\ phase' = "publish"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, prep, digest, sends, cap, proof, released, measured, summary, candidate, pending, published, committed, acked, crashed>>

Publish ==
  /\ phase = "publish" /\ ~expired /\ (summary \/ memory)
  /\ candidate' = summary /\ pending' = memory /\ published' = TRUE
  /\ phase' = "settle"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, prep, digest, sends, cap, proof, released, measured, summary, memory, committed, acked, crashed>>

Reject ==
  /\ phase = "publish" /\ (expired \/ (~summary /\ ~memory))
  /\ phase' = "settle"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, prep, digest, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

Crash ==
  /\ phase \in {"response","settle","commit","ack"} /\ ~crashed
  /\ crashed' = TRUE /\ phase' = IF pending THEN "reclaim" ELSE "done"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, prep, digest, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked>>

Reclaim ==
  /\ phase = "reclaim" /\ owner' = 3 - owner /\ expired' = FALSE
  /\ phase' = "settle"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, joint, prep, digest, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

SettleDigest ==
  /\ phase = "settle"
  /\ digest' = IF measured THEN "measured" ELSE digest
  /\ phase' = IF pending THEN "commit" ELSE "done"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, prep, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

Commit ==
  /\ phase = "commit" /\ ~lost /\ pending /\ committed' = TRUE /\ phase' = "ack"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, prep, digest, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, acked, crashed>>

Invalidate ==
  /\ phase = "commit" /\ ~committed /\ pending /\ lost
  /\ acked' = TRUE /\ pending' = FALSE /\ phase' = "done"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, prep, digest, sends, cap, proof, released, measured, summary, memory, candidate, published, committed, crashed>>

Acknowledge ==
  /\ phase = "ack" /\ committed /\ pending
  /\ acked' = TRUE /\ pending' = FALSE /\ phase' = "done"
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, prep, digest, sends, cap, proof, released, measured, summary, memory, candidate, published, committed, crashed>>

Repeat ==
  /\ phase = "response" /\ submitted /\ sends = 1
  /\ phase' = "duplicate" /\ sends' = sends
  /\ UNCHANGED <<submitted, lost, reserved, mode, scheduled, owner, expired, joint, prep, digest, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

LoseSource ==
  /\ phase = "commit" /\ ~committed /\ ~lost /\ lost' = TRUE
  /\ UNCHANGED <<submitted, reserved, phase, mode, scheduled, owner, expired, joint, prep, digest, sends, cap, proof, released, measured, summary, memory, candidate, pending, published, committed, acked, crashed>>

Done == (phase = "done") /\ UNCHANGED vars
Next == Claim \/ Plan \/ ReservePrep \/ ReserveDigest \/ Submit \/ Send \/ Unsent \/ ReleaseDigest \/ Withdraw \/ Expire \/ SettlePrep \/ VerifySummary \/ VerifyMemory \/ Publish \/ Reject \/ Crash \/ Reclaim \/ SettleDigest \/ Commit \/ Invalidate \/ Acknowledge \/ Repeat \/ LoseSource \/ Done
Spec == Init /\ [][Next]_vars

TypeOK ==
  /\ {submitted,lost,reserved} \subseteq BOOLEAN
  /\ phase \in {"claim","plan","reserve","second","submit","stamped","response","summary","memory",
                "publish","settle","commit","ack","reclaim","unsent","duplicate","release","withdraw","done"}
  /\ mode \in Modes /\ owner \in 0..2 /\ cap \in 1..2 /\ sends \in 0..2
  /\ {prep,digest} \subseteq States
  /\ {scheduled,expired,joint,proof,released,measured,summary,memory,candidate,
      pending,published,committed,acked,crashed} \subseteq BOOLEAN

OnePhysicalJointAttempt == sends <= 1

ReserveBeforeSubmission == sends > 0 => reserved /\ Fits /\ prep # "none" /\ digest # "none"

ReleaseOnlyProvenUnsent == released => proof /\ sends = 0

IndependentResultValidity ==
  /\ candidate = (published /\ summary)
  /\ (pending \/ acked) = (published /\ memory)
  /\ (committed => memory)

AcknowledgeAfterCommit == (acked => committed) /\ (published /\ memory /\ ~committed => pending)

NoUnapprovedSharing == joint => mode = "shared"
====
