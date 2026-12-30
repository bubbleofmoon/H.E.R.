---- MODULE GatewayRecovery ----
(*
 * Sync commit: 6e2795e2
 * dependency_watch.rs 88-120 and live_bridge.rs 1983,3157 run concurrently.
 * Generation is ghost evidence for the connection at request time.
 * config_tx.rs 387-515 holds both gates across two independent commits.
*)
EXTENDS Naturals

VARIABLES phase, kind, gen, connected, login, online, good, poll, evidence, silent, frames, published, pubGen, shown, follow, plan, db, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered
vars == <<phase, kind, gen, connected, login, online, good, poll, evidence, silent, frames, published, pubGen, shown, follow, plan, db, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered>>

Phases == {"connect","watch","reply","down","publish","read","discover","plan","snapshot","probe","commit","mirror","repair","load","episode","end"}
Kinds == {"snow","onebot"}
Tri == {"yes","no","unknown"}
Ready == connected /\ (login = "yes" \/ online = "yes")
         /\ login # "no" /\ online # "no" /\ good # "no" /\ ~silent

TypeOK ==
    /\ phase \in Phases
    /\ kind \in Kinds
    /\ gen \in 1..2
    /\ connected \in BOOLEAN
    /\ login \in Tri
    /\ online \in Tri
    /\ good \in Tri
    /\ poll \in 0..2
    /\ evidence \in 0..2
    /\ silent \in BOOLEAN
    /\ frames \in 0..2
    /\ published \in BOOLEAN
    /\ pubGen \in 0..2
    /\ shown \in BOOLEAN
    /\ follow \in BOOLEAN
    /\ plan \in BOOLEAN
    /\ db \in 1..2
    /\ mirror \in 1..2
    /\ loaded \in 0..2
    /\ warned \in BOOLEAN
    /\ active \in BOOLEAN
    /\ notified \in BOOLEAN
    /\ snapshotOK \in BOOLEAN
    /\ discovered \in BOOLEAN
    /\ observed \in {"unknown","in","needs"}

Init ==
    /\ phase \in {"connect","discover","episode"}
    /\ kind \in Kinds
    /\ gen = 1
    /\ connected = FALSE
    /\ login = "unknown"
    /\ online = "unknown"
    /\ good = "unknown"
    /\ poll = 0
    /\ evidence = 0
    /\ silent = FALSE
    /\ frames = 0
    /\ published = FALSE
    /\ pubGen = 0
    /\ shown = FALSE
    /\ follow = TRUE
    /\ plan = FALSE
    /\ db = 1
    /\ mirror = 1
    /\ loaded = 0
    /\ warned = FALSE
    /\ active = TRUE
    /\ notified = FALSE
    /\ snapshotOK = FALSE
    /\ discovered = FALSE
    /\ observed = "needs"

Connect ==
    /\ phase \in {"connect","down"}
    /\ connected' = TRUE
    /\ login' = "unknown"
    /\ online' = "unknown"
    /\ good' = "unknown"
    /\ evidence' = 0
    /\ phase' = IF poll = 0 THEN "watch" ELSE "reply"
    /\ UNCHANGED <<kind, gen, poll, silent, frames, published, pubGen, shown, follow, plan, db, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered>>

Login ==
    /\ phase \in {"watch","reply"} /\ login = "unknown"
    /\ login' \in {"yes","no"}
    /\ UNCHANGED <<phase, kind, gen, connected, online, good, poll, evidence, silent, frames, published, pubGen, shown, follow, plan, db, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered>>

Frame ==
    /\ phase \in {"watch","reply"} /\ frames < 2
    /\ \E o, g \in Tri :
        /\ online' = IF o = "unknown" THEN online ELSE o
        /\ evidence' = IF o = "unknown" THEN evidence ELSE IF o = "yes" THEN gen ELSE 0
        /\ good' = IF g = "unknown" /\ (kind = "snow" \/ good # "no") THEN good ELSE g
    /\ frames' = frames + 1
    /\ silent' = FALSE
    /\ UNCHANGED <<phase, kind, gen, connected, login, poll, published, pubGen, shown, follow, plan, db, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered>>

Silence ==
    /\ phase \in {"watch","reply"} /\ frames > 0 /\ ~silent
    /\ silent' = TRUE
    /\ UNCHANGED <<phase, kind, gen, connected, login, online, good, poll, evidence, frames, published, pubGen, shown, follow, plan, db, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered>>

Poll ==
    /\ phase = "watch"
    /\ poll' = gen
    /\ phase' = "reply"
    /\ UNCHANGED <<kind, gen, connected, login, online, good, evidence, silent, frames, published, pubGen, shown, follow, plan, db, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered>>

Disconnect ==
    /\ phase = "reply" /\ gen = 1
    /\ connected' = FALSE
    /\ login' = "unknown"
    /\ online' = "unknown"
    /\ good' = "unknown"
    /\ evidence' = 0
    /\ gen' = 2
    /\ phase' = "down"
    /\ UNCHANGED <<kind, poll, silent, frames, published, pubGen, shown, follow, plan, db, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered>>

Reply ==
    /\ phase = "reply"
    /\ \E o, g \in Tri :
        /\ online' = IF o = "unknown" THEN online ELSE o
        /\ evidence' = IF o = "unknown" THEN evidence ELSE IF o = "yes" THEN poll ELSE 0
        /\ good' = IF g = "unknown" /\ kind = "snow" THEN good ELSE g
    /\ phase' = "snapshot"
    /\ UNCHANGED <<kind, gen, connected, login, poll, silent, frames, published, pubGen, shown, follow, plan, db, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered>>

Publish ==
    /\ phase = "publish"
    /\ published' = snapshotOK
    /\ phase' = "read"
    /\ UNCHANGED <<kind, gen, connected, login, online, good, poll, evidence, silent, frames, pubGen, shown, follow, plan, db, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered>>

Read ==
    /\ phase = "read"
    /\ shown' \in IF published THEN BOOLEAN ELSE {FALSE}
    /\ phase' = "end"
    /\ UNCHANGED <<kind, gen, connected, login, online, good, poll, evidence, silent, frames, published, pubGen, follow, plan, db, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered>>

Discover ==
    /\ phase = "discover"
    /\ discovered' \in IF kind = "snow" THEN BOOLEAN ELSE {FALSE}
    /\ phase' = IF discovered' THEN "plan" ELSE "end"
    /\ UNCHANGED <<kind, gen, connected, login, online, good, poll, evidence, silent, frames, published, pubGen, shown, follow, plan, db, mirror, loaded, warned, active, notified, observed, snapshotOK>>

Reconfigure ==
    /\ phase = "commit" /\ kind = "snow"
    /\ kind' = "onebot"
    /\ UNCHANGED <<phase, gen, connected, login, online, good, poll, evidence, silent, frames, published, pubGen, shown, follow, plan, db, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered>>

Commit ==
    /\ phase = "commit"
    /\ db' = IF plan THEN 2 ELSE db
    /\ phase' = IF plan THEN "mirror" ELSE "load"
    /\ UNCHANGED <<kind, gen, connected, login, online, good, poll, evidence, silent, frames, published, pubGen, shown, follow, plan, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered>>

Mirror ==
    /\ phase = "mirror"
    /\ warned' \in BOOLEAN
    /\ mirror' = IF warned' THEN mirror ELSE db
    /\ phase' = "load"
    /\ UNCHANGED <<kind, gen, connected, login, online, good, poll, evidence, silent, frames, published, pubGen, shown, follow, plan, db, loaded, active, notified, observed, snapshotOK, discovered>>

Crash ==
    /\ phase = "mirror"
    /\ phase' = "repair"
    /\ UNCHANGED <<kind, gen, connected, login, online, good, poll, evidence, silent, frames, published, pubGen, shown, follow, plan, db, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered>>

Repair ==
    /\ phase = "repair"
    /\ warned' \in IF kind = "snow" THEN BOOLEAN ELSE {FALSE}
    /\ mirror' = IF kind = "snow" /\ ~warned' THEN db ELSE mirror
    /\ phase' = "load"
    /\ UNCHANGED <<kind, gen, connected, login, online, good, poll, evidence, silent, frames, published, pubGen, shown, follow, plan, db, loaded, active, notified, observed, snapshotOK, discovered>>

Load ==
    /\ phase = "load"
    /\ loaded' = db
    /\ phase' = "end"
    /\ UNCHANGED <<kind, gen, connected, login, online, good, poll, evidence, silent, frames, published, pubGen, shown, follow, plan, db, mirror, warned, active, notified, observed, snapshotOK, discovered>>

Episode ==
    /\ phase = "probe"
    /\ active' = (observed # "in" /\ kind # "onebot")
    /\ notified' = (observed = "unknown" /\ kind = "onebot")
    /\ phase' = "end"
    /\ UNCHANGED <<kind, gen, connected, login, online, good, poll, evidence, silent, frames, published, pubGen, shown, follow, plan, db, mirror, loaded, warned, observed, snapshotOK, discovered>>

Snapshot ==
    /\ phase = "snapshot"
    /\ snapshotOK' = Ready
    /\ pubGen' = gen
    /\ phase' = "publish"
    /\ UNCHANGED <<kind, gen, connected, login, online, good, poll, evidence, silent, frames, published, shown, follow, plan, db, mirror, loaded, warned, active, notified, observed, discovered>>

Plan ==
    /\ phase = "plan"
    /\ follow' \in BOOLEAN
    /\ plan' = (discovered /\ follow')
    /\ phase' = "commit"
    /\ UNCHANGED <<kind, gen, connected, login, online, good, poll, evidence, silent, frames, published, pubGen, shown, db, mirror, loaded, warned, active, notified, observed, snapshotOK, discovered>>

LoginProbe ==
    /\ phase = "episode"
    /\ observed' \in IF kind = "onebot" THEN {"unknown","in"} ELSE {"unknown","in","needs"}
    /\ phase' = "probe"
    /\ UNCHANGED <<kind, gen, connected, login, online, good, poll, evidence, silent, frames, published, pubGen, shown, follow, plan, db, mirror, loaded, warned, active, notified, snapshotOK, discovered>>

Done ==
    /\ phase = "end"
    /\ UNCHANGED vars

Next ==
    \/ Connect
    \/ Login
    \/ Frame
    \/ Silence
    \/ Poll
    \/ Disconnect
    \/ Reply
    \/ Publish
    \/ Read
    \/ Discover
    \/ Reconfigure
    \/ Commit
    \/ Mirror
    \/ Crash
    \/ Repair
    \/ Load
    \/ Episode
    \/ Snapshot
    \/ Plan
    \/ LoginProbe
    \/ Done

Spec == Init /\ [][Next]_vars

ConnectionIsNotReadiness ==
    (Ready \/ shown) => (connected /\ (login = "yes" \/ online = "yes"))

CurrentGatewayEvidence ==
    (Ready /\ online = "yes" => evidence = gen) /\ (shown => pubGen = gen)

CompatibleHealing ==
    db = 2 => (kind = "snow" /\ follow)

CoherentMirror ==
    loaded # 0 => (loaded = db /\ (kind = "snow" => (mirror = db \/ warned)))

LoginEpisodeIntegrity ==
    observed = "unknown" => (active /\ ~notified)
====
