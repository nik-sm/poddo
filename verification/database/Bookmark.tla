------------------------------ MODULE Bookmark ------------------------------
\* Can a reader start from one saved state instead of the first record?
\* A client saves its replayed state in a file that others may replace.
\* An old writer can put back an older bookmark at any time.
\* A power cut may remove records that were linked but not yet synced.
\* Numbered records are never deleted, so a late commit still finds its
\* position taken.
EXTENDS Integers, Sequences
CONSTANT Fault
Attempts == 1..4
None == -1
\* A state is the exact list of records replayed to reach it. Any
\* missing, extra or reordered record therefore gives another state.
VARIABLES log,    \* the numbered record files, in order
          safe,   \* how many of them survive a power cut
          base,   \* the revision each attempt competes against
          seen,   \* the state it was checked against
          told,   \* attempts reported to a caller as committed
          marks,  \* every bookmark ever written, replaced or not
          view,   \* one client's current state. Reopening covers others
          cuts, late
vars == <<log,safe,base,seen,told,marks,view,cuts,late>>
Range(s) == {s[i] : i \in 1..Len(s)}
First(s,k) == SubSeq(s,1,k)
Shown == IF Fault = "unsynced" THEN Len(log) ELSE safe

Init == /\ log = <<>> /\ safe = 0 /\ told = {} /\ marks = {} /\ view = <<>>
        /\ base = [a \in Attempts |-> None] /\ seen = [a \in Attempts |-> <<>>]
        /\ cuts = 0 /\ late = FALSE

Sync == /\ safe # Len(log) /\ safe' = Len(log)
        /\ UNCHANGED <<log,base,seen,told,marks,view,cuts,late>>
\* Read the next record, then sync the directory before using the result.
Read == /\ Len(view) < Shown /\ view' = Append(view,log[Len(view)+1])
        /\ UNCHANGED <<log,safe,base,seen,told,marks,cuts,late>>
\* Saved attempts and requests in flight survive their client.
Prepare(a) == /\ base[a] = None
              /\ base' = [base EXCEPT ![a] = Len(view)]
              /\ seen' = [seen EXCEPT ![a] = view]
              /\ UNCHANGED <<log,safe,told,marks,view,cuts,late>>
Link(a) == /\ base[a] = Len(log) /\ log' = Append(log,a)
           /\ UNCHANGED <<safe,base,seen,told,marks,view,cuts,late>>
Tell(a) == /\ base[a] \in 0..(Len(log)-1) /\ log[base[a]+1] = a
           /\ base[a] < safe \/ Fault = "hasty"
           /\ told' = told \cup {a}
           /\ UNCHANGED <<log,safe,base,seen,marks,view,cuts,late>>
\* A bookmark is private until complete. Loading checks its checksum
\* and database ID. This set includes delayed and replaced ones.
Save == /\ view # <<>> /\ marks' = marks \cup {[rev |-> Len(view), state |-> view]}
        /\ UNCHANGED <<log,safe,base,seen,told,view,cuts,late>>
\* A stale directory lookup or a delayed rename can select any of them.
\* A missing or unreadable bookmark means reading from the beginning.
Open == /\ \/ view' = <<>>
           \/ \E m \in marks :
                /\ Fault = "tail" => /\ m.rev <= Len(log)
                                     /\ log[m.rev] = m.state[m.rev]
                /\ view' = m.state
        /\ UNCHANGED <<log,safe,base,seen,told,marks,cuts,late>>
PowerCut == /\ cuts = 0 /\ cuts' = 1
            /\ \E k \in safe..Len(log) : log' = First(log,k) /\ safe' = k
            \* In the faulty cases restart every client. Only files remain.
            /\ view' = IF Fault = "none" THEN view ELSE <<>>
            /\ UNCHANGED <<base,seen,told,marks,late>>

\* Faults. Record its own proposal before it is known to have won.
Guess == /\ Fault = "guess"
         /\ \E a \in Attempts : /\ base[a] = Len(view)
                                /\ marks' = marks \cup {[rev |-> Len(view)+1, state |-> Append(view,a)]}
         /\ UNCHANGED <<log,safe,base,seen,told,view,cuts,late>>
\* Accept a partly written file or one from another database.
Broken == /\ \/ Fault = "torn" /\ \E m \in marks : view' = Append(First(m.state,m.rev-1),0)
             \/ Fault = "foreign" /\ view' = <<0>>
          /\ UNCHANGED <<log,safe,base,seen,told,marks,cuts,late>>
\* Delete the records a bookmark covers. A late link then succeeds.
Reuse(a) == /\ Fault = "delete" /\ \E m \in marks : base[a] \in 0..(m.rev-1)
            /\ a \notin Range(log)
            /\ told' = told \cup {a} /\ late' = TRUE
            /\ UNCHANGED <<log,safe,base,seen,marks,view,cuts>>

\* "tail" and "unsynced" both read before the sync.
Early == /\ Fault = "tail" /\ Len(view) < Len(log)
         /\ view' = Append(view,log[Len(view)+1])
         /\ UNCHANGED <<log,safe,base,seen,told,marks,cuts,late>>
Next == Sync \/ Read \/ Early \/ Save \/ Open \/ PowerCut \/ Guess \/ Broken
        \/ \E a \in Attempts : Prepare(a) \/ Link(a) \/ Tell(a) \/ Reuse(a)
\* Attempts are interchangeable. Issue them in order.
Spec == Init /\ [][Next /\ \A a \in 2..4 : base'[a] # None => base'[a-1] # None]_vars

\* Whatever the starting point, the state is the replay of the real history.
Correct == Len(view) <= Len(log) /\ view = First(log,Len(view))
\* Nothing reported as committed is ever lost.
Kept == told \subseteq Range(log)
\* Every decision took effect on exactly the state it was checked against.
Checked == \A i \in 1..Len(log) : seen[log[i]] = First(log,i-1)
Once == \A i,j \in 1..Len(log) : log[i] = log[j] => i = j

\* Show that the interesting cases do occur.
Backward == \E m,o \in marks : o.rev < m.rev /\ view = o.state /\ Len(log) > m.rev
NoBackward == ~(Backward /\ cuts = 1)
NoLateLoser == ~(\E m \in marks, a \in Attempts :
    base[a] \in 0..(m.rev-1) /\ a \notin Range(log) /\ told # {} /\ view = m.state)
NoLostRecord == [][Len(log') >= Len(log)]_vars
=============================================================================
