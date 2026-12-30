-------------------- MODULE BackupSnapshotPublication --------------------
(*
 * Sync commit: 623923d6
 * her/src/backup.rs. A detailed worker and a competing pre-restore worker.
 * Values in seen are samples, not a lock spanning multiple SQLite copies.
 *)
EXTENDS Naturals

VARIABLES pc, sample, live, seen, peer, dest
vars == <<pc, sample, live, seen, peer, dest>>

Samples == {"full", "pending", "online", "lateLibrary", "lateEvolution",
            "migration", "parallel", "preRestore", "badReceipt"}
Migration == sample = "migration"
Workers == {"start", "dir", "locked", "inventory", "social", "files", "hash",
            "walHash", "walCopy", "walPost", "retry", "copy", "post", "compare", "replica", "online", "history", "epoch",
            "settings", "library", "presence", "evolution", "add", "compareLib",
            "compareEvo", "finish", "verify", "wait", "guard", "link", "create",
            "write", "sync", "discard", "prune", "pin", "release", "abort", "end"}
Peers == {"sweep", "idle", "new", "lock", "snapshot", "pack", "verify", "wait",
          "create", "write", "sync", "pin", "release", "end"}
Old == {"pinned", "oldA", "oldB"}
Init ==
    /\ sample \in Samples
    /\ pc = "start"
    /\ peer = IF sample = "parallel" THEN "sweep" ELSE "end"
    /\ live = [db |-> 0, wal |-> 0, epoch |-> 0, lib |-> 0, evo |-> 0]
    /\ seen = [db |-> 0, copied |-> 0, post |-> 0, wal |-> 0, setOK |-> FALSE,
               finalWal |-> 0, offline |-> FALSE, epoch |-> 0, history |-> 0, pending |-> FALSE,
               lib |-> 0, entry |-> 0, evo |-> 0, verified |-> FALSE,
               guarded |-> FALSE, retry |-> FALSE, lost |-> FALSE]
    /\ dest = [old |-> Old, file |-> "none", other |-> "none",
               peerVerified |-> FALSE, owner |-> "free", pinned |-> FALSE]

Go(a,b) ==
    /\ pc = a /\ pc' = b
    /\ UNCHANGED <<sample, live, seen, peer, dest>>
Take(a,b,s) ==
    /\ pc = a /\ pc' = b /\ seen' = s
    /\ UNCHANGED <<sample, live, peer, dest>>
Put(a,b,t) ==
    /\ pc = a /\ pc' = b /\ dest' = t
    /\ UNCHANGED <<sample, live, seen, peer>>
Change(s) ==
    /\ live' = s
    /\ UNCHANGED <<pc, sample, seen, peer, dest>>

\* Scratch::new 899,906. The other worker may sweep between them.
CreateDir == Go("start", "dir")
LockDir == Go("dir", IF Migration THEN "files" ELSE IF sample = "preRestore" THEN "inventory" ELSE "locked")
ReadEpoch == Take("locked", "inventory", [seen EXCEPT !.epoch = live.epoch])
Inventory == Take("inventory", IF sample = "preRestore" THEN "files" ELSE "social",
                  [seen EXCEPT !.evo = live.evo])
ReadSocial ==
    Take("social", IF sample = "pending" THEN "abort" ELSE "files",
         [seen EXCEPT !.pending = (sample = "pending")])

\* snapshot_memory_database 1517-49. Full snapshots switch to the online
\* protocol for a live WAL. A migration copies even an existing WAL privately.
FileSet ==
    LET online == ~Migration /\ (sample = "online" \/ live.wal = 1)
    IN Take("files", IF online THEN "online" ELSE "hash",
            [seen EXCEPT !.wal = live.wal, !.offline = ~online])
ChangeMain ==
    /\ sample = "full" /\ live.db = 0
    /\ pc \in {"copy", "post"}
    /\ Change([live EXCEPT !.db = 1])
ChangeWal ==
    /\ sample \in {"full", "migration"} /\ live.wal = 0
    /\ pc \in {"hash", "walHash", "copy", "walCopy", "post", "walPost", "compare"}
    /\ Change([live EXCEPT !.wal = 1])
\* Each digest call observes one file. Encode the main/WAL pair as
\* 2*main + WAL. A new WAL on the full path changes the file set instead.
BeforeCopy ==
    Take("hash", IF Migration THEN "walHash" ELSE "copy",
         [seen EXCEPT !.db = 2 * live.db])
HashWal == Take("walHash", "copy", [seen EXCEPT !.db = @ + live.wal])
CopyBytes ==
    Take("copy", IF Migration THEN "walCopy" ELSE IF 2 * live.db = seen.db THEN "post" ELSE "retry",
         [seen EXCEPT !.copied = 2 * live.db])
CopyWal ==
    Take("walCopy", IF seen.copied + live.wal = seen.db THEN "post" ELSE "retry",
         [seen EXCEPT !.copied = @ + live.wal])
AfterCopy ==
    Take("post", IF Migration THEN "walPost" ELSE IF seen.db = 2 * live.db THEN "compare" ELSE "retry",
         [seen EXCEPT !.post = 2 * live.db])
PostWal ==
    Take("walPost", IF seen.post + live.wal = seen.db THEN "compare" ELSE "retry",
         [seen EXCEPT !.post = @ + live.wal])
CheckFiles ==
    LET matches == Migration \/ live.wal = seen.wal
    IN Take("compare", IF matches THEN "replica" ELSE "retry",
            [seen EXCEPT !.setOK = matches, !.finalWal = live.wal])
RetryCopy ==
    Take("retry", IF seen.retry THEN "abort" ELSE "files",
         [seen EXCEPT !.retry = TRUE])
NextDb == IF Migration \/ sample = "preRestore" THEN "finish" ELSE "history"
PrivateSnapshot == Go("replica", NextDb)
OnlineSnapshot == Go("online", NextDb)

\* 1994-2065. Only the observed boundary is compared. Clear epochs are
\* monotonic in this two-generation sample.
ClearHistory ==
    /\ sample = "full" /\ live.epoch = 0 /\ pc \in {"history", "epoch"}
    /\ Change([live EXCEPT !.epoch = 1])
History == Take("history", "epoch", [seen EXCEPT !.history = live.epoch])
CompareEpoch == Go("epoch", IF live.epoch = seen.epoch THEN "settings" ELSE "abort")
Settings == Go("settings", "library")

\* 2077-2097 and 2118-2143. For an absent inventory entry check again
\* after packing. With an existing library compare the actual archived bytes.
PublishLibrary ==
    /\ sample \in {"full", "lateLibrary"} /\ live.lib = 0
    /\ pc \in {"library", "presence", "evolution", "add", "compareLib"}
    /\ Change([live EXCEPT !.lib = 1])
PublishEvolution ==
    /\ sample = "lateEvolution" /\ live.evo = 0
    /\ pc \in {"presence", "add", "compareLib", "compareEvo"}
    /\ Change([live EXCEPT !.evo = 1])
SampleLibrary ==
    Take("library", IF sample = "lateLibrary" /\ live.lib = 1 THEN "abort" ELSE "presence",
         [seen EXCEPT !.lib = live.lib])
Presence ==
    Go("presence", IF live.evo # seen.evo THEN "abort"
                   ELSE IF sample = "lateEvolution" THEN "add" ELSE "evolution")
Evolution == Go("evolution", "add")
AddLibrary ==
    Take("add", "compareLib", [seen EXCEPT !.entry = IF sample = "lateLibrary" THEN 0 ELSE live.lib])
CheckLibrary ==
    LET ok == seen.lib = seen.entry /\ (sample # "lateLibrary" \/ live.lib = 0)
    IN Go("compareLib", IF ok THEN "compareEvo" ELSE "abort")
CheckEvolution == Go("compareEvo", IF seen.evo = live.evo THEN "finish" ELSE "abort")
FinishZip == Go("finish", "verify")
Verify ==
    /\ sample # "badReceipt"
    /\ Take("verify", "wait", [seen EXCEPT !.verified = TRUE])
Reject == Go("verify", "abort")
Cancel == Go("wait", "abort")

\* 2155 and 1201. The inode stays locked through prune or initial pin.
Acquire ==
    /\ dest.owner = "free"
    /\ Put("wait", IF Migration THEN "guard" ELSE "create", [dest EXCEPT !.owner = "main"])
\* Migration's incarnation guard spans hard_link (1246-51).
Guard ==
    Take("guard", IF live.db = 0 THEN "link" ELSE "release",
         [seen EXCEPT !.guarded = (live.db = 0)])
ReplaceSource ==
    /\ Migration /\ pc \in {"verify", "wait", "guard"} /\ live.db = 0
    /\ Change([live EXCEPT !.db = 1])
Link == Put("link", "release", [dest EXCEPT !.file = "synced"])
\* publish 622-656 exposes a name before the last write and sync.
CreateTarget == Put("create", "write", [dest EXCEPT !.file = "partial"])
WriteTarget == Put("write", "sync", [dest EXCEPT !.file = "complete"])
SyncTarget ==
    Put("sync", IF sample = "preRestore" THEN "pin" ELSE "prune",
        [dest EXCEPT !.file = "synced"])
CancelCopy == Go("write", "discard")
SyncError == Go("sync", "discard")
Discard == Put("discard", "release", [dest EXCEPT !.file = "none"])
LeavePartial == Go("discard", "release")
Pin == Put("pin", "release", [dest EXCEPT !.pinned = TRUE])
\* A single removal, after the latest-path and live pin exclusions.
Prune ==
    \E a \in dest.old :
        /\ a # "pinned"
        /\ Put("prune", "prune", [dest EXCEPT !.old = @ \ {a}])
Pruned == /\ dest.old = {"pinned"} /\ Go("prune", "release")
PruneError == Go("prune", "release")
Release == Put("release", "end", [dest EXCEPT !.owner = "free"])

\* The second worker runs a memory-only pre-restore snapshot at the same
\* configured destination (1327-39). It has a separate scratch directory.
PeerGo(a,b) ==
    /\ peer = a /\ peer' = b
    /\ UNCHANGED <<pc, sample, live, seen, dest>>
PeerPut(a,b,t) ==
    /\ peer = a /\ peer' = b /\ dest' = t
    /\ UNCHANGED <<pc, sample, live, seen>>
Probe ==
    PeerGo("sweep", IF pc = "dir" THEN "idle" ELSE "new")
\* Missing lock observed at 935. No new lock check at 1017. On a file
\* system permitting unlink of an open file the lock may now be held.
Sweep ==
    /\ peer = "idle" /\ pc \in {"dir", "locked"}
    /\ seen' = [seen EXCEPT !.lost = (pc = "locked")]
    /\ pc' = "abort" /\ peer' = "new"
    /\ UNCHANGED <<sample, live, dest>>
SkipSweep == PeerGo("idle", "new")
PeerScratch == PeerGo("new", "lock")
PeerInventory == PeerGo("lock", "snapshot")
PeerSnapshot == PeerGo("snapshot", "pack")
PeerPack == PeerGo("pack", "verify")
PeerVerify == PeerPut("verify", "wait", [dest EXCEPT !.peerVerified = TRUE])
PeerAcquire ==
    /\ dest.owner = "free"
    /\ PeerPut("wait", "create", [dest EXCEPT !.owner = "peer"])
PeerCreate == PeerPut("create", "write", [dest EXCEPT !.other = "partial"])
PeerWrite == PeerPut("write", "sync", [dest EXCEPT !.other = "complete"])
PeerSync == PeerPut("sync", "pin", [dest EXCEPT !.other = "synced"])
PeerPin == PeerGo("pin", "release")
PeerRelease == PeerPut("release", "end", [dest EXCEPT !.owner = "free"])

Done == pc \in {"abort", "end"} /\ peer = "end" /\ UNCHANGED vars
Next ==
    \/ CreateDir
    \/ LockDir
    \/ ReadEpoch
    \/ Inventory
    \/ ReadSocial
    \/ FileSet
    \/ ChangeMain
    \/ ChangeWal
    \/ BeforeCopy
    \/ CopyBytes
    \/ HashWal
    \/ CopyWal
    \/ PostWal
    \/ AfterCopy
    \/ CheckFiles
    \/ RetryCopy
    \/ PrivateSnapshot
    \/ OnlineSnapshot
    \/ ClearHistory
    \/ History
    \/ CompareEpoch
    \/ Settings
    \/ PublishLibrary
    \/ PublishEvolution
    \/ SampleLibrary
    \/ Presence
    \/ Evolution
    \/ AddLibrary
    \/ CheckLibrary
    \/ CheckEvolution
    \/ FinishZip
    \/ Verify
    \/ Reject
    \/ Cancel
    \/ Acquire
    \/ Guard
    \/ ReplaceSource
    \/ Link
    \/ CreateTarget
    \/ WriteTarget
    \/ SyncTarget
    \/ CancelCopy
    \/ SyncError
    \/ Discard
    \/ LeavePartial
    \/ Pin
    \/ Prune
    \/ Pruned
    \/ PruneError
    \/ Release
    \/ Probe
    \/ Sweep
    \/ SkipSweep
    \/ PeerScratch
    \/ PeerInventory
    \/ PeerSnapshot
    \/ PeerPack
    \/ PeerVerify
    \/ PeerAcquire
    \/ PeerCreate
    \/ PeerWrite
    \/ PeerSync
    \/ PeerPin
    \/ PeerRelease
    \/ Done
Spec == Init /\ [][Next]_vars

Files == {"none", "partial", "complete", "synced"}
TypeOK ==
    /\ sample \in Samples /\ pc \in Workers /\ peer \in Peers
    /\ live \in [db : 0..1, wal : 0..1, epoch : 0..1, lib : 0..1, evo : 0..1]
    /\ seen.db \in 0..3 /\ seen.copied \in 0..3 /\ seen.post \in 0..3
    /\ {seen.wal, seen.finalWal, seen.epoch, seen.history, seen.lib, seen.entry, seen.evo} \subseteq 0..1
    /\ {seen.setOK, seen.offline, seen.pending, seen.verified, seen.guarded,
        seen.retry, seen.lost} \subseteq BOOLEAN
    /\ dest \in [old : SUBSET Old, file : Files, other : Files,
                 peerVerified : BOOLEAN, owner : {"free", "main", "peer"}, pinned : BOOLEAN]

Published == dest.file # "none"
VerifiedBeforePublication ==
    /\ Published => seen.verified
    /\ dest.other # "none" => dest.peerVerified
CoherentSourceSet ==
    Published =>
        /\ ~seen.pending /\ sample # "badReceipt"
        /\ seen.epoch = seen.history /\ seen.epoch = live.epoch
        /\ seen.lib = seen.entry /\ seen.evo = live.evo
        /\ (sample = "lateLibrary" => live.lib = 0)
        /\ (Migration => seen.guarded /\ live.db = 0)
NoUnverifiedOfflineCopy ==
    (Published /\ seen.offline) =>
        /\ seen.db = seen.copied /\ seen.db = seen.post /\ seen.setOK
        /\ (Migration => seen.copied = 2 * live.db + seen.finalWal)
RetentionPreservesRecovery ==
    /\ "pinned" \in dest.old
    /\ dest.old # Old => (dest.file = "synced" /\ seen.verified)
    /\ dest.pinned => dest.file = "synced"
    /\ (pc \in {"prune", "pin", "link"} => dest.owner = "main")
    /\ (peer \in {"create", "write", "sync", "pin"} => dest.owner = "peer")
LiveScratchProtected == ~seen.lost
=============================================================================
