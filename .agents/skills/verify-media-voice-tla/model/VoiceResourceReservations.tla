---- MODULE VoiceResourceReservations ----
(* Sync commit: 799517c8
 * HER voice budgets, file identity and temporary WAV lifetime
 *)
EXTENDS Naturals, FiniteSets

VARIABLES pair, pc, bucket, charged, confirmed, chain, guarded, version, admitted, inspected,
              used, synthesized, header, temp, active, swept, dropped, processed, staged, wavOK,
              aged, sent
vars == <<pair, pc, bucket, charged, confirmed, chain, guarded, version, admitted, inspected,
              used, synthesized, header, temp, active, swept, dropped, processed, staged, wavOK,
              aged, sent>>

Callers == 1..2
\* Operator scope spans conversations. Library and TTS share a conversation.
Pairs == {"operators","same","different","mixed","speech","retry"}
Single == pair \in {"speech","retry"}
Operator(i) == pair = "operators" \/ (pair = "mixed" /\ i = 1)
Scope(i) == IF Operator(i) THEN 1 ELSE IF pair = "different" /\ i = 2 THEN 3 ELSE 2
Scopes == 1..3
States == {"start","probe","check","reference","synth","create","verify","inspect",
           "process","retry","ready","locked","pending","sent","paid","drop","end"}
\* One fixed time window, so retain in budget_commit drops no charges.
Spent(s) == {i \in charged : bucket[i] = s}
Busy == {i \in Callers : pc[i] \in {"locked","pending","sent","paid"}}

Init ==
    /\ pair \in Pairs
    /\ pc = [i \in Callers |-> IF Single /\ i = 2 THEN "end"
                              ELSE IF pair = "speech" THEN "check" ELSE "start"]
    /\ bucket = [i \in Callers |-> 0]
    /\ charged = {} /\ confirmed = {} /\ chain = 0 /\ guarded = {}
    /\ version = 1 /\ admitted = [i \in Callers |-> 0] /\ inspected = {}
    /\ used = [i \in Callers |-> 0]
    /\ wavOK = FALSE /\ aged = FALSE /\ sent = {}
    /\ synthesized = FALSE /\ header = "none" /\ temp = FALSE /\ active = FALSE
    /\ swept = {} /\ dropped = FALSE /\ processed = {} /\ staged = {}

\* A replaceable pathname, not an open file handle. No lock across use.
Replace ==
    /\ version = 1 /\ pc[1] # "end"
    /\ version' = 2
    /\ UNCHANGED <<pair, pc, bucket, charged, confirmed, chain, guarded, admitted, inspected, used,
              synthesized, header, temp, active, swept, dropped, processed, staged, wavOK, aged,
              sent>>

Resolve ==
    /\ \E i \in Callers :
          /\ pc[i] \in {"start","reference"}
          /\ admitted' = [admitted EXCEPT ![i] = IF i = 1 THEN version ELSE 2]
          /\ pc' = [pc EXCEPT ![i] = IF pair = "speech" THEN "synth"
                      ELSE IF Operator(i) THEN "probe" ELSE "check"]
    /\ UNCHANGED <<pair, bucket, charged, confirmed, chain, guarded, version, inspected, used,
              synthesized, header, temp, active, swept, dropped, processed, staged, wavOK, aged,
              sent>>

Preview ==
    /\ \E i \in Callers :
          /\ pc[i] = "probe"
          /\ pc' = [pc EXCEPT ![i] = "check"]
    /\ UNCHANGED <<pair, bucket, charged, confirmed, chain, guarded, version, admitted, inspected, used,
              synthesized, header, temp, active, swept, dropped, processed, staged, wavOK, aged,
              sent>>

\* Each check locks the map, but it does not write a reservation.
Check ==
    /\ \E i \in Callers :
          /\ pc[i] = "check"
          /\ bucket' = [bucket EXCEPT ![i] = Scope(i)]
          /\ pc' = [pc EXCEPT ![i] = IF Spent(bucket'[i]) # {} THEN "end"
                     ELSE IF pair = "speech" THEN "reference" ELSE "inspect"]
    /\ UNCHANGED <<pair, charged, confirmed, chain, guarded, version, admitted, inspected, used,
              synthesized, header, temp, active, swept, dropped, processed, staged, wavOK, aged,
              sent>>

\* No Content-Length is mandatory for synthesis. A supplied mismatch fails.
Synthesize ==
    /\ pc[1] = "synth"
    /\ header' \in {"absent","match","mismatch","failed"}
    /\ used' = [used EXCEPT ![1] = version]
    /\ synthesized' = (header' \in {"absent","match"})
    /\ pc' = [pc EXCEPT ![1] = IF synthesized' THEN "create" ELSE "end"]
    /\ UNCHANGED <<pair, bucket, charged, confirmed, chain, guarded, version, admitted, inspected, temp,
              active, swept, dropped, processed, staged, wavOK, aged, sent>>

Create ==
    /\ pc[1] = "create"
    /\ temp' \in BOOLEAN
    /\ active' = temp'
    /\ pc' = [pc EXCEPT ![1] = IF temp' THEN "verify" ELSE "end"]
    /\ UNCHANGED <<pair, bucket, charged, confirmed, chain, guarded, version, admitted, inspected, used,
              synthesized, header, swept, dropped, processed, staged, wavOK, aged,
              sent>>

\* Independent inspection after write_all and flush, before send_voice_core.
VerifyWav ==
    /\ pc[1] = "verify"
    /\ wavOK' \in BOOLEAN
    /\ (wavOK' => temp)
    /\ pc' = [pc EXCEPT ![1] = IF wavOK' THEN "inspect" ELSE "drop"]
    /\ UNCHANGED <<pair, bucket, charged, confirmed, chain, guarded, version, admitted, inspected, used,
              synthesized, header, temp, active, swept, dropped, processed, staged, aged,
              sent>>

Inspect ==
    /\ \E i \in Callers :
          /\ pc[i] = "inspect"
          /\ inspected' = IF pair # "speech" \/ temp THEN inspected \cup {i} ELSE inspected
          /\ pc' = [pc EXCEPT ![i] = IF i \in inspected' THEN "process" ELSE "drop"]
    /\ UNCHANGED <<pair, bucket, charged, confirmed, chain, guarded, version, admitted, used,
              synthesized, header, temp, active, swept, dropped, processed, staged, wavOK, aged,
              sent>>

\* Converted file branch, or original-volume passthrough for a staged WAV.
Process ==
    /\ \E i \in Callers :
          /\ pc[i] = "process"
          /\ used' = IF pair = "speech" THEN used
                     ELSE [used EXCEPT ![i] = IF i = 1 THEN version ELSE 2]
          /\ processed' = IF pair = "retry" THEN processed ELSE processed \cup {i}
          /\ staged' = IF i \in processed' THEN staged \cup {i} ELSE staged
          /\ pc' = [pc EXCEPT ![i] = IF i \in staged' THEN "ready" ELSE "retry"]
    /\ UNCHANGED <<pair, bucket, charged, confirmed, chain, guarded, version, admitted, inspected,
              synthesized, header, temp, active, swept, dropped, wavOK, aged, sent>>

\* Non-WAV first attempt failed but left a nonempty partial file.
\* A zero retry exit replaces result even when the WAV is absent.
RetryWav ==
    /\ pc[1] = "retry"
    /\ \E outcome \in {"error","ok","missing"} :
          /\ processed' = IF outcome = "ok" THEN {1} ELSE {}
          /\ staged' = IF outcome = "error" THEN {} ELSE {1}
          /\ pc' = [pc EXCEPT ![1] = IF 1 \in staged' THEN "ready" ELSE "end"]
    /\ used' = [used EXCEPT ![1] = version]
    /\ UNCHANGED <<pair, bucket, charged, confirmed, chain, guarded, version, admitted, inspected,
              synthesized, header, temp, active, swept, dropped, wavOK, aged, sent>>

Lock ==
    /\ chain = 0
    /\ \E i \in Callers :
          /\ pc[i] = "ready"
          /\ chain' = i
          /\ pc' = [pc EXCEPT ![i] = "locked"]
    /\ UNCHANGED <<pair, bucket, charged, confirmed, guarded, version, admitted, inspected, used,
              synthesized, header, temp, active, swept, dropped, processed, staged, wavOK, aged,
              sent>>

\* Submit under the optional authority guard, then settle separately.
Transmit ==
    /\ chain \in Callers /\ pc[chain] = "locked"
    /\ (pair # "speech" \/ temp)
    /\ guarded' = IF Operator(chain) THEN guarded ELSE guarded \cup {chain}
    /\ sent' = sent \cup {chain}
    /\ pc' = [pc EXCEPT ![chain] = "pending"]
    /\ UNCHANGED <<pair, bucket, charged, confirmed, chain, version, admitted, inspected, used,
              synthesized, header, temp, active, swept, dropped, processed, staged, wavOK,
              aged>>

Confirm ==
    /\ chain \in Callers /\ pc[chain] = "pending"
    /\ confirmed' = confirmed \cup {chain}
    /\ pc' = [pc EXCEPT ![chain] = "sent"]
    /\ UNCHANGED <<pair, bucket, charged, chain, guarded, version, admitted, inspected, used,
              synthesized, header, temp, active, swept, dropped, processed, staged, wavOK, aged,
              sent>>

Commit ==
    /\ chain \in Callers /\ pc[chain] = "sent"
    /\ charged' = charged \cup {chain}
    /\ pc' = [pc EXCEPT ![chain] = "paid"]
    /\ UNCHANGED <<pair, bucket, confirmed, chain, guarded, version, admitted, inspected, used,
              synthesized, header, temp, active, swept, dropped, processed, staged, wavOK, aged,
              sent>>

Unlock ==
    /\ chain \in Callers /\ pc[chain] \in {"locked","pending","paid"}
    /\ pc' = [pc EXCEPT ![chain] = IF pair = "speech" THEN "drop" ELSE "end"]
    /\ chain' = 0
    /\ UNCHANGED <<pair, bucket, charged, confirmed, guarded, version, admitted, inspected, used,
              synthesized, header, temp, active, swept, dropped, processed, staged, wavOK, aged,
              sent>>

Age ==
    /\ temp /\ ~aged
    /\ aged' = TRUE
    /\ UNCHANGED <<pair, pc, bucket, charged, confirmed, chain, guarded, version, admitted, inspected,
              used, synthesized, header, temp, active, swept, dropped, processed, staged, wavOK,
              sent>>

\* Sweep sees regular tts names only. Age alone suffices for a different PID.
Sweep ==
    /\ pair = "speech" /\ temp
    /\ \E candidate \in {"foreignOld","self","unrelated","dead"} :
          /\ candidate \notin swept
          /\ (candidate = "dead" \/ (candidate = "foreignOld" /\ aged))
          /\ swept' = swept \cup {candidate}
          /\ temp' = (temp /\ candidate # "foreignOld")
    /\ UNCHANGED <<pair, pc, bucket, charged, confirmed, chain, guarded, version, admitted, inspected,
              used, synthesized, header, active, dropped, processed, staged, wavOK, aged,
              sent>>

Drop ==
    /\ pc[1] = "drop"
    /\ active' = FALSE /\ dropped' = TRUE
    /\ temp' = FALSE
    /\ pc' = [pc EXCEPT ![1] = "end"]
    /\ UNCHANGED <<pair, bucket, charged, confirmed, chain, guarded, version, admitted, inspected, used,
              synthesized, header, swept, processed, staged, wavOK, aged, sent>>

Done == (\A i \in Callers : pc[i] = "end") /\ UNCHANGED vars

TypeOK ==
    /\ pair \in Pairs /\ pc \in [Callers -> States] /\ bucket \in [Callers -> 0..3]
    /\ {sent, charged, confirmed, guarded, inspected, processed, staged} \subseteq SUBSET Callers
    /\ chain \in 0..2 /\ version \in 1..2
    /\ admitted \in [Callers -> 0..2] /\ used \in [Callers -> 0..2]
    /\ {synthesized, temp, active, dropped, wavOK, aged} \subseteq BOOLEAN
    /\ header \in {"none","absent","match","mismatch","failed"}
    /\ swept \subseteq {"foreignOld","self","unrelated","dead"}

ConcurrentQuotaConservation ==
    /\ \A s \in Scopes :
          /\ Cardinality(Spent(s)) <= 1
          /\ Cardinality({i \in confirmed : Scope(i) = s}) <= 1
    /\ Busy = (IF chain = 0 THEN {} ELSE {chain})

CorrectBudgetScope ==
    /\ charged \subseteq confirmed /\ confirmed \subseteq sent
    /\ \A i \in Callers :
          /\ (bucket[i] # 0 => bucket[i] = Scope(i))
          /\ (i \in confirmed => bucket[i] = Scope(i) /\ (i \in guarded) = (~Operator(i)))
          /\ (pc[i] = "end" /\ i \in confirmed => i \in Spent(Scope(i)))

ValidatedLibrarySource ==
    \A i \in Callers : used[i] # 0 => used[i] = admitted[i]

TemporaryLifetime ==
    /\ (active => temp /\ ~dropped)
    /\ (pair = "speech" /\ pc[1] \in {"verify","inspect","process","ready",
                                       "locked","pending","sent","paid","drop"} => active)
    /\ (dropped => ~active /\ ~temp /\ pc[1] = "end")
    /\ (pair = "speech" /\ pc[1] = "end" /\ 1 \in staged => dropped)

SafeSweeping ==
    swept \subseteq {"dead"}

ProcessingFailureIsTerminalForArtifact ==
    /\ staged \subseteq processed /\ processed \subseteq inspected
    /\ sent \subseteq staged
    /\ (pair = "speech" /\ inspected # {} => wavOK)
    /\ (pair = "speech" /\ (temp \/ active \/ dropped \/ staged # {}) =>
          synthesized /\ header \in {"match","absent"})

Next ==
    \/ Replace
    \/ Resolve
    \/ Preview
    \/ Check
    \/ Synthesize
    \/ Create
    \/ VerifyWav
    \/ Inspect
    \/ Process
    \/ RetryWav
    \/ Lock
    \/ Transmit
    \/ Confirm
    \/ Commit
    \/ Unlock
    \/ Age
    \/ Sweep
    \/ Drop
    \/ Done

Spec == Init /\ [][Next]_vars
====
