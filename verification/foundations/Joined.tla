------------------------------ MODULE Joined ------------------------------
EXTENDS Links
ASSUME Requests = {1,2,3}
\* Three exact proposals. A claim and its subsequent permit from the
\* same worker, and an independent registrar's retirement of that worker.
VARIABLES db, env, claim, permit, retire
S == INSTANCE Schedule WITH Workers <- {1}, Jobs <- {1}, Scenario <- "race"
prepared == <<claim, permit, retire>>
all == <<vars, db, env, prepared>>
Start == Init /\ S!Init /\ claim = db /\ permit = db /\ retire = db

\* Capture the proposed image. A read already stale on issue can only
\* conflict, so here the stale interval starts just after Scan.
Prepare(r) ==
    /\ Scan(r) /\ base'[r] = Contents
    /\ UNCHANGED <<db, env>>
    /\ CASE r = 1 -> /\ 1 \notin env.dead /\ S!Claim(1,1,claim')
                     /\ UNCHANGED <<permit, retire>>
         [] r = 2 -> /\ 1 \notin env.dead /\ reply[1] = 1 /\ S!Authorize(1,1,permit')
                     /\ UNCHANGED <<claim, retire>>
         [] r = 3 -> /\ S!Retire(1,retire') /\ UNCHANGED <<claim, permit>>

\* The only selection rule is Links.Link. The registrar can retry with
\* a fresh proposal after loss outside this three-request safety slice.
Publish(r) == Link(r) /\ db' = prepared[r] /\ UNCHANGED <<env, prepared>>
Private(r) ==
    /\ \/ ApplyWrite(r) \/ Drop(r) \/ Unlink(r)
       \/ (r = 3 \/ 1 \notin env.dead) /\
           (Create(r) \/ Write(r) \/ Seal(r) \/ Send(r) \/ Read(r))
       \/ (r = 3 \/ 1 \in env.dead) /\ Crash(r)
    /\ UNCHANGED <<db, env, prepared>>

Launch ==
    \/ reply[2] = 2 /\ S!Send(1)
    \/ /\ Fault = "trust" /\ 2 \in wire /\ 1 \notin env.dead /\ env.sent[1] = 0
       /\ env' = [env EXCEPT !.sent[1] = 1, !.pending = {1}]

Physical ==
    /\ S!Die(1) \/ S!Confirm(1) \/ Launch \/ S!Spawn(1) \/ S!Drain(1)
    /\ UNCHANGED <<db, vars, prepared>>

Step == Physical \/ (\E r \in Requests : Prepare(r) \/ Publish(r) \/ Private(r))
Combined == Start /\ [][Step]_all
Scheduler == S!Spec
OnlyConfirmed == env.sent[1] = 0 \/ reply[2] = 2
NoStart == env.starts[1] = 0
NoCrashResult == db.result[1] # "crashed"
NoFencedPermit == ~(1 \in db.retired /\ 2 \in wire /\ db.permits[1] = 0)
============================================================================
