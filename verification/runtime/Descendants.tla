--------------------------- MODULE Descendants ---------------------------
CONSTANTS ScriptOnly, TrustLoss, ObserveEOF
VARIABLES live, forked, worker, helper, stop, phase
vars == <<live, forked, worker, helper, stop, phase>>

\* One running attempt with a detached child. A final fork may race
\* termination. Processes stay in this tree through adoption and reaping.
Init ==
    /\ live = {"script", "child"} /\ forked = "never"
    /\ worker = TRUE /\ helper = "watching"
    /\ stop = FALSE /\ phase = "held"

Fork ==
    /\ "child" \in live /\ forked = "never"
    /\ live' = live \cup {"late"} /\ forked' = IF stop THEN "duringStop" ELSE "early"
    /\ UNCHANGED <<worker, helper, stop, phase>>

Reap(p) ==
    /\ p \in live /\ live' = live \ {p}
    /\ UNCHANGED <<forked, worker, helper, stop, phase>>

WorkerDies ==
    /\ worker /\ worker' = FALSE
    /\ UNCHANGED <<live, forked, helper, stop, phase>>

LoseReport ==
    /\ helper = "watching" /\ helper' = "lost"
    /\ UNCHANGED <<live, forked, worker, stop, phase>>

\* Cancellation, wall deadline, grace expiry or EOF after worker death.
Stop ==
    /\ helper = "watching" /\ ~stop /\ live # {}
    /\ worker \/ ObserveEOF \/ "script" \notin live
    /\ stop' = TRUE
    /\ UNCHANGED <<live, forked, worker, helper, phase>>

\* Fairness for Drain assumes eventual delivery to a remaining process.
Drain == helper = "watching" /\ stop /\ \E p \in live : Reap(p)

Report ==
    /\ helper = "watching"
    /\ IF ScriptOnly THEN "script" \notin live ELSE live = {}
    /\ helper' = "reported"
    /\ UNCHANGED <<live, forked, worker, stop, phase>>

Collect ==
    /\ worker /\ phase = "held"
    /\ helper = "reported" \/ (TrustLoss /\ helper = "lost")
    /\ phase' = "collecting"
    /\ UNCHANGED <<live, forked, worker, helper, stop>>

Advance(before, after) ==
    /\ worker /\ phase = before /\ phase' = after
    /\ UNCHANGED <<live, forked, worker, helper, stop>>

Finish == Collect \/ Advance("collecting", "published") \/ Advance("published", "released")
Next == Fork \/ (\E p \in live : Reap(p)) \/ WorkerDies \/ LoseReport \/ Stop \/ Report \/ Finish
Spec == Init /\ [][Next]_vars

EmptyBeforeCollection == phase # "held" => live = {}
RequiresReport == phase # "held" => helper = "reported"
NoLateFork == forked # "duringStop"
NoNaturalCompletion == ~(phase = "released" /\ ~stop /\ forked = "early")

FairSpec == Spec /\ WF_vars(Stop) /\ WF_vars(Drain) /\ WF_vars(Report) /\ WF_vars(Finish)
Completion == <> (phase = "released" \/ ~worker \/ helper = "lost")
AfterWorkerDeath == ~worker ~> (live = {} \/ helper = "lost")
=========================================================================
