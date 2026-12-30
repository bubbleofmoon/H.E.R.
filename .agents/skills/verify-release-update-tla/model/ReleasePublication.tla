---- MODULE ReleasePublication ----
(*
 * Sync commit: 623923d6
 * HER release signing and publication
 *)
EXTENDS Naturals

VARIABLES pc, rev, gen, dry, checked, attested, signed, draft, edit,
          receipt, approval, permit, public, uncertain, verified, useOK
vars == <<pc, rev, gen, dry, checked, attested, signed, draft, edit,
          receipt, approval, permit, public, uncertain, verified, useOK>>

Ids == 1..2
Blank == [id |-> 0, target |-> 0, notes |-> 0, image |-> 0, sums |-> 0, sig |-> 0]
Drafts == [id : 0..2, target : 0..2, notes : 0..2, image : 0..2,
           sums : 0..2, sig : 0..2]
Phases == {"source","checks","manifest","attest","stage","hash","sign","verify",
           "rotate","rehearse","create","inspect","save","approve","commit","decision",
           "read","go","download","provenance","policy","refresh","patch",
           "unknown","confirm","use","stop","end"}

Init ==
    /\ pc = "source"
    /\ rev \in Ids /\ gen \in Ids /\ dry \in BOOLEAN
    /\ checked = 0 /\ attested = 0 /\ signed = 0
    /\ draft = Blank /\ edit = "none"
    /\ receipt = Blank /\ approval = Blank
    /\ permit = FALSE /\ public = FALSE /\ uncertain = FALSE
    /\ verified = FALSE /\ useOK = FALSE

TypeOK ==
    /\ pc \in Phases /\ rev \in Ids /\ gen \in Ids /\ dry \in BOOLEAN
    /\ checked \in 0..2 /\ attested \in 0..2 /\ signed \in 0..2
    /\ draft \in Drafts /\ receipt \in Drafts /\ approval \in Drafts
    /\ edit \in {"none","notes","target","removed","replaced","signature","deleted","newId"}
    /\ permit \in BOOLEAN /\ public \in BOOLEAN /\ uncertain \in BOOLEAN
    /\ verified \in BOOLEAN /\ useOK \in BOOLEAN

SourceBinding ==
    public => /\ ~dry /\ checked = rev /\ attested = rev
              /\ draft.target = rev /\ approval.target = rev
              /\ draft.image = rev
CompleteAssetSet ==
    public => /\ draft.image = rev /\ draft.sums = gen
              /\ draft.sig = gen /\ signed = gen
ApprovalBinding == public => (approval = receipt /\ draft = approval)
SeparatePublicationAuthority == public => (permit /\ approval.id # 0)
UncertainPublicationStopsDistribution == useOK => (verified /\ ~uncertain /\ public)

fixed == <<rev, gen, dry>>
build == <<fixed, checked, attested, signed>>
remote == <<draft, edit>>
result == <<public, uncertain, verified, useOK>>
context == <<build, remote, receipt, approval, permit>>

Advance(src, dst) ==
    /\ pc = src /\ pc' = dst
    /\ UNCHANGED <<context, result>>

\* Workflow 73-85,129,166. A failed check ends the invocation.
ValidateSource == Advance("source", IF dry THEN "manifest" ELSE "checks")
CheckMain ==
    /\ pc = "checks"
    /\ checked' \in {0, rev}
    /\ pc' = IF checked' = rev THEN "manifest" ELSE "stop"
    /\ UNCHANGED <<fixed, attested, signed, remote, receipt, approval, permit, result>>
WriteManifest == Advance("manifest", IF dry THEN "stage" ELSE "attest")
Attest ==
    /\ pc = "attest" /\ attested' = rev /\ pc' = "stage"
    /\ UNCHANGED <<fixed, checked, signed, remote, receipt, approval, permit, result>>

\* StageAttempt 316-336. One other generation represents a key rotation.
CheckBuild == Advance("stage", IF dry THEN "stop" ELSE "hash")
BuildSums == Advance("hash", "sign")
Sign ==
    /\ pc = "sign" /\ signed' = gen /\ pc' = "verify"
    /\ UNCHANGED <<fixed, checked, attested, remote, receipt, approval, permit, result>>
VerifyManifest == Advance("verify", "rotate")
CheckRotation ==
    \E verdict \in {"rehearse","stop"} : Advance("rotate", verdict)
Rehearse == Advance("rehearse", "create")
CreateDraft ==
    /\ pc = "create" /\ pc' = "inspect"
    /\ \E id \in Ids :
         draft' = [id |-> id, target |-> rev, notes |-> 1, image |-> rev,
                   sums |-> gen, sig |-> signed]
    /\ UNCHANGED <<build, edit, receipt, approval, permit, result>>

\* A single draft edit. Replacing one image requires two distinct server calls.
EditDraft ==
    /\ draft.id # 0 /\ ~public /\ edit = "none" /\ pc # "stop"
    /\ edit' \in {"notes","target","removed","signature","deleted"}
    /\ draft' = CASE edit' = "notes" -> [draft EXCEPT !.notes = 2]
                   [] edit' = "target" -> [draft EXCEPT !.target = 3 - rev]
                   [] edit' = "removed" -> [draft EXCEPT !.image = 0]
                   [] edit' = "deleted" -> Blank
                   [] OTHER -> [draft EXCEPT !.sig = 0]
    /\ UNCHANGED <<pc, build, receipt, approval, permit, result>>
RecreateDraft ==
    /\ edit = "deleted" /\ ~public /\ pc # "stop" /\ receipt.id # 0
    /\ draft' = [receipt EXCEPT !.id = 3 - receipt.id] /\ edit' = "newId"
    /\ UNCHANGED <<pc, build, receipt, approval, permit, result>>
UploadReplacement ==
    /\ edit = "removed" /\ ~public /\ pc # "stop"
    /\ draft' = [draft EXCEPT !.image = 3 - rev] /\ edit' = "replaced"
    /\ UNCHANGED <<pc, build, receipt, approval, permit, result>>

\* 368-375. Capture the observed identity, not a live reference.
InspectStage ==
    /\ pc = "inspect" /\ receipt' = draft
    /\ pc' = IF draft.target = rev /\ draft.image = rev /\ draft.sig = gen
                /\ draft.notes = 1 THEN "save" ELSE "stop"
    /\ UNCHANGED <<build, remote, approval, permit, result>>
SaveStage == Advance("save", "approve")
Approve ==
    /\ pc = "approve" /\ approval' = receipt /\ pc' = "commit"
    /\ UNCHANGED <<build, remote, receipt, permit, result>>
CommitApproval == Advance("commit", "decision")
RequestPublish ==
    /\ pc = "decision" /\ permit' \in BOOLEAN
    /\ pc' = IF permit' THEN "read" ELSE "stop"
    /\ UNCHANGED <<build, remote, receipt, approval, result>>

\* Invoke-ReleaseCheck 479-535. Equality abstracts exact identity and digest checks.
ReadDraft == Advance("read", IF draft = approval THEN "go" ELSE "stop")
VerifyGoAhead ==
    \E verdict \in {"download","stop"} : Advance("go", verdict)
CheckDownload ==
    Advance("download", IF draft.image = rev /\ draft.sig = gen
                        THEN "provenance" ELSE "stop")
CheckProvenance == Advance("provenance", "policy")
CheckPolicy == Advance("policy", "refresh")
Refresh == Advance("refresh", IF draft = approval THEN "patch" ELSE "stop")

\* 537 addresses the ID only. Lost response can hide either server outcome.
Publish ==
    /\ pc = "patch"
    /\ uncertain' \in (IF draft.id = approval.id THEN BOOLEAN ELSE {TRUE})
    /\ public' \in (IF draft.id # approval.id THEN {FALSE}
                    ELSE IF uncertain' THEN BOOLEAN ELSE {TRUE})
    /\ pc' = IF uncertain' THEN "unknown" ELSE "confirm"
    /\ UNCHANGED <<context, verified, useOK>>
ReadOnlyVerify == Advance("unknown", IF public THEN "confirm" ELSE "stop")
ConfirmPublished ==
    /\ pc = "confirm"
    /\ verified' \in (IF public /\ draft = approval THEN BOOLEAN ELSE {FALSE})
    /\ pc' = IF verified' THEN "use" ELSE "stop"
    /\ uncertain' = ~verified'
    /\ UNCHANGED <<context, public, useOK>>
ReportSuccess ==
    /\ pc = "use" /\ useOK' = TRUE /\ pc' = "end"
    /\ UNCHANGED <<context, public, uncertain, verified>>
Done == pc \in {"stop","end"} /\ UNCHANGED vars

Next ==
    \/ ValidateSource
    \/ CheckMain
    \/ WriteManifest
    \/ Attest
    \/ CheckBuild
    \/ BuildSums
    \/ Sign
    \/ VerifyManifest
    \/ CheckRotation
    \/ Rehearse
    \/ CreateDraft
    \/ EditDraft
    \/ RecreateDraft
    \/ UploadReplacement
    \/ InspectStage
    \/ SaveStage
    \/ Approve
    \/ CommitApproval
    \/ RequestPublish
    \/ ReadDraft
    \/ VerifyGoAhead
    \/ CheckDownload
    \/ CheckProvenance
    \/ CheckPolicy
    \/ Refresh
    \/ Publish
    \/ ReadOnlyVerify
    \/ ConfirmPublished
    \/ ReportSuccess
    \/ Done

Spec == Init /\ [][Next]_vars
====
