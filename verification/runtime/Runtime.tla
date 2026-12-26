-------------------------- MODULE Runtime --------------------------
\* One submission on oak A. Extend Joined's first two physical proposals
\* through a third publication, with cancellation, stop, death, delegation,
\* inspection and the grant of oak B (execution 3) competing at each step.
EXTENDS Joined
R == INSTANCE Rules WITH Mode <- "runtime", Fault <- "none"
T == INSTANCE Schedule WITH Workers <- {1,3}, Jobs <- {1}, Scenario <- "race"

\* extra tracks facts outside the database. Nested work can remain pending
\* even after the script supervisor has reaped all its children.
VARIABLE extra
v == <<all,extra>>
Begin ==
    /\ Start
    /\ extra = [side |-> FALSE, stopped |-> FALSE, nested |-> "none",
                expired |-> FALSE, abandoned |-> FALSE, complete |-> FALSE,
                sealed |-> FALSE, dirty |-> FALSE, late |-> FALSE]

\* Three physical attempts on a contiguous prefix, including private
\* preparation, lost replies and delivery after death. Insertions outside
\* that prefix occupy its next slot and fence all outstanding proposals.
\* A Stop, Cancel or Retire rules out further Claim and Authorize. Only a
\* Publish can still need a fresh base, handled by Retry below.
\* The third storage cell is named "retire" in Joined. It carries
\* publication here. Retirement itself competes in Other.
PrepareResult ==
    /\ 1 \notin env.dead /\ Scan(3) /\ base'[3] = Contents
    /\ S!Publish(1,1,retire') /\ UNCHANGED <<db,env,claim,permit>>
Storage(r) ==
    /\ UNCHANGED extra
    /\ \/ /\ ~extra.side /\ env.connected
          /\ (r = 2 => ~extra.abandoned /\ env.frozen[1] = "open")
          /\ IF r = 3 THEN PrepareResult ELSE Prepare(r)
       \/ /\ ~extra.side \/ Fault = "rebase"
          /\ Publish(r)
       \/ /\ r \in issued /\ reply[r] = 0
          /\ \/ ApplyWrite(r) \/ Drop(r)
             \/ /\ 1 \notin env.dead /\ env.connected
                /\ Create(r) \/ Write(r) \/ Seal(r) \/ Send(r) \/ Read(r)
          /\ UNCHANGED <<db,env,prepared>>

Retry == extra.side /\ 1 \notin env.dead /\ env.connected /\ S!Publish(1,1,db')
Other ==
    /\ UNCHANGED <<env,vars,prepared>>
    /\ \/ S!Cancel(1,db') \/ S!Stop(1,db') \/ S!Retire(1,db') \/ Retry
       \/ 1 \in db.retired /\ S!Register(3,db')
    /\ extra' = [extra EXCEPT !.side = TRUE, !.stopped = @ \/ 1 \in db'.stopping]

Closed == S!Busy = {} /\ extra.nested = "none"
Evidence ==
    /\ 1 \in db.owners \ env.proof
    /\ 1 \in env.dead \/ Fault = "silence"
    /\ env.pending = {} \/ Fault = "pending"
    /\ env.running = {} \/ Fault = "child"
    /\ extra.nested = "none" \/ Fault = "engine"
    /\ env' = [env EXCEPT !.proof = {1}]
LivePath == S!Active(1) /\ reply[1] = 1
Interrupted == S!Interrupted(1) \/ extra.expired
Handoff ==
    /\ ~extra.expired \/ Fault = "deadline"
    /\ ~extra.abandoned \/ Fault = "recovered"
    /\ \/ Launch
       \/ /\ reply[2] = 2 /\ LivePath /\ env.sent[1] = 0
          /\ (Fault = "halt" /\ 1 \in env.halt) \/ (Fault = "observed" /\ 1 \in env.observed)
          /\ env' = [env EXCEPT !.sent[1] = 1, !.pending = {1}]
\* Count actual script starts separately from sends and terminal outcomes.
\* Spawn may run after issuer death. Drain can close an unanswered send
\* without ever starting a script. A lost report need never enable Drain.
Process ==
    /\ UNCHANGED <<db,vars,prepared,extra>>
    /\ \/ S!Die(1) \/ S!Halt(1) \/ S!Observe(1) \/ S!Toggle
       \/ Evidence \/ Handoff \/ S!Spawn(1) \/ S!Drain(1)

ExternalStep ==
    /\ UNCHANGED <<db,env,vars,prepared>>
    /\ \/ /\ LivePath /\ extra' = [extra EXCEPT !.expired = TRUE]
       \/ /\ LivePath /\ env.sent[1] = 0
          /\ extra' = [extra EXCEPT !.abandoned = TRUE]
       \/ /\ 1 \in env.running /\ extra.nested = "none"
          /\ extra' = [extra EXCEPT !.nested = "pending"]
       \/ /\ extra.nested = "pending" /\ extra' = [extra EXCEPT !.nested = "running"]
       \/ /\ extra.nested # "none" /\ extra' = [extra EXCEPT !.nested = "none"]
       \* A delayed write to a provisional stream or discarded file.
       \/ /\ 3 \in db.owners /\ extra.sealed
          /\ extra' = [extra EXCEPT !.late = TRUE, !.dirty = Fault = "alias"]

Freeze ==
    /\ LivePath /\ (Closed \/ (Fault = "cleanup" /\ S!Busy = {}))
    /\ env.sent[1] > 0 \/ Interrupted \/ extra.abandoned
    /\ \E success \in BOOLEAN :
       /\ (success => env.starts[1] > 0 /\ ~Interrupted)
       /\ extra' = [extra EXCEPT !.sealed = Fault # "unsealed", !.complete = (success /\ Fault # "missing")]
       /\ env' = [env EXCEPT !.frozen[1] =
             IF Interrupted THEN "canceled" ELSE IF success THEN "ok" ELSE "failed"]
    /\ UNCHANGED <<db,vars,prepared>>

NextStep == Other \/ Process \/ ExternalStep \/ Freeze \/ (\E r \in Requests : Storage(r))
Check == Begin /\ [][NextStep]_v

\* Interpret the visible decisions using Stage 3's independent Rules.
\* Preserve the Stop tombstone even though Schedule removes it on retirement.
Category ==
    CASE db.result[1] = "open" -> 0
      [] db.result[1] = "crashed" -> 4
      [] db.result[1] = "ok" -> 1
      [] db.claim[1] = 0 -> 3
      [] env.starts[1] = 0 -> 2
      [] OTHER -> 6
Image ==
    [R!Seed EXCEPT !.owners = db.owners, !.retired = db.retired,
        !.last[1] = IF 3 \in db.owners THEN 3 ELSE 1,
        !.stop = IF extra.stopped THEN {1} ELSE {}, !.cancel = db.cancel,
        !.claim = db.claim, !.wins = db.wins, !.permit = db.permits, !.result[1] = Category]
Decision ==
    LET kind == CASE db'.retired # db.retired -> "Retire"
                  [] db'.owners # db.owners -> "Register"
                  [] db'.cancel # db.cancel -> "Cancel"
                  [] db'.stopping # db.stopping -> "Stop"
                  [] db'.claim # db.claim -> "Claim"
                  [] db'.permits # db.permits -> "Authorize"
                  [] OTHER -> "Publish"
        value == CASE kind = "Retire" -> R!Proof(1)
                   [] kind = "Publish" -> Category'
                   [] OTHER -> 1
        c == R!Op(kind, IF kind = "Register" THEN 3 ELSE 1, 1, value)
    IN R!Legal(Image,c) /\ Image' = R!Effect(Image,c)
Correspondence == Image = R!Seed /\ [][Decision]_Image
Quiescent == (1 \in env.proof => 1 \in env.dead /\ Closed) /\ (1 \in db.retired => 1 \in env.proof)
Sealed ==
    /\ env.frozen[1] # "open" => Closed /\ extra.sealed /\ ~extra.dirty
    /\ env.frozen[1] = "ok" => extra.complete /\ env.starts[1] = 1
    /\ db.claim[1] = 1 /\ Category \in {1,2,6} => db.result[1] = env.frozen[1]
AtMostOnce == env.starts[1] <= 1 /\ env.starts[1] <= env.sent[1] /\ env.sent[1] <= db.permits[1]
Gate == [][env'.sent[1] > env.sent[1] => ~Interrupted /\ ~extra.abandoned /\ LivePath]_v
\* Smaller slices for witnesses and mutations. Let every physical
\* preparation run through its first send without competing local steps.
Preparing == {r \in issued : reply[r] = 0 /\ r \notin wire /\ Target(r) \notin Used /\ ~extra.side}
Race ==
    /\ Begin
    /\ [][NextStep
           /\ (Preparing # {} => (\E r \in Preparing : Storage(r)))
           /\ (env'.lost => db.claim[1] = 1)
           /\ (extra'.abandoned => Fault = "recovered" \/ 2 \in wire \/ extra.abandoned)
           /\ (extra'.expired => Fault = "deadline")
           /\ (env'.halt # {} => Fault = "halt")
           /\ (env'.observed # {} => Fault = "observed")
           /\ (extra'.nested # "none" => Fault \in {"engine","cleanup","none"})
           /\ (db'.cancel # {} => Fault \in {"none","observed","rebase"})
           /\ (wire \subseteq wire' \/ db' # db)
           /\ (env'.connected \/ reply[2] = 2)]_v
Stability == T!Stable
Ordering == T!Ordered
ScriptsOnce == env.starts[1] <= 1
Monotonic == [][db.cancel \subseteq db'.cancel /\ db.retired \subseteq db'.retired]_db
Safety == OnlyConfirmed /\ Quiescent /\ Sealed /\ AtMostOnce /\ T!Ownership /\ T!Attempts

NoRejoin == ~(env.lost /\ env.connected /\ reply[3] = 3 /\ db.result[1] = "ok")
NoLatePermit == [][2 \in wire /\ db.permits[1] = 0 => db'.cancel = db.cancel]_v
NoLateStart == [][1 \in env.dead => env'.starts[1] = env.starts[1]]_v
NoAbandonedPermit == [][extra.abandoned => db'.permits = db.permits]_v
NoLateWrite == ~(extra.late /\ db.result[1] = "ok")
NoLostPublication == ~((3 \in db.owners) /\ 3 \in Used /\ reply[3] = 0 /\ db.result[1] = "ok")
NoPosthumousPublication == [][1 \in env.dead => db'.result[1] # "ok" \/ db.result[1] = "ok"]_v
NoFencedPublication == ~(3 \in db.owners /\ 3 \in wire /\ db.result[1] = "crashed")
NoPendingEngine == ~(1 \in env.dead /\ extra.nested = "pending" /\ S!Busy = {})
=======================================================================
