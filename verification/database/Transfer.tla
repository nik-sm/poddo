----------------------------- MODULE Transfer ------------------------------
\* Can two writers spend the same unit or mistake a later reversal for a failed transfer?
\* TLC checks conservation and recovery of the original decisions after the balances return to their starting values.
EXTENDS Naturals, Sequences, TLC
CONSTANT Bug
VARIABLES images, winners, issued, bases, answers, dead, submitted, view, lost, retried
A == 0
B == 1
Accounts(a,b) == [k \in {A,B} |-> IF k = A THEN a ELSE b]
Start == Accounts(1,0) @@ (2 :> 1)
Forward == Accounts(0,1)
Changes == <<Forward, Forward, Accounts(1,0), (2 :> 2), (2 :> 1)>>
M == INSTANCE AtomicMap WITH Requests <- 1..5, Database <- 7, Initial <- Start, Batches <- Changes
all == <<images, winners, issued, bases, answers, dead, submitted, view, lost, retried>>
Init == M!Init /\ lost = FALSE /\ retried = FALSE

\* All guards use the exact selected snapshot, even if already stale.
Eligible(r,k) ==
    LET m == images[k+1] IN
    CASE r \in {1,2} -> k = 0 /\ m[A] = 1 /\ m[B] = 0
      [] r = 3 -> m[B] = 1 /\ m[A] = 0
      [] r = 4 -> k = 2 /\ 2 \in DOMAIN m
      [] r = 5 -> 2 \notin DOMAIN m

Work(r) ==
    \/ M!Prepare(r) /\ Eligible(r,bases'[r].revision)
    \/ M!Submit(r)
    \/ M!Commit(r)
    \/ M!Learn(r)
    \/ r = 1 /\ M!Crash(r)
Step ==
    \/ /\ M!Observe \/ (\E r \in 1..5 : Work(r))
       /\ UNCHANGED <<lost, retried>>
    \/ /\ ~lost /\ M!Current = 1 /\ winners[1].id = 1 /\ 2 \in issued
       /\ answers[1] = 0 /\ dead = {} /\ lost' = TRUE /\ UNCHANGED <<images, winners, issued, bases, answers, dead, submitted, view, retried>>
    \/ /\ ~retried /\ M!Current = 4 /\ lost /\ answers[1] = 1 /\ answers[2] = 2
       /\ retried' = TRUE /\ UNCHANGED <<images, winners, issued, bases, answers, dead, submitted, view, lost>>
Spec == Init /\ [][Step]_all
Mapped == M!Spec
Safe == M!Complete /\ M!Unique /\ M!Accurate
Conserved ==
    \A m \in {images[i] : i \in DOMAIN images} :
        m[A] \in 0..1 /\ m[B] \in 0..1 /\ m[A] + m[B] = 1
Unique == M!Unique
Accurate == M!Accurate
NoTransfer == view.data[B] # 1
\* Force death after lost acknowledgement but before reversal, and both
\* reads after restoration. Retransmission projects to stutter.
HistoryStep ==
    /\ Step
    /\ (M!Current' > 0 => {1,2} \subseteq submitted)
    /\ (dead' # {} => lost)
    /\ (M!Current' >= 2 => dead # {})
    /\ (answers'[1] # 0 \/ answers'[2] # 0 => M!Current = 4)
History == Init /\ [][HistoryStep]_all
NoRecovery == ~(retried /\ images[5] = Start /\ view = M!Snapshot(4))
FairSpec == Spec /\ \A r \in 1..5 : WF_all(M!Commit(r) /\ UNCHANGED <<lost, retried>>)
    /\ WF_all(M!Learn(r) /\ UNCHANGED <<lost, retried>>)
Resolution == \A r \in 1..5 : (r \in submitted) ~> (answers[r] # 0)
============================================================================
