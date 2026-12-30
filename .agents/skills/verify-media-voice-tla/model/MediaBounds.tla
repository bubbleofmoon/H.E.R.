---- MODULE MediaBounds ----
(* Sync commit: 799517c8
 * HER media extents, timing and decoded output
 *)
EXTENDS Naturals, Sequences, FiniteSets

VARIABLES input, phase, stopped, readBytes, used, pts, checked, clockOK, count, pcm, complete,
              exposed, allFrames, retained, allPcm
vars == <<input, phase, stopped, readBytes, used, pts, checked, clockOK, count, pcm, complete,
              exposed, allFrames, retained, allPcm>>

\* Independent partitions. ISO has one mdat [0,4), two declared samples.
Movies == { [kind |-> "iso", off |-> o, size |-> n, times |-> t,
             ticks |-> d, whole |-> ok] :
            o \in 1..3, n \in 0..2, t \in {<<0,1>>, <<1,0>>, <<0,0>>, <<0,2>>},
            d \in 2..3, ok \in BOOLEAN }
Images == { [kind |-> "image", bytes |-> b, width |-> w, height |-> h,
             frames |-> f, intact |-> ok] :
            b \in 3..5, w \in {1,2,4}, h \in 1..2, f \in 2..4, ok \in BOOLEAN }
Audio == { [kind |-> "silk", packet |-> p, tail |-> t, samples |-> s] :
           p \in 0..3, t \in {"end","short","extra"}, s \in 1..3 }
Inputs == Movies \cup Images \cup Audio
Min(a,b) == IF a < b THEN a ELSE b
\* Scaled preflight prefix, sampling only endpoints when it has three frames.
Plan == Min(input.frames, Min(3, 8 \div (input.width * input.height)))

Init ==
    /\ input \in Inputs
    /\ phase = "start" /\ stopped = FALSE
    /\ readBytes = 0
    /\ used = {}
    /\ pts = <<>>
    /\ checked = FALSE
    /\ clockOK = FALSE
    /\ count = 0 /\ allFrames = {} /\ retained = {} /\ allPcm = 0
    /\ pcm = 0
    /\ complete = FALSE
    /\ exposed = FALSE

\* read_image_stream takes at most limit + 1. Interrupt between reads.
ReadChunk ==
    /\ phase \in {"start","reading"} /\ input.kind = "image" /\ ~stopped
    /\ readBytes < input.bytes
    /\ readBytes' = Min(input.bytes, readBytes + 2)
    /\ phase' = "reading"
    /\ UNCHANGED <<input, stopped, used, pts, checked, clockOK, count, pcm, complete, exposed, allFrames,
              retained, allPcm>>

EndStream ==
    /\ phase = "reading" /\ readBytes = input.bytes /\ ~stopped
    /\ phase' = IF readBytes <= 4 THEN "header" ELSE "reject"
    /\ UNCHANGED <<input, stopped, readBytes, used, pts, checked, clockOK, count, pcm, complete, exposed,
              allFrames, retained, allPcm>>

\* normalize_inner preflight. Scaled working set includes two buffers.
Preflight ==
    /\ phase = "header" /\ ~stopped
    /\ LET area == input.width * input.height
       IN checked' = (area <= 4 /\ 2 * area <= 8)
    /\ phase' = IF checked' THEN "frames" ELSE "reject"
    /\ UNCHANGED <<input, stopped, readBytes, used, pts, clockOK, count, pcm, complete, exposed,
              allFrames, retained, allPcm>>

\* sample_frames accepts a planned prefix only after every planned decode.
SampleFrames ==
    /\ phase = "frames" /\ ~stopped
    /\ count' = IF input.intact THEN Plan ELSE Plan - 1
    /\ allFrames' = 1..count'
    /\ retained' = allFrames' \cap {1,Plan}
    /\ complete' = (count' = Plan)
    /\ phase' = IF complete' THEN "ready" ELSE "reject"
    /\ UNCHANGED <<input, stopped, readBytes, used, pts, checked, clockOK, pcm, exposed,
              allPcm>>

\* iso::samples, including checked end, unused byte mask and picture check.
Samples ==
    /\ phase = "start" /\ input.kind = "iso" /\ ~stopped
    /\ LET last == input.off + input.size
           second == input.off..(last - 1)
       IN /\ checked' = (last <= 4 /\ input.size > 0 /\ input.whole
                          /\ second \cap {0,1} = {})
          /\ used' = IF checked' THEN {0,1} \cup second ELSE {}
    /\ phase' = IF checked' THEN "timing" ELSE "reject"
    /\ UNCHANGED <<input, stopped, readBytes, pts, clockOK, count, pcm, complete, exposed, allFrames,
              retained, allPcm>>

\* verify_timing with two one-tick runs, zero origin and possible reordering.
Timing ==
    /\ phase = "timing" /\ ~stopped
    /\ pts' = input.times
    /\ clockOK' = (pts' \in {<<0,1>>, <<1,0>>} /\ input.ticks = 2)
    /\ complete' = clockOK'
    /\ phase' = IF clockOK' THEN "ready" ELSE "reject"
    /\ UNCHANGED <<input, stopped, readBytes, used, checked, count, pcm, exposed, allFrames, retained,
              allPcm>>

\* validate_stream checks all framing before the first decode.
ValidateStream ==
    /\ phase = "start" /\ input.kind = "silk"
    /\ checked' = (input.packet <= 2 /\ input.tail = "end")
    /\ phase' = IF checked' THEN "decode" ELSE "reject"
    /\ UNCHANGED <<input, stopped, readBytes, used, pts, clockOK, count, pcm, complete, exposed,
              allFrames, retained, allPcm>>

\* push_pcm_samples clips the last frame to residual duration.
DecodeFrame ==
    /\ phase = "decode"
    /\ pcm' = pcm + Min(input.samples, 4 - pcm)
    /\ allPcm' = allPcm + input.samples
    /\ count' = count + 1
    /\ complete' = (pcm' >= 4 \/ count' = 2)
    /\ phase' = IF complete' THEN "ready" ELSE "decode"
    /\ UNCHANGED <<input, stopped, readBytes, used, pts, checked, clockOK, exposed, allFrames,
              retained>>

Interrupt ==
    /\ input.kind # "silk" /\ ~stopped /\ phase \notin {"reject","returned"}
    /\ stopped' = TRUE
    /\ UNCHANGED <<input, phase, readBytes, used, pts, checked, clockOK, count, pcm, complete, exposed,
              allFrames, retained, allPcm>>

Abort ==
    /\ stopped /\ phase # "reject"
    /\ phase' = "reject"
    /\ UNCHANGED <<input, stopped, readBytes, used, pts, checked, clockOK, count, pcm, complete, exposed,
              allFrames, retained, allPcm>>

ReturnMedia ==
    /\ phase = "ready" /\ ~stopped
    /\ exposed' = TRUE
    /\ phase' = "returned"
    /\ UNCHANGED <<input, stopped, readBytes, used, pts, checked, clockOK, count, pcm, complete,
              allFrames, retained, allPcm>>

Done == phase \in {"returned","reject"} /\ UNCHANGED vars

TypeOK ==
    /\ input \in Inputs
    /\ phase \in {"start","reading","header","frames","timing","decode",
                  "ready","reject","returned"}
    /\ {stopped, checked, clockOK, complete, exposed} \subseteq BOOLEAN
    /\ readBytes \in 0..5 /\ used \subseteq 0..4
    /\ pts \in {<<>>, <<0,1>>, <<1,0>>, <<0,0>>, <<0,2>>}
    /\ allFrames \subseteq 1..4 /\ retained \subseteq 1..4 /\ allPcm \in 0..6
    /\ count \in 0..4 /\ pcm \in 0..6

BoundedExtents ==
    /\ (input.kind = "iso" /\ checked =>
          used \subseteq 0..3 /\ input.off + input.size <= 4)
    /\ (input.kind = "silk" /\ checked => input.packet <= 2)
    /\ (input.kind = "image" /\ phase \in {"header","frames","ready","returned"}
          => readBytes = input.bytes /\ readBytes <= 4)

CheckedCapacity ==
    /\ readBytes <= 5
    /\ (input.kind = "image" /\ checked =>
          LET area == input.width * input.height
          IN area \in 1..4 /\ area * 2 <= 8 /\ count <= 3 /\ count * area <= 8)

CompleteSamples ==
    /\ (input.kind = "iso" /\ checked =>
          input.whole /\ input.size > 0 /\ Cardinality(used) = 2 + input.size
          /\ used = {0,1} \cup (input.off..(input.off + input.size - 1)))
    /\ (input.kind = "silk" /\ checked => input.tail = "end")
    /\ (input.kind = "image" /\ complete => input.intact /\ count = Plan /\ allFrames = 1..Plan /\ retained = {1,Plan})

ValidPresentationClock ==
    input.kind = "iso" /\ (clockOK \/ exposed) =>
        checked /\ pts = input.times /\ input.ticks = 2
        /\ {pts[1], pts[2]} = 0..1

BoundedDecodedOutput ==
    /\ pcm <= 4
    /\ (input.kind = "silk" => allPcm = count * input.samples /\ pcm = Min(4, allPcm) /\ count <= 2)
    /\ (input.kind = "image" => count <= Plan /\ allFrames = 1..count
          /\ retained \subseteq allFrames /\ Cardinality(retained) <= 2)

CancellationPreservesBounds ==
    exposed => ~stopped /\ complete /\ checked /\ phase = "returned"

Next ==
    \/ ReadChunk
    \/ EndStream
    \/ Preflight
    \/ SampleFrames
    \/ Samples
    \/ Timing
    \/ ValidateStream
    \/ DecodeFrame
    \/ Interrupt
    \/ Abort
    \/ ReturnMedia
    \/ Done

Spec == Init /\ [][Next]_vars
====
