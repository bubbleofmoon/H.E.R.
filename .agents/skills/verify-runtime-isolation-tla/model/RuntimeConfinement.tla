-------------------- MODULE RuntimeConfinement --------------------
(*
 * Sync commit: 623923d6
 * HER runtime selection and path use
 *)
EXTENDS Naturals

\* 0 is external, 1 is installed. Alias spellings have canonical identity 1.
VARIABLES imageKind, spelling, op, phase, root, entries, changed, index,
          admitted, opened, used
vars == <<imageKind, spelling, op, phase, root, entries, changed, index,
          admitted, opened, used>>
Selected == IF spelling = "external" THEN 0 ELSE 1
Elsewhere == 1 - root
Redirect == entries[1] = "link" \/ entries[2] = "link"
Location == IF Redirect /\ changed # "same" THEN Elsewhere ELSE root
Access == IF entries[3] = "link" THEN Elsewhere ELSE Location
Regular == entries[3] = "file"
Parents == \A i \in 1..2 : entries[i] \in {"dir","link"}
Plain == Parents /\ ~Redirect /\ (Regular \/ (op = "write" /\ entries[3] = "missing"))
Allowed(r) == imageKind = "release" \/ r = 0
Kinds == {"dir","file","link","missing"}
End == {"blocked","complete"}
TypeOK ==
    /\ imageKind \in {"dev","release"}
    /\ spelling \in {"external","alias","installed"}
    /\ op \in {"read","protectedRead","write","delete","backup"}
    /\ phase \in End \cup {"select","metadata","canonical","confirm","validate",
         "walk","mkdir","verifyDir","preopen","verifyRead","resolve","again","open","use","stage",
         "before","target","rename","post","lexical","local"}
    /\ root \in 0..1 /\ entries \in [1..3 -> Kinds]
    /\ changed \in {"none","other","same"} /\ index \in 1..3 /\ admitted \in BOOLEAN
    /\ opened \in 0..2 /\ used \in 0..2

\* 2 means no object. Include successful directory and temp creation even if commit fails.
SelectedRootOnly == \A r \in {opened,used} \ {2} : r = Selected
CanonicalAgreement == admitted => root = Selected
NoRedirectedAncestor == (op = "write" /\ used # 2) => ~Redirect
DevelopmentIsolation == (admitted /\ imageKind = "dev") => root = 0
ProtectedLayout ==
    /\ (op = "backup" /\ phase = "complete") => spelling = "external"
    /\ (op = "write" /\ Selected = 0) => 1 \notin {opened,used}

Init ==
    /\ imageKind \in {"dev","release"}
    /\ spelling \in {"external","alias","installed"}
    /\ op \in {"read","protectedRead","write","delete","backup"}
    /\ phase = IF op = "backup" THEN "lexical" ELSE "select"
    /\ root = Selected /\ entries \in IF op = "write" THEN {<<"dir","dir","file">>, <<"dir","dir","missing">>,
                       <<"dir","missing","missing">>, <<"missing","missing","missing">>}
                  ELSE {<<"dir","dir","file">>}
    /\ changed = "none" /\ index = 1 /\ admitted = FALSE
    /\ opened = 2 /\ used = 2

Advance(p) ==
    /\ phase' = p
    /\ UNCHANGED <<imageKind,spelling,op,root,entries,changed,index,admitted,opened,used>>

\* install_root.rs:78,94. For backup only, 1 denotes a forbidden subtree.
BackupLexical == phase = "lexical" /\ Advance(IF spelling = "installed" THEN "blocked" ELSE "local")
BackupLocal == phase = "local" /\ Advance(IF Selected = 1 THEN "blocked" ELSE "complete")

\* runtime.rs:415-432. A redirect above the final directory need not change its type.
CheckImage == phase = "select" /\ Advance(IF Allowed(Selected) THEN "metadata" ELSE "blocked")
StatRoot == phase = "metadata" /\ Advance("canonical")
MoveAncestor ==
    /\ phase \in {"metadata","canonical"} /\ changed = "none" /\ spelling = "external"
    /\ changed' = "other"
    /\ UNCHANGED <<imageKind,spelling,op,phase,root,entries,index,admitted,opened,used>>
Canonicalize ==
    /\ phase = "canonical" /\ root' = IF changed = "other" THEN 1 ELSE Selected
    /\ phase' = "confirm"
    /\ UNCHANGED <<imageKind,spelling,op,entries,changed,index,admitted,opened,used>>
RecheckImage ==
    /\ phase = "confirm" /\ admitted' = Allowed(root)
    /\ phase' = IF admitted' THEN "validate" ELSE "blocked"
    /\ UNCHANGED <<imageKind,spelling,op,root,entries,changed,index,opened,used>>

\* A link at a parent can point across roots. "same" below represents
\* a moved original directory reached through a new link to the same object.
ChangeEntry ==
    /\ admitted /\ changed = "none" /\ phase \notin (End \cup {"post"})
    /\ (phase # "use" \/ op # "read")
    /\ (phase # "mkdir" \/ index = 2)
    /\ \E i \in 1..3, k \in Kinds :
        /\ (phase # "mkdir" \/ (i = 1 /\ k = "link"))
        /\ k # entries[i] /\ entries' = [entries EXCEPT ![i] = k]
        /\ changed' \in IF i < 3 /\ k = "link" THEN {"same","other"} ELSE {"other"}
    /\ UNCHANGED <<imageKind,spelling,op,phase,root,index,admitted,opened,used>>

\* runtime.rs:1893,1995-2016. Invalid relative input has no filesystem effect.
Validate == phase = "validate" /\ \E p \in {"walk","blocked"} : Advance(p)
Walk ==
    /\ phase = "walk"
    /\ LET ok == IF index < 3 THEN entries[index] = "dir"
                 ELSE Regular \/ (op = "write" /\ entries[3] = "missing")
       IN /\ phase' = IF ok THEN IF index = 3 THEN "resolve" ELSE "walk"
                      ELSE IF index < 3 /\ entries[index] = "missing" /\ op = "write"
                           THEN "mkdir" ELSE "blocked"
          /\ index' = IF ok /\ index < 3 THEN index + 1 ELSE index
    /\ UNCHANGED <<imageKind,spelling,op,root,entries,changed,admitted,opened,used>>
MakeDir ==
    /\ phase = "mkdir" /\ entries' = [entries EXCEPT ![index] = "dir"]
    /\ opened' = IF index = 2 /\ entries[1] = "link" THEN Location ELSE root
    /\ phase' = "verifyDir"
    /\ UNCHANGED <<imageKind,spelling,op,root,changed,index,admitted,used>>
VerifyDir ==
    /\ phase = "verifyDir"
    /\ phase' = IF entries[index] = "dir" THEN "walk" ELSE "blocked"
    /\ index' = IF entries[index] = "dir" THEN index + 1 ELSE index
    /\ UNCHANGED <<imageKind,spelling,op,root,entries,changed,admitted,opened,used>>
Resolve ==
    /\ phase = "resolve"
    /\ Advance(IF ~Parents \/ (Access # root /\ ~(op = "write" /\ entries[3] = "missing")) THEN "blocked"
               ELSE IF op = "protectedRead" THEN "open" ELSE "again")
ResolveAgain ==
    /\ phase = "again"
    /\ Advance(IF ~Plain THEN "blocked" ELSE IF op = "delete" THEN "use"
               ELSE IF op = "write" THEN "preopen" ELSE "open")
PreOpen == phase = "preopen" /\ Advance(IF Regular \/ entries[3] = "missing" THEN "open" ELSE "blocked")

\* fs::read opens then reads a handle. remove_file uses a name. A sibling
\* create uses the current parent even when the previous check succeeded.
OpenFile ==
    /\ phase = "open"
    /\ LET ok == Parents /\ (IF op = "read" THEN Regular \/ entries[3] = "link"
                            ELSE IF op = "protectedRead" THEN Regular ELSE TRUE)
       IN /\ opened' = IF ok THEN IF op = "read" THEN Access ELSE Location ELSE opened
          /\ phase' = IF ~ok THEN "blocked" ELSE IF op = "write" THEN "stage" ELSE "use"
    /\ UNCHANGED <<imageKind,spelling,op,root,entries,changed,index,admitted,used>>
UseFile ==
    /\ phase = "use"
    /\ used' = IF op # "delete" THEN opened
               ELSE IF Parents /\ (Regular \/ entries[3] = "link") THEN Location ELSE 2
    /\ phase' = IF used' = 2 THEN "blocked" ELSE IF op = "protectedRead" THEN "verifyRead" ELSE "complete"
    /\ UNCHANGED <<imageKind,spelling,op,root,entries,changed,index,admitted,opened>>
VerifyRead == phase = "verifyRead" /\ Advance(IF Plain THEN "complete" ELSE "blocked")
AfterStage == phase = "stage" /\ Advance(IF Plain THEN "before" ELSE "blocked")
BeforeEach == phase = "before" /\ Advance(IF Plain THEN "target" ELSE "blocked")
CheckTarget == phase = "target" /\ Advance(IF Regular \/ entries[3] = "missing" THEN "rename" ELSE "blocked")

\* After a late parent change a sibling can still be present via the alias
\* of the original directory. Otherwise a missing sibling fails the call.
Publish ==
    /\ phase = "rename"
    /\ LET ok == Parents /\ Location = opened /\ entries[3] # "dir"
       IN /\ used' = IF ok THEN Location ELSE 2
          /\ phase' = IF ok THEN "post" ELSE "blocked"
    /\ UNCHANGED <<imageKind,spelling,op,root,entries,changed,index,admitted,opened>>
PostCheck == phase = "post" /\ Advance(IF Redirect THEN "blocked" ELSE "complete")
Done == phase \in End /\ UNCHANGED vars

Next == BackupLexical
     \/ BackupLocal
     \/ CheckImage
     \/ StatRoot
     \/ MoveAncestor
     \/ Canonicalize
     \/ RecheckImage
     \/ ChangeEntry
     \/ Validate
     \/ Walk
     \/ MakeDir
     \/ VerifyDir
     \/ Resolve
     \/ ResolveAgain
     \/ PreOpen
     \/ OpenFile
     \/ UseFile
     \/ VerifyRead
     \/ AfterStage
     \/ BeforeEach
     \/ CheckTarget
     \/ Publish
     \/ PostCheck
     \/ Done

Spec == Init /\ [][Next]_vars
============================================================
