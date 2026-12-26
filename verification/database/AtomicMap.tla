----------------------------- MODULE AtomicMap -----------------------------
\* What does a correct transaction look like to a caller?
\* This is the reference database that the file protocol must implement.
\* Check that a snapshot shows one complete revision and only one attempt can commit at each base.
EXTENDS Batch, Sequences
CONSTANTS Requests, Database, Initial, Batches, Bug
VARIABLES images, winners, issued, bases, answers, dead, submitted, view
vars == <<images, winners, issued, bases, answers, dead, submitted, view>>

Version(k) == [db |-> Database, revision |-> k]
Handle(r) == [base |-> bases[r], id |-> r, changes |-> Batches[r]]
Current == Len(images) - 1
Snapshot(k) == [version |-> Version(k), data |-> images[k+1]]
Unknown == 0
Won == 1
Lost == 2

Init ==
    /\ images = <<Initial>> /\ winners = <<>> /\ issued = {} /\ dead = {} /\ submitted = {}
    /\ bases = [r \in Requests |-> Version(0)]
    /\ answers = [r \in Requests |-> Unknown]
    /\ view = Snapshot(0)

Observe ==
    /\ \E k \in 0..Current : view' = Snapshot(k)
    /\ UNCHANGED <<images, winners, issued, bases, answers, dead, submitted>>

\* One client per original invocation. Selecting a snapshot here is
\* independent of the observer. Prepared handles survive their issuers.
Prepare(r) ==
    /\ r \notin issued \cup dead
    /\ issued' = issued \cup {r}
    /\ \E k \in 0..Current : bases' = [bases EXCEPT ![r] = Version(k)]
    /\ UNCHANGED <<images, winners, answers, dead, submitted, view>>

Submit(r) ==
    /\ r \in issued \ submitted /\ submitted' = submitted \cup {r}
    /\ UNCHANGED <<images, winners, issued, bases, answers, dead, view>>

Commit(r) ==
    /\ r \in submitted
    /\ bases[r] = Version(Current) \/ Bug = "rebase"
    /\ LET b == Batches[r]
           changes == IF Bug = "split" THEN [k \in {0} |-> b[k]] ELSE b
       IN images' = Append(images, Apply(images[Current+1], changes))
    /\ winners' = Append(winners, Handle(r))
    /\ UNCHANGED <<issued, bases, answers, dead, submitted, view>>

\* The resolver may be a new process. answers records definitive
\* knowledge. A call returning unknown leaves it unchanged.
Learn(r) ==
    /\ r \in issued /\ answers[r] = Unknown
    /\ bases[r].revision < Current
    /\ LET w == winners[bases[r].revision+1]
           same == IF Bug = "values" THEN w.changes = Batches[r] ELSE w = Handle(r)
       IN answers' = [answers EXCEPT ![r] = IF same THEN Won ELSE Lost]
    /\ UNCHANGED <<images, winners, issued, bases, dead, submitted, view>>

Crash(r) ==
    /\ r \notin dead /\ dead' = dead \cup {r}
    /\ UNCHANGED <<images, winners, issued, bases, answers, submitted, view>>
Next == Observe \/ \E r \in Requests : Prepare(r) \/ Submit(r) \/ Commit(r) \/ Learn(r) \/ Crash(r)
Spec == Init /\ [][Next]_vars

Complete ==
    /\ images[1] = Initial /\ Len(winners) = Current
    /\ view.version.revision \in 0..Current /\ view = Snapshot(view.version.revision)
    /\ \A i \in 1..Current : images[i+1] = Apply(images[i], winners[i].changes)
Unique ==
    \A i \in 1..Current :
        LET w == winners[i] IN
            /\ w.id \in submitted /\ w.id \in issued /\ w = Handle(w.id) /\ w.base = Version(i-1)
            /\ \A j \in 1..(i-1) : winners[j].base # w.base
Accurate ==
    \A r \in Requests : answers[r] # Unknown =>
        /\ r \in issued /\ bases[r].revision < Current
        /\ answers[r] = IF winners[bases[r].revision+1] = Handle(r) THEN Won ELSE Lost

\* Progress only for clients that keep trying. Recovery by an independent
\* reader after death is separately exercised in Transfer.
FairSpec == Spec /\ \A r \in Requests :
    /\ WF_vars(r \notin dead /\ Commit(r))
    /\ WF_vars(r \notin dead /\ Learn(r))
Resolution == \A r \in Requests : (r \in submitted) ~> (r \in dead \/ answers[r] # Unknown)
============================================================================
