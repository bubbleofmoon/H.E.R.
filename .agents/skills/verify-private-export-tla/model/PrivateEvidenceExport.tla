---- MODULE PrivateEvidenceExport ----
(*
 * Sync commit: 799517c8
 * Offline calls. Generations, records and file contents are symbolic.
 * The four entry points share the same private versus public policy.
 *)
EXTENDS Naturals

VARIABLES pc, s, k, t, p
vars == <<pc, s, k, t, p>>

Gen == 1..2
Count == 0..2
Content == {"public", "raw", "stripped", "report"}
MaybeContent == Content \cup {"none"}
Results == {"clean", "hit", "error", "empty"}
Pending == Results \cup {"none"}
\* Exit one with an existing empty report also produces ([], None).
Accepted(r) == r \in {"clean", "empty"}
ExportPC == {"output", "before", "read", "after", "open", "write",
             "rename", "ack", "unlink", "retry"}
SnapshotPC == {"backup", "directory", "digest", "seal", "discard"} \cup ExportPC
KeyPC == {"create", "restrict", "checkWrite", "openKey", "writeKey",
          "checkLoad", "load", "removeKey"}
StripPC == {"records", "strip", "self", "stage", "secret", "report",
            "stageReport", "bodyMove", "reportMove", "rollback", "retryStrip"}
PostPC == {"bodyScan", "field", "argv", "launch"}
PublicPC == {"select", "whole", "blob", "decision"} \cup PostPC

Init ==
    /\ pc \in {"backup", "create", "records", "select"}
    /\ s = [disk |-> 0, side |-> FALSE, digest |-> 0, marker |-> 0,
            first |-> 0, rows |-> 0, last |-> 0, partial |-> 0, written |-> 0,
            final |-> 0, allUsed |-> {}, commits |-> 0, retry |-> FALSE,
            alias |-> FALSE, live |-> TRUE, lost |-> FALSE, interrupted |-> FALSE]
    /\ k = [created |-> FALSE, private |-> FALSE, checkedWrite |-> FALSE,
            saved |-> FALSE, checkedLoad |-> FALSE, loaded |-> FALSE, exposed |-> FALSE]
    /\ t = [n |-> 0, input |-> 0, made |-> 0, checked |-> 0, bad |-> FALSE, staged |-> 0,
            file |-> "none", result |-> "none", scanned |-> "none",
            summary |-> 0, reportReady |-> FALSE, body |-> "none",
            report |-> FALSE, allBodies |-> {}]
    /\ p = [file |-> "none", review |-> "none", result |-> "none",
            fields |-> 0, checked |-> 0, fieldResult |-> "none",
            args |-> 0, sent |-> "none"]

\* snowluma_export.py 159-206. Start after the fresh destination, directory,
\* live sidecar and read-only open checks. Only generation one was backed up.
Backup ==
    /\ pc = "backup"
    /\ s' = [s EXCEPT !.disk = 1]
    /\ pc' = "directory"
    /\ UNCHANGED <<k, t, p>>

CheckDirectory ==
    /\ pc = "directory"
    /\ pc' \in {"digest", "discard"}
    /\ UNCHANGED <<s, k, t, p>>

HashCopy ==
    /\ pc = "digest"
    /\ s' = [s EXCEPT !.digest = s.disk]
    /\ pc' = "seal"
    /\ UNCHANGED <<k, t, p>>

WriteMarker ==
    /\ pc = "seal"
    /\ s' = [s EXCEPT !.marker = s.digest]
    /\ pc' = "output"
    /\ UNCHANGED <<k, t, p>>

DiscardCopy ==
    /\ pc = "discard"
    /\ s' = [s EXCEPT !.disk = 0]
    /\ pc' = "done"
    /\ UNCHANGED <<k, t, p>>

\* Other filesystem operations need no lock held across the two sealed calls.
ReplaceCopy ==
    /\ pc \in SnapshotPC /\ s.disk # 0
    /\ s' = [s EXCEPT !.disk = 3 - s.disk]
    /\ UNCHANGED <<pc, k, t, p>>

ToggleSidecar ==
    /\ pc \in ExportPC
    /\ s' = [s EXCEPT !.side = ~s.side]
    /\ UNCHANGED <<pc, k, t, p>>

\* export 214-240. A retry uses the same paths. The optional filter is absent.
CheckOutput ==
    /\ pc = "output"
    /\ pc' = IF s.final = 0 THEN "before" ELSE "done"
    /\ UNCHANGED <<s, k, t, p>>

Verified == IF s.disk = s.marker /\ ~s.side THEN s.disk ELSE 0

VerifyBefore ==
    /\ pc = "before"
    /\ s' = [s EXCEPT !.first = Verified]
    /\ pc' = IF s'.first = 0 THEN "done" ELSE "read"
    /\ UNCHANGED <<k, t, p>>

ReadRows ==
    /\ pc = "read"
    /\ s' = [s EXCEPT !.rows = s.disk]
    /\ pc' = "after"
    /\ UNCHANGED <<k, t, p>>

VerifyAfter ==
    /\ pc = "after"
    /\ s' = [s EXCEPT !.last = Verified]
    /\ pc' = IF s'.last = 0 THEN "done" ELSE "open"
    /\ UNCHANGED <<k, t, p>>

\* 260-275. The chosen partial pathname can be the live source itself.
\* Capture admission at the first destructive open, including an empty file.
OpenPartial ==
    /\ pc = "open"
    /\ \E clash \in (IF s.retry THEN {s.alias} ELSE BOOLEAN):
        s' = [s EXCEPT !.alias = clash, !.live = (s.live /\ ~clash),
               !.lost = (s.lost \/ clash), !.partial = s.rows, !.written = 0,
               !.allUsed = @ \cup {<<s.first, s.rows, s.last>>}]
    /\ pc' = "write"
    /\ UNCHANGED <<k, t, p>>

WriteRow ==
    /\ pc = "write"
    /\ s' = [s EXCEPT !.written = @ + 1]
    /\ pc' = IF s'.written = 2 THEN "rename" ELSE "write"
    /\ UNCHANGED <<k, t, p>>

CommitExport ==
    /\ pc = "rename"
    /\ s' = [s EXCEPT !.final = s.partial, !.partial = 0,
              !.written = 0, !.commits = @ + 1]
    /\ pc' = "ack"
    /\ UNCHANGED <<k, t, p>>

Acknowledge ==
    /\ pc = "ack"
    /\ pc' = "done"
    /\ UNCHANGED <<s, k, t, p>>

InterruptExport ==
    /\ pc \in {"write", "rename", "ack"}
    /\ s' = [s EXCEPT !.interrupted = TRUE]
    /\ pc' = IF s.retry THEN "done" ELSE "retry"
    /\ UNCHANGED <<k, t, p>>

WriteError ==
    /\ pc \in {"write", "rename"}
    /\ pc' = "unlink"
    /\ UNCHANGED <<s, k, t, p>>

CleanPartial ==
    /\ pc = "unlink"
    /\ s' \in {s, [s EXCEPT !.partial = 0, !.written = 0]}
    /\ pc' = IF s.retry THEN "done" ELSE "retry"
    /\ UNCHANGED <<k, t, p>>

RetryExport ==
    /\ pc = "retry"
    /\ s' = [s EXCEPT !.retry = TRUE, !.first = 0, !.rows = 0, !.last = 0]
    /\ pc' = "output"
    /\ UNCHANGED <<k, t, p>>

\* strip_history.py 415-476. The empty file and its ACL are distinct.
CreateEmpty ==
    /\ pc = "create"
    /\ k' = [k EXCEPT !.created = TRUE]
    /\ pc' = "restrict"
    /\ UNCHANGED <<s, t, p>>

RestrictAccess ==
    /\ pc = "restrict"
    /\ k' = [k EXCEPT !.private = TRUE]
    /\ pc' = "checkWrite"
    /\ UNCHANGED <<s, t, p>>

ChangeAccess ==
    /\ pc \in KeyPC /\ k.created
    /\ k' = [k EXCEPT !.private = ~k.private,
              !.exposed = (k.exposed \/ (k.saved /\ k.private))]
    /\ UNCHANGED <<pc, s, t, p>>

CheckWrite ==
    /\ pc = "checkWrite"
    /\ k' = [k EXCEPT !.checkedWrite = k.private]
    /\ pc' = IF k'.checkedWrite THEN "openKey" ELSE "removeKey"
    /\ UNCHANGED <<s, t, p>>

OpenKey ==
    /\ pc = "openKey"
    /\ pc' = "writeKey"
    /\ UNCHANGED <<s, k, t, p>>

WriteKey ==
    /\ pc = "writeKey"
    /\ k' = [k EXCEPT !.saved = TRUE, !.exposed = (k.exposed \/ ~k.private)]
    /\ pc' = "checkLoad"
    /\ UNCHANGED <<s, t, p>>

RemoveKey ==
    /\ pc = "removeKey"
    /\ k' \in {k, [k EXCEPT !.created = FALSE]}
    /\ pc' = "done"
    /\ UNCHANGED <<s, t, p>>

CheckLoad ==
    /\ pc = "checkLoad"
    /\ k' = [k EXCEPT !.checkedLoad = k.private]
    /\ pc' = IF k'.checkedLoad THEN "load" ELSE "done"
    /\ UNCHANGED <<s, t, p>>

LoadKey ==
    /\ pc = "load"
    /\ k' = [k EXCEPT !.loaded = TRUE]
    /\ pc' = "done"
    /\ UNCHANGED <<s, t, p>>

\* strip 585-645. Enter with a successful key load and free output names.
ReadRecords ==
    /\ pc = "records"
    /\ \E n \in 1..2: t' = [t EXCEPT !.n = n, !.input = n]
    /\ pc' = "strip"
    /\ UNCHANGED <<s, k, p>>

StripOne ==
    /\ pc = "strip"
    /\ t' = [t EXCEPT !.made = @ + 1]
    /\ pc' = IF t'.made = t.n THEN "self" ELSE "strip"
    /\ UNCHANGED <<s, k, p>>

SelfScan ==
    /\ pc = "self"
    /\ \E finding \in BOOLEAN:
        t' = [t EXCEPT !.checked = @ + 1, !.bad = (t.bad \/ finding)]
    /\ pc' = IF t'.checked < t.n THEN "self"
             ELSE IF t'.bad THEN "done" ELSE "stage"
    /\ UNCHANGED <<s, k, p>>

StageRow ==
    /\ pc = "stage"
    /\ t' = [t EXCEPT !.staged = @ + 1, !.file = "stripped"]
    /\ pc' = IF t'.staged = t.n THEN "secret" ELSE "stage"
    /\ UNCHANGED <<s, k, p>>

\* A same-user writer can replace the closed staged file even after scanning.
ReplaceStaged ==
    /\ pc \in {"secret", "report", "stageReport", "bodyMove"}
    /\ t' = [t EXCEPT !.file = IF t.file = "raw" THEN "stripped" ELSE "raw"]
    /\ UNCHANGED <<pc, s, k, p>>

ScanStage ==
    /\ pc = "secret"
    /\ \E r \in Results: t' = [t EXCEPT !.result = r, !.scanned = t.file]
    /\ pc' = IF Accepted(t'.result) THEN "report" ELSE "done"
    /\ UNCHANGED <<s, k, p>>

MakeReport ==
    /\ pc = "report"
    /\ t' = [t EXCEPT !.summary = t.made]
    /\ pc' = "stageReport"
    /\ UNCHANGED <<s, k, p>>

StageReport ==
    /\ pc = "stageReport"
    /\ t' = [t EXCEPT !.reportReady = TRUE]
    /\ pc' = "bodyMove"
    /\ UNCHANGED <<s, k, p>>

MoveBody ==
    /\ pc = "bodyMove"
    /\ t' = [t EXCEPT !.body = t.file, !.file = "none",
              !.allBodies = @ \cup {t.file}]
    /\ pc' = "reportMove"
    /\ UNCHANGED <<s, k, p>>

MoveReport ==
    /\ pc = "reportMove"
    /\ t' = [t EXCEPT !.report = TRUE, !.reportReady = FALSE]
    /\ pc' = "select"
    /\ UNCHANGED <<s, k, p>>

InterruptStrip ==
    /\ pc = "reportMove"
    /\ pc' = "retryStrip"
    /\ UNCHANGED <<s, k, t, p>>

ReportError ==
    /\ pc = "reportMove"
    /\ pc' = "rollback"
    /\ UNCHANGED <<s, k, t, p>>

RollbackBody ==
    /\ pc = "rollback"
    /\ t' \in {t, [t EXCEPT !.body = "none"]}
    /\ pc' = IF t'.body = "none" THEN "done" ELSE "retryStrip"
    /\ UNCHANGED <<s, k, p>>

\* The existing body refuses another strip. A separate caller can still select it.
RetryStrip ==
    /\ pc = "retryStrip" /\ t.body # "none"
    /\ pc' = "select"
    /\ UNCHANGED <<s, k, t, p>>

\* gh-public.py 88-214, 306-324, 340-391. Only public prose has approval.
\* An independent invocation can name a raw file without invoking strip.
Available == IF t.allBodies = {} THEN {"public", "raw"}
             ELSE {"public", t.body} \cup (IF t.report THEN {"report"} ELSE {})

ParsePost ==
    /\ pc = "select"
    \* Exercise metadata combinations on standalone posts and a comment after strip.
    /\ \E f \in Available, n \in (IF t.allBodies = {} THEN Count ELSE {0}):
        p' = [p EXCEPT !.file = f, !.fields = n]
    /\ pc' = "bodyScan"
    /\ UNCHANGED <<s, k, t>>

ReplaceBody ==
    /\ pc \in PostPC
    /\ \E f \in Available \ {p.file}: p' = [p EXCEPT !.file = f]
    /\ UNCHANGED <<pc, s, k, t>>

ScanBody ==
    /\ pc = "bodyScan"
    /\ \E r \in Results: p' = [p EXCEPT !.review = p.file, !.result = r]
    /\ pc' = IF ~Accepted(p'.result) THEN "done"
             ELSE IF p.fields = 0 THEN "argv" ELSE "field"
    /\ UNCHANGED <<s, k, t>>

\* Each accepted field advances the immutable parsed prefix. Keep ambiguity.
ScanField ==
    /\ pc = "field"
    /\ \E r \in Results:
        p' = [p EXCEPT !.checked = IF Accepted(r) THEN @ + 1 ELSE @,
               !.fieldResult = IF r = "clean" /\ @ = "empty" THEN @ ELSE r]
    /\ pc' = IF ~Accepted(p'.fieldResult) THEN "done"
             ELSE IF p'.checked = p.fields THEN "argv" ELSE "field"
    /\ UNCHANGED <<s, k, t>>

BuildArgs ==
    /\ pc = "argv"
    /\ p' = [p EXCEPT !.args = p.fields]
    /\ pc' = "launch"
    /\ UNCHANGED <<s, k, t>>

Dispatch ==
    /\ pc = "launch"
    /\ p' = [p EXCEPT !.sent = p.file]
    /\ pc' = "done"
    /\ UNCHANGED <<s, k, t>>

\* scan-public.py 249-287, 356-380, 454-474. One immutable path and blob.
CollectAdded ==
    /\ pc = "select"
    /\ \E f \in Available: p' = [p EXCEPT !.file = f]
    /\ pc' \in {"whole", "blob", "done"}
    /\ UNCHANGED <<s, k, t>>

CollectWhole ==
    /\ pc = "whole"
    /\ pc' \in {"blob", "done"}
    /\ UNCHANGED <<s, k, t, p>>

ScanBlob ==
    /\ pc = "blob"
    /\ \E r \in Results: p' = [p EXCEPT !.review = p.file, !.result = r]
    /\ pc' = "decision"
    /\ UNCHANGED <<s, k, t>>

DecideBlob ==
    /\ pc = "decision"
    /\ p' = [p EXCEPT !.sent = IF Accepted(p.result) THEN p.file ELSE "none"]
    /\ pc' = "done"
    /\ UNCHANGED <<s, k, t>>

Done == pc = "done" /\ UNCHANGED vars

Next ==
    \/ Backup \/ CheckDirectory \/ HashCopy \/ WriteMarker \/ DiscardCopy
    \/ ReplaceCopy \/ ToggleSidecar \/ CheckOutput \/ VerifyBefore \/ ReadRows
    \/ VerifyAfter \/ OpenPartial \/ WriteRow \/ CommitExport \/ Acknowledge
    \/ InterruptExport \/ WriteError \/ CleanPartial \/ RetryExport
    \/ CreateEmpty \/ RestrictAccess \/ ChangeAccess \/ CheckWrite \/ OpenKey
    \/ WriteKey \/ RemoveKey \/ CheckLoad \/ LoadKey
    \/ ReadRecords \/ StripOne \/ SelfScan \/ StageRow \/ ReplaceStaged
    \/ ScanStage \/ MakeReport \/ StageReport \/ MoveBody \/ MoveReport
    \/ InterruptStrip \/ ReportError \/ RollbackBody \/ RetryStrip
    \/ ParsePost \/ ReplaceBody \/ ScanBody \/ ScanField \/ BuildArgs \/ Dispatch
    \/ CollectAdded \/ CollectWhole \/ ScanBlob \/ DecideBlob \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ pc \in SnapshotPC \cup KeyPC \cup StripPC \cup PublicPC \cup {"done"}
    /\ s \in [disk : Count, side : BOOLEAN, digest : Count, marker : Count,
               first : Count, rows : Count, last : Count, partial : Count,
               written : Count, final : Count, allUsed : SUBSET (Gen \X Gen \X Gen),
               commits : Count, retry : BOOLEAN, alias : BOOLEAN, live : BOOLEAN,
               lost : BOOLEAN, interrupted : BOOLEAN]
    /\ k \in [created : BOOLEAN, private : BOOLEAN, checkedWrite : BOOLEAN,
               saved : BOOLEAN, checkedLoad : BOOLEAN, loaded : BOOLEAN, exposed : BOOLEAN]
    /\ t \in [n : Count, input : Count, made : Count, checked : Count, bad : BOOLEAN, staged : Count,
               file : MaybeContent, result : Pending, scanned : MaybeContent,
               summary : Count, reportReady : BOOLEAN, body : MaybeContent,
               report : BOOLEAN, allBodies : SUBSET Content]
    /\ p \in [file : MaybeContent, review : MaybeContent, result : Pending,
               fields : Count, checked : Count, fieldResult : Pending,
               args : Count, sent : MaybeContent]

VerifiedSnapshotOnly ==
    /\ s.allUsed \subseteq {<<1, 1, 1>>}
    /\ (s.partial # 0 => s.partial = 1)
    /\ (s.final # 0 => s.final = 1)

PrivateKeyHandling ==
    /\ ~k.exposed
    /\ (k.saved => k.created /\ k.checkedWrite /\ k.private)
    /\ (k.loaded => k.saved /\ k.checkedLoad /\ k.private)

FailedRunPreservesSources ==
    (s.interrupted \/ pc = "unlink" \/ s.retry \/ t.bad
     \/ t.result \in {"hit", "error"} \/ p.result \in {"hit", "error"}
     \/ p.fieldResult \in {"hit", "error"}) => (s.live /\ ~s.lost /\ t.input = t.n)

RetryPreservesCommit ==
    /\ s.commits <= 1
    /\ (s.commits = 1 => s.final # 0 /\ s.written = 0 /\ s.partial = 0)
    /\ (s.final # 0 => s.commits = 1 /\ (\E a \in s.allUsed: a[2] = s.final))

StripChecks ==
    /\ t.n > 0 /\ t.made = t.n /\ t.checked = t.n /\ ~t.bad
    /\ t.staged = t.n /\ Accepted(t.result) /\ t.summary = t.n

\* Procedural checks apply to every body move, even a rolled back one.
StripGate ==
    /\ (\A b \in t.allBodies: b \in {"raw", "stripped"} /\ b = t.scanned /\ StripChecks)
    /\ (t.body # "none" => t.body \in t.allBodies /\ t.body = t.scanned /\ StripChecks)
    /\ (t.report => t.body # "none" /\ t.body = t.scanned /\ StripChecks)

PublicScanGate ==
    p.sent # "none" =>
        /\ Accepted(p.result) /\ p.checked = p.fields
        /\ (p.fields > 0 => Accepted(p.fieldResult))

CompleteSanitizationBeforeRelease ==
    p.sent # "none" =>
        /\ p.result = "clean" /\ p.review = p.sent
        /\ p.checked = p.fields
        /\ (p.fields > 0 => p.fieldResult = "clean")
        /\ p.sent # "raw"
        /\ (p.sent \in {"stripped", "report"} =>
              /\ StripChecks /\ t.result = "clean" /\ t.scanned = "stripped"
              /\ t.body = "stripped" /\ t.allBodies = {"stripped"}
              /\ (p.sent = "report" => t.report))

ExactReviewedContent ==
    p.sent # "none" =>
        /\ p.review = p.sent /\ p.args = p.checked /\ p.args = p.fields
        /\ (p.sent = "stripped" => t.scanned = p.sent /\ t.body = p.sent)

NoUnapprovedAudienceChange == p.sent \in {"none", "public"}
====
