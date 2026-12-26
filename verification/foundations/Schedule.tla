---------------------------- MODULE Schedule ----------------------------
EXTENDS Naturals, FiniteSets
CONSTANTS Workers, Jobs, Scenario, Fault
ASSUME Workers \subseteq {1,2,3} /\ Jobs \subseteq {1,2,3,4} /\ 1 \in Jobs
\* 1 and 3 compete for oak. 2 runs on elm. Job 1 is pinned to oak,
\* 2 can run anywhere, 3 is exclusive, 1 and 4 need a nested slot.
Budget(w) == IF w = 2 THEN 1 ELSE 2
Nested == {1,4}
Node(w) == IF w = 2 THEN "elm" ELSE "oak"
Fits(j, w) == j # 1 \/ Node(w) = "oak"
PlacementRun == Scenario = "placement"
Race == Scenario = "race"
VARIABLES db, env
state == <<db, env>>
Zeros == [j \in Jobs |-> 0]
Init ==
    /\ db = [owners |-> IF PlacementRun THEN Workers ELSE IF Race THEN {1} ELSE {},
             retired |-> {}, stopping |-> {},
             submission |-> IF Scenario = "full" THEN Zeros ELSE [j \in Jobs |-> 1],
             claim |-> Zeros, wins |-> Zeros, permits |-> Zeros, cancel |-> {},
             result |-> [j \in Jobs |-> "open"]]
    /\ env = [dead |-> {}, proof |-> {}, halt |-> {}, connected |-> TRUE,
              observed |-> {}, sent |-> Zeros, pending |-> {}, running |-> {},
              starts |-> Zeros, frozen |-> [j \in Jobs |-> "open"], lost |-> FALSE]

Open(j) == db.result[j] = "open"
Held(w) == {j \in Jobs : db.claim[j] = w /\ Open(j)}
Busy == env.pending \cup env.running
Gone(w) == w \in env.dead /\ (\A j \in Busy : db.claim[j] # w)
Available(w) == w \in db.owners \ db.stopping
Room(j, w) ==
    /\ Cardinality(Held(w)) < Budget(w) \/ Fault = "budget"
    /\ j \notin Nested \/ Held(w) \cap Nested = {} \/ Fault = "slot"
    /\ (3 \notin Held(w) /\ (j = 3 => Held(w) = {})) \/ Fault = "exclusive"

\* Each successful transaction writes one logical image. Guards use the
\* committed state or irreversible facts. Issuers can die before commit.
Register(w, to) ==
    /\ w \notin db.owners \cup db.retired
    /\ Fault = "duplicate" \/ (\A a \in db.owners : Node(a) # Node(w))
    /\ to = [db EXCEPT !.owners = @ \cup {w}]

Stop(w, to) ==
    /\ Available(w) /\ w \in env.halt
    /\ to = [db EXCEPT !.stopping = @ \cup {w}]

Retire(w, to) ==
    /\ w \in db.owners /\ w \in env.proof /\ Fault # "hold"
    /\ to = [db EXCEPT !.owners = @ \ {w}, !.retired = @ \cup {w},
             !.stopping = @ \ {w},
             !.result = [j \in Jobs |-> IF j \in Held(w) THEN "crashed" ELSE db.result[j]]]

Submit(j, to) ==
    /\ db.submission[j] = 0 \/ Fault = "reuse"
    /\ \E id \in {1,2} : to = [db EXCEPT !.submission[j] = id]

Cancel(j, to) ==
    /\ db.submission[j] # 0 /\ Open(j) /\ j \notin db.cancel
    /\ to = [db EXCEPT !.cancel = @ \cup {j},
             !.result[j] = IF db.claim[j] = 0 THEN "canceled" ELSE @]

Claim(j, w, to) ==
    /\ Available(w) /\ db.submission[j] # 0 /\ Open(j)
    /\ db.claim[j] = 0 \/ Fault = "reclaim"
    /\ Fits(j, w) \/ Fault = "pin"
    /\ Room(j, w)
    /\ to = [db EXCEPT !.claim[j] = w, !.wins[j] = @ + 1]

Authorize(j, w, to) ==
    /\ Available(w) /\ db.claim[j] = w /\ Open(j)
    /\ db.permits[j] = 0 \/ Fault = "permit"
    /\ j \notin db.cancel \/ Fault = "ignoreCancel"
    /\ to = [db EXCEPT !.permits[j] = @ + 1]

Publish(j, w, to) ==
    /\ w \in db.owners /\ db.claim[j] = w /\ Open(j)
    /\ env.frozen[j] # "open"
    /\ to = [db EXCEPT !.result[j] = env.frozen[j]]

\* Actor 0 is a client or host registrar. A register can commit for
\* an already exited, uniquely identified standby. It cannot launch.
Change(a, to) ==
    IF a = 0 THEN
        (\E w \in Workers : Register(w, to) \/ Retire(w, to))
        \/ (\E j \in Jobs : Submit(j, to) \/ (~PlacementRun /\ Cancel(j, to)))
    ELSE Stop(a, to) \/ (\E j \in Jobs : Claim(j,a,to) \/ Authorize(j,a,to) \/ Publish(j,a,to))

\* Registration.tla expands the standby, grant and no-op handshake.
\* Here an execution enters the environment at admission. An already
\* dead standby corresponds to admission then death without intervening work.
Halt(w) ==
    /\ w \in db.owners \ env.dead
    /\ env' = [env EXCEPT !.halt = @ \cup {w}]

Die(w) ==
    /\ w \in db.owners \ env.dead
    /\ env' = [env EXCEPT !.dead = @ \cup {w}]

Confirm(w) ==
    /\ w \in db.owners \ env.proof
    /\ Gone(w) \/ Fault = "silence" \/ (Fault = "exit" /\ w \in env.dead)
    /\ env' = [env EXCEPT !.proof = @ \cup {w}]

Active(j) == Open(j) /\ db.claim[j] \in db.owners \ env.dead /\ env.frozen[j] = "open"
Observe(j) ==
    /\ Active(j) /\ env.connected /\ j \in db.cancel \ env.observed
    /\ env' = [env EXCEPT !.observed = @ \cup {j}]

\* Only the original live path can spend the permit. Once handed to
\* a helper a launch can still occur after stop, cancellation or death.
Send(j) ==
    /\ Active(j) /\ env.connected /\ db.permits[j] > 0
    /\ db.claim[j] \notin env.halt /\ j \notin env.observed
    /\ env.sent[j] = 0 \/ (Fault = "replay" /\ j \notin Busy)
    /\ env' = [env EXCEPT !.sent[j] = @ + 1, !.pending = @ \cup {j}]

Spawn(j) ==
    /\ j \in env.pending
    /\ env' = [env EXCEPT !.pending = @ \ {j}, !.running = @ \cup {j}, !.starts[j] = @ + 1]

Drain(j) ==
    /\ j \in Busy
    /\ env' = [env EXCEPT !.pending = @ \ {j}, !.running = @ \ {j}]

\* A failed launch can drain without starting. Freeze follows cleanup
\* and output collection. A request arriving during publication is late.
Interrupted(j) == j \in env.observed \/ db.claim[j] \in env.halt
Freeze(j) ==
    /\ Active(j) /\ j \notin Busy /\ (env.sent[j] > 0 \/ Interrupted(j))
    /\ env' = [env EXCEPT !.frozen[j] =
          IF Interrupted(j) THEN "canceled" ELSE IF env.starts[j] > 0 THEN "ok" ELSE "failed"]

Toggle ==
    /\ ~PlacementRun
    /\ env' = [env EXCEPT !.connected = ~@,
               !.lost = (@ \/ (1 \in db.owners /\ db.claim[1] = 1 /\ Open(1)))]

Local ==
    \/ (~PlacementRun /\ (\E w \in Workers : Halt(w) \/ Die(w) \/ Confirm(w)))
    \/ Toggle
    \/ (\E j \in Jobs : Observe(j) \/ Send(j) \/ Spawn(j) \/ Drain(j) \/ Freeze(j))

External == Local /\ UNCHANGED db
Commit == (\E a \in Workers \cup {0} : Change(a, db')) /\ UNCHANGED env
Next == External \/ Commit
Spec == Init /\ [][Next]_state

Ownership ==
    /\ db.owners \cap db.retired = {} /\ db.stopping \subseteq db.owners
    /\ \A w \in db.owners : \A v \in db.owners : Node(w) = Node(v) => w = v
Evidence == db.retired \subseteq env.proof /\ (\A w \in db.retired : Gone(w))
Capacity == \A w \in Workers :
    /\ Cardinality(Held(w)) <= Budget(w)
    /\ Cardinality(Held(w) \cap Nested) <= 1
    /\ 3 \in Held(w) => Held(w) = {3}
    /\ \A j \in Jobs : db.claim[j] = w => Fits(j,w)
OneClaim == \A j \in Jobs : db.wins[j] <= 1
NoReplay == \A j \in Jobs : env.starts[j] <= 1
Attempts == \A j \in Jobs :
    /\ env.starts[j] <= env.sent[j] /\ env.sent[j] <= db.permits[j] /\ db.permits[j] <= 1
    /\ db.permits[j] > 0 => db.claim[j] \in Workers
    /\ j \in Busy => Open(j) /\ db.claim[j] \in db.owners
    /\ db.claim[j] # 0 /\ Open(j) => db.claim[j] \in db.owners
    /\ db.result[j] = "crashed" => db.claim[j] \in db.retired /\ db.claim[j] \in env.dead
    /\ db.result[j] = "ok" => env.starts[j] = 1 /\ env.frozen[j] = "ok"
    /\ db.claim[j] = 0 /\ ~Open(j) => j \in db.cancel /\ db.result[j] = "canceled"
Ordered == [][
    /\ db.retired \subseteq db'.retired
    /\ \A j \in Jobs :
        /\ env'.sent[j] > env.sent[j] => j \notin env.observed /\ db.claim[j] \notin env.halt
        /\ env.frozen[j] = "open" /\ env'.frozen[j] # "open" /\ j \in env.observed =>
             env'.frozen[j] = "canceled"
        /\ Open(j) /\ db'.result[j] # "open" /\ db'.result[j] # "crashed" /\ db.claim[j] # 0 =>
             db'.result[j] = env.frozen[j]]_state
Stable == [][\A j \in Jobs :
    /\ db.submission[j] # 0 => db'.submission[j] = db.submission[j]
    /\ db.claim[j] # 0 => db'.claim[j] = db.claim[j]
    /\ ~Open(j) => db'.result[j] = db.result[j]
    /\ db'.permits[j] > db.permits[j] => j \notin db.cancel /\ Available(db.claim[j])
    /\ db'.claim[j] # db.claim[j] => Available(db'.claim[j])
    /\ env.frozen[j] # "open" => env'.frozen[j] = env.frozen[j]]_state
NoRejoin == ~(env.lost /\ env.connected /\ 1 \in db.owners /\ db.claim[1] = 1 /\ db.result[1] = "ok")
NoRecovery == ~(1 \in db.retired /\ 3 \in db.owners /\ db.result[1] = "crashed")
NoShared == ~\E w \in Workers : Cardinality(Held(w)) = 2
NoLateStart == [][\A j \in Jobs : db.claim[j] \in env.dead => env'.starts[j] = env.starts[j]]_state
NoLateCancel == ~\E j \in Jobs : j \in db.cancel /\ db.result[j] = "ok"

\* Finite workload. No fairness on cancellation, death, or stop requests.
\* Fairness of the group suffices since useful steps consume finite stages.
CleanExit(w) == w \in db.stopping /\ Held(w) = {} /\ Die(w)
Work ==
    /\ UNCHANGED db
    /\ \/ \E j \in Jobs : Observe(j) \/ Send(j) \/ Drain(j) \/ Freeze(j)
       \/ ~PlacementRun /\ (\E w \in Workers : Confirm(w) \/ CleanExit(w))
Autonomous == UNCHANGED <<db.submission, db.cancel>>
Service ==
    /\ env.connected
    /\ ((Commit /\ Autonomous) \/ Work)
FairSpec == Spec /\ <>[]env.connected /\ WF_state(Service)
Resolution == \A j \in Jobs : (db.claim[j] # 0) ~> ~Open(j)
Retirement == \A w \in Workers : w \in env.dead ~> w \in db.retired
Shutdown == \A w \in Workers : w \in env.halt ~> w \in db.retired
Replaced == (1 \in env.dead) ~> (3 \in db.owners \cup db.retired)
Rejoin == \A j \in Jobs :
    (db.submission[j] # 0 /\ Available(1)) ~> (~Open(j) \/ 1 \in env.halt \/ 1 \in env.dead)
Completion == <> (\A j \in Jobs : ~Open(j))
=========================================================================
