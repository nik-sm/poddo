--------------------------- MODULE FilesToMap ------------------------------
\* Can file operations, delayed requests and crashes produce a history the database would forbid?
\* TLC checks that the two-writer filesystem model follows the publication rules and the reference map.
\* Separate temporal checks ask when a caller eventually learns a decision.
EXTENDS Links, TLC, Batch
ASSUME Requests = {1,2}
VARIABLES view, recovered, lost, submitted
all == <<vars, view, recovered, lost, submitted>>
Identity == 7
Ver(k) == [db |-> Identity, revision |-> k]
Changes == <<(0 :> 1) @@ (1 :> 0), (0 :> 2) @@ (1 :> 1)>>
Empty == [k \in {} |-> 0]
\* Decode each winning object, retaining an invalid ID for torn bytes
\* so that the simulation, not a TLC evaluation error, catches them.
Rows == [i \in DOMAIN Contents |->
            LET r == Contents[i] IN
            [base |-> Ver(i-1), id |-> r, changes |-> IF r = 0 THEN Empty ELSE Changes[r]]]
\* Independent fold by the latest operation on each key.
Fold(n) ==
    [k \in {x \in {0,1} : LastAt(Rows,Empty,x,n) # 2} |-> LastAt(Rows,Empty,k,n)]
Images == [i \in 1..(Len(Rows)+1) |-> Fold(i-1)]
Bases == [r \in Requests |-> Ver(Len(base[r]))]
Learned(r) == IF reply[r] = 0 THEN recovered[r] ELSE reply[r]
Answers == [r \in Requests |-> IF Learned(r) = 0 THEN 0 ELSE IF Learned(r) = r THEN 1 ELSE 2]
Linkable == wire \cap private
M == INSTANCE Progress WITH pending <- Linkable,
    visible <- {r \in issued : Target(r) \in Used},
    Sources <- Requests, Owner <- [r \in Requests |-> r],
    sent <- submitted, slots <- [i \in Used |-> slot[i]],
    Database <- Identity, Batches <- Changes, Initial <- Empty,
    Bug <- "none", images <- Images, winners <- Rows, bases <- Bases, answers <- Answers

Observe ==
    /\ \E n \in 0..Len(Contents) : view' = [version |-> Ver(n), data |-> Fold(n)]
    /\ UNCHANGED <<slot, bytes, private, phase, wire, issued, base, reply, dead, recovered, lost, submitted>>
\* A fresh process reads the original target after issuer death.
Recover(r) ==
    /\ r \in issued \cap dead /\ Learned(r) = 0 /\ Target(r) \in Used
    /\ recovered' = [recovered EXCEPT ![r] = bytes[slot[Target(r)]]]
    /\ UNCHANGED <<slot, bytes, private, phase, wire, issued, base, reply, dead, view, lost, submitted>>
Start == Init /\ view = [version |-> Ver(0), data |-> Empty]
         /\ recovered = [r \in Requests |-> 0] /\ lost = FALSE /\ submitted = {}
Step ==
    \/ Observe
    \/ \E r \in Requests : Recover(r)
    \/ /\ Next /\ UNCHANGED <<view, recovered>>
       /\ submitted' = submitted \cup (wire' \ wire)
       /\ lost' = (lost \/ (1 \in (dead' \ dead) /\ slot[1] = 1 /\ reply[1] = 0))

Combined == Start /\ [][Step]_all
MapSpec == M!Spec
Publishes == M!PublicationSpec
PublicationInv == M!Good /\ M!Inv
PermanentHistory == M!StableHistory
PublicationStep == [][M!Step]_M!allVars
MapStep == [][M!Next]_M!vars
IntactMap == M!Complete /\ M!Unique /\ M!Accurate
\* Restrict only the witness search. Both installations must be pending
\* when the first slot fills. A later scan alone can also learn a conflict.
RaceStep == Step /\ ((slot[1] = 0 /\ slot'[1] # 0) => wire = Requests)
Race == Start /\ [][RaceStep]_all
NoRace == [][~(Len(Rows) = 1 /\ Rows[1].id = 1 /\ lost /\ recovered[1] = 1
            /\ reply[2] = 1 /\ view.version = Ver(1) /\ view'.version = Ver(0))]_all
NoRetry == ~(reply[1] = 1 /\ 1 \in wire)
FairClients == Combined /\ \A r \in Requests : ClientFair(r) /\ SF_vars(Link(r))
FairCombined == FairClients /\ \A r \in Requests : WF_all(Recover(r))
WeakCombined == Combined /\ \A r \in Requests : ClientFair(r) /\ WF_vars(Link(r))
FairMap == M!FairSpec
FairPublication == \A r \in Requests :
    M!Retry(r) /\ M!Service(r) /\ M!Visibility(r) /\ M!FairReader(r)
Served == \A r \in Requests : M!Service(r)
Readers == \A r \in Requests : M!FairReader(r)
\* A queued request can outlive its private name after death.
RawWireServed == \A r \in Requests :
    []<>(r \in wire /\ r \in submitted /\ ~M!Occupied(r)) => []<><<Link(r)>>_vars
Resolved == M!Resolution
DecisionOrIdle == \A r \in Requests : M!DecisionOrIdle(r)
\* Too strong when a client dies and its last offer is lost.
AlwaysDecided == \A r \in Requests : (r \in submitted) ~> M!Known(r)
Reconciled == \A r \in Requests :
    (r \in issued /\ Target(r) \in Used) ~> (Learned(r) # 0)
NoStaleRead == [][~(view.version = Ver(1) /\ view'.version = Ver(0))]_all
============================================================================
