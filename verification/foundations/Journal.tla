---------------------------- MODULE Journal ----------------------------
EXTENDS Versions
CONSTANT Requests
ASSUME 0 \notin Requests
\* Each positive request ID denotes one exact immutable value. The durable
\* state is just history. The other variables describe invocation and I/O.
VARIABLES history, issued, base, reply, dead
vars == <<history, issued, base, reply, dead>>

Init ==
    /\ history = <<>> /\ issued = {} /\ dead = {}
    /\ base = [r \in Requests |-> <<>>]
    /\ reply = [r \in Requests |-> 0]

\* The caller selects a historical snapshot and proposes exactly one row.
Begin(r) ==
    /\ r \notin issued \cup dead
    /\ issued' = issued \cup {r}
    /\ \E k \in 0..Len(history) : base' = [base EXCEPT ![r] = Prefix(history, k)]
    /\ UNCHANGED <<history, reply, dead>>

\* An outstanding request outlives its caller. No negative decision from
\* silence. A different winner permanently aborts this exact proposal.
Commit(r) ==
    /\ r \in issued
    /\ Install(history, base[r], r, history')
    /\ UNCHANGED <<issued, base, reply, dead>>

Read(r) ==
    /\ r \in issued \ dead /\ reply[r] = 0
    /\ Len(history) > Len(base[r])
    /\ reply' = [reply EXCEPT ![r] = Winner(history, base[r])]
    /\ UNCHANGED <<history, issued, base, dead>>

Crash(r) ==
    /\ r \notin dead /\ dead' = dead \cup {r}
    /\ UNCHANGED <<history, issued, base, reply>>

Next == \E r \in Requests : Begin(r) \/ Commit(r) \/ Read(r) \/ Crash(r)
Spec == Init /\ [][Next]_vars

Sound ==
    /\ \A i \in 1..Len(history) :
         LET r == history[i] IN r \in issued /\ base[r] = Prefix(history, i - 1)
    /\ \A r \in Requests : reply[r] # 0 =>
         /\ r \in issued /\ Len(history) > Len(base[r])
         /\ reply[r] = Winner(history, base[r])

FairSpec == Spec /\ \A r \in Requests : WF_vars(r \notin dead /\ Commit(r)) /\ WF_vars(Read(r))
Resolution == \A r \in Requests : (r \in issued) ~> (r \in dead \/ reply[r] # 0)
========================================================================
